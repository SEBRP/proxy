use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;

use arc_swap::ArcSwap;
use tracing::Level;

use crate::config::Config;
use multi_server_common::log_buffer::{LogBuffer, LogEntry};
use crate::session::{SessionSnapshot, SessionStore};
use crate::transfer::TransferEngine;

const MAX_LOG_LINES: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Servers,
    Players,
    Logs,
}

impl Panel {
    pub fn next(self) -> Self {
        match self {
            Panel::Servers => Panel::Players,
            Panel::Players => Panel::Logs,
            Panel::Logs => Panel::Servers,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Panel::Servers => Panel::Logs,
            Panel::Players => Panel::Servers,
            Panel::Logs => Panel::Players,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ServerRow {
    pub name: String,
    pub address: String,
    pub players: usize,
    pub max_players: u32,
    pub is_default: bool,
}

#[derive(Debug, Clone)]
pub struct TransferPopup {
    pub player_addr: SocketAddr,
    pub player_display: String,
    pub targets: Vec<String>,
    pub cursor: usize,
}

/// TUI application state — refreshed every tick from live data
pub struct App {
    pub config: Arc<ArcSwap<Config>>,
    pub sessions: SessionStore,
    pub log_buffer: LogBuffer,
    pub transfer_engine: Option<TransferEngine>,
    pub focused: Panel,
    pub server_cursor: usize,
    pub player_cursor: usize,
    pub log_scroll: usize,
    pub log_level: Level,
    pub servers: Vec<ServerRow>,
    pub players: Vec<SessionSnapshot>,
    pub logs: VecDeque<LogEntry>,
    pub transfer_popup: Option<TransferPopup>,
    pub should_quit: bool,
}

impl App {
    pub fn new(config: Arc<ArcSwap<Config>>, sessions: SessionStore, log_buffer: LogBuffer) -> Self {
        Self {
            config,
            sessions,
            log_buffer,
            transfer_engine: None,
            focused: Panel::Servers,
            server_cursor: 0,
            player_cursor: 0,
            log_scroll: 0,
            log_level: Level::INFO,
            servers: Vec::new(),
            players: Vec::new(),
            logs: VecDeque::with_capacity(MAX_LOG_LINES),
            transfer_popup: None,
            should_quit: false,
        }
    }

    pub fn set_transfer_engine(&mut self, engine: TransferEngine) {
        self.transfer_engine = Some(engine);
    }

    pub fn tick(&mut self) {
        self.log_buffer.drain_into(&mut self.logs, MAX_LOG_LINES);

        let cfg = self.config.load();
        let counts = self.sessions.server_counts();
        self.servers = cfg
            .servers
            .iter()
            .map(|sc| {
                let player_count = counts
                    .iter()
                    .find(|(name, _)| name == &sc.name)
                    .map(|(_, c)| *c)
                    .unwrap_or(0);
                ServerRow {
                    name: sc.name.clone(),
                    address: sc.address.clone(),
                    players: player_count,
                    max_players: sc.max_players,
                    is_default: sc.default,
                }
            })
            .collect();

        self.players = self.sessions.snapshot();
        self.players
            .sort_by(|a, b| a.backend_name.cmp(&b.backend_name));

        // Clamp cursors
        if !self.servers.is_empty() {
            self.server_cursor = self.server_cursor.min(self.servers.len() - 1);
        }
        if !self.players.is_empty() {
            self.player_cursor = self.player_cursor.min(self.players.len() - 1);
        }
    }

    pub fn cursor_up(&mut self) {
        match self.focused {
            Panel::Servers => {
                self.server_cursor = self.server_cursor.saturating_sub(1);
            }
            Panel::Players => {
                self.player_cursor = self.player_cursor.saturating_sub(1);
            }
            Panel::Logs => {
                self.log_scroll = self.log_scroll.saturating_sub(1);
            }
        }
    }

    pub fn cursor_down(&mut self) {
        match self.focused {
            Panel::Servers => {
                if !self.servers.is_empty() {
                    self.server_cursor =
                        (self.server_cursor + 1).min(self.servers.len() - 1);
                }
            }
            Panel::Players => {
                if !self.players.is_empty() {
                    self.player_cursor =
                        (self.player_cursor + 1).min(self.players.len() - 1);
                }
            }
            Panel::Logs => {
                if !self.logs.is_empty() {
                    self.log_scroll =
                        (self.log_scroll + 1).min(self.logs.len().saturating_sub(1));
                }
            }
        }
    }

    pub fn focus_next(&mut self) {
        self.focused = self.focused.next();
    }

    pub fn focus_prev(&mut self) {
        self.focused = self.focused.prev();
    }

    pub fn selected_player(&self) -> Option<&SessionSnapshot> {
        self.players.get(self.player_cursor)
    }

    pub fn open_transfer_popup(&mut self) {
        if let Some(player) = self.selected_player().cloned() {
            let cfg = self.config.load();
            let targets: Vec<String> = cfg
                .servers
                .iter()
                .filter(|s| s.name != player.backend_name)
                .map(|s| s.name.clone())
                .collect();

            if targets.is_empty() {
                return; // only one server configured, nothing to transfer to
            }

            self.transfer_popup = Some(TransferPopup {
                player_addr: player.client_addr,
                player_display: player.client_addr.to_string(),
                targets,
                cursor: 0,
            });
        }
    }

    pub fn close_transfer_popup(&mut self) {
        self.transfer_popup = None;
    }

    pub fn confirm_transfer(&mut self) {
        if let Some(popup) = &self.transfer_popup {
            let target_name = popup.targets[popup.cursor].clone();
            let player_addr = popup.player_addr;
            self.execute_transfer(player_addr, &target_name);
        }
        self.transfer_popup = None;
    }

    /// Set the selected server as the default (in-memory via ArcSwap).
    pub fn set_default_server(&mut self) {
        if self.servers.is_empty() {
            return;
        }
        let selected_name = self.servers[self.server_cursor].name.clone();

        let old = self.config.load();
        let mut new_cfg: Config = (**old).clone();
        for s in &mut new_cfg.servers {
            s.default = s.name == selected_name;
        }
        self.config.store(Arc::new(new_cfg));

        tracing::info!("Default server changed to '{}'", selected_name);
    }

    fn execute_transfer(&mut self, player_addr: SocketAddr, target_server: &str) {
        if let Some(engine) = &self.transfer_engine {
            let engine = engine.clone();
            let target = target_server.to_string();
            tokio::spawn(async move {
                match engine.execute_transfer(player_addr, &target).await {
                    Ok(()) => {
                        tracing::info!("Transfer {} → {} completed", player_addr, target);
                    }
                    Err(e) => {
                        tracing::error!("Transfer {} → {} failed: {}", player_addr, target, e);
                    }
                }
            });
        } else {
            tracing::error!(
                "Transfer requested but no transfer engine configured: {} → {}",
                player_addr,
                target_server,
            );
        }
    }
}
