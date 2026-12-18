//! Mounts the MCP server onto the axum app as `/mcp` (Streamable HTTP).
//!
//! Stateless by design: no session pinning, so every request carries the
//! principal its API key resolved to, and key revocation is instant.

use rmcp::transport::streamable_http_server::{
    session::never::NeverSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use vctx_db::services::Services;
use vctx_mcp::VctxMcp;

/// Build the MCP tower service over shared services. The factory runs per
/// request inside the auth middleware's `CURRENT_PRINCIPAL` scope.
pub fn mcp_service(services: Services) -> StreamableHttpService<VctxMcp, NeverSessionManager> {
    let config = StreamableHttpServerConfig::default()
        // Stateless MCP: no session issuance at all...
        .with_legacy_session_mode(false)
        // ...and JSON answers keep the stdio bridge and curl tests simple.
        .with_json_response(true)
        .with_allowed_hosts(allowed_hosts());

    StreamableHttpService::new(
        move || {
            let principal = vctx_mcp::CURRENT_PRINCIPAL
                .try_with(|p| p.clone())
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "no authenticated principal",
                    )
                })?;
            Ok(VctxMcp::new(services.clone(), principal))
        },
        NeverSessionManager::default().into(),
        config,
    )
}

/// `Host` authorities the MCP transport accepts. rmcp only allows loopback by
/// default (DNS-rebinding protection); behind our TLS proxy the external
/// `Host` arrives unchanged, so deployments list their public names in
/// `VCTX_MCP_ALLOWED_HOSTS` (comma-separated, `host` or `host:port`) next to
/// the loopback defaults. Unset keeps stock behavior.
fn allowed_hosts() -> Vec<String> {
    let mut hosts = StreamableHttpServerConfig::default().allowed_hosts;
    if let Ok(extra) = std::env::var("VCTX_MCP_ALLOWED_HOSTS") {
        hosts.extend(
            extra
                .split(',')
                .map(str::trim)
                .filter(|host| !host.is_empty())
                .map(str::to_owned),
        );
    }
    hosts
}
