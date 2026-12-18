//! Web connector (M9): a crawl of a real local HTTP server imports pages
//! as markdown, repeat crawls are no-ops via the cursor, and deletions
//! only fire after a *clean* crawl — a site with a failing page never
//! wipes imports, even when another page truly disappeared.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{header, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use serde_json::json;
use vctx_server::sync::SyncEngine;
use vctx_tests::Env;

/// A tiny docs site: a map of page paths to HTML, plus a set of paths that
/// answer 500 (simulating a transient outage). `/` is generated from the
/// map, so removing a page also removes its link — like a real site would.
#[derive(Clone)]
struct Site {
    pages: Arc<Mutex<BTreeMap<String, String>>>,
    fail: Arc<Mutex<HashSet<String>>>,
}

impl Site {
    fn new(pages: &[(&str, &str)]) -> Self {
        Self {
            pages: Arc::new(Mutex::new(
                pages
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )),
            fail: Arc::new(Mutex::new(HashSet::new())),
        }
    }
    fn set(&self, path: &str, html: &str) {
        self.pages.lock().unwrap().insert(path.into(), html.into());
    }
    fn remove(&self, path: &str) {
        self.pages.lock().unwrap().remove(path);
    }
    fn fail_page(&self, path: &str, on: bool) {
        let mut f = self.fail.lock().unwrap();
        if on {
            f.insert(path.into());
        } else {
            f.remove(path);
        }
    }
}

async fn page(State(site): State<Site>, uri: Uri) -> impl IntoResponse {
    let path = uri.path().to_string();
    if site.fail.lock().unwrap().contains(&path) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let pages = site.pages.lock().unwrap();
    if path == "/" {
        let mut html = String::from("<html><body><h1>Home</h1><ul>");
        for p in pages.keys() {
            html.push_str(&format!("<li><a href=\"{p}\">{p}</a></li>"));
        }
        html.push_str("</ul><a href=\"/logo.png\">the logo</a></body></html>");
        return ([(header::CONTENT_TYPE, "text/html")], html).into_response();
    }
    match pages.get(&path) {
        Some(body) => ([(header::CONTENT_TYPE, "text/html")], body.clone()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Spawn the site on an ephemeral loopback port; returns its root URL.
async fn serve(site: Site) -> String {
    let app = Router::new()
        .route("/", get(page))
        .route("/{*path}", get(page))
        .with_state(site);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/")
}

async fn register(env: &Env, name: &str, root: &str) -> vctx_db::sources::Source {
    env.services
        .create_source(
            &env.owner,
            name,
            "web",
            &json!({ "root": root, "allowPrivate": true }),
            "imports/site",
            "mirror",
            300,
        )
        .await
        .unwrap()
}

/// Re-read the source so its persisted cursor is visible to the next run.
async fn refresh(env: &Env, id: vctx_core::Id) -> vctx_db::sources::Source {
    env.services.get_source(&env.owner, id).await.unwrap()
}

#[tokio::test]
async fn crawl_imports_updates_and_deletes() {
    let env = Env::new().await;
    let site = Site::new(&[
        (
            "/a",
            "<html><body><h1>Alpha</h1><p>alpha body</p></body></html>",
        ),
        (
            "/b",
            "<html><body><h1>Beta</h1><p>beta body</p></body></html>",
        ),
    ]);
    let root = serve(site.clone()).await;
    let engine = SyncEngine::new(env.services.clone(), vctx_connectors::Registry::builtin());
    let source = register(&env, "site", &root).await;

    let report = engine.run_source(&source).await.unwrap();
    assert_eq!(report.created, 3, "index + two pages: {:?}", report.errors);
    assert_eq!(report.deleted, 0);
    assert!(env.cat("imports/site/index.md").await.contains("Home"));
    assert!(env.cat("imports/site/a.md").await.contains("alpha body"));
    // linked assets are neither imported nor crawled
    assert!(env.cat_or_none("imports/site/logo.png").await.is_none());

    // unchanged site → the cursor makes the next crawl a no-op
    let report = engine
        .run_source(&refresh(&env, source.id).await)
        .await
        .unwrap();
    assert_eq!(report.polled, 0, "{:?}", report.errors);

    // a page changes → exactly one update
    site.set(
        "/a",
        "<html><body><h1>Alpha</h1><p>alpha revised</p></body></html>",
    );
    let report = engine
        .run_source(&refresh(&env, source.id).await)
        .await
        .unwrap();
    assert_eq!((report.updated, report.created, report.deleted), (1, 0, 0));
    assert!(env.cat("imports/site/a.md").await.contains("alpha revised"));

    // a page disappears (link included) → clean crawl reports the delete
    site.remove("/b");
    let report = engine
        .run_source(&refresh(&env, source.id).await)
        .await
        .unwrap();
    assert_eq!(report.deleted, 1, "{:?}", report.errors);
    assert!(env.cat_or_none("imports/site/b.md").await.is_none());
}

#[tokio::test]
async fn failing_page_suppresses_all_deletes() {
    let env = Env::new().await;
    let site = Site::new(&[
        ("/a", "<html><body>a</body></html>"),
        ("/b", "<html><body>b</body></html>"),
        ("/c", "<html><body>c</body></html>"),
    ]);
    let root = serve(site.clone()).await;
    let engine = SyncEngine::new(env.services.clone(), vctx_connectors::Registry::builtin());
    let source = register(&env, "site", &root).await;
    engine.run_source(&source).await.unwrap();
    assert_eq!(
        engine
            .run_source(&refresh(&env, source.id).await)
            .await
            .unwrap()
            .polled,
        0
    );

    // b vanishes while c is transiently broken: the crawl is not *clean*,
    // so nothing may be deleted — the removal of one page is not confirmed
    site.remove("/b");
    site.fail_page("/c", true);
    let report = engine
        .run_source(&refresh(&env, source.id).await)
        .await
        .unwrap();
    assert_eq!(report.deleted, 0);
    assert!(
        env.cat_or_none("imports/site/b.md").await.is_some(),
        "a truncated crawl must never delete"
    );

    // c recovers → the crawl is clean and b's removal finally lands
    site.fail_page("/c", false);
    let report = engine
        .run_source(&refresh(&env, source.id).await)
        .await
        .unwrap();
    assert_eq!(report.deleted, 1, "{:?}", report.errors);
    assert!(env.cat_or_none("imports/site/b.md").await.is_none());
    // and the surviving fingerprints survived the broken crawl: a is not
    // re-imported after recovery
    let report = engine
        .run_source(&refresh(&env, source.id).await)
        .await
        .unwrap();
    assert_eq!(report.polled, 0);
}

#[tokio::test]
async fn private_refused_without_opt_in() {
    // Same seam the REST layer uses: `POST /v1/sources` asks the connector
    // to validate before anything is persisted.
    let registry = vctx_connectors::Registry::builtin();
    let web = registry.get("web").expect("web connector registered");
    let err = web.validate(&json!({ "root": "http://127.0.0.1:9/" }));
    assert!(
        err.is_err(),
        "private IP literals need \"allowPrivate\": true"
    );
    let ok = web.validate(&json!({ "root": "http://127.0.0.1:9/", "allowPrivate": true }));
    assert!(ok.is_ok(), "explicit opt-in is honored: {err:?}");
}
