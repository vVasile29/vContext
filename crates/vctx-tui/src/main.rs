//! vctx-tui — terminal workspace for vContext.
//!
//! Thin event loop: keys go to [`App::on_key`] (pure state), the resulting
//! [`Cmd`]s are executed against the REST API with the [`Client`], and the
//! replies come back as [`AppEvent`]s into [`App::apply`]. The one piece of
//! I/O too invasive for a spawned task is the `$EDITOR` roundtrip: the TUI
//! suspends (raw mode off, alternate screen left), the editor runs, and the
//! saved body is PUT (or POSTed for a new file).

mod app;
mod client;
mod ui;

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use clap::Parser;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::DefaultTerminal;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use app::{App, AppEvent, Cmd, NodeMeta, Screen, FILTERS};
use client::Client;

#[derive(Parser)]
#[command(name = "vctx-tui", about = "vContext terminal workspace")]
struct Args {
    /// vContext server base URL.
    #[arg(long, env = "VCTX_SERVER")]
    server: Option<String>,
    /// API key (vctx_…).
    #[arg(long, env = "VCTX_KEY")]
    key: Option<String>,
    /// Workspace id (defaults to the key's home workspace).
    #[arg(long, env = "VCTX_WORKSPACE")]
    workspace: Option<String>,
    /// Named connection profile from config.json (or VCTX_PROFILE).
    #[arg(long, env = "VCTX_PROFILE", value_name = "NAME")]
    profile: Option<String>,
    /// Check connectivity + credentials, print a summary, exit (no TTY).
    #[arg(long)]
    check: bool,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let connection = vctx_client_config::Connection::load_with_profile(
        args.server,
        args.key,
        args.workspace,
        args.profile,
    )?;
    let base = connection.server.trim_end_matches('/').to_string();

    if args.check {
        return check(&base, connection).await;
    }
    if !connection.has_credentials() {
        return Err(
            "no credentials: run vctx login --profile <name> or configure an API key".into(),
        );
    }
    let client = Client::new(connection);
    let mut app = App::new(base);

    // Panic-safe terminal: always hand the shell back usable.
    let orig_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        orig_hook(info);
    }));

    let mut terminal = setup_terminal();
    let (evtx, mut evrx) = mpsc_channel::<AppEvent>();
    let paused = Arc::new(AtomicBool::new(false));
    let mut keys = spawn_input_thread(paused.clone());

    // Kick off: who am I, and the root folder.
    {
        let c = client.clone();
        let tx = evtx.clone();
        tokio::spawn(async move {
            let _ = tx.send(AppEvent::Whoami(c.me().await));
        });
    }
    dispatch(Cmd::LoadTree(String::new()), client.clone(), evtx.clone());

    let mut tick = tokio::time::interval(std::time::Duration::from_millis(150));
    loop {
        terminal.draw(|f| ui::draw(f, &app))?;
        tokio::select! {
            maybe_key = keys.recv() => {
                let Some(Event::Key(k)) = maybe_key else { continue };
                if k.kind != KeyEventKind::Press {
                    continue;
                }
                let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                match k.code {
                    KeyCode::PageDown | KeyCode::Char('d') if ctrl => scroll(&mut app, 10),
                        KeyCode::PageUp | KeyCode::Char('u') if ctrl => scroll(&mut app, -10),
                        KeyCode::PageDown if app.screen == Screen::Changes && app.diff.is_some() => {
                            scroll(&mut app, 10);
                        }
                        KeyCode::PageUp if app.screen == Screen::Changes && app.diff.is_some() => {
                            scroll(&mut app, -10);
                        }
                        KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right
                            if app.screen == Screen::Changes && app.diff.is_some() =>
                        {
                            let key = match k.code {
                                KeyCode::Up => 'k',
                                KeyCode::Down => 'j',
                                KeyCode::Left => 'h',
                                _ => 'l',
                            };
                            app.on_key(key, false);
                        }
                    KeyCode::Char(c) => {
                        if let Some(cmd) = app.on_key(c, k.modifiers.contains(KeyModifiers::SHIFT))
                        {
                            handle(cmd, &mut app, &mut terminal, &client, &evtx, &paused).await;
                        }
                    }
                    KeyCode::Enter => {
                        if let Some(cmd) = app.on_key('\n', false) {
                            handle(cmd, &mut app, &mut terminal, &client, &evtx, &paused).await;
                        }
                    }
                    KeyCode::Backspace => {
                        app.on_key('\x08', false);
                    }
                    KeyCode::Esc => {
                        app.on_key('\x1b', false);
                    }
                    _ => {}
                }
            }
            maybe_ev = evrx.recv() => {
                let Some(ev) = maybe_ev else { break };
                let decision = matches!(ev, AppEvent::Done(Ok(_))) && app.screen == Screen::Changes;
                app.apply(ev);
                if decision {
                    // Keep the review queue fresh after accept/reject/resolve.
                    spawn_changes(&app, &client, &evtx);
                }
            }
            _ = tick.tick() => {}
        }
        if app.quit {
            break;
        }
    }

    paused.store(true, Ordering::Relaxed);
    restore_terminal(&mut terminal)?;
    Ok(())
}

/// `--check`: probe healthz + credentials without touching the TTY.
async fn check(
    base: &str,
    connection: vctx_client_config::Connection,
) -> Result<(), Box<dyn std::error::Error>> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    match connection.profile_name() {
        Some(profile) => println!("profile  {profile}"),
        None => println!("profile  legacy"),
    }
    match http.get(format!("{base}/healthz")).send().await {
        Ok(r) if r.status().is_success() => println!("server   {base} — healthz ok"),
        Ok(r) => {
            println!("server   {base} — healthz {}", r.status());
            return Err("server unhealthy".into());
        }
        Err(e) => return Err(format!("cannot reach {base}: {e}").into()),
    }
    if !connection.has_credentials() {
        return Err(
            "no credentials: run vctx login --profile <name> or configure an API key".into(),
        );
    }
    let client = Client::new(connection);
    match client.me().await {
        Ok(v) => {
            let groups = v["groups"]
                .as_array()
                .map(|g| {
                    g.iter()
                        .filter_map(|x| x.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            println!(
                "auth     {} · {} · role {}",
                v["actor"].as_str().unwrap_or("?"),
                v["kind"].as_str().unwrap_or("?"),
                v["role"].as_str().unwrap_or("—")
            );
            if !groups.is_empty() {
                println!("groups   {groups}");
            }
            println!("ready    run vctx-tui without --check");
            Ok(())
        }
        Err(e) => {
            println!("auth     REJECTED: {e}");
            Err("bad credentials".into())
        }
    }
}

fn setup_terminal() -> DefaultTerminal {
    ratatui::init()
}

fn restore_terminal(_terminal: &mut DefaultTerminal) -> io::Result<()> {
    ratatui::restore();
    Ok(())
}

/// Suspend the UI for the external editor. The input thread is paused FIRST
/// so it never steals keystrokes meant for $EDITOR; anything typed around
/// the handover is drained after the editor exits.
fn suspend(paused: &AtomicBool) {
    paused.store(true, Ordering::Relaxed);
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen);
}

fn resume(terminal: &mut DefaultTerminal, paused: &AtomicBool) -> io::Result<()> {
    // Drain events buffered in the tty (and any already queued to us).
    while event::poll(std::time::Duration::from_millis(20)).unwrap_or(false) {
        let _ = event::read();
    }
    let reentered = (|| -> io::Result<()> {
        enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        // Force a full repaint WITHOUT a DSR cursor-position query (those
        // race the tty handover and time out): resizing to the identical
        // size invalidates ratatui's diff buffer.
        let size = terminal.size()?;
        terminal.resize(size.into())?;
        Ok(())
    })();
    // Input ownership must return no matter what the re-entry did.
    paused.store(false, Ordering::Relaxed);
    reentered
}

/// Run $EDITOR (fallback: vi) on a temp copy of `content`.
/// Returns the new body, or None if nothing was edited.
fn edit_in_editor(label: &str, content: &str) -> Result<Option<String>, String> {
    let name = label.rsplit('/').next().unwrap_or("untitled.md");
    let tmp = std::env::temp_dir().join(format!("vctx-tui-{name}"));
    std::fs::write(&tmp, content).map_err(|e| format!("temp file: {e}"))?;
    let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} '{}'", tmp.display()))
        .status()
        .map_err(|e| format!("editor `{editor}`: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("editor exited with {status}"));
    }
    let body = std::fs::read_to_string(&tmp).map_err(|e| format!("read back: {e}"))?;
    let _ = std::fs::remove_file(&tmp);
    if body == content {
        Ok(None)
    } else {
        Ok(Some(body))
    }
}

fn mpsc_channel<T>() -> (UnboundedSender<T>, UnboundedReceiver<T>) {
    unbounded_channel()
}

/// Background thread turning crossterm events into a channel. Skips polling
/// while paused (external editor owns the tty).
fn spawn_input_thread(paused: Arc<AtomicBool>) -> UnboundedReceiver<Event> {
    let (tx, rx) = mpsc_channel();
    std::thread::spawn(move || loop {
        if paused.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(30));
            continue;
        }
        match event::poll(std::time::Duration::from_millis(100)) {
            Ok(true) => match event::read() {
                Ok(ev) => {
                    if tx.send(ev).is_err() {
                        return;
                    }
                }
                Err(_) => return,
            },
            Ok(false) => {}
            Err(_) => return,
        }
    });
    rx
}

fn scroll(app: &mut App, delta: i32) {
    if app.screen == Screen::Changes {
        if let Some(diff) = &mut app.diff {
            diff.scroll(delta);
        }
        return;
    }
    if let Some(f) = app.file.as_mut() {
        f.scroll = (f.scroll as i64 + delta as i64).max(0) as usize;
    }
}

fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Fire-and-forget server calls; the result lands in the event channel.
fn dispatch(cmd: Cmd, client: Client, evtx: UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        let ev = match cmd {
            Cmd::LoadTree(path) => {
                let r = client.tree(&path).await.map(|v| {
                    v["children"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .map(|c| NodeMeta::from_json(c, &path))
                        .collect()
                });
                AppEvent::Tree { path, result: r }
            }
            Cmd::OpenFile(id) => AppEvent::File(client.open(&id).await),
            Cmd::LoadHistory(id) => AppEvent::History(client.history(&id).await),
            Cmd::RunSearch | Cmd::LoadChanges => unreachable!("handled with live app state"),
            Cmd::LoadChange(id) => AppEvent::ChangeDetail(client.change(&id).await),
            Cmd::LoadDiff { request, edit } => AppEvent::Diff {
                request,
                result: client.diff(&edit).await,
            },
            Cmd::Accept(id) => AppEvent::Done(
                client
                    .accept(&id)
                    .await
                    .map(|_| format!("accepted {}", short(&id))),
            ),
            Cmd::Reject(id) => AppEvent::Done(
                client
                    .reject(&id, "rejected from vctx-tui")
                    .await
                    .map(|_| format!("rejected {}", short(&id))),
            ),
            Cmd::Resolve { id, accept, reject } => AppEvent::Done(
                client
                    .resolve(&id, &accept, &reject, "reviewed from vctx-tui")
                    .await
                    .map(|_| {
                        format!(
                            "resolved {} — {} applied, {} rejected",
                            short(&id),
                            accept.len(),
                            reject.len()
                        )
                    }),
            ),
            Cmd::LoadPeople => {
                let out = tokio::try_join!(client.members(), client.groups());
                AppEvent::People(out)
            }
            Cmd::EditExisting { .. } | Cmd::EditNew { .. } => unreachable!("editor path"),
        };
        let _ = evtx.send(ev);
    });
}

/// The review queue with the app's current filter (live state, so it can
/// never go through the stateless `dispatch`).
fn spawn_changes(app: &App, client: &Client, evtx: &UnboundedSender<AppEvent>) {
    let status = FILTERS[app.filter].0;
    let (c, tx) = (client.clone(), evtx.clone());
    tokio::spawn(async move {
        let _ = tx.send(AppEvent::Changes(c.changes(status).await));
    });
}

/// Commands needing the loop itself: the editor roundtrip, and the two
/// commands whose request depends on live app state (search, filtered list).
async fn handle(
    cmd: Cmd,
    app: &mut App,
    terminal: &mut DefaultTerminal,
    client: &Client,
    evtx: &UnboundedSender<AppEvent>,
    paused: &AtomicBool,
) {
    match cmd {
        Cmd::RunSearch => {
            let query = app.query.clone();
            let mode = app::MODES[app.mode];
            let expand = app.expand_toggle;
            let (c, tx) = (client.clone(), evtx.clone());
            tokio::spawn(async move {
                let _ = tx.send(AppEvent::SearchDone(
                    c.search(&query, mode, 20, expand).await,
                ));
            });
        }
        Cmd::LoadChanges => spawn_changes(app, client, evtx),
        Cmd::EditExisting {
            id,
            path,
            base,
            content,
        } => {
            suspend(paused);
            let edited = edit_in_editor(&path, &content);
            if let Err(e) = resume(terminal, paused) {
                app.set_status(format!("ui resume: {e}"));
            }
            match edited {
                Ok(None) => app.set_status("editor closed — no changes".into()),
                Ok(Some(body)) => {
                    let (c, tx) = (client.clone(), evtx.clone());
                    tokio::spawn(async move {
                        let msg = match c.save(&id, &body, base).await {
                            Ok(v) if v["outcome"] == "applied" => {
                                let vno = v["node"]["version"].as_i64().unwrap_or(0);
                                Ok(format!("saved {path} · v{vno}"))
                            }
                            Ok(v) => Ok(format!(
                                "{} · parked for review ({})",
                                path,
                                short(v["change"]["id"].as_str().unwrap_or(""))
                            )),
                            Err(e) => Err(e),
                        };
                        let refreshed = msg.is_ok();
                        let _ = tx.send(AppEvent::Done(msg));
                        if refreshed {
                            // Pull the new version back into the viewer.
                            let _ = tx.send(AppEvent::File(c.open(&id).await));
                        }
                    });
                }
                Err(e) => app.set_status(e),
            }
        }
        Cmd::EditNew { path } => {
            suspend(paused);
            let edited = edit_in_editor(&path, "");
            if let Err(e) = resume(terminal, paused) {
                app.set_status(format!("ui resume: {e}"));
            }
            match edited {
                Ok(None) => app.set_status("cancelled".into()),
                Ok(Some(body)) => {
                    let (c, tx) = (client.clone(), evtx.clone());
                    let parent = match path.rfind('/') {
                        Some(i) => path[..i].to_string(),
                        None => String::new(),
                    };
                    tokio::spawn(async move {
                        let ev = match c.create(&path, &body).await {
                            Ok(v) if v["node"]["id"].is_string() => {
                                AppEvent::Done(Ok(format!("created {path}")))
                            }
                            Ok(v) => AppEvent::Done(Ok(format!(
                                "{path} · proposed change {} for review",
                                short(v["change"]["id"].as_str().unwrap_or(""))
                            ))),
                            Err(e) => AppEvent::Done(Err(e)),
                        };
                        let _ = tx.send(ev);
                        // Reveal it in the tree.
                        let r = c.tree(&parent).await.map(|v| {
                            v["children"]
                                .as_array()
                                .cloned()
                                .unwrap_or_default()
                                .iter()
                                .map(|n| NodeMeta::from_json(n, &parent))
                                .collect()
                        });
                        let _ = tx.send(AppEvent::Tree {
                            path: parent,
                            result: r,
                        });
                    });
                }
                Err(e) => app.set_status(e),
            }
        }
        other => dispatch(other, client.clone(), evtx.clone()),
    }
}
