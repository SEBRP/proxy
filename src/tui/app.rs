use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use tokio::net::UdpSocket;
use tracing::Level;

use crate::config::Config;
use crate::protocol::build_channel_disconnect;
use crate::proxy_state::ProxyState;
use crate::session::{SessionSnapshot, SessionStore};
use crate::steam_auth::{SteamAuthHandle, SteamAuthStatus};
use crate::transfer::TransferEngine;

use multi_server_common::log_buffer::{LogBuffer, LogEntry};

const MAX_LOG_LINES: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Servers,
    Players,
    Mappings,
    Logs,
}

impl Panel {
    pub fn next(self) -> Self {
        match self {
            Panel::Servers => Panel::Players,
            Panel::Players => Panel::Mappings,
            Panel::Mappings => Panel::Logs,
            Panel::Logs => Panel::Servers,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Panel::Servers => Panel::Logs,
            Panel::Players => Panel::Servers,
            Panel::Mappings => Panel::Players,
            Panel::Logs => Panel::Mappings,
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
pub struct TransferTarget {
    pub name: String,
    pub address: String,
    pub players: usize,
    pub max_players: u32,
}

impl TransferTarget {
    /// A target is selectable when the server has room.
    pub fn is_available(&self) -> bool {
        self.players < self.max_players as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupState {
    /// Choosing which server to transfer to.
    Selecting,
    /// Asking "are you sure?" before executing.
    Confirming,
}

#[derive(Debug, Clone)]
pub struct TransferPopup {
    pub player_addr: SocketAddr,
    pub player_display: String,
    pub current_server: String,
    pub targets: Vec<TransferTarget>,
    pub cursor: usize,
    pub state: PopupState,
}

#[derive(Debug, Clone)]
pub struct KickPopup {
    pub player_addr: SocketAddr,
    pub player_display: String,
    pub current_server: String,
}

/// A row in the IP→SteamID mappings panel.
#[derive(Debug, Clone)]
pub struct MappingRow {
    pub ip: String,
    pub steam_id_64: u64,
    pub age: Duration,
    pub kind: MappingKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingKind {
    /// Active session — stays as long as the player is connected.
    Session,
    /// Triage entry — short-lived (10s TTL).
    Triage,
}

/// TUI application state — refreshed every tick from live data
pub struct App {
    pub config: Arc<ArcSwap<Config>>,
    pub sessions: SessionStore,
    pub log_buffer: LogBuffer,
    pub transfer_engine: Option<TransferEngine>,
    pub state: Arc<ProxyState>,
    pub steam_auth: Option<SteamAuthHandle>,
    pub listener: Option<Arc<UdpSocket>>,
    pub focused: Panel,
    pub server_cursor: usize,
    pub player_cursor: usize,
    pub mapping_cursor: usize,
    pub log_scroll: usize,
    pub auto_scroll: bool,
    pub log_level: Level,
    pub servers: Vec<ServerRow>,
    pub players: Vec<SessionSnapshot>,
    pub mappings: Vec<MappingRow>,
    pub logs: VecDeque<LogEntry>,
    pub transfer_popup: Option<TransferPopup>,
    pub kick_popup: Option<KickPopup>,
    pub steam_auth_status: SteamAuthStatus,
    pub should_quit: bool,
}

impl App {
    pub fn new(
        config: Arc<ArcSwap<Config>>,
        sessions: SessionStore,
        log_buffer: LogBuffer,
        state: Arc<ProxyState>,
    ) -> Self {
        Self {
            config,
            sessions,
            log_buffer,
            transfer_engine: None,
            state,
            steam_auth: None,
            listener: None,
            focused: Panel::Servers,
            server_cursor: 0,
            player_cursor: 0,
            mapping_cursor: 0,
            log_scroll: 0,
            auto_scroll: true,
            log_level: Level::INFO,
            servers: Vec::new(),
            players: Vec::new(),
            mappings: Vec::new(),
            logs: VecDeque::with_capacity(MAX_LOG_LINES),
            transfer_popup: None,
            kick_popup: None,
            steam_auth_status: SteamAuthStatus::Stopped,
            should_quit: false,
        }
    }

    pub fn set_transfer_engine(&mut self, engine: TransferEngine) {
        self.transfer_engine = Some(engine);
    }

    pub fn set_steam_auth(&mut self, handle: SteamAuthHandle) {
        self.steam_auth = Some(handle);
    }

    pub fn set_listener(&mut self, listener: Arc<UdpSocket>) {
        self.listener = Some(listener);
    }

    pub fn tick(&mut self) {
        self.log_buffer.drain_into(&mut self.logs, MAX_LOG_LINES);

        // Refresh Steam auth status.
        if let Some(ref sa) = self.steam_auth {
            self.steam_auth_status = sa.status();
        }

        let counts = self.sessions.server_counts();
        let default_id = self.state.default_server_id();
        self.servers = self
            .state
            .all_servers()
            .into_iter()
            .map(|s| {
                let player_count = counts
                    .iter()
                    .find(|(name, _)| name == &s.server_id)
                    .map(|(_, c)| *c)
                    .unwrap_or(0);
                ServerRow {
                    name: s.server_id.clone(),
                    address: s.address.to_string(),
                    players: player_count,
                    max_players: s.effective_max() as u32,
                    is_default: s.server_id == **default_id,
                }
            })
            .collect();

        self.players = self.sessions.snapshot();
        self.players
            .sort_by(|a, b| a.backend_name.cmp(&b.backend_name));

        // Build IP→SteamID mappings from active sessions + triage map.
        self.mappings.clear();
        // Active sessions with known SteamIDs.
        for p in &self.players {
            if p.steam_id_64 != 0 {
                self.mappings.push(MappingRow {
                    ip: p.client_addr.ip().to_string(),
                    steam_id_64: p.steam_id_64,
                    age: Duration::from_secs(p.connected_secs),
                    kind: MappingKind::Session,
                });
            }
        }
        // Triage entries (short-lived).
        if let Some(routing) = self.sessions.routing() {
            let session_ips: std::collections::HashSet<IpAddr> = self
                .mappings
                .iter()
                .filter(|m| m.kind == MappingKind::Session)
                .map(|m| m.ip.parse::<IpAddr>().unwrap())
                .collect();
            for (ip, steam_id, age) in routing.triage_snapshot() {
                // Skip triage entries that already have an active session row.
                if !session_ips.contains(&ip) {
                    self.mappings.push(MappingRow {
                        ip: ip.to_string(),
                        steam_id_64: steam_id,
                        age,
                        kind: MappingKind::Triage,
                    });
                }
            }
        }
        self.mappings.sort_by(|a, b| a.ip.cmp(&b.ip));

        // Clamp cursors
        if !self.servers.is_empty() {
            self.server_cursor = self.server_cursor.min(self.servers.len() - 1);
        }
        if !self.players.is_empty() {
            self.player_cursor = self.player_cursor.min(self.players.len() - 1);
        }
        if !self.mappings.is_empty() {
            self.mapping_cursor = self.mapping_cursor.min(self.mappings.len() - 1);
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
            Panel::Mappings => {
                self.mapping_cursor = self.mapping_cursor.saturating_sub(1);
            }
            Panel::Logs => {
                self.log_scroll = self.log_scroll.saturating_sub(1);
                self.auto_scroll = false;
            }
        }
    }

    pub fn cursor_down(&mut self) {
        match self.focused {
            Panel::Servers => {
                if !self.servers.is_empty() {
                    self.server_cursor = (self.server_cursor + 1).min(self.servers.len() - 1);
                }
            }
            Panel::Players => {
                if !self.players.is_empty() {
                    self.player_cursor = (self.player_cursor + 1).min(self.players.len() - 1);
                }
            }
            Panel::Mappings => {
                if !self.mappings.is_empty() {
                    self.mapping_cursor = (self.mapping_cursor + 1).min(self.mappings.len() - 1);
                }
            }
            Panel::Logs => {
                self.log_scroll = self.log_scroll.saturating_add(1);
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
            let counts = self.sessions.server_counts();
            let targets: Vec<TransferTarget> = self
                .state
                .all_servers()
                .into_iter()
                .filter(|s| s.server_id != player.backend_name)
                .map(|s| {
                    let player_count = counts
                        .iter()
                        .find(|(name, _)| name == &s.server_id)
                        .map(|(_, c)| *c)
                        .unwrap_or(0);
                    TransferTarget {
                        name: s.server_id.clone(),
                        address: s.address.to_string(),
                        players: player_count,
                        max_players: s.effective_max() as u32,
                    }
                })
                .collect();

            if targets.is_empty() {
                return; // only one server configured, nothing to transfer to
            }

            // Pre-select the first available target (skip unavailable ones).
            let initial_cursor = targets.iter().position(|t| t.is_available()).unwrap_or(0);

            self.transfer_popup = Some(TransferPopup {
                player_addr: player.client_addr,
                player_display: player.client_addr.to_string(),
                current_server: player.backend_name.clone(),
                targets,
                cursor: initial_cursor,
                state: PopupState::Selecting,
            });
        }
    }

    pub fn close_transfer_popup(&mut self) {
        self.transfer_popup = None;
    }

    /// Move cursor to the next available target, wrapping around.
    pub fn popup_cursor_down(&mut self) {
        if let Some(popup) = &mut self.transfer_popup {
            if popup.state != PopupState::Selecting || popup.targets.is_empty() {
                return;
            }
            let len = popup.targets.len();
            // Search forward for the next available target.
            for offset in 1..=len {
                let idx = (popup.cursor + offset) % len;
                if popup.targets[idx].is_available() {
                    popup.cursor = idx;
                    return;
                }
            }
        }
    }

    /// Move cursor to the previous available target, wrapping around.
    pub fn popup_cursor_up(&mut self) {
        if let Some(popup) = &mut self.transfer_popup {
            if popup.state != PopupState::Selecting || popup.targets.is_empty() {
                return;
            }
            let len = popup.targets.len();
            for offset in 1..=len {
                let idx = (popup.cursor + len - offset) % len;
                if popup.targets[idx].is_available() {
                    popup.cursor = idx;
                    return;
                }
            }
        }
    }

    /// Enter pressed — either advance to confirmation or execute.
    pub fn popup_enter(&mut self) {
        let do_transfer = match &mut self.transfer_popup {
            Some(popup) => match popup.state {
                PopupState::Selecting => {
                    if popup
                        .targets
                        .get(popup.cursor)
                        .map_or(false, |t| t.is_available())
                    {
                        popup.state = PopupState::Confirming;
                    }
                    None
                }
                PopupState::Confirming => {
                    let target = popup.targets[popup.cursor].name.clone();
                    let addr = popup.player_addr;
                    Some((addr, target))
                }
            },
            None => None,
        };
        if let Some((addr, target)) = do_transfer {
            self.execute_transfer(addr, &target);
            self.transfer_popup = None;
        }
    }

    /// Go back from confirmation to selection.
    pub fn popup_back(&mut self) {
        if let Some(popup) = &mut self.transfer_popup {
            match popup.state {
                PopupState::Confirming => popup.state = PopupState::Selecting,
                PopupState::Selecting => self.transfer_popup = None,
            }
        }
    }

    pub fn open_kick_popup(&mut self) {
        if let Some(player) = self.selected_player().cloned() {
            self.kick_popup = Some(KickPopup {
                player_addr: player.client_addr,
                player_display: player.client_addr.to_string(),
                current_server: player.backend_name.clone(),
            });
        }
    }

    pub fn close_kick_popup(&mut self) {
        self.kick_popup = None;
    }

    pub fn confirm_kick(&mut self) {
        let popup = match self.kick_popup.take() {
            Some(p) => p,
            None => return,
        };
        let addr = popup.player_addr;

        // Abort the relay first so no more backend packets reach the
        // client — the sequence numbers we read after removal are final.
        self.sessions.abort_relay(&addr);
        let session = match self.sessions.remove(&addr) {
            Some(s) => s,
            None => return,
        };

        let out_seq = session
            .channel.last_backend_seq
            .load(std::sync::atomic::Ordering::Relaxed)
            .wrapping_add(1);
        let in_ack = session
            .channel.last_client_seq
            .load(std::sync::atomic::Ordering::Relaxed);
        let chal = session
            .channel.channel_challenge
            .load(std::sync::atomic::Ordering::Relaxed);
        let client_pkt = build_channel_disconnect(out_seq, in_ack, "Kicked by operator", chal);
        let backend_pkt = build_channel_disconnect(out_seq, 0, "Kicked by operator", chal);
        let backend_socket = session.backend_socket.clone();
        let backend_addr = session.backend_addr;
        drop(session);

        if let Some(ref listener) = self.listener {
            let listener = listener.clone();
            tokio::spawn(async move {
                // Send disconnect to client 3× for UDP reliability.
                for _ in 0..3 {
                    let _ = listener.send_to(&client_pkt, addr).await;
                }
                let _ = backend_socket.send_to(&backend_pkt, backend_addr).await;
            });
        }

        metrics::counter!("disconnects_total", "reason" => "kick").increment(1);
        tracing::info!("Kicked client {} (operator)", addr);
    }

    fn execute_transfer(&mut self, player_addr: SocketAddr, target_server: &str) {
        if let Some(engine) = &self.transfer_engine {
            let engine = engine.clone();
            let target = target_server.to_string();
            tokio::spawn(async move {
                match engine.execute_transfer(player_addr, &target).await {
                    Ok(()) => {
                        tracing::info!("Transfer {} → {} retry sent (awaiting reconnect)", player_addr, target);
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

    /// Restart the Steam auth subsystem (re-reads config).
    /// Only triggers when current status is Online or Error to prevent
    /// duplicate restarts from rapid key presses.
    pub fn restart_steam_auth(&self) {
        if let Some(ref sa) = self.steam_auth {
            let status = sa.status();
            if status != SteamAuthStatus::Online && status != SteamAuthStatus::Error {
                tracing::debug!("Steam restart ignored — already {}", status);
                return;
            }
            if let Some(ref listener) = self.listener {
                crate::steam_auth::restart_steam_auth(sa, self.config.clone(), listener.clone());
                tracing::info!("Steam auth restart requested");
            }
        }
    }
}
