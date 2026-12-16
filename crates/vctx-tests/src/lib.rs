//! Integration test harness.
//!
//! One shared `pgvector/pgvector:pg17` container for the whole test binary
//! (spawned lazily, reaped with the process by testcontainers) and **one
//! fresh database per test** — migrations run against an empty schema, so
//! every test starts exactly where a new deployment starts.
//!
//! Tests drive the `Services` seam directly: every transport (REST, MCP,
//! CLI) funnels through it, so a green suite here means the guarantees
//! hold for all of them. The git tests shell out to the real `git` CLI,
//! and the clone → edit → push loop is a real clone of the real bare repo.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use testcontainers::core::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage};
use tokio::sync::OnceCell;
use vctx_core::embed::HashEmbedder;
use vctx_core::{Id, InitRequest, Principal, PrincipalKind};
use vctx_db::pool::Db;
use vctx_db::services::Services;

/// Shared Postgres for this test binary.
static PG: OnceCell<ContainerAsync<GenericImage>> = OnceCell::const_new();

async fn pg() -> &'static ContainerAsync<GenericImage> {
    PG.get_or_init(|| async {
        GenericImage::new("pgvector/pgvector", "pg17")
            .with_env_var("POSTGRES_USER", "vctx")
            .with_env_var("POSTGRES_PASSWORD", "vctx")
            .with_env_var("POSTGRES_DB", "postgres")
            .start()
            .await
            .expect(
                "integration tests need a working docker daemon \
                 (run `cargo test --workspace --exclude vctx-tests` without it)",
            )
    })
    .await
}

/// Base connection URL for the shared container, waited until Postgres
/// actually accepts queries (no fragile log-scraping wait strategies).
async fn pg_base() -> String {
    let c = pg().await;
    let port = c.get_host_port_ipv4(5432).await.expect("port");
    let base = format!("postgres://vctx:vctx@127.0.0.1:{port}");
    for _ in 0..100 {
        if let Ok(pool) = PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(2))
            .max_connections(1)
            // explicit maintenance database: without a path sqlx would
            // default to a database named after the user
            .connect(&format!("{base}/postgres"))
            .await
        {
            if sqlx::query("SELECT 1").fetch_one(&pool).await.is_ok() {
                pool.close().await;
                return base;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("Postgres container never became ready");
}

/// One test environment: fresh database, fresh workspace, owner principal.
pub struct Env {
    pub services: Services,
    pub ws: Id,
    pub owner: Principal,
}

impl Env {
    /// New database (unique name), migrations applied, workspace + owner
    /// bootstrapped through the real one-shot init path.
    pub async fn new() -> Self {
        let base = pg_base().await;
        let dbname = format!("t_{}", vctx_core::new_id().simple());
        let admin = PgPoolOptions::new()
            .acquire_timeout(Duration::from_secs(5))
            .connect(&format!("{base}/postgres"))
            .await
            .expect("admin connection");
        // Identifier is a generated hex uuid — no quoting hazard.
        sqlx::query(&format!("CREATE DATABASE {dbname}"))
            .execute(&admin)
            .await
            .expect("create db");
        drop(admin);

        let db = Db::connect(&format!("{base}/{dbname}"))
            .await
            .expect("connect fresh db");
        vctx_db::bootstrap(&db).await.expect("migrations");
        let services = Services::new(db, Arc::new(HashEmbedder::default()));

        let resp = services
            .init_first_workspace(&InitRequest {
                workspace: format!("ws-{dbname}"),
                key_name: "owner".into(),
            })
            .await
            .expect("init");
        let owner = Principal {
            workspace_id: resp.workspace_id,
            key_id: vctx_core::new_id(),
            actor: "test:owner".into(),
            kind: PrincipalKind::ApiKey,
            groups: Vec::new(),
        };
        Self {
            services,
            ws: resp.workspace_id,
            owner,
        }
    }

    // ---- convenience wrappers over Services (tests stay about behavior)

    pub async fn mkdir(&self, path: &str) {
        self.services
            .create_folder(&self.owner, path)
            .await
            .unwrap_or_else(|e| panic!("mkdir {path}: {e}"));
    }

    /// Create or replace a file as owner; returns nothing fancy, just
    /// asserts success. (Replace path handles both cases.)
    pub async fn put(&self, path: &str, body: &str) {
        match self.services.get_node_by_path(&self.owner, path).await {
            Ok(node) => {
                self.services
                    .put_content(&self.owner, node.id, body, Some(node.version))
                    .await
                    .unwrap_or_else(|e| panic!("put {path}: {e}"));
            }
            Err(_) => {
                self.services
                    .create_file(&self.owner, path, body)
                    .await
                    .unwrap_or_else(|e| panic!("create {path}: {e}"));
            }
        }
    }

    pub async fn cat(&self, path: &str) -> String {
        let (_, body) = self
            .services
            .get_content_by_path(&self.owner, path)
            .await
            .unwrap_or_else(|e| panic!("cat {path}: {e}"));
        body
    }

    pub async fn cat_or_none(&self, path: &str) -> Option<String> {
        match self.services.get_content_by_path(&self.owner, path).await {
            Ok((_, body)) => Some(body),
            Err(vctx_core::Error::NotFound { .. }) => None,
            Err(e) => panic!("cat {path}: {e}"),
        }
    }

    pub fn git(&self) -> &dyn GitProbe {
        &RealGit
    }
}

/// Real-`git` probes for assertions against the workspace repo.
pub trait GitProbe {
    /// Run `git` with args; panic with stderr on failure.
    fn run(&self, args: &[&str]) -> String;
}

pub struct RealGit;

impl GitProbe for RealGit {
    fn run(&self, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .output()
            .expect("git on PATH");
        if !out.status.success() {
            panic!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

/// `git -C repo show <rev>:<path>` → content; empty string when missing.
pub fn repo_file(repo: &Path, rev: &str, path: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["-C"])
        .arg(repo)
        .args(["show", &format!("{rev}:{path}")])
        .output()
        .expect("git on PATH");
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

pub fn repo_has(repo: &Path, path: &str) -> bool {
    repo_file(repo, "HEAD", path).is_some()
}

/// Clone `bare` into `dir` and return the clone path, configured for
/// commits without ambient identity.
pub fn clone_repo(bare: &Path, parent: &Path) -> PathBuf {
    let dir = parent.join("clone");
    let status = std::process::Command::new("git")
        .args(["clone", "-q"])
        .arg(bare)
        .arg(&dir)
        .status()
        .expect("git on PATH");
    assert!(status.success(), "clone failed");
    dir
}

/// `git add -A && commit && push` with an injected identity.
pub fn commit_and_push(dir: &Path, msg: &str) {
    let run = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=human"])
            .args(["-c", "user.email=human@example.invalid"])
            .args(args)
            .status()
            .expect("git on PATH");
        assert!(status.success(), "git {args:?} failed");
    };
    run(&["add", "-A"]);
    run(&["commit", "-m", msg]);
    run(&["push", "origin", "main"]);
}
