use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};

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
