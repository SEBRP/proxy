use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use arc_swap::ArcSwap;
use dashmap::DashMap;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use crate::routing::RoutingState;

use super::session::Session;
use super::session_phase::SessionPhase;
use super::session_snapshot::{ConnectedClientSnapshot, SessionSnapshot};
use super::transfer_intent::TransferIntentStore;

pub(crate) type SessionId = SocketAddr;

#[derive(Debug, Clone)]
pub struct SessionStore {
    inner: Arc<DashMap<SessionId, Session>>,
    /// Transfer intents: client IP → target backend for reconnecting clients.
    transfer_intents: TransferIntentStore,
    /// Optional routing state — if set, `remove()` marks the known-player
    /// entry as disconnected (starts TTL countdown).
    /// Shared across all clones via ArcSwap so it can be set after cloning.
    routing: Arc<ArcSwap<Option<RoutingState>>>,
    /// Optional sender for disconnect reports.  When set, `remove()` and
    /// `expire_inactive()` send the SteamID64 of every removed session so
    /// the daemon client can report disconnects.
    /// Shared across all clones via ArcSwap so it can be set after cloning.
    disconnect_tx: Arc<ArcSwap<Option<Arc<mpsc::UnboundedSender<u64>>>>>,
}

impl SessionStore {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(DashMap::new()),
            transfer_intents: TransferIntentStore::new(),
            routing: Arc::new(ArcSwap::new(Arc::new(None))),
            disconnect_tx: Arc::new(ArcSwap::new(Arc::new(None))),
        }
    }

    /// Attach routing state so `remove()` can mark known-player entries as disconnected.
    /// Visible to all clones immediately.
    pub fn set_routing(&self, routing: RoutingState) {
        self.routing.store(Arc::new(Some(routing)));
    }

    /// Access the routing state (if attached) for TUI display.
    pub fn routing(&self) -> Option<RoutingState> {
        let guard = self.routing.load();
        (**guard).clone()
    }

    /// Attach a disconnect report sender.  When a session is removed,
    /// its SteamID64 (if non-zero) is sent through this channel.
    /// Visible to all clones immediately.
    pub fn set_disconnect_tx(&self, tx: mpsc::UnboundedSender<u64>) {
        self.disconnect_tx.store(Arc::new(Some(Arc::new(tx))));
    }

    pub fn insert(&self, session: Session) -> bool {
        use dashmap::mapref::entry::Entry;
        let client_addr = session.client_addr;
        match self.inner.entry(client_addr) {
            Entry::Vacant(e) => {
                metrics::gauge!("session_phase_total", "phase" => "handshaking").increment(1.0);
                e.insert(session);
                self.update_gauges();
                true
            }
            Entry::Occupied(_) => false,
        }
    }

    pub fn touch(&self, client_addr: &SocketAddr) {
        if let Some(mut session) = self.inner.get_mut(client_addr) {
            session.last_activity = Instant::now();
        }
    }

    pub fn get_backend_socket(&self, client_addr: &SocketAddr) -> Option<Arc<UdpSocket>> {
        self.inner
            .get(client_addr)
            .map(|s| s.backend_socket.clone())
    }

    pub fn get_backend_addr(&self, client_addr: &SocketAddr) -> Option<SocketAddr> {
        self.inner.get(client_addr).map(|s| s.backend_addr)
    }

    pub fn get_session(
        &self,
        client_addr: &SocketAddr,
    ) -> Option<dashmap::mapref::one::Ref<'_, SessionId, Session>> {
        self.inner.get(client_addr)
    }

    pub fn abort_relay(&self, client_addr: &SocketAddr) {
        if let Some(session) = self.inner.get(client_addr) {
            session.relay_task.abort();
        }
    }

    pub fn set_pending_retry(&self, client_addr: &SocketAddr, pending: bool) {
        if let Some(session) = self.inner.get(client_addr) {
            session
                .channel
                .pending_retry
                .store(pending, Ordering::Release);
        }
    }

    pub fn is_pending_retry(&self, client_addr: &SocketAddr) -> bool {
        self.inner
            .get(client_addr)
            .map(|s| s.channel.pending_retry.load(Ordering::Acquire))
            .unwrap_or(false)
    }

    pub fn set_steam_id(&self, client_addr: &SocketAddr, steam_id: u64) {
        if let Some(session) = self.inner.get(client_addr) {
            session
                .channel
                .steam_id_64
                .store(steam_id, Ordering::Release);
        }
    }

    pub fn get_steam_id(&self, client_addr: &SocketAddr) -> u64 {
        self.inner
            .get(client_addr)
            .map(|s| s.channel.steam_id_64.load(Ordering::Acquire))
            .unwrap_or(0)
    }

    /// Store a transfer intent: when a client reconnects from this IP,
    /// route them to `target_server_name` instead of the default.
    pub fn set_transfer_intent(&self, client_ip: std::net::IpAddr, target_server_name: String) {
        self.transfer_intents.set(client_ip, target_server_name);
    }

    /// Consume a transfer intent for this IP.  Returns `(target, elapsed)` if
    /// one exists and hasn't exceeded `max_age`.
    pub fn take_transfer_intent(
        &self,
        client_ip: std::net::IpAddr,
        max_age: std::time::Duration,
    ) -> Option<(String, std::time::Duration)> {
        self.transfer_intents.take(client_ip, max_age)
    }

    /// Remove expired transfer intents.
    pub fn expire_transfer_intents(&self, max_age: std::time::Duration) {
        self.transfer_intents.expire(max_age);
    }

    /// Remove all transfer intents targeting a specific backend (e.g. when it goes offline).
    pub fn remove_transfer_intents_for(&self, server_name: &str) -> usize {
        self.transfer_intents.remove_by_target(server_name)
    }

    pub fn remove(&self, client_addr: &SocketAddr) -> Option<Session> {
        self.inner.remove(client_addr).map(|(_, s)| {
            let duration = Instant::now().duration_since(s.connected_at).as_secs_f64();
            metrics::histogram!("session_duration_seconds").record(duration);

            let phase_label = s.phase.lock().unwrap().label();
            metrics::gauge!("session_phase_total", "phase" => phase_label).decrement(1.0);
            self.update_gauges();
            // If this was the last session for this backend, zero out its gauge
            // so Prometheus doesn't retain the stale non-zero value.
            if !self.inner.iter().any(|e| e.value().backend_name == s.backend_name) {
                metrics::gauge!("sessions_active_per_server", "server" => s.backend_name.clone()).set(0.0);
            }
            // Start the known-player TTL countdown on disconnect.
            if let Some(ref routing) = **self.routing.load() {
                routing.mark_disconnected(&client_addr.ip());
            }
            // Report disconnect to daemon.
            self.report_disconnect(&s);
            s
        })
    }

    pub fn contains(&self, client_addr: &SocketAddr) -> bool {
        self.inner.contains_key(client_addr)
    }

    pub fn active_count(&self) -> usize {
        self.inner.len()
    }

    pub fn all_client_addrs(&self) -> Vec<SocketAddr> {
        self.inner.iter().map(|entry| *entry.key()).collect()
    }

    /// Find and remove sessions whose phase has expired or that have been idle
    /// longer than `timeout`.
    ///
    /// - Non-`Active` phases carry their own deadline via `SessionPhase::is_expired()`.
    /// - `Active` sessions are reaped when `last_activity` exceeds `timeout`.
    ///
    /// Returns the removed sessions so the caller can send disconnect packets.
    pub fn expire_inactive(&self, timeout: std::time::Duration) -> Vec<(SocketAddr, Session)> {
        let now = Instant::now();

        let mut to_remove = Vec::new();
        for entry in self.inner.iter() {
            let session = entry.value();
            let phase = session.phase.lock().unwrap();
            let should_reap = match *phase {
                SessionPhase::Active => {
                    let idle = now.duration_since(session.last_activity);
                    if idle >= timeout {
                        tracing::info!(
                            "Reaping idle session {} → {} (idle {:.1}s, timeout {:.1}s)",
                            entry.key(),
                            session.backend_name,
                            idle.as_secs_f64(),
                            timeout.as_secs_f64(),
                        );
                        true
                    } else {
                        false
                    }
                }
                ref p => {
                    if p.is_expired() {
                        tracing::info!(
                            "Reaping expired {} session {} → {}",
                            p.label(),
                            entry.key(),
                            session.backend_name,
                        );
                        true
                    } else {
                        false
                    }
                }
            };
            if should_reap {
                to_remove.push(*entry.key());
            }
        }

        let mut expired = Vec::with_capacity(to_remove.len());
        for addr in to_remove {
            if let Some(session) = self.remove(&addr) {
                expired.push((addr, session));
            }
        }
        expired
    }

    /// Find the client address for a given SteamID64.  Returns `None` if
    /// no active session matches.
    pub fn find_by_steam_id(&self, steam_id_64: u64) -> Option<SocketAddr> {
        self.inner
            .iter()
            .find(|entry| entry.value().channel.steam_id_64.load(Ordering::Acquire) == steam_id_64)
            .map(|entry| *entry.key())
    }

    pub fn sessions_for_backend(&self, backend: SocketAddr) -> Vec<SocketAddr> {
        self.inner
            .iter()
            .filter(|entry| entry.value().backend_addr == backend)
            .map(|entry| *entry.key())
            .collect()
    }

    pub fn snapshot(&self) -> Vec<SessionSnapshot> {
        let now = Instant::now();
        self.inner
            .iter()
            .map(|entry| {
                let s = entry.value();
                SessionSnapshot {
                    client_addr: s.client_addr,
                    backend_addr: s.backend_addr,
                    backend_name: s.backend_name.clone(),
                    connected_secs: now.duration_since(s.connected_at).as_secs(),
                    steam_id_64: s.channel.steam_id_64.load(Ordering::Acquire),
                }
            })
            .collect()
    }

    /// Snapshot of all sessions that have a known SteamID64 (i.e. completed handshake).
    /// Used to re-report connected clients to the daemon after a reconnect.
    pub fn connected_clients_snapshot(&self) -> Vec<ConnectedClientSnapshot> {
        self.inner
            .iter()
            .filter_map(|entry| {
                let s = entry.value();
                let steam_id = s.channel.steam_id_64.load(Ordering::Acquire);
                if steam_id == 0 {
                    return None;
                }
                Some(ConnectedClientSnapshot {
                    steam_id_64: steam_id,
                    client_ip: s.client_addr.ip().to_string(),
                    client_port: s.client_addr.port(),
                    backend_server_id: s.backend_name.clone(),
                })
            })
            .collect()
    }

    pub fn server_counts(&self) -> Vec<(String, usize)> {
        let mut result: Vec<_> = self.count_by_server().into_iter().collect();
        result.sort_by(|a, b| a.0.cmp(&b.0));
        result
    }

    /// Count sessions grouped by backend name.
    /// Shared implementation for `server_counts` and `update_gauges`.
    fn count_by_server(&self) -> std::collections::HashMap<String, usize> {
        let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for entry in self.inner.iter() {
            *counts
                .entry(entry.value().backend_name.clone())
                .or_default() += 1;
        }
        counts
    }

    /// Recalculate all session gauges from the authoritative DashMap.
    /// Called on every insert/remove so Prometheus never sees stale counts.
    fn update_gauges(&self) {
        metrics::gauge!("sessions_active").set(self.inner.len() as f64);
        for (server, count) in self.count_by_server() {
            metrics::gauge!("sessions_active_per_server", "server" => server).set(count as f64);
        }
    }

    /// Send a disconnect report for a removed session (if the SteamID is known).
    fn report_disconnect(&self, session: &Session) {
        if let Some(ref tx) = **self.disconnect_tx.load() {
            let steam_id = session.channel.steam_id_64.load(Ordering::Acquire);
            if steam_id != 0 {
                let _ = tx.send(steam_id);
            } else {
                tracing::warn!(
                    "Disconnect for {} → {} skipped: SteamID not yet identified (pre-handshake disconnect)",
                    session.client_addr,
                    session.backend_name,
                );
            }
        }
    }
}

impl Default for SessionStore {
    fn default() -> Self {
        Self::new()
    }
}
