//! vctx — the vContext CLI. One binary, REST client to any vContext server.
//!
//! Config: `vcontext/config.json` under the user's configuration directory,
//! with named profiles and flags/environment variables for overrides.

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;
use uuid::Uuid;
use vctx_client_config::Connection;

#[derive(Parser)]
#[command(
    name = "vctx",
    version,
    about = "vContext — a context repository for humans and agents"
)]
struct Cli {
    /// Server base URL, e.g. http://localhost:8080
    #[arg(long, env = "VCTX_SERVER", global = true)]
    server: Option<String>,
    /// API key (vctx_live_...) or OIDC user token (a JWT)
    #[arg(long, env = "VCTX_KEY", global = true)]
    key: Option<String>,
    /// Workspace id to act in. Only needed for user tokens when the
    /// person belongs to more than one workspace.
    #[arg(long, env = "VCTX_WORKSPACE", global = true)]
    workspace: Option<String>,
    /// Named connection profile from config.json (or VCTX_PROFILE).
    #[arg(long, env = "VCTX_PROFILE", global = true, value_name = "NAME")]
    profile: Option<String>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Sign in as a person through your browser
    Login,
    /// Remove the saved personal sign-in from this machine
    Logout,
    /// One-shot bootstrap: create the first workspace + API key
    Init {
        #[arg(long, default_value = "default")]
        workspace: String,
        #[arg(long, default_value = "cli")]
        key_name: String,
    },
    /// List the tree (default: root)
    Ls { path: Option<String> },
    /// Print a file's markdown
    Cat { target: String },
    /// Create or replace a file. `--from -` reads stdin.
    Put {
        path: String,
        #[arg(long)]
        from: Option<String>,
        /// Replace an existing file (PUT content) instead of create.
        #[arg(long)]
        replace: bool,
    },
    /// Create a folder (parents created as needed)
    Mkdir { path: String },
    /// Delete a file or (with -r) a folder subtree
    Rm {
        target: String,
        #[arg(short, long)]
        recursive: bool,
    },
    /// Protect / unprotect a node (changes then require review)
    Protect {
        target: String,
        #[arg(long)]
        off: bool,
    },
    /// Show version history of a file
    History { target: String },
    /// Hybrid search (modes: hybrid|keyword|vector|regex)
    Search {
        query: String,
        #[arg(long, default_value = "hybrid")]
        mode: String,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Skip LLM query expansion (hybrid): search the literal query only
        #[arg(long)]
        no_expand: bool,
    },
    /// Manage changes
    Changes {
        #[command(subcommand)]
        cmd: ChangesCmd,
    },
    /// Manage API keys and their access levels
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
    },
    /// Manage continuous-update sources (fs/git imports)
    Source {
        #[command(subcommand)]
        cmd: SourceCmd,
    },
    /// Browse and publish skills (instruction packs under /.skills/)
    Skills {
        #[command(subcommand)]
        cmd: SkillsCmd,
    },
    /// Print the .context.md instruction chain for a path
    Context { path: String },
    /// Who am I: kind, workspace, role and mirrored groups of the token
    Me,
    /// Manage workspace members (people with access)
    Members {
        #[command(subcommand)]
        cmd: MembersCmd,
    },
    /// List workspace groups mirrored from the identity provider
    Groups,
    /// Workspace access defaults (role baselines)
    Workspace {
        #[command(subcommand)]
        cmd: WorkspaceCmd,
    },
    /// Git interchange: a cloneable repo mirroring this workspace
    Git {
        #[command(subcommand)]
        cmd: GitCmd,
    },
    /// Rebuild the search index for all files
    Reindex,
    /// MCP-over-stdio bridge: speak MCP on stdin/stdout, forward to the
    /// server's /mcp endpoint over HTTP with the configured API key.
    /// This is how Claude Desktop / Cursor connect: command = `vctx`, args = ["bridge"].
    Bridge,
}

#[derive(Subcommand)]
enum ChangesCmd {
    /// List recent changes
    List {
        #[arg(long)]
        status: Option<String>,
    },
    /// Show a change and its edits (full uuid or short prefix)
    Show { id: String },
    /// Accept a change (applies all edits atomically)
    Accept { id: String },
    /// Reject a change
    Reject {
        id: String,
        #[arg(long, default_value = "rejected via CLI")]
        reason: String,
    },
    /// Partially resolve: accept some edits, reject the rest. Every pending
    /// edit must be decided exactly once; edit ids come from `show`.
    Resolve {
        /// Change uuid or short prefix
        id: String,
        /// Edit ids to accept (repeatable or comma-separated; prefixes ok)
        #[arg(long, value_delimiter = ',')]
        accept: Vec<String>,
        /// Edit ids to reject (repeatable or comma-separated; prefixes ok)
        #[arg(long, value_delimiter = ',')]
        reject: Vec<String>,
        #[arg(long, default_value = "resolved via CLI")]
        reason: String,
    },
}

#[derive(Subcommand)]
enum KeyCmd {
    /// Create an additional API key (owner access required)
    Add { name: String },
    /// List keys: ids address grants, plaintext is never shown again
    List,
    /// Grant a key access to a folder subtree; omit --path to set its baseline
    Grant {
        /// Key id or short prefix (see `vctx key list`)
        #[arg(value_name = "KEY")]
        key_ref: String,
        /// Folder path the grant applies to (and everything below)
        #[arg(long)]
        path: Option<String>,
        /// none | read | edit | full
        #[arg(long)]
        level: String,
    },
    /// Remove a folder grant; omit --path to remove the baseline row
    Revoke {
        #[arg(value_name = "KEY")]
        key_ref: String,
        #[arg(long)]
        path: Option<String>,
    },
    /// Show everything a key can see (baseline + grants)
    Access {
        #[arg(value_name = "KEY")]
        key_ref: String,
    },
}

#[derive(Subcommand)]
enum MembersCmd {
    /// Show the roster (owners first)
    List,
    /// Add a person, or update the role of one already present. Identify
    /// by --email (invitation before first login works) and/or --subject.
    Add {
        #[arg(long)]
        email: Option<String>,
        /// IdP subject claim (Keycloak user id)
        #[arg(long)]
        subject: Option<String>,
        #[arg(long)]
        display: Option<String>,
        /// owner | admin | member
        #[arg(long)]
        role: String,
    },
    /// Change a role. USER is a user id (or prefix) or email address.
    Role {
        #[arg(value_name = "USER")]
        user_ref: String,
        /// owner | admin | member
        role: String,
    },
    /// Remove a person; their direct grants are removed too
    Rm {
        #[arg(value_name = "USER")]
        user_ref: String,
    },
}

#[derive(Subcommand)]
enum WorkspaceCmd {
    /// Show the role baselines
    Show,
    /// Set what the admin/member roles get with no explicit grants
    Set {
        /// none | read | edit | full
        #[arg(long)]
        admin: String,
        /// none | read | edit | full
        #[arg(long)]
        member: String,
    },
}

#[derive(Subcommand)]
enum SourceCmd {
    /// Register a source; --config is connector JSON, e.g. '{"root":"/docs"}'
    Add {
        name: String,
        #[arg(long)]
        connector: String,
        #[arg(long, default_value = "{}")]
        config: String,
        /// Folder the import lands in (created if missing)
        #[arg(long)]
        target: String,
        #[arg(long, default_value = "mirror")]
        mode: String,
        #[arg(long, default_value_t = 300)]
        schedule: i32,
    },
    /// List sources and their last run status
    List,
    /// Run a sync now (by name or id/prefix)
    Sync { source: String },
    /// Remove a source (its imported files stay; its access grants are revoked)
    Rm { source: String },
}

#[derive(Subcommand)]
enum GitCmd {
    /// Show git state: repo path, agreed head, changes waiting to commit
    Status,
    /// Enable on first use, then one pass: admit pushed commits, commit
    /// applied changes, reconcile the tree
    Sync,
}

#[derive(Subcommand)]
enum SkillsCmd {
    /// List published skills
    List,
    /// Print a skill's instructions
    Get { name: String },
    /// Create or replace a skill file (`--from -` reads stdin)
    Publish {
        name: String,
        #[arg(long)]
        from: String,
    },
}

struct Api {
    http: Client,
    base: String,
    connection: Connection,
}

impl Api {
    fn new(connection: Connection) -> Self {
        Self {
            http: Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap(),
            base: connection.server.trim_end_matches('/').to_string(),
            connection,
        }
    }

    async fn req(&self, method: reqwest::Method, path: &str) -> Result<reqwest::RequestBuilder> {
        self.connection
            .authorize(self.http.request(method, format!("{}{}", self.base, path)))
            .await
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        let mut r = self.req(method, path).await?;
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r
            .send()
            .await
            .context("request failed — is the server up?")?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let pretty = serde_json::from_str::<Value>(&text)
                .map(|v| v["error"]["message"].as_str().unwrap_or(&text).to_string())
                .unwrap_or_else(|_| text.clone());
            return Err(anyhow!("HTTP {status}: {pretty}"));
        }
        if text.is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_str(&text)?)
    }

    /// Resolve a CLI target (path or uuid) to a node.
    async fn resolve(&self, target: &str) -> Result<Value> {
        if let Ok(id) = Uuid::parse_str(target) {
            return self
                .call(reqwest::Method::GET, &format!("/v1/nodes/{id}"), None)
                .await;
        }
        self.call(
            reqwest::Method::GET,
            &format!("/v1/resolve?path={}", urlenc(target)),
            None,
        )
        .await
    }

    /// Accept a full change uuid or the short prefix the CLI prints; a
    /// prefix is resolved against the visible change list.
    async fn resolve_change(&self, target: &str) -> Result<Uuid> {
        if let Ok(u) = Uuid::parse_str(target) {
            return Ok(u);
        }
        let v = self.call(reqwest::Method::GET, "/v1/changes", None).await?;
        let hits: Vec<String> = v["changes"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|c| c["id"].as_str().map(str::to_string))
            .filter(|id| id.starts_with(target))
            .collect();
        match hits.len() {
            0 => Err(anyhow!("no change id starts with `{target}`")),
            1 => Ok(Uuid::parse_str(&hits[0])?),
            n => Err(anyhow!(
                "`{target}` is ambiguous between {n} changes — use more characters: {}",
                hits.iter().map(|h| short(h)).collect::<Vec<_>>().join(", ")
            )),
        }
    }

    /// Resolve a full key uuid or the short prefix `key list` prints.
    async fn resolve_key(&self, target: &str) -> Result<Uuid> {
        if let Ok(u) = Uuid::parse_str(target) {
            return Ok(u);
        }
        let v = self.call(reqwest::Method::GET, "/v1/keys", None).await?;
        let hits: Vec<String> = v["keys"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|k| k["id"].as_str().map(str::to_string))
            .filter(|id| id.starts_with(target))
            .collect();
        match hits.len() {
            0 => Err(anyhow!("no key id starts with `{target}`")),
            1 => Ok(Uuid::parse_str(&hits[0])?),
            n => Err(anyhow!(
                "`{target}` is ambiguous between {n} keys — {}",
                hits.iter().map(|h| short(h)).collect::<Vec<_>>().join(", ")
            )),
        }
    }

    /// Resolve a member target: full uuid, uuid prefix, or email address.
    async fn resolve_user(&self, target: &str) -> Result<Uuid> {
        if let Ok(u) = Uuid::parse_str(target) {
            return Ok(u);
        }
        let v = self.call(reqwest::Method::GET, "/v1/members", None).await?;
        let members = v["members"].as_array().cloned().unwrap_or_default();
        let id_of = |m: &Value| m["userId"].as_str().map(str::to_string);
        let hits: Vec<String> = if target.contains('@') {
            members
                .iter()
                .filter(|m| {
                    m["email"]
                        .as_str()
                        .is_some_and(|e| e.eq_ignore_ascii_case(target))
                })
                .filter_map(id_of)
                .collect()
        } else {
            members
                .iter()
                .filter_map(id_of)
                .filter(|id| id.starts_with(target))
                .collect()
        };
        match hits.len() {
            0 => Err(anyhow!("no member matches `{target}`")),
            1 => Ok(Uuid::parse_str(&hits[0])?),
            n => Err(anyhow!(
                "`{target}` is ambiguous between {n} members — {}",
                hits.iter().map(|h| short(h)).collect::<Vec<_>>().join(", ")
            )),
        }
    }

    /// Resolve a source by exact name, full id, or short id prefix.
    async fn resolve_source(&self, target: &str) -> Result<Uuid> {
        if let Ok(u) = Uuid::parse_str(target) {
            return Ok(u);
        }
        let v = self.call(reqwest::Method::GET, "/v1/sources", None).await?;
        let srcs = v.as_array().cloned().unwrap_or_default();
        let by_name: Vec<&Value> = srcs.iter().filter(|s| s["name"] == target).collect();
        if by_name.len() == 1 {
            return Ok(Uuid::parse_str(
                by_name[0]["id"].as_str().unwrap_or_default(),
            )?);
        }
        let hits: Vec<String> = srcs
            .iter()
            .filter_map(|s| s["id"].as_str().map(str::to_string))
            .filter(|id| id.starts_with(target))
            .collect();
        match hits.len() {
            0 => Err(anyhow!("no source named or id-prefixed `{target}`")),
            1 => Ok(Uuid::parse_str(&hits[0])?),
            n => Err(anyhow!(
                "`{target}` matches {n} sources — use the name or more characters"
            )),
        }
    }
}

fn urlenc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                String::from(b as char)
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

fn print_tree(v: &Value) {
    let path = v["path"].as_str().unwrap_or("");
    println!("/{}", path);
    if let Some(children) = v["children"].as_array() {
        for c in children {
            let kind = if c["kind"] == "folder" { "d" } else { "-" };
            let prot = if c["protected"].as_bool().unwrap_or(false) {
                "*"
            } else {
                " "
            };
            println!(
                "  {kind}{prot} {:>8}  {}",
                c["version"].as_i64().unwrap_or(0),
                c["name"].as_str().unwrap_or("?")
            );
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let Cli {
        server,
        key,
        workspace,
        profile,
        cmd,
    } = cli;
    match &cmd {
        Cmd::Login => {
            println!(
                "{}",
                Connection::login_with_profile(server.clone(), workspace.clone(), profile.clone(),)
                    .await?
            );
            return Ok(());
        }
        Cmd::Logout => {
            Connection::logout_with_profile(profile.clone()).await?;
            println!(
                "Removed the selected profile's local personal sign-in. Any configured API key remains available."
            );
            return Ok(());
        }
        _ => {}
    }
    let api = Api::new(Connection::load_with_profile(
        server, key, workspace, profile,
    )?);

    match cmd {
        Cmd::Login | Cmd::Logout => unreachable!(),
        Cmd::Init {
            workspace,
            key_name,
        } => {
            let v = api
                .call(
                    reqwest::Method::POST,
                    "/v1/admin/init",
                    Some(json!({ "workspace": workspace, "keyName": key_name })),
                )
                .await?;
            println!(
                "workspace id : {}",
                v["workspaceId"].as_str().unwrap_or("?")
            );
            println!("key name     : {}", v["keyName"].as_str().unwrap_or("?"));
            println!(
                "API key      : {}  (shown once — store it now)",
                v["plaintextKey"].as_str().unwrap_or("?")
            );
        }
        Cmd::Ls { path } => {
            let q = path
                .map(|p| format!("?path={}", urlenc(&p)))
                .unwrap_or_default();
            let v = api
                .call(reqwest::Method::GET, &format!("/v1/tree{q}"), None)
                .await?;
            print_tree(&v);
        }
        Cmd::Cat { target } => {
            let node = api.resolve(&target).await?;
            let id = node["id"].as_str().context("no id")?;
            let v = api
                .call(reqwest::Method::GET, &format!("/v1/files/{id}"), None)
                .await?;
            print!("{}", v["content"].as_str().unwrap_or(""));
        }
        Cmd::Put {
            path,
            from,
            replace,
        } => {
            let content = match from.as_deref() {
                Some("-") => {
                    use std::io::Read;
                    let mut s = String::new();
                    std::io::stdin().read_to_string(&mut s)?;
                    s
                }
                Some(f) => std::fs::read_to_string(f)?,
                None => String::new(),
            };
            if replace {
                let node = api.resolve(&path).await?;
                let id = node["id"].as_str().context("no id")?;
                let base = node["version"].as_i64().unwrap_or(0) as i32;
                let v = api
                    .call(
                        reqwest::Method::PUT,
                        &format!("/v1/files/{id}/content"),
                        Some(json!({ "body": content, "baseVersion": base })),
                    )
                    .await?;
                report_write(&v);
            } else {
                let v = api
                    .call(
                        reqwest::Method::POST,
                        "/v1/files",
                        Some(json!({ "path": path, "content": content })),
                    )
                    .await?;
                report_write(
                    &json!({ "outcome": if v["node"].is_null() { "pendingReview" } else { "applied" },
                             "change": v["change"], "node": v["node"] }),
                );
            }
        }
        Cmd::Mkdir { path } => {
            let v = api
                .call(
                    reqwest::Method::POST,
                    "/v1/folders",
                    Some(json!({ "path": path })),
                )
                .await?;
            println!(
                "folder {} created ({})",
                v["path"].as_str().unwrap_or("?"),
                short(v["id"].as_str().unwrap_or(""))
            );
        }
        Cmd::Rm { target, recursive } => {
            let node = api.resolve(&target).await?;
            let id = node["id"].as_str().context("no id")?;
            api.call(
                reqwest::Method::DELETE,
                &format!("/v1/files/{id}?recursive={recursive}"),
                None,
            )
            .await?;
            println!("deleted {target}");
        }
        Cmd::Protect { target, off } => {
            let node = api.resolve(&target).await?;
            let id = node["id"].as_str().context("no id")?;
            api.call(
                reqwest::Method::PATCH,
                &format!("/v1/files/{id}"),
                Some(json!({ "protected": !off })),
            )
            .await?;
            println!(
                "{} {}",
                target,
                if off {
                    "unprotected"
                } else {
                    "protected — changes now require review"
                }
            );
        }
        Cmd::History { target } => {
            let node = api.resolve(&target).await?;
            let id = node["id"].as_str().context("no id")?;
            let v = api
                .call(
                    reqwest::Method::GET,
                    &format!("/v1/files/{id}/history"),
                    None,
                )
                .await?;
            if let Some(vs) = v["versions"].as_array() {
                for ver in vs {
                    println!(
                        "v{:<4} {}  {}",
                        ver["version"].as_i64().unwrap_or(0),
                        &ver["sha256"].as_str().unwrap_or("")[..12],
                        ver["createdAt"].as_str().unwrap_or("?")
                    );
                }
            }
        }
        Cmd::Search {
            query,
            mode,
            scope,
            limit,
            no_expand,
        } => {
            let mut body = json!({ "mode": mode, "query": query, "limit": limit });
            if let Some(s) = scope {
                body["scope"] = json!(s);
            }
            if no_expand {
                body["expand"] = json!(false);
            }
            let v = api
                .call(reqwest::Method::POST, "/v1/search", Some(body))
                .await?;
            let results = v["results"].as_array().cloned().unwrap_or_default();
            if results.is_empty() {
                println!("no results");
            }
            for (i, h) in results.iter().enumerate() {
                let text = h["text"].as_str().unwrap_or("");
                let snip: String = text
                    .chars()
                    .take(100)
                    .collect::<String>()
                    .replace('\n', " ");
                println!(
                    "{:>2}. [{}] {}  ({:.4})",
                    i + 1,
                    short(h["fileId"].as_str().unwrap_or("")),
                    h["path"].as_str().unwrap_or("?"),
                    h["score"].as_f64().unwrap_or(0.0)
                );
                if !h["headingTrail"].as_str().unwrap_or("").is_empty() {
                    println!("     § {}", h["headingTrail"].as_str().unwrap());
                }
                println!("     {snip}…");
            }
        }
        Cmd::Changes { cmd } => match cmd {
            ChangesCmd::List { status } => {
                let q = status.map(|s| format!("?status={s}")).unwrap_or_default();
                let v = api
                    .call(reqwest::Method::GET, &format!("/v1/changes{q}"), None)
                    .await?;
                for c in v["changes"].as_array().cloned().unwrap_or_default() {
                    println!(
                        "{}  {:17} {:8}  {}",
                        short(c["id"].as_str().unwrap_or("")),
                        c["status"].as_str().unwrap_or("?"),
                        c["author"].as_str().unwrap_or("?"),
                        c["note"].as_str().unwrap_or("")
                    );
                }
            }
            ChangesCmd::Show { id } => {
                let id = api.resolve_change(&id).await?;
                let v = api
                    .call(reqwest::Method::GET, &format!("/v1/changes/{id}"), None)
                    .await?;
                let c = &v["change"];
                println!("change   : {}", c["id"].as_str().unwrap_or("?"));
                println!("status   : {}", c["status"].as_str().unwrap_or("?"));
                println!("author   : {}", c["author"].as_str().unwrap_or("?"));
                println!("note     : {}", c["note"].as_str().unwrap_or(""));
                if let Some(edits) = v["edits"].as_array() {
                    println!("edits    :");
                    for e in edits {
                        let kind = e["kind"].as_str().unwrap_or("?");
                        let path = e["targetPath"].as_str().unwrap_or("?");
                        let res = e["resolution"].as_str().unwrap_or("?");
                        println!(
                            "  {}  {kind:7} {path}  [{res}]",
                            e["id"].as_str().unwrap_or("?")
                        );
                    }
                }
            }
            ChangesCmd::Accept { id } => {
                let id = api.resolve_change(&id).await?;
                let v = api
                    .call(
                        reqwest::Method::POST,
                        &format!("/v1/changes/{id}/accept"),
                        Some(json!({})),
                    )
                    .await?;
                println!(
                    "change {} → {}",
                    short(&id.to_string()),
                    v["status"].as_str().unwrap_or("?")
                );
            }
            ChangesCmd::Reject { id, reason } => {
                let id = api.resolve_change(&id).await?;
                let v = api
                    .call(
                        reqwest::Method::POST,
                        &format!("/v1/changes/{id}/reject"),
                        Some(json!({ "reason": reason })),
                    )
                    .await?;
                println!(
                    "change {} → {}",
                    short(&id.to_string()),
                    v["status"].as_str().unwrap_or("?")
                );
            }
            ChangesCmd::Resolve {
                id,
                accept,
                reject,
                reason,
            } => {
                let id = api.resolve_change(&id).await?;
                // Expand edit-id prefixes client-side, like change ids.
                let v = api
                    .call(reqwest::Method::GET, &format!("/v1/changes/{id}"), None)
                    .await?;
                let edit_ids: Vec<String> = v["edits"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|e| e["id"].as_str().map(str::to_string))
                    .collect();
                let expand = |t: &str| -> Result<String> {
                    let hits: Vec<&String> = edit_ids.iter().filter(|i| i.starts_with(t)).collect();
                    match hits.len() {
                        0 => Err(anyhow!("no edit id of this change starts with `{t}`")),
                        1 => Ok(hits[0].clone()),
                        n => Err(anyhow!(
                            "`{t}` is ambiguous between {n} edits — use more characters"
                        )),
                    }
                };
                let accept: Vec<String> =
                    accept.iter().map(|t| expand(t)).collect::<Result<_>>()?;
                let reject: Vec<String> =
                    reject.iter().map(|t| expand(t)).collect::<Result<_>>()?;
                let v = api
                    .call(
                        reqwest::Method::POST,
                        &format!("/v1/changes/{id}/resolve"),
                        Some(json!({ "accept": accept, "reject": reject, "reason": reason })),
                    )
                    .await?;
                println!(
                    "change {} → {}",
                    short(&id.to_string()),
                    v["status"].as_str().unwrap_or("?")
                );
            }
        },
        Cmd::Key { cmd } => match cmd {
            KeyCmd::Add { name } => {
                let v = api
                    .call(
                        reqwest::Method::POST,
                        "/v1/keys",
                        Some(json!({ "name": name })),
                    )
                    .await?;
                println!(
                    "new key: {}  (shown once)",
                    v["key"].as_str().unwrap_or("?")
                );
                println!(
                    "its id:  {}  (needed for `vctx key grant`)",
                    v["id"].as_str().unwrap_or("?")
                );
            }
            KeyCmd::List => {
                let v = api.call(reqwest::Method::GET, "/v1/keys", None).await?;
                for k in v["keys"].as_array().cloned().unwrap_or_default() {
                    let me = if k["current"].as_bool().unwrap_or(false) {
                        " ← you"
                    } else {
                        ""
                    };
                    let revoked = if k["revokedAt"].is_null() {
                        ""
                    } else {
                        " [revoked]"
                    };
                    println!(
                        "{}  {:16}{}{}",
                        k["id"].as_str().unwrap_or("?"),
                        k["name"].as_str().unwrap_or("?"),
                        revoked,
                        me
                    );
                }
            }
            KeyCmd::Grant {
                key_ref,
                path,
                level,
            } => {
                let key_id = api.resolve_key(&key_ref).await?;
                let mut body = json!({ "keyId": key_id, "level": level });
                if let Some(p) = &path {
                    body["path"] = json!(p);
                }
                let v = api
                    .call(reqwest::Method::PUT, "/v1/acls", Some(body))
                    .await?;
                println!(
                    "granted {} on {} to key {}",
                    v["level"].as_str().unwrap_or("?"),
                    v["path"].as_str().unwrap_or("?"),
                    short(&key_id.to_string())
                );
            }
            KeyCmd::Revoke { key_ref, path } => {
                let key_id = api.resolve_key(&key_ref).await?;
                let mut body = json!({ "keyId": key_id });
                if let Some(p) = &path {
                    body["path"] = json!(p);
                }
                let v = api
                    .call(reqwest::Method::DELETE, "/v1/acls", Some(body))
                    .await?;
                println!(
                    "{}",
                    if v["removed"].as_bool().unwrap_or(false) {
                        "grant removed"
                    } else {
                        "no such grant"
                    }
                );
            }
            KeyCmd::Access { key_ref } => {
                let key_id = api.resolve_key(&key_ref).await?;
                let v = api
                    .call(
                        reqwest::Method::GET,
                        &format!("/v1/acls?keyId={key_id}"),
                        None,
                    )
                    .await?;
                let grants = v["grants"].as_array().cloned().unwrap_or_default();
                if grants.is_empty() {
                    println!(
                        "key {} has no ACL rows — full workspace access (owner default)",
                        short(&key_id.to_string())
                    );
                }
                for g in grants {
                    println!(
                        "{:16}  {}",
                        g["level"].as_str().unwrap_or("?"),
                        g["path"].as_str().unwrap_or("?")
                    );
                }
            }
        },
        Cmd::Source { cmd } => match cmd {
            SourceCmd::Add {
                name,
                connector,
                config,
                target,
                mode,
                schedule,
            } => {
                let config: Value =
                    serde_json::from_str(&config).context("--config must be valid JSON")?;
                let v = api
                    .call(
                        reqwest::Method::POST,
                        "/v1/sources",
                        Some(json!({
                            "name": name, "connector": connector, "config": config,
                            "targetPath": target, "mode": mode, "scheduleSecs": schedule,
                        })),
                    )
                    .await?;
                println!(
                    "source {} ({}) → {} every {}s  (id {})",
                    v["name"].as_str().unwrap_or("?"),
                    v["connector"].as_str().unwrap_or("?"),
                    v["targetPath"].as_str().unwrap_or("?"),
                    v["scheduleSecs"].as_i64().unwrap_or(0),
                    short(v["id"].as_str().unwrap_or(""))
                );
            }
            SourceCmd::List => {
                let v = api.call(reqwest::Method::GET, "/v1/sources", None).await?;
                for s in v.as_array().cloned().unwrap_or_default() {
                    println!(
                        "{}  {:14} {:8} → {:<20} {}",
                        short(s["id"].as_str().unwrap_or("")),
                        s["name"].as_str().unwrap_or("?"),
                        s["connector"].as_str().unwrap_or("?"),
                        s["targetPath"].as_str().unwrap_or("?"),
                        s["lastStatus"].as_str().unwrap_or("never run"),
                    );
                }
            }
            SourceCmd::Sync { source } => {
                let id = api.resolve_source(&source).await?;
                let v = api
                    .call(
                        reqwest::Method::POST,
                        &format!("/v1/sources/{id}/sync"),
                        Some(json!({})),
                    )
                    .await?;
                println!(
                    "polled {} → {} created, {} updated, {} deleted, {} parked, {} skipped",
                    v["polled"].as_i64().unwrap_or(0),
                    v["created"].as_i64().unwrap_or(0),
                    v["updated"].as_i64().unwrap_or(0),
                    v["deleted"].as_i64().unwrap_or(0),
                    v["parked"].as_i64().unwrap_or(0),
                    v["skipped"].as_i64().unwrap_or(0),
                );
                if let Some(errs) = v["errors"].as_array() {
                    for e in errs.iter().take(5) {
                        println!("  ! {}", e.as_str().unwrap_or(""));
                    }
                }
            }
            SourceCmd::Rm { source } => {
                let id = api.resolve_source(&source).await?;
                api.call(reqwest::Method::DELETE, &format!("/v1/sources/{id}"), None)
                    .await?;
                println!("source removed (imported files stay)");
            }
        },
        Cmd::Git { cmd } => match cmd {
            GitCmd::Status => {
                let v = api
                    .call(reqwest::Method::GET, "/v1/git/status", None)
                    .await?;
                if !v["enabled"].as_bool().unwrap_or(false) {
                    println!("git is not enabled for this workspace — run `vctx git sync`");
                } else {
                    println!("repo:    {}", v["repoPath"].as_str().unwrap_or("?"));
                    println!("head:    {}", v["head"].as_str().unwrap_or("-"));
                    if let Some(ext) = v["externalHead"].as_str() {
                        if ext != v["head"].as_str().unwrap_or("") {
                            println!("pushed:  {ext}  (not admitted yet — `vctx git sync`)");
                        }
                    }
                    println!(
                        "pending: {} applied change(s) waiting to commit",
                        v["pendingChanges"].as_i64().unwrap_or(0)
                    );
                    if let Some(s) = v["lastStatus"].as_str() {
                        println!("last:    {s}");
                    }
                }
            }
            GitCmd::Sync => {
                let v = api
                    .call(reqwest::Method::POST, "/v1/git/sync", Some(json!({})))
                    .await?;
                println!(
                    "{} committed, {} commits imported ({} files, {} parked), reconcile {}",
                    v["committedChanges"].as_i64().unwrap_or(0),
                    v["importedCommits"].as_i64().unwrap_or(0),
                    v["admitted"].as_i64().unwrap_or(0),
                    v["parked"].as_i64().unwrap_or(0),
                    if v["reconciled"].as_bool().unwrap_or(false) {
                        "wrote a commit"
                    } else {
                        "clean"
                    },
                );
                println!("head:    {}", v["head"].as_str().unwrap_or("-"));
                if let Some(errs) = v["errors"].as_array() {
                    for e in errs.iter().take(5) {
                        println!("  ! {}", e.as_str().unwrap_or(""));
                    }
                }
            }
        },
        Cmd::Skills { cmd } => match cmd {
            SkillsCmd::List => {
                let v = api.call(reqwest::Method::GET, "/v1/skills", None).await?;
                let skills = v["skills"].as_array().cloned().unwrap_or_default();
                if skills.is_empty() {
                    println!("no skills published (publish one with `vctx skills publish <name> --from skill.md`)");
                }
                for s in skills {
                    println!(
                        "{:20} {}  [{}]",
                        s["name"].as_str().unwrap_or("?"),
                        s["description"].as_str().unwrap_or(""),
                        s["path"].as_str().unwrap_or("?"),
                    );
                }
            }
            SkillsCmd::Get { name } => {
                let v = api
                    .call(
                        reqwest::Method::GET,
                        &format!("/v1/skills/{}", urlenc(&name)),
                        None,
                    )
                    .await?;
                print!("{}", v["content"].as_str().unwrap_or(""));
            }
            SkillsCmd::Publish { name, from } => {
                let content = match from.as_str() {
                    "-" => {
                        use std::io::Read;
                        let mut s = String::new();
                        std::io::stdin().read_to_string(&mut s)?;
                        s
                    }
                    f => std::fs::read_to_string(f)?,
                };
                let v = api
                    .call(
                        reqwest::Method::POST,
                        "/v1/skills",
                        Some(json!({ "name": name, "content": content })),
                    )
                    .await?;
                report_write(&v);
            }
        },
        Cmd::Context { path } => {
            let v = api
                .call(
                    reqwest::Method::GET,
                    &format!("/v1/context?path={}", urlenc(&path)),
                    None,
                )
                .await?;
            let ctx = v["context"].as_str().unwrap_or("");
            if ctx.trim().is_empty() {
                println!("(no .context.md guidance for {path})");
            } else {
                println!("{ctx}");
            }
        }
        Cmd::Me => {
            let v = api.call(reqwest::Method::GET, "/v1/me", None).await?;
            let groups = v["groups"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|g| g.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "{} `{}` in workspace {}",
                v["kind"].as_str().unwrap_or("?"),
                v["actor"].as_str().unwrap_or("?"),
                v["workspaceId"].as_str().unwrap_or("?")
            );
            println!(
                "role: {}   groups: {}",
                v["role"].as_str().unwrap_or("(api key)"),
                if groups.is_empty() { "—" } else { &groups }
            );
        }
        Cmd::Members { cmd } => match cmd {
            MembersCmd::List => {
                let v = api.call(reqwest::Method::GET, "/v1/members", None).await?;
                for m in v["members"].as_array().cloned().unwrap_or_default() {
                    let who = m["display"]
                        .as_str()
                        .or(m["email"].as_str())
                        .or(m["subject"].as_str())
                        .unwrap_or("?");
                    let subject = if m["subject"].is_null() {
                        " [invited]"
                    } else {
                        ""
                    };
                    println!(
                        "{}  {:8} {}{}",
                        short(m["userId"].as_str().unwrap_or("?")),
                        m["role"].as_str().unwrap_or("?"),
                        who,
                        subject
                    );
                }
            }
            MembersCmd::Add {
                email,
                subject,
                display,
                role,
            } => {
                if email.is_none() && subject.is_none() {
                    return Err(anyhow!("need --email and/or --subject"));
                }
                let body = json!({
                    "email": email, "subject": subject,
                    "display": display, "role": role,
                });
                let who = email.or(subject).unwrap_or_default();
                let v = api
                    .call(reqwest::Method::POST, "/v1/members", Some(body))
                    .await?;
                println!(
                    "member {who} is {} (id {})",
                    v["role"].as_str().unwrap_or("?"),
                    v["userId"].as_str().unwrap_or("?")
                );
            }
            MembersCmd::Role { user_ref, role } => {
                let user_id = api.resolve_user(&user_ref).await?;
                api.call(
                    reqwest::Method::PATCH,
                    &format!("/v1/members/{user_id}"),
                    Some(json!({ "role": role })),
                )
                .await?;
                println!("{} is now {}", short(&user_id.to_string()), role);
            }
            MembersCmd::Rm { user_ref } => {
                let user_id = api.resolve_user(&user_ref).await?;
                api.call(
                    reqwest::Method::DELETE,
                    &format!("/v1/members/{user_id}"),
                    None,
                )
                .await?;
                println!("removed {}", short(&user_id.to_string()));
            }
        },
        Cmd::Groups => {
            let v = api.call(reqwest::Method::GET, "/v1/groups", None).await?;
            let groups = v["groups"].as_array().cloned().unwrap_or_default();
            if groups.is_empty() {
                println!("(no groups yet — they appear when members log in)");
            }
            for g in groups {
                let n = g["members"].as_array().map(|a| a.len()).unwrap_or(0);
                println!(
                    "{}  {:24} {} member{}",
                    short(g["id"].as_str().unwrap_or("?")),
                    g["name"].as_str().unwrap_or("?"),
                    n,
                    if n == 1 { "" } else { "s" }
                );
            }
        }
        Cmd::Workspace { cmd } => match cmd {
            WorkspaceCmd::Show => {
                let v = api
                    .call(reqwest::Method::GET, "/v1/workspace", None)
                    .await?;
                println!(
                    "workspace {}  admin baseline: {}   member baseline: {}",
                    v["id"].as_str().unwrap_or("?"),
                    v["adminBaseline"].as_str().unwrap_or("?"),
                    v["memberBaseline"].as_str().unwrap_or("?")
                );
            }
            WorkspaceCmd::Set { admin, member } => {
                api.call(
                    reqwest::Method::PUT,
                    "/v1/workspace",
                    Some(json!({ "adminBaseline": admin, "memberBaseline": member })),
                )
                .await?;
                println!("admin baseline: {admin}   member baseline: {member}");
            }
        },
        Cmd::Reindex => {
            let v = api
                .call(reqwest::Method::POST, "/v1/admin/reindex", None)
                .await?;
            println!(
                "reindexed {} files",
                v["reindexedFiles"].as_i64().unwrap_or(0)
            );
        }
        Cmd::Bridge => bridge(&api).await?,
    }
    Ok(())
}

/// stdio MCP bridge: newline-delimited JSON-RPC on stdin/stdout, each line
/// POSTed to the server's /mcp endpoint (stateless). Keeps desktop clients
/// away from long-lived HTTP sessions and gives instant key revocation.
async fn bridge(api: &Api) -> Result<()> {
    use std::io::{BufRead, Write};
    let http = api.http.clone();
    if !api.connection.has_credentials() {
        return Err(anyhow!(
            "bridge requires vctx login or a configured API key"
        ));
    }
    let url = format!("{}/mcp", api.base);
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();

    for line in stdin.lock().lines() {
        let line = line.context("stdin closed")?;
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let request = http
            .post(&url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(line);
        let request = match api.connection.authorize(request).await {
            Ok(request) => request,
            Err(error) => {
                let out = json!({"error": {"message": error.to_string()}});
                writeln!(stdout, "{out}")?;
                stdout.flush()?;
                continue;
            }
        };
        let resp = request.send().await;

        // Serialize one answer per request line. SSE-framed answers get
        // unwrapped to their data payload.
        match resp {
            Ok(r) => {
                let ct = r
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let body = r.text().await.unwrap_or_default();
                let out = if ct.contains("text/event-stream") {
                    // take last `data:` line of the stream
                    body.lines()
                        .rev()
                        .find_map(|l| l.strip_prefix("data:").map(|d| d.trim().to_string()))
                        .unwrap_or_else(|| "{\"error\":\"empty sse response\"}".into())
                } else if body.trim().is_empty() {
                    // notifications get 202: stdio needs a response only for requests,
                    // but emitting nothing for a notification would be fine; emit nothing.
                    String::new()
                } else {
                    body
                };
                if !out.is_empty() {
                    writeln!(stdout, "{out}")?;
                    stdout.flush()?;
                }
            }
            Err(e) => {
                let msg = format!("{{\"error\":{{\"message\":\"bridge http failure: {e}\"}}}}");
                writeln!(stdout, "{msg}")?;
                stdout.flush()?;
            }
        }
    }
    Ok(())
}

fn report_write(v: &Value) {
    match v["outcome"].as_str() {
        Some("pendingReview") => println!(
            "protected target — change {} is awaiting review",
            short(v["change"]["id"].as_str().unwrap_or("?"))
        ),
        _ => {
            let node = &v["node"];
            println!(
                "applied v{} of {} (change {})",
                node["version"].as_i64().unwrap_or(0),
                node["path"].as_str().unwrap_or("?"),
                short(v["change"]["id"].as_str().unwrap_or("?"))
            );
        }
    }
}
