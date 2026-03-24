use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState};
use tracing::Level;

use multi_server_common::tui as shared_tui;

use super::app::{App, Panel};
use crate::ServerStatus;
use crate::steam_auth::SteamAuthStatus;

const TICK_RATE_MS: u64 = 250;

pub async fn run_tui(mut app: App) -> Result<()> {
    let mut terminal = ratatui::init();
    let tick_rate = Duration::from_millis(TICK_RATE_MS);
    let mut reader = EventStream::new();

    loop {
        app.tick();
        terminal.draw(|f| draw_ui(f, &mut app))?;

        // Wait for either a crossterm event or the tick interval, without
        // blocking the tokio runtime (EventStream is async-compatible).
        let maybe_event = tokio::select! {
            event = reader.next() => event,
            _ = tokio::time::sleep(tick_rate) => None,
        };

        if let Some(Ok(Event::Key(key))) = maybe_event {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            // Transfer popup keys
            if app.transfer_popup.is_some() {
                match key.code {
                    KeyCode::Esc => app.popup_back(),
                    KeyCode::Up | KeyCode::Char('k') => app.popup_cursor_up(),
                    KeyCode::Down | KeyCode::Char('j') => app.popup_cursor_down(),
                    KeyCode::Enter => app.popup_enter(),
                    _ => {}
                }
                continue;
            }

            // Kick confirmation popup keys
            if app.kick_popup.is_some() {
                match key.code {
                    KeyCode::Enter => app.confirm_kick(),
                    KeyCode::Esc => app.close_kick_popup(),
                    _ => {}
                }
                continue;
            }

            match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    app.should_quit = true;
                }

                KeyCode::Tab => app.focus_next(),
                KeyCode::BackTab => app.focus_prev(),
                KeyCode::Up | KeyCode::Char('k') => app.cursor_up(),
                KeyCode::Down | KeyCode::Char('j') => app.cursor_down(),

                // Log level controls
                KeyCode::Char('1') => app.log_level = Level::ERROR,
                KeyCode::Char('2') => app.log_level = Level::WARN,
                KeyCode::Char('3') => app.log_level = Level::INFO,
                KeyCode::Char('4') => app.log_level = Level::DEBUG,

                KeyCode::Enter => match app.focused {
                    Panel::Servers => app.set_default_server(),
                    Panel::Players => app.open_transfer_popup(),
                    Panel::Logs => {}
                },

                // Kick selected player
                KeyCode::Char('d') | KeyCode::Delete => {
                    if app.focused == Panel::Players {
                        app.open_kick_popup();
                    }
                }

                // Restart Steam auth server
                KeyCode::Char('r') if app.steam_auth.is_some() => {
                    app.restart_steam_auth();
                }

                _ => {}
            }
        }

        if app.should_quit {
            break;
        }
    }

    ratatui::restore();
    Ok(())
}

fn draw_ui(f: &mut ratatui::Frame, app: &mut App) {
    // Top-level: header + main + footer
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // header
            Constraint::Min(10),   // main
            Constraint::Length(1), // footer / keybinds
        ])
        .split(f.area());

    draw_header(f, outer[0], app);
    draw_main(f, outer[1], app);
    draw_footer(f, outer[2], app);

    // Transfer popup overlay
    if app.transfer_popup.is_some() {
        draw_transfer_popup(f, app);
    }

    // Kick confirmation overlay
    if app.kick_popup.is_some() {
        draw_kick_popup(f, app);
    }
}

fn draw_header(f: &mut ratatui::Frame, area: Rect, app: &App) {
    let active = app.sessions.active_count();
    let total = app.sessions.total_created();

    let mut title_spans: Vec<Span> = vec![Span::styled(
        format!(
            " sv-proxy │ Players: {} │ Total sessions: {} ",
            active, total
        ),
        Style::default().fg(Color::Cyan),
    )];

    // Daemon connection status
    let (daemon_text, daemon_color) = if app.state.is_daemon_connected() {
        ("connected", Color::Green)
    } else if app.state.has_servers() {
        ("reconnecting", Color::Yellow)
    } else {
        ("disconnected", Color::Red)
    };
    title_spans.push(Span::styled("│ Daemon: ", Style::default().fg(Color::Cyan)));
    title_spans.push(Span::styled(daemon_text, Style::default().fg(daemon_color)));

    // Steam auth status
    if app.steam_auth.is_some() {
        let (status_text, status_color) = match app.steam_auth_status {
            SteamAuthStatus::Online => ("online", Color::Green),
            SteamAuthStatus::Starting => ("starting", Color::Yellow),
            SteamAuthStatus::Error => ("error", Color::Red),
            SteamAuthStatus::Stopped => ("stopped", Color::DarkGray),
        };
        title_spans.push(Span::styled(" │ Steam: ", Style::default().fg(Color::Cyan)));
        title_spans.push(Span::styled(status_text, Style::default().fg(status_color)));
    }

    title_spans.push(Span::styled(" ", Style::default().fg(Color::Cyan)));

    let block = Block::bordered()
        .title(Line::from(title_spans))
        .border_style(Style::default().fg(Color::Cyan));
    f.render_widget(block, area);
}

fn draw_main(f: &mut ratatui::Frame, area: Rect, app: &mut App) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);

    let left = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(cols[0]);

    draw_servers(f, left[0], app);
    draw_players(f, left[1], app);
    draw_logs(f, cols[1], app);
}

fn draw_servers(f: &mut ratatui::Frame, area: Rect, app: &mut App) {
    let focused = app.focused == Panel::Servers;
    let border_color = shared_tui::focused_border_color(focused);

    let header = Row::new(vec![
        Cell::from("Name"),
        Cell::from("Address"),
        Cell::from("Players"),
        Cell::from("Status"),
        Cell::from("Default"),
    ])
    .style(Style::default().fg(Color::Cyan).bold());

    let rows: Vec<Row> = app
        .servers
        .iter()
        .map(|s| {
            let default_marker = if s.is_default { "★" } else { "" };
            let (status_text, status_color) = match s.status {
                ServerStatus::Online => ("online", Color::Green),
                ServerStatus::Reconnecting => ("reconnecting", Color::Yellow),
                ServerStatus::Offline => ("offline", Color::Red),
                ServerStatus::Unknown => ("...", Color::DarkGray),
            };
            Row::new(vec![
                Cell::from(s.name.clone()),
                Cell::from(s.address.clone()),
                Cell::from(format!("{}/{}", s.players, s.max_players)),
                Cell::from(Span::styled(status_text, Style::default().fg(status_color))),
                Cell::from(default_marker),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Percentage(20),
            Constraint::Percentage(30),
            Constraint::Percentage(20),
            Constraint::Percentage(15),
            Constraint::Percentage(15),
        ],
    )
    .header(header)
    .block(
        Block::bordered()
            .title(" Servers ")
            .border_style(Style::default().fg(border_color)),
    )
    .row_highlight_style(Style::default().bg(Color::DarkGray).bold());

    let mut state = TableState::default();
    if !app.servers.is_empty() {
        state.select(Some(app.server_cursor));
    }
    f.render_stateful_widget(table, area, &mut state);
}

fn draw_players(f: &mut ratatui::Frame, area: Rect, app: &mut App) {
    let focused = app.focused == Panel::Players;
    let border_color = shared_tui::focused_border_color(focused);

    let header = Row::new(vec![
        Cell::from("Client"),
        Cell::from("Backend"),
        Cell::from("Server"),
        Cell::from("Connected"),
    ])
    .style(Style::default().fg(Color::Cyan).bold());

    let rows: Vec<Row> = app
        .players
        .iter()
        .map(|p| {
            let duration = shared_tui::format_duration(p.connected_secs);
            Row::new(vec![
                Cell::from(p.client_addr.to_string()),
                Cell::from(p.backend_addr.to_string()),
                Cell::from(p.backend_name.clone()),
                Cell::from(duration),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Percentage(30),
            Constraint::Percentage(30),
            Constraint::Percentage(20),
            Constraint::Percentage(20),
        ],
    )
    .header(header)
    .block(
        Block::bordered()
            .title(format!(" Players ({}) ", app.players.len()))
            .border_style(Style::default().fg(border_color)),
    )
    .row_highlight_style(Style::default().bg(Color::DarkGray).bold());

    let mut state = TableState::default();
    if !app.players.is_empty() {
        state.select(Some(app.player_cursor));
    }
    f.render_stateful_widget(table, area, &mut state);
}

fn draw_logs(f: &mut ratatui::Frame, area: Rect, app: &App) {
    shared_tui::draw_tracing_log_panel(
        f,
        area,
        "Logs",
        app.focused == Panel::Logs,
        &app.logs,
        app.log_level,
        true,
        app.log_scroll,
    );
}

fn draw_footer(f: &mut ratatui::Frame, area: Rect, app: &App) {
    if let Some(popup) = &app.transfer_popup {
        use super::app::PopupState;
        let keys = match popup.state {
            PopupState::Selecting => Line::from(vec![
                Span::styled(" ↑↓/jk", Style::default().fg(Color::Yellow)),
                Span::raw(" navigate │ "),
                Span::styled("Enter", Style::default().fg(Color::Yellow)),
                Span::raw(" select │ "),
                Span::styled("Esc", Style::default().fg(Color::Yellow)),
                Span::raw(" cancel"),
            ]),
            PopupState::Confirming => Line::from(vec![
                Span::styled(" Enter", Style::default().fg(Color::Yellow)),
                Span::raw(" confirm transfer │ "),
                Span::styled("Esc", Style::default().fg(Color::Yellow)),
                Span::raw(" back"),
            ]),
        };
        f.render_widget(Paragraph::new(keys), area);
    } else if app.kick_popup.is_some() {
        let keys = Line::from(vec![
            Span::styled(" Enter", Style::default().fg(Color::Yellow)),
            Span::raw(" confirm kick │ "),
            Span::styled("Esc", Style::default().fg(Color::Yellow)),
            Span::raw(" cancel"),
        ]);
        f.render_widget(Paragraph::new(keys), area);
    } else {
        let mut extra: Vec<Span> = Vec::new();
        extra.extend(shared_tui::keybind("Tab", "panel"));
        extra.extend(shared_tui::keybind("↑↓/jk", "navigate"));
        match app.focused {
            Panel::Servers => {
                extra.extend(shared_tui::keybind("Enter", "set default"));
            }
            Panel::Players => {
                extra.extend(shared_tui::keybind("Enter", "transfer"));
                extra.extend(shared_tui::keybind("d", "kick"));
            }
            Panel::Logs => {}
        }
        if app.steam_auth.is_some() {
            extra.extend(shared_tui::keybind("r", "restart steam"));
        }
        extra.extend(shared_tui::common_keybinds());
        shared_tui::draw_log_level_bar(f, area, app.log_level, extra);
    }
}

fn draw_transfer_popup(f: &mut ratatui::Frame, app: &mut App) {
    use super::app::PopupState;

    let popup = match &app.transfer_popup {
        Some(p) => p,
        None => return,
    };

    let area = f.area();

    match popup.state {
        PopupState::Selecting => draw_transfer_select(f, area, popup),
        PopupState::Confirming => draw_transfer_confirm(f, area, popup),
    }
}

fn draw_transfer_select(f: &mut ratatui::Frame, area: Rect, popup: &super::app::TransferPopup) {
    // Sizing: wide enough for server details, tall enough for all targets + header lines.
    let popup_width = 60u16.min(area.width.saturating_sub(4));
    // 2 border + 1 "from" line + 1 blank + targets + 1 padding
    let content_lines = popup.targets.len() as u16 + 3;
    let popup_height = (content_lines + 2).min(area.height.saturating_sub(4));
    let x = area.width.saturating_sub(popup_width) / 2;
    let y = area.height.saturating_sub(popup_height) / 2;
    let popup_area = Rect::new(x, y, popup_width, popup_height);

    f.render_widget(Clear, popup_area);

    let title = format!(" Transfer {} ", popup.player_display);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(" Currently on: ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            &popup.current_server,
            Style::default().fg(Color::Cyan).bold(),
        ),
    ]));
    lines.push(Line::raw(""));

    for (i, target) in popup.targets.iter().enumerate() {
        let is_selected = i == popup.cursor;
        let available = target.is_available();

        let (status_text, status_color) = match target.status {
            ServerStatus::Online => ("●", Color::Green),
            ServerStatus::Reconnecting => ("●", Color::Yellow),
            ServerStatus::Offline => ("●", Color::Red),
            ServerStatus::Unknown => ("○", Color::DarkGray),
        };

        let players_str = format!("{}/{}", target.players, target.max_players);
        let full = target.players >= target.max_players as usize;

        let (name_style, detail_style, cursor_sym) = if !available {
            // Greyed out for unavailable targets
            (
                Style::default().fg(Color::DarkGray),
                Style::default().fg(Color::DarkGray),
                if is_selected { "▸ " } else { "  " },
            )
        } else if is_selected {
            (
                Style::default().fg(Color::White).bold(),
                Style::default().fg(Color::Gray),
                "▸ ",
            )
        } else {
            (
                Style::default().fg(Color::White),
                Style::default().fg(Color::DarkGray),
                "  ",
            )
        };

        let unavail_tag = if !available {
            if full && target.status == ServerStatus::Online {
                Span::styled(" FULL", Style::default().fg(Color::Yellow))
            } else if target.status == ServerStatus::Offline {
                Span::styled(" DOWN", Style::default().fg(Color::Red))
            } else if target.status == ServerStatus::Reconnecting {
                Span::styled(" RECONNECTING", Style::default().fg(Color::Yellow))
            } else {
                Span::raw("")
            }
        } else {
            Span::raw("")
        };

        let bg = if is_selected && available {
            Style::default().bg(Color::DarkGray)
        } else {
            Style::default()
        };

        lines.push(Line::styled("", bg));
        // Overwrite the last empty line with actual spans.
        let last = lines.last_mut().unwrap();
        *last = Line::from(vec![
            Span::styled(cursor_sym, name_style),
            Span::styled(status_text, Style::default().fg(status_color)),
            Span::styled(" ", Style::default()),
            Span::styled(&target.name, name_style),
            Span::styled(format!("  {}", players_str), detail_style),
            unavail_tag,
        ]);
        if is_selected && available {
            *last = last.clone().style(bg);
        }
    }

    let block = Block::bordered()
        .title(title)
        .border_style(Style::default().fg(Color::Magenta));

    let paragraph = Paragraph::new(lines).block(block);
    f.render_widget(paragraph, popup_area);
}

fn draw_transfer_confirm(f: &mut ratatui::Frame, area: Rect, popup: &super::app::TransferPopup) {
    let target = &popup.targets[popup.cursor];
    let popup_width = 50u16.min(area.width.saturating_sub(4));
    let popup_height = 8u16.min(area.height.saturating_sub(4));
    let x = area.width.saturating_sub(popup_width) / 2;
    let y = area.height.saturating_sub(popup_height) / 2;
    let popup_area = Rect::new(x, y, popup_width, popup_height);

    f.render_widget(Clear, popup_area);

    let lines = vec![
        Line::raw(""),
        Line::from(vec![
            Span::styled("  Transfer ", Style::default().fg(Color::White)),
            Span::styled(
                &popup.player_display,
                Style::default().fg(Color::Cyan).bold(),
            ),
        ]),
        Line::from(vec![
            Span::styled("  from ", Style::default().fg(Color::White)),
            Span::styled(
                &popup.current_server,
                Style::default().fg(Color::Yellow).bold(),
            ),
            Span::styled(" → ", Style::default().fg(Color::DarkGray)),
            Span::styled(&target.name, Style::default().fg(Color::Green).bold()),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::styled("  Enter", Style::default().fg(Color::Yellow).bold()),
            Span::raw(" confirm  "),
            Span::styled("Esc", Style::default().fg(Color::Yellow).bold()),
            Span::raw(" back"),
        ]),
    ];

    let block = Block::bordered()
        .title(" Confirm Transfer ")
        .border_style(Style::default().fg(Color::Yellow));

    let paragraph = Paragraph::new(lines).block(block);
    f.render_widget(paragraph, popup_area);
}

fn draw_kick_popup(f: &mut ratatui::Frame, app: &App) {
    let popup = match &app.kick_popup {
        Some(p) => p,
        None => return,
    };

    let area = f.area();
    let popup_width = 50u16.min(area.width.saturating_sub(4));
    let popup_height = 8u16.min(area.height.saturating_sub(4));
    let x = area.width.saturating_sub(popup_width) / 2;
    let y = area.height.saturating_sub(popup_height) / 2;
    let popup_area = Rect::new(x, y, popup_width, popup_height);

    f.render_widget(Clear, popup_area);

    let lines = vec![
        Line::raw(""),
        Line::from(vec![
            Span::styled("  Kick ", Style::default().fg(Color::White)),
            Span::styled(
                &popup.player_display,
                Style::default().fg(Color::Cyan).bold(),
            ),
        ]),
        Line::from(vec![
            Span::styled("  on ", Style::default().fg(Color::White)),
            Span::styled(
                &popup.current_server,
                Style::default().fg(Color::Yellow).bold(),
            ),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::styled("  Enter", Style::default().fg(Color::Red).bold()),
            Span::raw(" confirm  "),
            Span::styled("Esc", Style::default().fg(Color::Yellow).bold()),
            Span::raw(" cancel"),
        ]),
    ];

    let block = Block::bordered()
        .title(" Confirm Kick ")
        .border_style(Style::default().fg(Color::Red));

    let paragraph = Paragraph::new(lines).block(block);
    f.render_widget(paragraph, popup_area);
}
