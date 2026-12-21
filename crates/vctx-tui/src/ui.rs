//! Rendering. One function per region; styling leans Obsidian: dark,
//! restrained accents — cyan folders, magenta headings, dim code, yellow
//! protection and pending-review badges.

use std::rc::Rc;

use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
    Frame,
};

use crate::app::{classify, flatten_tree, App, DiffView, LineKind, Screen, FILTERS, MODES};

fn st(color: Color) -> Style {
    Style::default().fg(color)
}

pub fn draw(f: &mut Frame, app: &App) {
    let area = f.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header
            Constraint::Length(1), // tabs
            Constraint::Min(3),    // body
            Constraint::Length(1), // keys
            Constraint::Length(1), // status
        ])
        .split(area);

    draw_header(f, app, chunks[0]);
    draw_tabs(f, app, chunks[1]);
    match app.screen {
        Screen::Browse => {
            let cols = split_body(chunks[2], 34);
            draw_tree(f, app, cols[0]);
            draw_file(f, app, cols[1]);
        }
        Screen::Search => {
            let cols = split_body(chunks[2], 45);
            draw_results(f, app, cols[0]);
            draw_file(f, app, cols[1]);
        }
        Screen::Changes => {
            if let Some(diff) = &app.diff {
                draw_diff(f, diff, chunks[2]);
            } else {
                let cols = split_body(chunks[2], 42);
                draw_changes(f, app, cols[0]);
                draw_change_detail(f, app, cols[1]);
            }
        }
        Screen::People => draw_people(f, app, chunks[2]),
    }
    draw_keys(f, app, chunks[3]);
    draw_status(f, app, chunks[4]);

    if app.show_help {
        draw_help(f, area);
    }
}

fn split_body(area: Rect, left: u16) -> Rc<[Rect]> {
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(left), Constraint::Min(10)])
        .split(area)
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = vec![Span::styled(
        " vContext ",
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(me) = &app.me {
        spans.push(Span::raw(format!(
            " {} · {} ({})",
            me["actor"].as_str().unwrap_or("?"),
            me["kind"].as_str().unwrap_or("?"),
            me["role"].as_str().unwrap_or("—")
        )));
        if let Some(gs) = me["groups"].as_array().filter(|g| !g.is_empty()) {
            let names: Vec<&str> = gs.iter().filter_map(|g| g.as_str()).collect();
            spans.push(Span::styled(
                format!("  ⌂ {}", names.join(", ")),
                st(Color::Blue),
            ));
        }
    } else {
        spans.push(Span::styled(" connecting…", st(Color::DarkGray)));
    }
    spans.push(Span::styled(
        format!("   {}", app.server),
        st(Color::DarkGray),
    ));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_tabs(f: &mut Frame, app: &App, area: Rect) {
    let tab = |label: &str, active: bool| {
        Span::styled(
            format!(" {label} "),
            if active {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD)
            } else {
                st(Color::DarkGray)
            },
        )
    };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            tab("1 Browse", app.screen == Screen::Browse),
            tab("2 Search", app.screen == Screen::Search),
            tab("3 Review", app.screen == Screen::Changes),
            tab("4 People", app.screen == Screen::People),
        ])),
        area,
    );
}

fn draw_tree(f: &mut Frame, app: &App, area: Rect) {
    let rows = flatten_tree(&app.tree_cache, &app.expanded);
    let items: Vec<ListItem> = rows
        .iter()
        .map(|r| {
            let icon = match (r.node.kind.as_str(), r.open) {
                ("folder", true) => "▾ ",
                ("folder", false) => "▸ ",
                _ => "  ",
            };
            let mut spans = vec![
                Span::raw(" ".repeat(r.depth * 2)),
                Span::styled(
                    icon.to_string(),
                    st(if r.node.kind == "folder" {
                        Color::Cyan
                    } else {
                        Color::DarkGray
                    }),
                ),
                Span::styled(
                    r.node.name.clone(),
                    if r.node.kind == "folder" {
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    },
                ),
            ];
            if r.node.protected {
                spans.push(Span::styled(" ⚿", st(Color::Yellow)));
            }
            if r.node.kind != "folder" {
                spans.push(Span::styled(
                    format!(" v{}", r.node.version),
                    st(Color::DarkGray),
                ));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let mut state = ListState::default().with_selected(Some(app.tree_sel));
    f.render_stateful_widget(
        List::new(items)
            .highlight_style(Style::default().bg(Color::DarkGray))
            .block(Block::default().borders(Borders::ALL).title(" tree ")),
        area,
        &mut state,
    );
}

fn draw_file(f: &mut Frame, app: &App, area: Rect) {
    // History overlays the content view when loaded.
    if let Some(h) = &app.history {
        let items: Vec<ListItem> = h
            .iter()
            .map(|v| {
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("v{:<3}", v["version"].as_i64().unwrap_or(0)),
                        st(Color::Cyan),
                    ),
                    Span::styled(
                        v["createdAt"]
                            .as_str()
                            .map(|s| s.replace('T', " ").chars().take(19).collect::<String>())
                            .unwrap_or_default(),
                        st(Color::DarkGray),
                    ),
                    Span::styled(
                        format!(
                            "  {}",
                            v["sha256"]
                                .as_str()
                                .unwrap_or("")
                                .chars()
                                .take(10)
                                .collect::<String>()
                        ),
                        st(Color::DarkGray),
                    ),
                ]))
            })
            .collect();
        f.render_widget(
            List::new(items).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" history (esc back) "),
            ),
            area,
        );
        return;
    }
    let Some(file) = &app.file else {
        f.render_widget(
            Paragraph::new("select a file (l / Enter)")
                .style(st(Color::DarkGray))
                .block(Block::default().borders(Borders::ALL)),
            area,
        );
        return;
    };

    let mut in_code = false;
    let mut lines: Vec<Line> = Vec::new();
    let meta = Line::from(vec![
        Span::styled(
            file.path.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("  v{}", file.version), st(Color::DarkGray)),
        if file.protected {
            Span::styled("  ⚿ protected", st(Color::Yellow))
        } else {
            Span::raw("")
        },
    ]);
    lines.push(meta);
    lines.push(Line::from(""));
    for raw in file.content.lines() {
        let (kind, text) = classify(raw, &mut in_code);
        let line = match kind {
            LineKind::Heading(n) => Line::from(Span::styled(
                text.to_string(),
                Style::default().fg(Color::Magenta).add_modifier(if n <= 2 {
                    Modifier::BOLD | Modifier::UNDERLINED
                } else {
                    Modifier::BOLD
                }),
            )),
            LineKind::Bullet => Line::from(vec![
                Span::styled("  • ", st(Color::Green)),
                Span::raw(text[2..].to_string()),
            ]),
            LineKind::Quote => Line::from(Span::styled(
                text.to_string(),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            )),
            LineKind::Code => Line::from(Span::styled(format!("  {text}"), st(Color::Yellow))),
            LineKind::CodeFence => {
                Line::from(Span::styled(format!("  {text}"), st(Color::DarkGray)))
            }
            LineKind::Text => Line::raw(raw.to_string()),
        };
        lines.push(line);
    }
    let para = Paragraph::new(lines).scroll((file.scroll as u16, 0));
    f.render_widget(para, area);
}

fn draw_results(f: &mut Frame, app: &App, area: Rect) {
    let items: Vec<ListItem> = app
        .results
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let score = h["score"].as_f64().unwrap_or(0.0);
            let trail = h["headingTrail"].as_str().unwrap_or("");
            let text = h["text"].as_str().unwrap_or("");
            let snip: String = text
                .chars()
                .take(70)
                .collect::<String>()
                .replace('\n', " ⏎ ");
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(format!("{:>1}. ", i + 1), st(Color::DarkGray)),
                    Span::styled(
                        h["path"].as_str().unwrap_or("?").to_string(),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("  {score:.3}"), st(Color::Blue)),
                ]),
                Line::from(vec![
                    Span::styled(
                        if trail.is_empty() {
                            "    ".to_string()
                        } else {
                            format!("    § {trail}  ")
                        },
                        st(Color::Magenta),
                    ),
                    Span::styled(snip, st(Color::DarkGray)),
                ]),
            ])
        })
        .collect();
    let expand = match app.expand_toggle {
        None => "default".to_string(),
        Some(true) => "forced on".to_string(),
        Some(false) => "off".to_string(),
    };
    let query_line = if app.typing {
        format!("query> {}▏", app.query)
    } else if app.query.is_empty() {
        "query> (press /)".to_string()
    } else {
        format!("query> {}", app.query)
    };
    let title = format!(
        " search [{}] expand:{expand} · {} ",
        MODES[app.mode], query_line
    );
    let mut state = ListState::default().with_selected(Some(app.res_sel));
    f.render_stateful_widget(
        List::new(items)
            .highlight_style(Style::default().bg(Color::DarkGray))
            .block(Block::default().borders(Borders::ALL).title(title)),
        area,
        &mut state,
    );
}

fn draw_changes(f: &mut Frame, app: &App, area: Rect) {
    let items: Vec<ListItem> = app
        .changes
        .iter()
        .map(|c| {
            let status = c["status"].as_str().unwrap_or("?");
            let color = match status {
                "awaitingReviewer" => Color::Yellow,
                "applied" => Color::Green,
                "rejected" => Color::Red,
                "conflicted" => Color::Magenta,
                "partiallyApplied" => Color::Cyan,
                _ => Color::White,
            };
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!("{:>17} ", status),
                    st(color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{}  ", c["author"].as_str().unwrap_or("?")),
                    st(Color::DarkGray),
                ),
                Span::raw(
                    c["note"]
                        .as_str()
                        .unwrap_or("")
                        .chars()
                        .take(38)
                        .collect::<String>(),
                ),
            ]))
        })
        .collect();
    let mut state = ListState::default().with_selected(Some(app.ch_sel));
    f.render_stateful_widget(
        List::new(items)
            .highlight_style(Style::default().bg(Color::DarkGray))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" changes [{}] (f) ", FILTERS[app.filter].1)),
            ),
        area,
        &mut state,
    );
}

fn draw_change_detail(f: &mut Frame, app: &App, area: Rect) {
    let Some((change, edits)) = &app.detail else {
        f.render_widget(
            Paragraph::new("select a change (Enter) — SPACE marks edits, x resolves the mix")
                .style(st(Color::DarkGray))
                .block(Block::default().borders(Borders::ALL)),
            area,
        );
        return;
    };
    let lines = vec![
        Line::from(vec![
            Span::styled("status ", st(Color::DarkGray)),
            Span::styled(
                change["status"].as_str().unwrap_or("?").to_string(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  by {}", change["author"].as_str().unwrap_or("?")),
                st(Color::DarkGray),
            ),
        ]),
        Line::from(vec![
            Span::styled("note   ", st(Color::DarkGray)),
            Span::raw(change["note"].as_str().unwrap_or("").to_string()),
        ]),
    ];
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" review · Enter opens diff ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let sections = Layout::vertical([Constraint::Length(3), Constraint::Min(0)]).split(inner);
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), sections[0]);
    let mut items = Vec::with_capacity(edits.len());
    for (i, e) in edits.iter().enumerate() {
        let id = e["id"].as_str().unwrap_or("");
        let picked = app.picked.contains(id);
        let res = e["resolution"].as_str().unwrap_or("?");
        let mark = if picked { "[x]" } else { "[ ]" };
        let res_color = match res {
            "applied" => Color::Green,
            "rejected" => Color::Red,
            _ => Color::DarkGray,
        };
        items.push(ListItem::new(Line::from(vec![
            Span::styled(
                format!("{} ", if i == app.det_sel { ">" } else { " " }),
                st(Color::Cyan),
            ),
            Span::styled(
                mark.to_string(),
                st(if picked {
                    Color::Green
                } else {
                    Color::DarkGray
                }),
            ),
            Span::raw(format!(" {:7} ", e["kind"].as_str().unwrap_or("?"))),
            Span::styled(format!("[{res}] "), st(res_color)),
            Span::styled(
                e["targetPath"].as_str().unwrap_or("?"),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ])));
    }
    let mut state = ListState::default().with_selected(Some(app.det_sel));
    f.render_stateful_widget(
        List::new(items).highlight_style(Style::default().bg(Color::DarkGray)),
        sections[1],
        &mut state,
    );
}

fn draw_diff(f: &mut Frame, diff: &DiffView, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" edit diff · Esc back ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let sections = Layout::vertical([Constraint::Length(3), Constraint::Min(0)]).split(inner);
    let (summary, content) = match &diff.result {
        None => (Line::raw("Loading diff…"), None),
        Some(Err(error)) => (Line::styled(error, st(Color::LightRed)), None),
        Some(Ok(content)) => (Line::raw(&content.summary), Some(content)),
    };
    f.render_widget(
        Paragraph::new(vec![
            Line::styled(&diff.path, Style::default().add_modifier(Modifier::BOLD)),
            summary,
        ])
        .wrap(Wrap { trim: true }),
        sections[0],
    );
    if let Some(content) = content {
        let visible: Vec<_> = content
            .body
            .lines()
            .skip(diff.row)
            .take(sections[1].height as usize)
            .map(|line| {
                let color = match line.chars().next().filter(|_| content.unified) {
                    Some('+') => Color::LightGreen,
                    Some('-') => Color::LightRed,
                    Some('@') => Color::LightCyan,
                    _ => Color::Reset,
                };
                let text: String = line
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\t')
                    .collect();
                Line::styled(text.replace('\t', "    "), st(color))
            })
            .collect();
        f.render_widget(
            Paragraph::new(visible).scroll((0, diff.column)),
            sections[1],
        );
    }
}

fn draw_people(f: &mut Frame, app: &App, area: Rect) {
    let (rows, title): (Vec<ListItem>, String) = if app.people_tab == 0 {
        (
            app.members
                .iter()
                .map(|m| {
                    let role = m["role"].as_str().unwrap_or("?");
                    let linked = m["subject"].is_string();
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!("{:>7} ", role),
                            st(if role == "owner" {
                                Color::Yellow
                            } else {
                                Color::Cyan
                            }),
                        ),
                        Span::raw(
                            m["email"]
                                .as_str()
                                .or(m["display"].as_str())
                                .unwrap_or("?")
                                .to_string(),
                        ),
                        Span::styled(
                            if linked {
                                "  ✓ linked"
                            } else {
                                "  ⏳ invited"
                            },
                            st(if linked {
                                Color::Green
                            } else {
                                Color::DarkGray
                            }),
                        ),
                    ]))
                })
                .collect(),
            format!(" members ({}) (t toggle) ", app.members.len()),
        )
    } else {
        (
            app.groups
                .iter()
                .map(|g| {
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!("{:<24}", g["name"].as_str().unwrap_or("?")),
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!(
                                "{} member(s)",
                                g["members"].as_array().map_or(0, |m| m.len())
                            ),
                            st(Color::DarkGray),
                        ),
                    ]))
                })
                .collect(),
            format!(" groups ({}) (t toggle) ", app.groups.len()),
        )
    };
    f.render_widget(
        List::new(rows).block(Block::default().borders(Borders::ALL).title(title)),
        area,
    );
}

fn draw_keys(f: &mut Frame, app: &App, area: Rect) {
    let keys = match app.screen {
        Screen::Browse => {
            if app.typing {
                "type a path — Enter creates · Esc cancels"
            } else {
                "j/k move · l open · h collapse · r refresh · e edit · N new · v history · / search"
            }
        }
        Screen::Search => "/ type · Enter run/open · t mode · x expand · j/k select",
        Screen::Changes => {
            if app.diff.is_some() {
                "j/k scroll · PgUp/PgDn page · h/l pan · Esc back"
            } else if app.detail.is_some() {
                "Enter diff · j/k edit · SPACE mark · a accept · r reject · x resolve · Esc back"
            } else {
                "f filter · j/k select · Enter open · r refresh"
            }
        }
        Screen::People => "t toggle members/groups",
    };
    f.render_widget(
        Paragraph::new(format!(" {keys} · ? help · q quit")).style(st(Color::DarkGray)),
        area,
    );
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    if app.status.is_empty() {
        return;
    }
    f.render_widget(
        Paragraph::new(format!(" {}", app.status)).style(Style::default().fg(Color::Reset)),
        area,
    );
}

fn draw_help(f: &mut Frame, area: Rect) {
    let text = vec![
        Line::from(Span::styled(
            " vContext — keys ",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from("  1/2/3/4   browse · search · review · people      q  quit"),
        Line::from("  j/k       move up/down                          ?   close help"),
        Line::from("  browse    l open · h collapse · r refresh       v history"),
        Line::from("            e edit in $EDITOR · N new file"),
        Line::from("  search    / type · Enter run or open · t cycle mode · x expand on/off"),
        Line::from("  review    f cycle filter · Enter open change or selected edit diff"),
        Line::from("            Diff: j/k scroll · PgUp/PgDn page · h/l pan · Esc back"),
        Line::from("            SPACE mark edit ACCEPT · a accept all · r reject all"),
        Line::from("            x PARTIAL RESOLVE: marked edits accepted,"),
        Line::from("              other pending edits rejected (mixed → partiallyApplied)"),
    ];
    let w = 78u16.min(area.width.saturating_sub(4));
    let h = (text.len() as u16 + 2).min(area.height.saturating_sub(2));
    let popup = Rect {
        x: (area.width.saturating_sub(w)) / 2,
        y: (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    };
    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(text).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" help ")
                .style(Style::default().bg(Color::Reset)),
        ),
        popup,
    );
}
