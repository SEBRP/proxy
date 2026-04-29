use std::net::IpAddr;
use std::sync::Arc;
use std::time::Instant;

use dashmap::DashMap;

/// A pending transfer intent: route a reconnecting client to a specific backend.
#[derive(Debug, Clone)]
pub struct TransferIntent {
    pub target_server_name: String,
    pub created_at: Instant,
}

/// A map from client IP → pending transfer target.
///
/// Keyed by IP (not IP:port) because the client port changes on reconnect.
/// Entries are consumed after use or expired by the cleanup task.
#[derive(Clone, Debug)]
pub struct TransferIntentStore {
    inner: Arc<DashMap<IpAddr, TransferIntent>>,
}

impl TransferIntentStore {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(DashMap::new()),
        }
    }

    /// Store a transfer intent for a reconnecting client.
    pub fn set(&self, client_ip: IpAddr, target_server_name: String) {
        self.inner.insert(
            client_ip,
            TransferIntent {
                target_server_name,
                created_at: Instant::now(),
            },
        );
    }

    /// Consume a transfer intent for this IP.
    /// Returns `(target_name, elapsed_since_intent)` if one exists and hasn't expired.
    pub fn take(
        &self,
        client_ip: IpAddr,
        max_age: std::time::Duration,
    ) -> Option<(String, std::time::Duration)> {
        let (_, intent) = self.inner.remove(&client_ip)?;
        let elapsed = intent.created_at.elapsed();
        if elapsed < max_age {
            Some((intent.target_server_name, elapsed))
        } else {
            None
        }
    }

    /// Remove all entries older than `max_age`.
    pub fn expire(&self, max_age: std::time::Duration) {
        self.inner
            .retain(|_, intent| intent.created_at.elapsed() < max_age);
    }

    /// Remove all intents targeting `server_name` (e.g. when that backend goes offline).
    /// Returns the number of removed intents.
    pub fn remove_by_target(&self, server_name: &str) -> usize {
        let before = self.inner.len();
        self.inner
            .retain(|_, intent| intent.target_server_name != server_name);
        before - self.inner.len()
    }
}

impl Default for TransferIntentStore {
    fn default() -> Self {
        Self::new()
    }
}
