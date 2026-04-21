// The old `app` module is replaced by individual files.
// We keep the name `app` as a re-export module for `render.rs` backward compat.
mod kick_popup;
mod mapping_row;
mod panel;
mod render;
mod server_row;
mod transfer_popup;
mod tui_app;

use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use tracing::Level;

use panel::Panel;

pub use mapping_row::MappingKind;
pub use transfer_popup::{PopupState, TransferPopup};
pub use tui_app::App;

use crate::constants::TUI_TICK_RATE_MS;

pub async fn run_tui(mut app: App) -> Result<()> {
    let mut terminal = ratatui::init();
    let tick_rate = Duration::from_millis(TUI_TICK_RATE_MS);
    let mut reader = EventStream::new();

    loop {
        app.tick();
        terminal.draw(|f| render::draw_ui(f, &mut app))?;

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
                    Panel::Servers => {}
                    Panel::Players => app.open_transfer_popup(),
                    Panel::Mappings => {}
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
