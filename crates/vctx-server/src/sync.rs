//! The sync engine: run a source's connector against the repository.
//!
//! The engine holds no privilege of its own — every import executes as the
//! source's principal (`none` baseline + `edit` on the target folder), so
//! protection parks imports under protected folders and anything outside
//! the target is simply not writable. Connector output goes through the
//! ordinary change pipeline: one change per file, same audit trail.

use std::sync::Arc;

use serde::Serialize;
use vctx_connectors::Registry;
use vctx_core::connect::ItemAction;
use vctx_db::services::{Services, WriteOutcome};
use vctx_db::sources::Source;

#[derive(Clone)]
pub struct SyncEngine {
    services: Services,
    registry: Registry,
}

/// What one run did. `parked` = imports held by protection, awaiting review.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub polled: usize,
    pub created: u32,
    pub updated: u32,
    pub deleted: u32,
    pub parked: u32,
    pub skipped: u32,
    pub errors: Vec<String>,
}

impl SyncEngine {
    pub fn new(services: Services, registry: Registry) -> Self {
        Self { services, registry }
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Poll + apply. Persists the new cursor and a status line even when
    /// individual items failed (connector cursors are monotone).
    pub async fn run_source(&self, src: &Source) -> Result<SyncReport, String> {
        let connector = self
            .registry
            .get(&src.connector)
            .ok_or_else(|| format!("unknown connector `{}`", src.connector))?;

        let (items, new_cursor) = connector
            .poll(&src.config, &src.cursor)
            .await
            .map_err(|e| e.to_string())?;

        let principal = Services::source_principal(src.workspace_id, src);
        let mut report = SyncReport {
            polled: items.len(),
            ..Default::default()
        };

        for item in &items {
            let Some(path) = import_path(&src.target_path, &item.external_id) else {
                report.skipped += 1;
                report
                    .errors
                    .push(format!("skipped unsafe external id `{}`", item.external_id));
                continue;
            };
            match item.action {
                ItemAction::Upsert => match self
                    .apply_upsert(&principal, &path, &item.body_markdown)
                    .await
                {
                    Ok(outcome) => match outcome {
                        Outcome::Created => report.created += 1,
                        Outcome::Updated => report.updated += 1,
                        Outcome::Parked => report.parked += 1,
                    },
                    Err(err) => {
                        report.skipped += 1;
                        report.errors.push(format!("{path}: {err}"));
                    }
                },
                ItemAction::Delete => match self.apply_delete(&principal, &path).await {
                    Ok(true) => report.deleted += 1,
                    Ok(false) => report.skipped += 1,
                    Err(err) => {
                        report.skipped += 1;
                        report.errors.push(format!("{path}: {err}"));
                    }
                },
            }
        }

        let status = summarize(&report);
        if let Err(err) = self
            .services
            .record_source_run(src.id, &new_cursor, &status)
            .await
        {
            tracing::warn!(source = %src.id, error = %err, "could not record sync run");
        }
        tracing::info!(source = %src.name, polled = report.polled, created = report.created,
            updated = report.updated, deleted = report.deleted, parked = report.parked, "sync run done");
        Ok(report)
    }

    async fn apply_upsert(
        &self,
        principal: &vctx_core::Principal,
        path: &str,
        body: &str,
    ) -> vctx_core::Result<Outcome> {
        match self.services.get_node_by_path(principal, path).await {
            Ok(node) => match self
                .services
                .put_content(principal, node.id, body, Some(node.version))
                .await?
            {
                WriteOutcome::Applied { .. } => Ok(Outcome::Updated),
                WriteOutcome::PendingReview(_) => Ok(Outcome::Parked),
            },
            Err(vctx_core::Error::NotFound { .. }) => {
                let (_change, node) = self.services.create_file(principal, path, body).await?;
                Ok(if node.is_some() {
                    Outcome::Created
                } else {
                    Outcome::Parked
                })
            }
            Err(e) => Err(e),
        }
    }

    async fn apply_delete(
        &self,
        principal: &vctx_core::Principal,
        path: &str,
    ) -> vctx_core::Result<bool> {
        match self.services.get_node_by_path(principal, path).await {
            Ok(node) => {
                // Protected files refuse deletion via Conflict — surfaced as
                // an error line, the import simply stays until a human acts.
                self.services.delete(principal, node.id, false).await?;
                Ok(true)
            }
            Err(vctx_core::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

enum Outcome {
    Created,
    Updated,
    Parked,
}

/// `target/external_id` with traversal refused: ids come from an external
/// system and must never escape the import folder.
fn import_path(target: &str, external_id: &str) -> Option<String> {
    let ext = external_id.trim_matches('/');
    if ext.is_empty() || ext.split('/').any(|s| s == ".." || s.is_empty()) {
        return None;
    }
    Some(format!("{target}/{ext}"))
}

fn summarize(r: &SyncReport) -> String {
    if r.polled == 0 {
        "ok: no changes".into()
    } else if r.errors.is_empty() {
        format!(
            "ok: {} created, {} updated, {} deleted, {} parked",
            r.created, r.updated, r.deleted, r.parked
        )
    } else {
        format!(
            "partial: {} ok, {} skipped (first error: {})",
            r.created + r.updated + r.deleted + r.parked,
            r.skipped,
            r.errors[0]
        )
    }
}

/// The scheduler loop: a slow heartbeat that asks the DB which sources are
/// due (per-source schedule) and runs them. One run at a time keeps Postgres
/// and embedder load predictable; sources are due every `schedule_secs`.
/// Each tick also runs one git pass per enabled workspace (cheap when the
/// repo head has not moved).
pub async fn scheduler(engine: Arc<SyncEngine>, git: Arc<vctx_git::GitEngine>, services: Services) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let due = match vctx_db::sources::due(services.db_pool()).await {
            Ok(d) => d,
            Err(err) => {
                tracing::warn!(error = %err, "scheduler: due-sources query failed");
                continue;
            }
        };
        for src in due {
            if let Err(err) = engine.run_source(&src).await {
                tracing::warn!(source = %src.name, error = %err, "scheduled sync failed");
            }
        }
        git.tick().await;
    }
}
