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
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table};
use tokio::sync::mpsc;
use tokio::time::{interval, MissedTickBehavior};

use crate::enrich::Enricher;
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

/// Apply one event and, if it revealed a new IP, spawn its enrichment.
fn process_event(
    ev: Event,
    state: &mut TraceState,
    tx: &mpsc::Sender<Event>,
    enricher: &Option<Enricher>,
) -> bool {
    let outcome = state.apply(ev);
    if let (Some(ip), Some(enr)) = (outcome.new_ip, enricher) {
        // Mark in-flight so the UI can show a spinner and we don't double-fetch.
        for hop in state.hops.iter_mut() {
            if hop.addr == Some(ip) {
                hop.geo_pending = true;
            }
        }
        let enr = enr.clone();
        let tx = tx.clone();
        tokio::spawn(async move { enr.enrich(ip, tx).await });
    }
    outcome.finished
}

// ---------------------------------------------------------------------------
// Rich TUI
// ---------------------------------------------------------------------------

pub async fn run_tui(
    mut state: TraceState,
    mut rx: mpsc::Receiver<Event>,
    tx: mpsc::Sender<Event>,
    enricher: Option<Enricher>,
) -> anyhow::Result<TraceState> {
    let mut terminal = setup_terminal()?;
    // Forward blocking key input onto an async channel.
    let (key_tx, mut key_rx) = mpsc::channel::<CtEvent>(32);
    spawn_input_reader(key_tx);

    let mut ticker = interval(Duration::from_millis(120));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    // Paint an initial frame so the user sees the table immediately.
    terminal.draw(|f| draw(f, &state))?;

    // The loop NEVER auto-exits: once the trace finishes it holds the final
    // view on screen (like `mtr`/`htop`) so a human can actually read it. The
    // only way out is an explicit quit key — otherwise a fast trace would just
    // flash and vanish.
    let result = loop {
        tokio::select! {
            maybe_ev = rx.recv() => {
                match maybe_ev {
                    // Keep folding in late enrichment updates after finish, too.
                    Some(ev) => { process_event(ev, &mut state, &tx, &enricher); }
                    None => { /* producers gone; stay up until the user quits */ }
                }
            }
            maybe_key = key_rx.recv() => {
                if let Some(CtEvent::Key(k)) = maybe_key {
                    if k.kind != KeyEventKind::Release {
                        let quit = matches!(k.code, KeyCode::Char('q') | KeyCode::Esc)
                            || (k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL));
                        if quit { break Ok(()); }
                    }
                }
            }
            _ = ticker.tick() => {
                terminal.draw(|f| draw(f, &state))?;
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

fn draw(f: &mut Frame, state: &TraceState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // header
            Constraint::Min(6),    // table
            Constraint::Length(3), // human ribbon
            Constraint::Length(1), // footer / controls
        ])
        .split(f.size());

    draw_header(f, chunks[0], state);
    draw_table(f, chunks[1], state);
    draw_ribbon(f, chunks[2], state);
    draw_footer(f, chunks[3], state);
}

fn draw_footer(f: &mut Frame, area: Rect, state: &TraceState) {
    let line = if state.finished {
        Line::from(vec![
            Span::styled(
                if state.reached { "  ✔ Trace complete " } else { "  ✔ Trace ended " },
                Style::default().fg(Color::Black).bg(Color::Green).add_modifier(Modifier::BOLD),
            ),
            Span::styled("  press ", Style::default().fg(Color::Gray)),
            Span::styled("q", Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
            Span::styled(" to quit", Style::default().fg(Color::Gray)),
        ])
    } else {
        Line::from(vec![
            Span::styled("  ● tracing… ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::styled("  press ", Style::default().fg(Color::DarkGray)),
            Span::styled("q", Style::default().fg(Color::Gray).add_modifier(Modifier::BOLD)),
            Span::styled(" to quit", Style::default().fg(Color::DarkGray)),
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

fn draw_table(f: &mut Frame, area: Rect, state: &TraceState) {
    let header = Row::new(
        ["#", "Tag", "Host / IP", "ASN", "Owner / Location", "Loss", "Min", "Avg", "Max", "Jit"]
            .into_iter()
            .map(|h| Cell::from(h).style(Style::default().fg(Color::DarkGray).add_modifier(Modifier::BOLD))),
    );

    let rows = state.hops.iter().map(|hop| hop_row(hop));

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
        .block(Block::default().borders(Borders::ALL).border_style(Style::default().fg(Color::DarkGray)).title(" Path "));

    f.render_widget(table, area);
}

fn hop_row(hop: &Hop) -> Row<'static> {
    let tag_span = Span::styled(hop.tag.badge(), tag_style(hop.tag));

    let host = hop.display_host();
    let host_style = if hop.addr.is_none() {
        Style::default().fg(Color::DarkGray)
    } else {
        Style::default().fg(Color::White)
    };

    let asn = hop.geo.asn.clone().unwrap_or_default();

    let owner_loc = {
        let owner = hop.geo.owner_label();
        let loc = hop.geo.location_label();
        match (owner, loc) {
            (Some(o), Some(l)) => format!("{o} · {l}"),
            (Some(o), None) => o,
            (None, Some(l)) => l,
            (None, None) => {
                if hop.geo_pending { "…".into() } else { String::new() }
            }
        }
    };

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
    enricher: Option<Enricher>,
) -> anyhow::Result<TraceState> {
    println!("pathview → {} ({})", state.target, state.target_ip);
    println!("{}", "─".repeat(60));

    let mut printed = vec![false; state.hops.len() + 2];

    while let Some(ev) = rx.recv().await {
        let finished = process_event(ev, &mut state, &tx, &enricher);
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

    // Give in-flight enrichment a brief window to complete for the summary.
    // Skip entirely when enrichment is disabled — nothing more is coming.
    if enricher.is_some() {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
        while state.hops.iter().any(|h| h.geo_pending) {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(ev)) => {
                    process_event(ev, &mut state, &tx, &enricher);
                }
                _ => break,
            }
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
        println!(
            "{:>2}  {:<21} {:<22} {:<9} {:<6} {:<9} {}",
            hop.ttl,
            hop.tag.label(),
            truncate(&hop.display_host(), 22),
            hop.geo.asn.clone().unwrap_or_default(),
            if hop.sent == 0 { String::new() } else { format!("{:.0}%", hop.loss_pct()) },
            hop.avg().map(fmt_ms).unwrap_or_else(|| "*".into()),
            hop.geo.location_label().unwrap_or_default(),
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
