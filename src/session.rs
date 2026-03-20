use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use dashmap::DashMap;
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

use crate::protocol::SeqTranslator;

pub(crate) type SessionId = SocketAddr;

pub struct Session {
    pub client_addr: SocketAddr,
    pub backend_addr: SocketAddr,
    pub backend_name: String,
    pub backend_socket: Arc<UdpSocket>,
    relay_task: JoinHandle<()>,
    pub connected_at: Instant,
    pub last_activity: Instant,

    pub last_backend_seq: Arc<AtomicU32>,
    pub last_client_seq: Arc<AtomicU32>,
    pub cached_connect_payload: Arc<Mutex<Option<Vec<u8>>>>,
    pub seq_translator: Arc<Mutex<SeqTranslator>>,
    pub transferring: Arc<AtomicBool>,
    /// The netchannel challenge the client expects.  Captured from the
    /// first relayed channel packet with the CHALLENGE flag set.
    /// Zero means "not yet captured".
    pub channel_challenge: Arc<AtomicU32>,
}

impl Session {
    pub fn new(
        client_addr: SocketAddr,
        backend_addr: SocketAddr,
        backend_name: String,
        backend_socket: Arc<UdpSocket>,
        relay_task: JoinHandle<()>,
        last_backend_seq: Arc<AtomicU32>,
        channel_challenge: Arc<AtomicU32>,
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
            last_backend_seq,
            last_client_seq: Arc::new(AtomicU32::new(0)),
            cached_connect_payload: Arc::new(Mutex::new(None)),
            seq_translator: Arc::new(Mutex::new(SeqTranslator::ZERO)),
            transferring: Arc::new(AtomicBool::new(false)),
            channel_challenge,
        }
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
            .field("transferring", &self.transferring.load(Ordering::Relaxed))
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    inner: Arc<DashMap<SessionId, Session>>,
    total_created: Arc<AtomicU64>,
}

impl SessionStore {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(DashMap::new()),
            total_created: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn insert(&self, session: Session) -> bool {
        use dashmap::mapref::entry::Entry;
        let client_addr = session.client_addr;
        match self.inner.entry(client_addr) {
            Entry::Vacant(e) => {
                e.insert(session);
                self.total_created.fetch_add(1, Ordering::Relaxed);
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

    pub fn get_backend_name(&self, client_addr: &SocketAddr) -> Option<String> {
        self.inner.get(client_addr).map(|s| s.backend_name.clone())
    }

    pub fn get_session(
        &self,
        client_addr: &SocketAddr,
    ) -> Option<dashmap::mapref::one::Ref<'_, SessionId, Session>> {
        self.inner.get(client_addr)
    }

    pub fn set_transferring(&self, client_addr: &SocketAddr, transferring: bool) {
        if let Some(session) = self.inner.get(client_addr) {
            session.transferring.store(transferring, Ordering::Release);
        }
    }

    pub fn is_transferring(&self, client_addr: &SocketAddr) -> bool {
        self.inner
            .get(client_addr)
            .map(|s| s.transferring.load(Ordering::Acquire))
            .unwrap_or(false)
    }

    pub fn abort_relay(&self, client_addr: &SocketAddr) {
        if let Some(session) = self.inner.get(client_addr) {
            session.relay_task.abort();
        }
    }

    pub fn get_last_backend_seq_atomic(&self, client_addr: &SocketAddr) -> Option<Arc<AtomicU32>> {
        self.inner
            .get(client_addr)
            .map(|s| s.last_backend_seq.clone())
    }

    pub fn get_channel_challenge(&self, client_addr: &SocketAddr) -> u32 {
        self.inner
            .get(client_addr)
            .map(|s| s.channel_challenge.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// # Panics
    /// Panics if the `cached_connect_payload` mutex is poisoned.
    pub fn set_cached_connect(&self, client_addr: &SocketAddr, payload: Vec<u8>) {
        if let Some(session) = self.inner.get(client_addr) {
            *session.cached_connect_payload.lock().unwrap() = Some(payload);
        }
    }

    /// # Panics
    /// Panics if the `seq_translator` mutex is poisoned.
    pub fn complete_transfer(
        &self,
        client_addr: &SocketAddr,
        new_backend_addr: SocketAddr,
        new_backend_name: String,
        new_backend_socket: Arc<UdpSocket>,
        new_relay_task: JoinHandle<()>,
        new_translator: SeqTranslator,
    ) {
        if let Some(mut session) = self.inner.get_mut(client_addr) {
            // Old relay_task was already aborted in abort_relay() — no double-abort.
            session.relay_task = new_relay_task;
            session.backend_addr = new_backend_addr;
            session.backend_name = new_backend_name;
            session.backend_socket = new_backend_socket;
            *session.seq_translator.lock().unwrap() = new_translator;
            session.transferring.store(false, Ordering::Release);
            session.last_activity = Instant::now();
        }
        self.update_gauges();
    }

    pub fn remove(&self, client_addr: &SocketAddr) -> Option<Session> {
        self.inner.remove(client_addr).map(|(_, s)| {
            let duration = Instant::now().duration_since(s.connected_at).as_secs_f64();
            metrics::histogram!("session_duration_seconds").record(duration);
            self.update_gauges();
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

    pub fn total_created(&self) -> u64 {
        self.total_created.load(Ordering::Relaxed)
    }

    /// Find and remove sessions that have been idle longer than `timeout`.
    /// Returns the removed sessions so callers can send disconnect packets
    /// to both the client and backend.
    pub fn expire_inactive(&self, timeout: std::time::Duration) -> Vec<(SocketAddr, Session)> {
        let now = Instant::now();

        // Collect addresses to remove — can't send async disconnects inside
        // DashMap::retain because retain takes a sync closure.
        let mut to_remove = Vec::new();
        for entry in self.inner.iter() {
            // Mid-transfer sessions are idle by design (client is loading).
            if entry.value().transferring.load(Ordering::Relaxed) {
                continue;
            }
            let idle = now.duration_since(entry.value().last_activity);
            if idle >= timeout {
                tracing::info!(
                    "Reaping session {} → {} (idle {:.1}s, timeout {:.1}s, connected {:.1}s)",
                    entry.key(),
                    entry.value().backend_name,
                    idle.as_secs_f64(),
                    timeout.as_secs_f64(),
                    now.duration_since(entry.value().connected_at).as_secs_f64(),
                );
                to_remove.push(*entry.key());
            }
        }

        let mut expired = Vec::with_capacity(to_remove.len());
        for addr in to_remove {
            if let Some((_, session)) = self.inner.remove(&addr) {
                metrics::histogram!("session_duration_seconds")
                    .record(now.duration_since(session.connected_at).as_secs_f64());
                expired.push((addr, session));
            }
        }
        if !expired.is_empty() {
            self.update_gauges();
        }
        expired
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
                }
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
}
