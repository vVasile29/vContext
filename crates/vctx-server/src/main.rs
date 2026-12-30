//! vContext server.

mod api;
mod auth;
mod dto;
mod idempotency;
mod mcp;
mod oidc;

use vctx_server::sync;

use std::sync::Arc;

use axum::{
    middleware,
    routing::{get, post},
    Router,
};
use tower_http::trace::TraceLayer;
use vctx_core::embed::HashEmbedder;
use vctx_db::services::Services;

pub struct AppState {
    pub services: Services,
    pub engine: sync::SyncEngine,
    pub git: vctx_git::GitEngine,
    /// OIDC (Keycloak) verification for user tokens; None = keys only.
    pub oidc: Option<Arc<oidc::Oidc>>,
    pub oidc_group_access: Option<auth::GroupAccess>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,vctx=info,vctx_db=info,vctx_server=info".into()),
        )
        .init();

    let db_url = std::env::var("VCTX_DB_URL")
        .unwrap_or_else(|_| "postgres://vctx:vctx@localhost:5432/vcontext".into());
    let addr = std::env::var("VCTX_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".into());

    let db = vctx_db::Db::connect(&db_url).await?;
    vctx_db::bootstrap(&db).await?;

    // The embedder is deployment config. Swapping providers means
    // constructing a different `dyn Embedder` here and nothing else —
    // existing workspaces keep their generation-tagged vectors and reindex
    // into the new generation on demand (`vctx reindex` after a model
    // change creates/activates it via the same lifecycle code).
    let embedder: std::sync::Arc<dyn vctx_core::embed::Embedder> =
        match std::env::var("VCTX_EMBEDDER")
            .unwrap_or_else(|_| "hash".into())
            .as_str()
        {
            "hash" | "" => Arc::new(HashEmbedder::default()),
            name => match vctx_embed::spec_from_name(name) {
                Some(spec) => {
                    tracing::info!(
                        model = name,
                        "loading fastembed model (downloads on first run)"
                    );
                    Arc::new(vctx_embed::FastEmbedder::new(spec)?)
                }
                None => {
                    tracing::warn!("unknown VCTX_EMBEDDER `{name}`; falling back to hash embedder");
                    Arc::new(HashEmbedder::default())
                }
            },
        };
    tracing::info!(
        provider = embedder.info().provider,
        model = embedder.info().model,
        dims = embedder.info().dims,
        "embedder ready"
    );
    let oidc = oidc::Oidc::from_env().map(Arc::new);
    let oidc_group_access = auth::GroupAccess::from_env(oidc.as_deref())?;
    let people_reader_group: Option<Arc<str>> = match std::env::var("VCTX_PEOPLE_READER_GROUP") {
        Ok(group) => {
            anyhow::ensure!(
                oidc_group_access.is_some()
                    && group.starts_with('/')
                    && group.split('/').skip(1).all(|part| {
                        !part.is_empty() && part.trim() == part && !matches!(part, "." | "..")
                    })
                    && group.len() <= 200 && !group.chars().any(char::is_control),
                "VCTX_PEOPLE_READER_GROUP requires Keycloak-managed access and a full group path"
            );
            Some(Arc::from(group))
        }
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(o) = &oidc {
        tracing::info!(issuer = %o.issuer_summary(), "OIDC enabled — user tokens accepted");
    }
    // Optional LLM query expansion for hybrid search. Off unless ALL of
    // VCTX_LLM_URL (chat-completions endpoint), VCTX_LLM_KEY and
    // VCTX_LLM_MODEL are set — a deployment without an LLM stays fully
    // offline and deterministic, and even with one configured the search
    // path degrades to no-expansion on any LLM failure.
    let expander: Arc<dyn vctx_core::expand::QueryExpander> = match (
        std::env::var("VCTX_LLM_URL"),
        std::env::var("VCTX_LLM_KEY"),
        std::env::var("VCTX_LLM_MODEL"),
    ) {
        (Ok(url), Ok(key), Ok(model)) => {
            let timeout_ms: u64 = std::env::var("VCTX_LLM_TIMEOUT_MS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(2500);
            tracing::info!(
                model = %model,
                timeout_ms,
                "query expansion enabled — hybrid searches get 2–4 query variants"
            );
            Arc::new(vctx_agent::LlmExpander::new(
                url,
                key,
                model,
                std::time::Duration::from_millis(timeout_ms),
            ))
        }
        _ => Arc::new(vctx_core::expand::NoExpander),
    };
    let new_services = || {
        Services::new(db.clone(), embedder.clone())
            .with_expander(expander.clone())
            .with_people_reader_group(people_reader_group.clone())
    };
    let state = Arc::new(AppState {
        engine: sync::SyncEngine::new(new_services(), vctx_connectors::Registry::builtin()),
        git: vctx_git::GitEngine::new(
            new_services(),
            std::env::var("VCTX_DATA").unwrap_or_else(|_| "data".into()),
        ),
        services: new_services(),
        oidc,
        oidc_group_access,
    });

    // Continuous updates: heartbeat that runs whichever sources are due,
    // plus the git pass (import pushes / commit applied changes) for
    // workspaces with git enabled.
    tokio::spawn(sync::scheduler(
        Arc::new(state.engine.clone()),
        Arc::new(state.git.clone()),
        state.services.clone(),
    ));

    let api_routes = Router::new()
        .route("/v1/tree", get(api::tree))
        .route("/v1/resolve", get(api::resolve))
        .route("/v1/nodes/{id}", get(api::get_node))
        .route("/v1/folders", post(api::create_folder))
        .route("/v1/files", post(api::create_file))
        .route(
            "/v1/files/{id}",
            get(api::get_file)
                .patch(api::update_file)
                .delete(api::delete_node),
        )
        .route(
            "/v1/files/{id}/content",
            axum::routing::put(api::put_content),
        )
        .route("/v1/files/{id}/history", get(api::history))
        .route(
            "/v1/changes",
            post(api::propose_change).get(api::list_changes),
        )
        .route("/v1/changes/{id}", get(api::get_change))
        .route("/v1/changes/{id}/accept", post(api::accept_change))
        .route("/v1/changes/{id}/reject", post(api::reject_change))
        .route("/v1/changes/{id}/resolve", post(api::resolve_change))
        .route("/v1/search", post(api::search))
        .route("/v1/keys", get(api::list_keys).post(api::create_key))
        .route(
            "/v1/acls",
            get(api::list_access).put(api::grant).delete(api::revoke),
        )
        .route("/v1/connectors", get(api::list_connectors))
        .route(
            "/v1/sources",
            get(api::list_sources).post(api::create_source),
        )
        .route(
            "/v1/sources/{id}",
            axum::routing::delete(api::delete_source),
        )
        .route("/v1/sources/{id}/sync", post(api::sync_source))
        .route("/v1/git/status", get(api::git_status))
        .route("/v1/git/sync", post(api::git_sync))
        .route("/v1/skills", get(api::list_skills).post(api::publish_skill))
        .route("/v1/skills/{name}", get(api::get_skill))
        .route("/v1/context", get(api::folder_context))
        .route("/v1/me", get(api::me))
        .route("/v1/members", get(api::list_members).post(api::add_member))
        .route(
            "/v1/members/{id}",
            axum::routing::patch(api::set_member_role).delete(api::remove_member),
        )
        .route("/v1/groups", get(api::list_groups).put(api::register_group))
        .route(
            "/v1/workspace",
            get(api::get_workspace).put(api::update_workspace),
        )
        .route("/v1/admin/reindex", post(api::reindex))
        // everything under /v1 (except admin/init below) needs a valid key.
        // Layer order note: layers added LATER run FIRST; `idempotent` is
        // added before auth so it runs INSIDE it and can see the resolved
        // Principal in request extensions.
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            idempotency::idempotent,
        ))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_api_key,
        ));

    let mcp_router = axum::Router::new()
        .nest_service("/mcp", mcp::mcp_service(state.services.clone()))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::mcp_auth,
        ));

    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .merge(api_routes)
        .merge(mcp_router);
    // Managed deployments turn this off once their private bootstrap is done.
    // Only the explicit value "true" enables it when configured.
    let bootstrap_enabled = match std::env::var("VCTX_BOOTSTRAP_ENABLED") {
        Ok(value) => value == "true",
        Err(std::env::VarError::NotPresent) => true,
        Err(std::env::VarError::NotUnicode(_)) => false,
    };
    let app = if bootstrap_enabled {
        app.route("/v1/admin/init", post(api::init))
    } else {
        // Explicitly deny this path rather than falling through to MCP auth.
        app.route(
            "/v1/admin/init",
            post(|| async { axum::http::StatusCode::NOT_FOUND }),
        )
    };
    let app = app
        .with_state(state)
        .layer(TraceLayer::new_for_http());

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("vContext listening on http://{addr}");
    axum::serve(listener, app).await?;
    Ok(())
}
