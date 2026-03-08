use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table, TableState,
};
use tracing::Level;

use multi_server_shared::tui as shared_tui;

use super::app::{App, Panel};

const TICK_RATE_MS: u64 = 250;

pub async fn run_tui(mut app: App) -> Result<()> {
    let mut terminal = ratatui::init();
    let tick_rate = Duration::from_millis(TICK_RATE_MS);

    loop {
        app.tick();
        terminal.draw(|f| draw_ui(f, &mut app))?;

        if event::poll(tick_rate)? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                // Transfer popup keys
                if app.transfer_popup.is_some() {
                    match key.code {
                        KeyCode::Esc => app.close_transfer_popup(),
                        KeyCode::Up | KeyCode::Char('k') => {
                            if let Some(popup) = &mut app.transfer_popup {
                                popup.cursor = popup.cursor.saturating_sub(1);
                            }
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if let Some(popup) = &mut app.transfer_popup {
                                if !popup.targets.is_empty() {
                                    popup.cursor =
                                        (popup.cursor + 1).min(popup.targets.len() - 1);
                                }
                            }
                        }
                        KeyCode::Enter => app.confirm_transfer(),
                        _ => {}
                    }
                    continue;
                }

                match key.code {
                    KeyCode::Char('c')
                        if key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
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

                    _ => {}
                }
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
            Constraint::Length(3),  // header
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
}

fn draw_header(f: &mut ratatui::Frame, area: Rect, app: &App) {
    let active = app.sessions.active_count();
    let total = app.sessions.total_created();
    let title = format!(
        " sv-proxy │ Players: {} │ Total sessions: {} ",
        active, total
    );
    let block = Block::bordered()
        .title(title)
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
        Cell::from("Default"),
    ])
    .style(Style::default().fg(Color::Cyan).bold());

    let rows: Vec<Row> = app
        .servers
        .iter()
        .map(|s| {
            let default_marker = if s.is_default { "★" } else { "" };
            Row::new(vec![
                Cell::from(s.name.clone()),
                Cell::from(s.address.clone()),
                Cell::from(format!("{}/{}", s.players, s.max_players)),
                Cell::from(default_marker),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Percentage(25),
            Constraint::Percentage(35),
            Constraint::Percentage(25),
            Constraint::Percentage(15),
        ],
    )
    .header(header)
    .block(
        Block::bordered()
            .title(" Servers ")
            .border_style(Style::default().fg(border_color)),
    )
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .bold(),
    );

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
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .bold(),
    );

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
    if app.transfer_popup.is_some() {
        let keys = Line::from(vec![
            Span::styled(" ↑↓/jk", Style::default().fg(Color::Yellow)),
            Span::raw(" select server │ "),
            Span::styled("Enter", Style::default().fg(Color::Yellow)),
            Span::raw(" confirm │ "),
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
            }
            Panel::Logs => {}
        }
        extra.extend(shared_tui::common_keybinds());
        shared_tui::draw_log_level_bar(f, area, app.log_level, extra);
    }
}

fn draw_transfer_popup(f: &mut ratatui::Frame, app: &mut App) {
    let popup = match &app.transfer_popup {
        Some(p) => p,
        None => return,
    };

    let area = f.area();
    let popup_width = 44u16;
    let popup_height = (popup.targets.len() as u16 + 4).min(area.height.saturating_sub(4));
    let x = area.width.saturating_sub(popup_width) / 2;
    let y = area.height.saturating_sub(popup_height) / 2;
    let popup_area = Rect::new(x, y, popup_width.min(area.width), popup_height);

    f.render_widget(Clear, popup_area);

    let title = format!(" Transfer {} ", popup.player_display);
    let items: Vec<ListItem> = popup
        .targets
        .iter()
        .map(|name| ListItem::new(format!("  {}", name)))
        .collect();

    let list = List::new(items)
        .block(
            Block::bordered()
                .title(title)
                .border_style(Style::default().fg(Color::Magenta)),
        )
        .highlight_style(
            Style::default()
                .fg(Color::Black)
                .bg(Color::Magenta)
                .bold(),
        )
        .highlight_symbol("▸ ");

    let mut state = ListState::default();
    state.select(Some(popup.cursor));
    f.render_stateful_widget(list, popup_area, &mut state);
}

