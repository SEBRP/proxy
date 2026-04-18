pub mod transfer_intent;

pub use transfer_intent::TransferIntentStore;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use arc_swap::ArcSwap;
use dashmap::DashMap;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::routing::RoutingState;

// ── Session lifecycle state machine ──────────────────────────────────────────

/// The lifecycle phase of a player session.
///
/// Each phase that has a natural deadline carries it inline, eliminating the
/// need for scattered `AtomicBool` flags and `channel_challenge == 0` sentinels.
/// Transitions are:
///
/// ```text
/// Handshaking → Connecting → Active
///                          ↘ PendingRedirect → Transferring
/// ```
///
/// The reaper uses `is_expired()` for non-Active phases, and `last_activity`
/// for `Active` — no special-casing needed.
#[derive(Debug, Clone)]
pub enum SessionPhase {
    /// A2S_GETCHALLENGE received, waiting for C2S_CONNECT.
    Handshaking { deadline: Instant },
    /// C2S_CONNECT received and forwarded, SteamID extracted.
    /// Waiting for first channel packet (challenge capture).
    Connecting { steam_id_64: u64, deadline: Instant },
    /// Routing mismatch detected — redirect retry will be sent once
    /// the channel challenge is captured.
    PendingRedirect { steam_id_64: u64, target: String, deadline: Instant },
    /// Fully connected and playing.
    Active,
    /// Retry packet sent; waiting for client to disconnect and reconnect
    /// to the new backend.
    Transferring { target: String, deadline: Instant },
}

impl SessionPhase {
    /// Returns `true` if this phase has a deadline and it has passed.
    /// `Active` sessions never expire via this method — use `last_activity`.
    pub fn is_expired(&self) -> bool {
        match self {
            Self::Active => false,
            Self::Handshaking { deadline }
            | Self::Connecting { deadline, .. }
            | Self::PendingRedirect { deadline, .. }
            | Self::Transferring { deadline, .. } => Instant::now() >= *deadline,
        }
    }

    /// Short string label used in metrics (`session_phase_total{phase}`).
    pub fn label(&self) -> &'static str {
        match self {
            Self::Handshaking { .. }     => "handshaking",
            Self::Connecting { .. }      => "connecting",
            Self::PendingRedirect { .. } => "pending_redirect",
            Self::Active                 => "active",
            Self::Transferring { .. }    => "transferring",
        }
    }
}

/// Default handshake deadline — if we don't see C2S_CONNECT within 30 s
/// the session is reaped.
pub const HANDSHAKE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);
/// Default connecting deadline — challenge must be captured within 10 s of
/// C2S_CONNECT, after which the session is zombie.
pub const CONNECT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
/// Default transfer deadline — client must reconnect within this window.
/// Matches `transfer_intent_ttl` in config (default 30 s).
pub const TRANSFER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) type SessionId = SocketAddr;

/// Low-level atomic state for a single player connection.
///
/// Shared between the `Session`, the backend relay task, and the proxy
/// packet handler via `Arc` clones.  Lifecycle decisions (redirect, transfer,
/// connect-reported) now live in `Session::phase`; only the numeric channel
/// bookkeeping remains here.
#[derive(Clone)]
pub struct ChannelState {
    pub last_backend_seq: Arc<AtomicU32>,
    pub last_client_seq: Arc<AtomicU32>,
    /// The netchannel challenge the client expects.  Captured from the
    /// first relayed channel packet with the CHALLENGE flag set.
    /// Zero means "not yet captured".
    pub channel_challenge: Arc<AtomicU32>,
    /// Set after injecting the `retry` packet into the client stream.
    /// While true, the proxy applies a +1/-1 seq/ack fixup to compensate
    /// for the packet the backend doesn't know about.
    pub pending_retry: Arc<AtomicBool>,
    /// SteamID64 extracted from C2S_CONNECT auth ticket.
    pub steam_id_64: Arc<AtomicU64>,
}

impl ChannelState {
    pub fn new() -> Self {
        Self {
            last_backend_seq: Arc::new(AtomicU32::new(0)),
            last_client_seq: Arc::new(AtomicU32::new(0)),
            channel_challenge: Arc::new(AtomicU32::new(0)),
            pending_retry: Arc::new(AtomicBool::new(false)),
            steam_id_64: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl Default for ChannelState {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Session {
    pub client_addr: SocketAddr,
    pub backend_addr: SocketAddr,
    pub backend_name: String,
    pub backend_socket: Arc<UdpSocket>,
    relay_task: JoinHandle<()>,
    pub connected_at: Instant,
    pub last_activity: Instant,
    pub channel: ChannelState,
    /// Current lifecycle phase.  Mutated by the proxy worker and relay task;
    /// guarded by a `Mutex` so transitions are atomic across both.
    pub phase: Mutex<SessionPhase>,
}

impl Session {
    pub fn new(
        client_addr: SocketAddr,
        backend_addr: SocketAddr,
        backend_name: String,
        backend_socket: Arc<UdpSocket>,
        relay_task: JoinHandle<()>,
        channel: ChannelState,
    ) -> Self {
        let now = Instant::now();
        Self {
            client_addr,
            backend_addr,
            backend_name,
            backend_socket,
            relay_task,
            connected_at: now,
            last_activity: now,
            channel,
            phase: Mutex::new(SessionPhase::Handshaking {
                deadline: now + HANDSHAKE_DEADLINE,
            }),
        }
    }

    /// Transition to a new phase, updating the `session_phase_total` gauge
    /// and `session_phase_transitions_total` counter.
    pub fn transition(&self, new_phase: SessionPhase) {
        let mut guard = self.phase.lock().unwrap();
        Self::transition_inner(&mut guard, new_phase);
    }

    /// If the current phase is `PendingRedirect`, atomically transition to
    /// `Transferring` and return the target server name.  Otherwise return
    /// `None`.  This keeps the conditional check and the metric bookkeeping
    /// under a single lock acquisition — no TOCTOU window.
    pub fn try_start_transfer(&self, deadline: std::time::Instant) -> Option<String> {
        let mut guard = self.phase.lock().unwrap();
        if let SessionPhase::PendingRedirect { ref target, .. } = *guard {
            let target_name = target.clone();
            Self::transition_inner(
                &mut guard,
                SessionPhase::Transferring {
                    target: target_name.clone(),
                    deadline,
                },
            );
            Some(target_name)
        } else {
            None
        }
    }

    /// Shared implementation: update gauges/counters and overwrite the phase.
    fn transition_inner(guard: &mut std::sync::MutexGuard<'_, SessionPhase>, new_phase: SessionPhase) {
        let old_label = guard.label();
        let new_label = new_phase.label();
        metrics::gauge!("session_phase_total", "phase" => old_label).decrement(1.0);
        metrics::gauge!("session_phase_total", "phase" => new_label).increment(1.0);
        metrics::counter!("session_phase_transitions_total", "from" => old_label, "to" => new_label)
            .increment(1);
        **guard = new_phase;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.relay_task.abort();
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("client_addr", &self.client_addr)
            .field("backend_addr", &self.backend_addr)
            .field("backend_name", &self.backend_name)
            .field("connected_at", &self.connected_at)
            .field("last_activity", &self.last_activity)
            .field("phase", &self.phase.lock().unwrap().label())
            .finish()
    }
}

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
            session.channel.pending_retry.store(pending, Ordering::Release);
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
            session.channel.steam_id_64.store(steam_id, Ordering::Release);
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

    pub fn remove(&self, client_addr: &SocketAddr) -> Option<Session> {
        self.inner.remove(client_addr).map(|(_, s)| {
            let duration = Instant::now().duration_since(s.connected_at).as_secs_f64();
            metrics::histogram!("session_duration_seconds").record(duration);
            self.update_gauges();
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
    pub fn expire_inactive(
        &self,
        timeout: std::time::Duration,
        _transfer_timeout: std::time::Duration,
    ) -> Vec<(SocketAddr, Session)> {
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
                            entry.key(), session.backend_name,
                            idle.as_secs_f64(), timeout.as_secs_f64(),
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
                            p.label(), entry.key(), session.backend_name,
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
}

impl SessionStore {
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
                    session.client_addr, session.backend_name,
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

#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub client_addr: SocketAddr,
    pub backend_addr: SocketAddr,
    pub backend_name: String,
    pub connected_secs: u64,
    pub steam_id_64: u64,
}

/// A snapshot of a fully-authenticated session, used to re-report
/// connected clients to the daemon after a reconnect.
#[derive(Debug, Clone)]
pub struct ConnectedClientSnapshot {
    pub steam_id_64: u64,
    pub client_ip: String,
    pub client_port: u16,
    pub backend_server_id: String,
}
