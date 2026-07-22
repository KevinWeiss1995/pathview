//! Presentation layer: a live `ratatui` dashboard and a headless-safe plain
//! renderer. Both share one event-processing core so the two views can never
//! drift apart.
//!
//! The UI loop is the *sole owner* of [`TraceState`]. It:
//!   1. drains network/enrichment [`Event`]s from the engine,
//!   2. kicks off enrichment for newly-discovered IPs,
//!   3. redraws on a fixed cadence (TUI) or streams lines (plain).
//!
//! Choosing between them: `--plain`, a non-TTY stdout, or a dumb `$TERM` all
//! force plain mode — which is what keeps pathview 100% SSH/headless-safe by
//! default.

use std::io::{self, IsTerminal, Stdout};
use std::time::Duration;

use crossterm::event::{Event as CtEvent, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, event};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState, Wrap};
use tokio::sync::mpsc;
use tokio::time::{interval, MissedTickBehavior};

use crate::enrich::Enrichment;
use crate::model::{Event, Hop, HopTag};
use crate::state::TraceState;

/// Decide whether the rich TUI is appropriate for this environment.
pub fn should_use_tui(force_plain: bool) -> bool {
    if force_plain {
        return false;
    }
    let stdout_tty = io::stdout().is_terminal();
    let dumb = std::env::var("TERM").map(|t| t == "dumb").unwrap_or(false);
    stdout_tty && !dumb
}

// ---------------------------------------------------------------------------
// Shared event core
// ---------------------------------------------------------------------------

/// Apply one event; if it revealed a new IP, fan out enrichment; if it ended
/// the trace, run the drift compare/record hook.
fn process_event(
    ev: Event,
    state: &mut TraceState,
    tx: &mpsc::Sender<Event>,
    enr: &Enrichment,
) -> bool {
    let outcome = state.apply(ev);
    if let Some(ip) = outcome.new_ip {
        // Mark in-flight per enabled source so the UI can show progress and
        // plain mode knows when the summary is fully enriched.
        for hop in state.hops.iter_mut().filter(|h| h.addr == Some(ip)) {
            hop.geo_pending = enr.geo.is_some();
            hop.ptr_pending = enr.ptr.is_some();
            hop.net_pending = enr.netbox.is_some();
        }
        enr.spawn_for_ip(ip, tx);
    }
    if outcome.finished {
        crate::history::on_finished(state);
    }
    outcome.finished
}

// ---------------------------------------------------------------------------
// Rich TUI
// ---------------------------------------------------------------------------

/// Interactive view state: row selection + the progressive-disclosure drawer.
/// Defaults keep the primary view untouched — no selection, no drawer — so
/// the zero-noise baseline is exactly what it was before.
#[derive(Default)]
struct ViewState {
    table: TableState,
    drawer: bool,
}

impl ViewState {
    fn move_sel(&mut self, delta: i64, len: usize) {
        if len == 0 {
            return;
        }
        let cur = self.table.selected().map(|s| s as i64).unwrap_or(-1);
        let next = (cur + delta).clamp(0, len as i64 - 1);
        self.table.select(Some(next as usize));
    }
}

pub async fn run_tui(
    mut state: TraceState,
    mut rx: mpsc::Receiver<Event>,
    tx: mpsc::Sender<Event>,
    enrichment: Enrichment,
) -> anyhow::Result<TraceState> {
    let mut terminal = setup_terminal()?;
    // Forward blocking key input onto an async channel.
    let (key_tx, mut key_rx) = mpsc::channel::<CtEvent>(32);
    spawn_input_reader(key_tx);

    let mut ticker = interval(Duration::from_millis(120));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut view = ViewState::default();

    // Paint an initial frame so the user sees the table immediately.
    terminal.draw(|f| draw(f, &state, &mut view))?;

    // The loop NEVER auto-exits: once the trace finishes it holds the final
    // view on screen (like `mtr`/`htop`) so a human can actually read it. The
    // only way out is an explicit quit key — otherwise a fast trace would just
    // flash and vanish.
    let result = loop {
        tokio::select! {
            maybe_ev = rx.recv() => {
                match maybe_ev {
                    // Keep folding in late enrichment updates after finish, too.
                    Some(ev) => { process_event(ev, &mut state, &tx, &enrichment); }
                    None => { /* producers gone; stay up until the user quits */ }
                }
            }
            maybe_key = key_rx.recv() => {
                if let Some(CtEvent::Key(k)) = maybe_key {
                    if k.kind != KeyEventKind::Release {
                        match k.code {
                            KeyCode::Char('q') => break Ok(()),
                            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => break Ok(()),
                            // Esc peels back one layer: drawer first, then quit.
                            KeyCode::Esc => {
                                if view.drawer { view.drawer = false; } else { break Ok(()); }
                            }
                            KeyCode::Up | KeyCode::Char('k') => view.move_sel(-1, state.hops.len()),
                            KeyCode::Down | KeyCode::Char('j') => view.move_sel(1, state.hops.len()),
                            KeyCode::Enter | KeyCode::Char('d') => {
                                if view.table.selected().is_none() {
                                    view.table.select(Some(0));
                                }
                                view.drawer = !view.drawer;
                            }
                            _ => {}
                        }
                        // Redraw immediately so navigation feels instant.
                        terminal.draw(|f| draw(f, &state, &mut view))?;
                    }
                }
            }
            _ = ticker.tick() => {
                terminal.draw(|f| draw(f, &state, &mut view))?;
            }
        }
    };

    restore_terminal(&mut terminal)?;

    // Leave a clean, persistent record in the normal-screen scrollback, since
    // the alternate screen is wiped on exit.
    print_plain_summary(&state);

    result.map(|_| state)
}

fn setup_terminal() -> anyhow::Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    Ok(Terminal::new(backend)?)
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> anyhow::Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

/// Blocking crossterm reader on a dedicated thread, forwarding to async land.
fn spawn_input_reader(tx: mpsc::Sender<CtEvent>) {
    std::thread::spawn(move || loop {
        if event::poll(Duration::from_millis(200)).unwrap_or(false) {
            if let Ok(ev) = event::read() {
                if tx.blocking_send(ev).is_err() {
                    break;
                }
            }
        }
        if tx.is_closed() {
            break;
        }
    });
}

fn draw(f: &mut Frame, state: &TraceState, view: &mut ViewState) {
    // The drift/pin line only exists when there's something to say — the
    // zero-noise contract in layout form.
    let notice = drift_notice(state);
    let mut constraints = vec![
        Constraint::Length(3), // header
        Constraint::Min(6),    // table (+ optional drawer)
    ];
    if notice.is_some() {
        constraints.push(Constraint::Length(1));
    }
    constraints.push(Constraint::Length(3)); // human ribbon
    constraints.push(Constraint::Length(1)); // footer / controls

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(f.size());

    // Clamp selection if the hop list shrank (trim_tail at finish).
    if let Some(s) = view.table.selected() {
        if s >= state.hops.len() {
            view.table.select(state.hops.len().checked_sub(1));
        }
    }

    draw_header(f, chunks[0], state);

    // Progressive disclosure: the detail drawer splits off the right side of
    // the table area only while open — the primary view stays untouched.
    let selected_hop = view.table.selected().and_then(|s| state.hops.get(s));
    if let (true, Some(hop)) = (view.drawer, selected_hop) {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(46), Constraint::Length(44)])
            .split(chunks[1]);
        draw_table(f, cols[0], state, &mut view.table);
        draw_drawer(f, cols[1], hop, state);
    } else {
        draw_table(f, chunks[1], state, &mut view.table);
    }

    let mut idx = 2;
    if let Some(line) = notice {
        f.render_widget(Paragraph::new(line), chunks[idx]);
        idx += 1;
    }
    draw_ribbon(f, chunks[idx], state);
    draw_footer(f, chunks[idx + 1], state);
}

/// One amber (drift) or green (pinned) line — or nothing at all.
fn drift_notice(state: &TraceState) -> Option<Line<'static>> {
    if let Some(d) = &state.drift {
        return Some(Line::from(Span::styled(
            format!("  {}", d.banner()),
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        )));
    }
    if state.pinned {
        return Some(Line::from(Span::styled(
            format!("  📌 Pinned as drift baseline for {}", state.target),
            Style::default().fg(Color::Green),
        )));
    }
    None
}

fn draw_footer(f: &mut Frame, area: Rect, state: &TraceState) {
    let hints = "  ↑↓ select · d details · q quit";
    let line = if state.finished {
        Line::from(vec![
            Span::styled(
                if state.reached { "  ✔ Trace complete " } else { "  ✔ Trace ended " },
                Style::default().fg(Color::Black).bg(Color::Green).add_modifier(Modifier::BOLD),
            ),
            Span::styled(hints, Style::default().fg(Color::Gray)),
        ])
    } else {
        Line::from(vec![
            Span::styled("  ● tracing… ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled(hints, Style::default().fg(Color::DarkGray)),
        ])
    };
    f.render_widget(Paragraph::new(line), area);
}

fn draw_header(f: &mut Frame, area: Rect, state: &TraceState) {
    let elapsed = state.elapsed().as_secs_f64();
    let status = if state.finished {
        if state.reached { "✔ reached" } else { "⚠ incomplete" }
    } else {
        "● tracing"
    };
    let status_color = if state.finished {
        if state.reached { Color::Green } else { Color::Yellow }
    } else {
        Color::Cyan
    };

    let line = Line::from(vec![
        Span::styled(" pathview ", Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::raw("  "),
        Span::styled(state.target.clone(), Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(format!("  ({})   ", state.target_ip)),
        Span::styled(status, Style::default().fg(status_color).add_modifier(Modifier::BOLD)),
        Span::raw(format!("   {elapsed:.1}s")),
    ]);

    f.render_widget(
        Paragraph::new(line).block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(Color::DarkGray))),
        area,
    );
}

fn draw_table(f: &mut Frame, area: Rect, state: &TraceState, ts: &mut TableState) {
    let header = Row::new(
        ["#", "Tag", "Host / IP", "ASN", "Owner / Location", "Loss", "Min", "Avg", "Max", "Jit"]
            .into_iter()
            .map(|h| Cell::from(h).style(Style::default().fg(Color::DarkGray).add_modifier(Modifier::BOLD))),
    );

    let rows = state.hops.iter().map(hop_row);

    let widths = [
        Constraint::Length(3),
        Constraint::Length(22),
        Constraint::Min(18),
        Constraint::Length(9),
        Constraint::Min(18),
        Constraint::Length(6),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Length(7),
    ];

    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(Color::DarkGray)).title(" Path "));

    f.render_stateful_widget(table, area, ts);
}

/// The progressive-disclosure drawer: all the heavy metadata (NetBox rack/
/// serial/interface, geo, probe stats, drift) for one selected hop.
fn draw_drawer(f: &mut Frame, area: Rect, hop: &Hop, state: &TraceState) {
    let gray = Style::default().fg(Color::DarkGray);
    let key = Style::default().fg(Color::Gray);
    let mut lines: Vec<Line> = Vec::new();

    let kv = |lines: &mut Vec<Line>, k: &str, v: Option<String>| {
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            lines.push(Line::from(vec![
                Span::styled(format!("{k:>9}  "), key),
                Span::raw(v),
            ]));
        }
    };
    let section = |lines: &mut Vec<Line>, title: &str| {
        if !lines.is_empty() {
            lines.push(Line::raw(""));
        }
        lines.push(Line::from(Span::styled(format!("── {title} "), gray)));
    };

    section(&mut lines, "Identity");
    kv(&mut lines, "IP", hop.addr.map(|a| a.to_string()));
    kv(&mut lines, "PTR", hop.hostname.clone());

    if let Some(net) = &hop.net {
        section(&mut lines, "NetBox");
        kv(&mut lines, "Device", net.device.clone());
        kv(&mut lines, "Role", net.role.clone());
        kv(&mut lines, "Site", net.site.clone());
        let rack = match (&net.rack, net.position) {
            (Some(r), Some(u)) => Some(format!("{r} · U{u}")),
            (Some(r), None) => Some(r.clone()),
            _ => None,
        };
        kv(&mut lines, "Rack", rack);
        kv(&mut lines, "Iface", net.interface.clone());
        kv(&mut lines, "Model", net.device_type.clone());
        kv(&mut lines, "Serial", net.serial.clone());
        kv(&mut lines, "Status", net.status.clone());
        kv(&mut lines, "Tenant", net.tenant.clone());
        let prefix = match (&net.prefix, &net.prefix_role) {
            (Some(p), Some(r)) => Some(format!("{p} ({r})")),
            (Some(p), None) => Some(p.clone()),
            _ => None,
        };
        kv(&mut lines, "Prefix", prefix);
        kv(&mut lines, "DNS", net.dns_name.clone());
        kv(&mut lines, "Notes", net.description.clone());
        kv(&mut lines, "Link", net.url.clone().map(|u| {
            u.trim_start_matches("https://").trim_start_matches("http://").to_string()
        }));
    }

    if hop.geo != Default::default() {
        section(&mut lines, "Internet");
        kv(&mut lines, "ASN", hop.geo.asn.clone());
        kv(&mut lines, "Org", hop.geo.org.clone());
        kv(&mut lines, "ISP", hop.geo.isp.clone());
        kv(&mut lines, "Location", hop.geo.location_label());
    }

    section(&mut lines, "Probes");
    kv(&mut lines, "Sent/Recv", Some(format!("{} / {}  ({:.0}% loss)", hop.sent, hop.recv, hop.loss_pct())));
    let stats = match (hop.min(), hop.avg(), hop.max()) {
        (Some(mn), Some(av), Some(mx)) => Some(format!(
            "{} / {} / {}",
            fmt_ms(mn),
            fmt_ms(av),
            fmt_ms(mx)
        )),
        _ => None,
    };
    kv(&mut lines, "Min/Av/Mx", stats);
    kv(&mut lines, "Jitter", hop.jitter().map(fmt_ms));
    if let Some(d) = &state.drift {
        if let Some((_, delta)) = d.hop_deltas.iter().find(|(ttl, _)| *ttl == hop.ttl) {
            kv(&mut lines, "Δ base", Some(format!("{delta:+.1}ms vs {}", d.vs)));
        }
    }
    if hop.pending() {
        lines.push(Line::from(Span::styled("  … enriching", gray)));
    }

    let title = format!(" Hop {} — {} ", hop.ttl, hop.tag.label());
    f.render_widget(
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(Color::DarkGray)).title(title)),
        area,
    );
}

fn hop_row(hop: &Hop) -> Row<'static> {
    let tag_span = Span::styled(hop.tag.badge(), tag_style(hop.tag));

    // Canonical name first: NetBox device > PTR hostname > IP.
    let host = hop.primary_name();
    let host_style = if hop.addr.is_none() {
        Style::default().fg(Color::DarkGray)
    } else {
        Style::default().fg(Color::White)
    };

    let asn = hop.geo.asn.clone().unwrap_or_default();

    // Managed hops carry the micro-context badge ("Role · Site"); everything
    // else keeps the macro-context (org · city). One column, two worlds.
    let owner_loc = hop
        .net
        .as_ref()
        .filter(|n| n.is_managed())
        .and_then(|n| n.role_site_label())
        .unwrap_or_else(|| {
            let owner = hop.geo.owner_label();
            let loc = hop.geo.location_label();
            match (owner, loc) {
                (Some(o), Some(l)) => format!("{o} · {l}"),
                (Some(o), None) => o,
                (None, Some(l)) => l,
                (None, None) => {
                    if hop.pending() { "…".into() } else { String::new() }
                }
            }
        });

    let loss = hop.loss_pct();
    let loss_cell = if hop.sent == 0 {
        Cell::from("")
    } else {
        let s = format!("{loss:.0}%");
        let color = if loss == 0.0 { Color::Green } else if loss < 50.0 { Color::Yellow } else { Color::Red };
        Cell::from(s).style(Style::default().fg(color))
    };

    Row::new(vec![
        Cell::from(hop.ttl.to_string()).style(Style::default().fg(Color::DarkGray)),
        Cell::from(tag_span),
        Cell::from(host).style(host_style),
        Cell::from(asn).style(Style::default().fg(Color::Magenta)),
        Cell::from(owner_loc).style(Style::default().fg(Color::Gray)),
        loss_cell,
        latency_cell(hop.min()),
        latency_cell(hop.avg()),
        latency_cell(hop.max()),
        latency_cell(hop.jitter()),
    ])
}

fn tag_style(tag: HopTag) -> Style {
    let c = match tag {
        HopTag::Home => Color::Green,
        HopTag::Private => Color::LightGreen,
        HopTag::Managed => Color::LightCyan,
        HopTag::LocalIsp => Color::Cyan,
        HopTag::Backbone => Color::Blue,
        HopTag::Exchange => Color::Magenta,
        HopTag::Target => Color::LightYellow,
        HopTag::Destination => Color::LightRed,
        HopTag::Unknown => Color::DarkGray,
    };
    Style::default().fg(c)
}

fn latency_cell(d: Option<Duration>) -> Cell<'static> {
    match d {
        None => Cell::from("*").style(Style::default().fg(Color::DarkGray)),
        Some(d) => {
            let ms = d.as_secs_f64() * 1000.0;
            let color = if ms < 30.0 { Color::Green } else if ms < 100.0 { Color::Yellow } else { Color::Red };
            Cell::from(format!("{ms:.1}ms")).style(Style::default().fg(color))
        }
    }
}

/// The "for normies" story line: a deduped chain of hop tags.
fn draw_ribbon(f: &mut Frame, area: Rect, state: &TraceState) {
    let mut spans: Vec<Span> = Vec::new();
    let mut last_tag: Option<HopTag> = None;
    for hop in state.hops.iter().filter(|h| h.addr.is_some()) {
        if Some(hop.tag) == last_tag {
            continue;
        }
        if !spans.is_empty() {
            spans.push(Span::styled("  →  ", Style::default().fg(Color::DarkGray)));
        }
        spans.push(Span::styled(hop.tag.badge(), tag_style(hop.tag).add_modifier(Modifier::BOLD)));
        last_tag = Some(hop.tag);
    }
    if spans.is_empty() {
        spans.push(Span::styled("discovering path…", Style::default().fg(Color::DarkGray)));
    }

    f.render_widget(
        Paragraph::new(Line::from(spans))
            .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(Color::DarkGray)).title(" Journey ")),
        area,
    );
}

// ---------------------------------------------------------------------------
// Plain / headless renderer
// ---------------------------------------------------------------------------

pub async fn run_plain(
    mut state: TraceState,
    mut rx: mpsc::Receiver<Event>,
    tx: mpsc::Sender<Event>,
    enrichment: Enrichment,
) -> anyhow::Result<TraceState> {
    println!("pathview → {} ({})", state.target, state.target_ip);
    println!("{}", "─".repeat(60));

    let mut printed = vec![false; state.hops.len() + 2];

    while let Some(ev) = rx.recv().await {
        let finished = process_event(ev, &mut state, &tx, &enrichment);
        // Stream a line the first time each hop resolves an address.
        for hop in &state.hops {
            let idx = hop.ttl as usize;
            if idx < printed.len() && !printed[idx] && hop.addr.is_some() {
                printed[idx] = true;
                println!(
                    "{:>2}  {:<22} {:<28} {}",
                    hop.ttl,
                    hop.tag.badge(),
                    hop.display_host(),
                    hop.last().map(fmt_ms).unwrap_or_else(|| "*".into())
                );
            }
        }
        if finished {
            break;
        }
    }

    // Give in-flight enrichment (geo, PTR, NetBox alike) a brief window to
    // land in the summary. When nothing is pending, this exits immediately.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
    while state.any_pending() {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(ev)) => {
                process_event(ev, &mut state, &tx, &enrichment);
            }
            _ => break,
        }
    }

    print_plain_summary(&state);
    Ok(state)
}

fn print_plain_summary(state: &TraceState) {
    // Location lives in the trailing column so it stays unobtrusive — it never
    // shifts the other fields and is simply absent for hops without geo data.
    println!("\n{}", "═".repeat(92));
    println!(
        "{:>2}  {:<21} {:<22} {:<9} {:<6} {:<9} Location",
        "#", "Tag", "Host / IP", "ASN", "Loss", "Avg"
    );
    println!("{}", "─".repeat(92));
    for hop in &state.hops {
        // Managed hops swap the trailing column to their micro-context
        // ("Role · Site"); everyone else keeps geo city/country.
        let location = hop
            .net
            .as_ref()
            .filter(|n| n.is_managed())
            .and_then(|n| n.role_site_label())
            .or_else(|| hop.geo.location_label())
            .unwrap_or_default();
        println!(
            "{:>2}  {:<21} {:<22} {:<9} {:<6} {:<9} {}",
            hop.ttl,
            hop.tag.label(),
            truncate(&hop.primary_name(), 22),
            hop.geo.asn.clone().unwrap_or_default(),
            if hop.sent == 0 { String::new() } else { format!("{:.0}%", hop.loss_pct()) },
            hop.avg().map(fmt_ms).unwrap_or_else(|| "*".into()),
            location,
        );
    }
    println!("{}", "═".repeat(92));

    // The journey ribbon, in text.
    let mut journey: Vec<String> = Vec::new();
    let mut last: Option<HopTag> = None;
    for hop in state.hops.iter().filter(|h| h.addr.is_some()) {
        if Some(hop.tag) != last {
            journey.push(hop.tag.badge());
            last = Some(hop.tag);
        }
    }
    if !journey.is_empty() {
        println!("\n{}", journey.join("  →  "));
    }

    // Drift + baseline notices: one line each, only when there's news.
    if let Some(d) = &state.drift {
        println!("\n\x1b[1;33m{}\x1b[0m", d.banner());
    }
    if state.pinned {
        println!("\n📌 Pinned as drift baseline for {}", state.target);
    }
}

fn fmt_ms(d: Duration) -> String {
    format!("{:.1}ms", d.as_secs_f64() * 1000.0)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}
