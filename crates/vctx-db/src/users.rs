//! Identity directory: users (OIDC subjects), workspace memberships with
//! roles, and IdP-mirrored groups.
//!
//! Trust model: the OIDC layer (server) validates tokens; this module only
//! ever sees already-authenticated claims. A login UPSERTs the global user
//! row (identity), links a pre-provisioned by-email row by subject, and —
//! crucially — REQUIRES a `workspace_user` row: no membership, no access.
//! Group membership is replaced from the token on every login, so removing
//! someone from a Keycloak group revokes repository access at their next
//! request that authenticates.

use serde::Serialize;
use sqlx::PgPool;
use vctx_core::{Error, Id, Level, Result};

use crate::err::e;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Member {
    pub user_id: Id,
    pub subject: Option<String>,
    pub email: Option<String>,
    pub display: Option<String>,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    pub id: Id,
    pub name: String,
    pub members: Vec<Id>,
}

fn rank(l: &str) -> i32 {
    match l {
        "full" => 3,
        "edit" => 2,
        "read" => 1,
        _ => 0,
    }
}

/// Rank of a role's workspace baseline. Owner is governance itself.
pub fn role_baseline_rank(role: &str, admin_baseline: &str, member_baseline: &str) -> i32 {
    match role {
        "owner" => 3,
        "admin" => rank(admin_baseline),
        _ => rank(member_baseline),
    }
}

/// Login identity resolution. Returns `None` when the user has no
/// membership in the requested workspace (the server turns that into a
/// 403 "ask an owner to add you").
pub async fn resolve_login(
    pool: &PgPool,
    workspace_id: Option<Id>,
    subject: &str,
    email: Option<&str>,
    display: Option<&str>,
    groups: &[String],
) -> Result<Option<(Id, Id, String, Vec<Id>)>> {
    // Link or create the global identity row. If a pre-provisioned row
    // exists (same email, subject still NULL), adopt it and set the subject.
    let user_id: Id = if let Some(em) = email {
        let linked = sqlx::query_as::<_, (Id,)>(
            "UPDATE \"user\" SET subject = $1, display = COALESCE($3, display) \
             WHERE subject IS NULL AND lower(email) = lower($2) \
             RETURNING id",
        )
        .bind(subject)
        .bind(em)
        .bind(display)
        .fetch_optional(pool)
        .await
        .map_err(e)?;
        match linked {
            Some((id,)) => id,
            None => {
                sqlx::query_as::<_, (Id,)>(
                    "INSERT INTO \"user\" (id, subject, email, display) \
                     VALUES ($1, $2, $3, $4) \
                     ON CONFLICT (subject) DO UPDATE SET \
                       email = COALESCE(\"user\".email, EXCLUDED.email), \
                       display = COALESCE(EXCLUDED.display, \"user\".display) \
                     RETURNING id",
                )
                .bind(vctx_core::new_id())
                .bind(subject)
                .bind(em)
                .bind(display)
                .fetch_one(pool)
                .await
                .map_err(e)?
                .0
            }
        }
    } else {
        sqlx::query_as::<_, (Id,)>(
            "INSERT INTO \"user\" (id, subject, display) VALUES ($1, $2, $3) \
             ON CONFLICT (subject) DO UPDATE SET display = COALESCE(EXCLUDED.display, \"user\".display) \
             RETURNING id",
        )
        .bind(vctx_core::new_id())
        .bind(subject)
        .bind(display)
        .fetch_one(pool)
        .await
        .map_err(e)?
        .0
    };

    // Which workspace? explicit, or the user's only membership.
    let ws: Option<(Id, String)> = match workspace_id {
        Some(w) => sqlx::query_as::<_, (Id, String)>(
            "SELECT workspace_id, role FROM workspace_user WHERE workspace_id = $1 AND user_id = $2",
        )
        .bind(w)
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map_err(e)?,
        None => {
            let rows = sqlx::query_as::<_, (Id, String)>(
                "SELECT workspace_id, role FROM workspace_user WHERE user_id = $1 \
                 ORDER BY created_at LIMIT 2",
            )
            .bind(user_id)
            .fetch_all(pool)
            .await
            .map_err(e)?;
            match rows.len() {
                1 => Some(rows.into_iter().next().expect("len 1")),
                0 => None,
                // ambiguous without X-Workspace: refuse rather than guess
                _ => {
                    return Err(Error::Forbidden(
                        "user belongs to multiple workspaces; send X-Workspace".into(),
                    ))
                }
            }
        }
    };
    let Some((ws_id, role)) = ws else {
        return Ok(None);
    };

    // Mirror groups from the token: ensure rows, replace membership.
    let group_ids = sync_groups(pool, ws_id, user_id, groups).await?;
    Ok(Some((ws_id, user_id, role, group_ids)))
}

/// Enroll a subject already authorized by the caller's IdP group check.
/// Do not bind email-based invitations or allow a requested workspace to
/// override the sole configured workspace.
pub async fn resolve_group_login(
    pool: &PgPool,
    workspace_name: &str,
    requested_workspace: Option<Id>,
    subject: &str,
    display: Option<&str>,
    groups: &[String],
) -> Result<(Id, Id, String, Vec<Id>)> {
    let mut tx = pool.begin().await.map_err(e)?;
    let ws: Option<Id> = sqlx::query_scalar("SELECT id FROM workspace WHERE name = $1")
        .bind(workspace_name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(e)?;
    let ws = ws
        .filter(|ws| requested_workspace.is_none_or(|requested| requested == *ws))
        .ok_or_else(|| Error::Forbidden("workspace is not available for group sign-in".into()))?;
    let user_id: Id = sqlx::query_scalar(
        "INSERT INTO \"user\" (id, subject, display) VALUES ($1, $2, $3) \
         ON CONFLICT (subject) DO UPDATE SET display = COALESCE(EXCLUDED.display, \"user\".display) \
         RETURNING id",
    )
    .bind(vctx_core::new_id())
    .bind(subject)
    .bind(display)
    .fetch_one(&mut *tx)
    .await
    .map_err(e)?;
    sqlx::query(
        "INSERT INTO workspace_user (workspace_id, user_id, role) VALUES ($1, $2, 'member') \
         ON CONFLICT (workspace_id, user_id) DO NOTHING",
    )
    .bind(ws)
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .map_err(e)?;
    let role = sqlx::query_scalar(
        "SELECT role FROM workspace_user WHERE workspace_id = $1 AND user_id = $2",
    )
    .bind(ws)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(e)?;
    tx.commit().await.map_err(e)?;
    let group_ids = sync_groups(pool, ws, user_id, groups).await?;
    Ok((ws, user_id, role, group_ids))
}

pub(crate) async fn ensure_group(pool: &PgPool, workspace: Id, name: &str) -> Result<Id> {
    sqlx::query_scalar(
        "INSERT INTO \"group\" (id, workspace_id, name) VALUES ($1, $2, $3) \
         ON CONFLICT (workspace_id, name) DO UPDATE SET name = EXCLUDED.name \
         RETURNING id",
    )
    .bind(vctx_core::new_id())
    .bind(workspace)
    .bind(name)
    .fetch_one(pool)
    .await
    .map_err(e)
}

/// Ensure workspace group rows for the claimed names and make the user's
/// group membership exactly match the token.
pub async fn sync_groups(pool: &PgPool, ws: Id, user_id: Id, names: &[String]) -> Result<Vec<Id>> {
    let mut ids = Vec::new();
    for name in names {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.len() > 200 {
            continue;
        }
        let id = ensure_group(pool, ws, trimmed).await?;
        ids.push(id);
    }
    // Replace: memberships not in the token are revoked.
    sqlx::query(
        "DELETE FROM workspace_user_group WHERE user_id = $1 \
         AND group_id IN (SELECT id FROM \"group\" WHERE workspace_id = $2)",
    )
    .bind(user_id)
    .bind(ws)
    .execute(pool)
    .await
    .map_err(e)?;
    for gid in &ids {
        sqlx::query(
            "INSERT INTO workspace_user_group (group_id, user_id) VALUES ($1, $2) \
             ON CONFLICT DO NOTHING",
        )
        .bind(gid)
        .bind(user_id)
        .execute(pool)
        .await
        .map_err(e)?;
    }
    Ok(ids)
}

pub async fn list_members(pool: &PgPool, ws: Id) -> Result<Vec<Member>> {
    list_members_raw(pool, ws).await
}

pub async fn list_members_raw(pool: &PgPool, ws: Id) -> Result<Vec<Member>> {
    let rows = sqlx::query_as::<_, Member>(
        "SELECT u.id AS user_id, u.subject, u.email, u.display, wu.role, wu.created_at \
         FROM workspace_user wu JOIN \"user\" u ON u.id = wu.user_id \
         WHERE wu.workspace_id = $1 ORDER BY \
           CASE wu.role WHEN 'owner' THEN 0 WHEN 'admin' THEN 1 ELSE 2 END, \
           COALESCE(u.display, u.email, u.subject)",
    )
    .bind(ws)
    .fetch_all(pool)
    .await
    .map_err(e)?;
    Ok(rows)
}

/// Pre-provision (or update the role of) a member by subject and/or email.
pub async fn add_member(
    pool: &PgPool,
    ws: Id,
    subject: Option<&str>,
    email: Option<&str>,
    display: Option<&str>,
    role: &str,
) -> Result<Id> {
    if !matches!(role, "owner" | "admin" | "member") {
        return Err(Error::Invalid("role must be owner|admin|member".into()));
    }
    if subject.is_none() && email.is_none() {
        return Err(Error::Invalid("member needs a subject and/or email".into()));
    }
    let user_id: Id = match (subject, email) {
        (Some(s), _) => {
            sqlx::query_as::<_, (Id,)>(
                "INSERT INTO \"user\" (id, subject, email, display) VALUES ($1, $2, $3, $4) \
                 ON CONFLICT (subject) DO UPDATE SET \
                   email = COALESCE(EXCLUDED.email, \"user\".email), \
                   display = COALESCE(EXCLUDED.display, \"user\".display) \
                 RETURNING id",
            )
            .bind(vctx_core::new_id())
            .bind(s)
            .bind(email)
            .bind(display)
            .fetch_one(pool)
            .await
            .map_err(e)?
            .0
        }
        (None, Some(em)) => {
            // Match an existing user by email first (already logged in).
            if let Some((id,)) =
                sqlx::query_as::<_, (Id,)>("SELECT id FROM \"user\" WHERE lower(email) = lower($1)")
                    .bind(em)
                    .fetch_optional(pool)
                    .await
                    .map_err(e)?
            {
                id
            } else {
                sqlx::query_as::<_, (Id,)>(
                    "INSERT INTO \"user\" (id, email, display) VALUES ($1, $2, $3) RETURNING id",
                )
                .bind(vctx_core::new_id())
                .bind(em)
                .bind(display)
                .fetch_one(pool)
                .await
                .map_err(e)?
                .0
            }
        }
        (None, None) => unreachable!("checked above"),
    };
    sqlx::query(
        "INSERT INTO workspace_user (workspace_id, user_id, role) VALUES ($1, $2, $3) \
         ON CONFLICT (workspace_id, user_id) DO UPDATE SET role = EXCLUDED.role",
    )
    .bind(ws)
    .bind(user_id)
    .bind(role)
    .execute(pool)
    .await
    .map_err(e)?;
    Ok(user_id)
}

pub async fn set_role(pool: &PgPool, ws: Id, user_id: Id, role: &str) -> Result<bool> {
    if !matches!(role, "owner" | "admin" | "member") {
        return Err(Error::Invalid("role must be owner|admin|member".into()));
    }
    let res =
        sqlx::query("UPDATE workspace_user SET role = $3 WHERE workspace_id = $1 AND user_id = $2")
            .bind(ws)
            .bind(user_id)
            .bind(role)
            .execute(pool)
            .await
            .map_err(e)?;
    Ok(res.rows_affected() > 0)
}

/// Remove membership. Direct user ACL grants are removed too — leaving
/// them would resurrect access on re-join as a surprise.
pub async fn remove_member(pool: &PgPool, ws: Id, user_id: Id) -> Result<bool> {
    let mut tx = pool.begin().await.map_err(e)?;
    sqlx::query(
        "DELETE FROM acl WHERE workspace_id = $1 AND principal_type = 'user' AND principal_id = $2",
    )
    .bind(ws)
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .map_err(e)?;
    let res = sqlx::query("DELETE FROM workspace_user WHERE workspace_id = $1 AND user_id = $2")
        .bind(ws)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(e)?;
    tx.commit().await.map_err(e)?;
    Ok(res.rows_affected() > 0)
}

pub async fn list_groups(pool: &PgPool, ws: Id) -> Result<Vec<Group>> {
    let rows = sqlx::query_as::<_, (Id, String, Option<Vec<Id>>)>(
        "SELECT g.id, g.name, \
           (SELECT array_agg(wug.user_id) FROM workspace_user_group wug WHERE wug.group_id = g.id) \
         FROM \"group\" g WHERE g.workspace_id = $1 ORDER BY g.name",
    )
    .bind(ws)
    .fetch_all(pool)
    .await
    .map_err(e)?;
    Ok(rows
        .into_iter()
        .map(|(id, name, members)| Group {
            id,
            name,
            members: members.unwrap_or_default(),
        })
        .collect())
}

pub async fn group_names(pool: &PgPool, ws: Id, ids: &[Id]) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as::<_, (String,)>(
        "SELECT name FROM \"group\" WHERE workspace_id = $1 AND id = ANY($2) ORDER BY name",
    )
    .bind(ws)
    .bind(ids)
    .fetch_all(pool)
    .await
    .map_err(e)?;
    Ok(rows.into_iter().map(|(n,)| n).collect())
}

pub async fn get_role(pool: &PgPool, ws: Id, user_id: Id) -> Result<Option<String>> {
    Ok(sqlx::query_as::<_, (String,)>(
        "SELECT role FROM workspace_user WHERE workspace_id = $1 AND user_id = $2",
    )
    .bind(ws)
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(e)?
    .map(|(r,)| r))
}

/// The role baselines of a workspace (for the evaluator and the API).
pub async fn baselines(pool: &PgPool, ws: Id) -> Result<(Level, Level)> {
    let row = sqlx::query_as::<_, (String, String)>(
        "SELECT admin_baseline, member_baseline FROM workspace WHERE id = $1",
    )
    .bind(ws)
    .fetch_optional(pool)
    .await
    .map_err(e)?;
    Ok(match row {
        Some((a, m)) => (
            Level::parse(&a).unwrap_or(Level::Edit),
            Level::parse(&m).unwrap_or(Level::Read),
        ),
        None => (Level::Edit, Level::Read),
    })
}

pub async fn set_baselines(pool: &PgPool, ws: Id, admin: Level, member: Level) -> Result<()> {
    sqlx::query("UPDATE workspace SET admin_baseline = $2, member_baseline = $3 WHERE id = $1")
        .bind(ws)
        .bind(admin.as_str())
        .bind(member.as_str())
        .execute(pool)
        .await
        .map_err(e)?;
    Ok(())
}
