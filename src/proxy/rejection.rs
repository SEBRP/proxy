use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use tokio::net::UdpSocket;

use crate::protocol::{
    build_oob_reject_with_challenge, build_s2c_challenge, extract_connect_challenge,
    extract_getchallenge_client_challenge,
};
use crate::state::ProxyState;
use crate::rejection_messages;
use crate::steam_auth::SteamAuthHandle;

/// How long a pending challenge entry lives before it is considered stale.
const OFFLINE_CHALLENGE_TTL: Duration = Duration::from_secs(30);

/// (server_challenge, client_challenge, issued_at, reject_message)
type Entry = (i32, i32, Instant, String);

/// Manages the two-step rejection handshake:
/// 1. We receive A2S_GETCHALLENGE from a client we want to reject.
/// 2. We issue an S2C_CHALLENGE with a server-chosen nonce and store it.
/// 3. Client echoes the nonce in C2S_CONNECT.
/// 4. We verify the echo and send the reject popup.
///
/// This prevents trivially spoofed C2S_CONNECT from triggering the popup.
#[derive(Clone)]
pub struct RejectionHandler {
    pending: Arc<DashMap<IpAddr, Entry>>,
}

impl RejectionHandler {
    pub fn new() -> Self {
        Self {
            pending: Arc::new(DashMap::new()),
        }
    }

    /// Issue a rejection challenge for an incoming A2S_GETCHALLENGE.
    /// Stores the pending entry and sends S2C_CHALLENGE to the client.
    pub async fn issue_challenge(
        &self,
        listener: &Arc<UdpSocket>,
        src_addr: SocketAddr,
        data: &[u8],
        msg: String,
        steam_auth: Option<&SteamAuthHandle>,
    ) {
        let client_challenge = extract_getchallenge_client_challenge(data).unwrap_or(0);
        let server_challenge = Self::gen_challenge(src_addr, client_challenge);
        self.pending
            .insert(src_addr.ip(), (server_challenge, client_challenge, Instant::now(), msg));

        let server_steam_id = steam_auth.map_or(0u64, |sa| sa.steam_id());
        let pkt = build_s2c_challenge(server_challenge, client_challenge, server_steam_id);
        let _ = listener.send_to(&pkt, src_addr).await;
    }

    /// Handle a C2S_CONNECT from an unknown client that has a pending challenge.
    /// Returns `true` if a reject was sent (caller should `continue`).
    pub async fn handle_connect_echo(
        &self,
        listener: &Arc<UdpSocket>,
        src_addr: SocketAddr,
        data: &[u8],
    ) -> bool {
        let Some(entry) = self.pending.get(&src_addr.ip()) else {
            return false;
        };
        let (server_challenge, client_challenge, issued_at, ref msg) = *entry;
        let msg = msg.clone();
        drop(entry);

        if issued_at.elapsed() >= OFFLINE_CHALLENGE_TTL {
            self.pending.remove(&src_addr.ip());
            return false;
        }

        if let Some(echoed) = extract_connect_challenge(data) {
            if echoed == server_challenge {
                self.pending.remove(&src_addr.ip());
                let reject = build_oob_reject_with_challenge(client_challenge, &msg);
                let _ = listener.send_to(&reject, src_addr).await;
                tracing::info!("Sent reject popup to {}: {}", src_addr, msg);
                return true;
            }
        }
        false
    }

    /// Evict stale entries.  Call periodically from the cleanup task.
    pub fn cleanup(&self) {
        self.pending
            .retain(|_, (_, _, issued_at, _)| issued_at.elapsed() < OFFLINE_CHALLENGE_TTL);
    }

    /// Current depth of the pending challenge map (used for the metric).
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Generate an opaque server challenge for the Source handshake.
    ///
    /// In the Source connect flow the client sends a random `client_challenge`
    /// in `A2S_GETCHALLENGE` and expects the server to echo it back inside
    /// `S2C_CHALLENGE` alongside a new `server_challenge`.  The client then
    /// echoes `server_challenge` in its `C2S_CONNECT` packet — the server
    /// verifies the echo to prove the client actually received the challenge
    /// (prevents spoofed connect packets from triggering reject popups).
    ///
    /// The value itself is never inspected by the client; it only needs to be
    /// unpredictable enough that an attacker can't guess it.  We mix the
    /// current sub-second timestamp, the client's source port, and the
    /// client_challenge through XOR / multiply to produce a sufficiently
    /// unique nonce.
    fn gen_challenge(src_addr: SocketAddr, client_challenge: i32) -> i32 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos();
        (nanos as i32)
            ^ (src_addr.port() as i32).wrapping_shl(16)
            ^ client_challenge.wrapping_mul(0x5851F42D_u32 as i32)
    }
}

impl Default for RejectionHandler {
    fn default() -> Self {
        Self::new()
    }
}

/// Issue a rejection for a full proxy (max_players reached).
/// Returns `true` so the caller can `continue`.
pub async fn reject_proxy_full(
    handler: &RejectionHandler,
    listener: &Arc<UdpSocket>,
    src_addr: SocketAddr,
    data: &[u8],
    state: &Arc<ProxyState>,
    proxy_id: &str,
    steam_auth: Option<&SteamAuthHandle>,
) -> bool {
    let msg = rejection_messages::render_proxy_full(state, proxy_id);
    handler
        .issue_challenge(listener, src_addr, data, msg, steam_auth)
        .await;
    metrics::counter!("connections_rejected_full_total").increment(1);
    true
}

/// Issue a rejection because all backends are offline or full.
pub async fn reject_backends(
    handler: &RejectionHandler,
    listener: &Arc<UdpSocket>,
    src_addr: SocketAddr,
    data: &[u8],
    msg: String,
    reason: crate::routing::RejectReason,
    steam_auth: Option<&SteamAuthHandle>,
) -> bool {
    handler
        .issue_challenge(listener, src_addr, data, msg, steam_auth)
        .await;
    let metric = match reason {
        crate::routing::RejectReason::NoServers => "connections_rejected_offline_total",
        crate::routing::RejectReason::AllFull => "connections_rejected_backends_full_total",
    };
    metrics::counter!(metric).increment(1);
    true
}
