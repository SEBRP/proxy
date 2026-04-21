use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result};
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use crate::constants::{RETRY_COPIES, RETRY_INTERVAL};
use crate::protocol::build_retry_command;
use crate::retry_send::send_with_retries;
use crate::session::SessionStore;
use crate::state::ProxyState;

#[derive(Clone, Debug)]
pub struct TransferEngine {
    sessions: SessionStore,
    listener: Arc<UdpSocket>,
    state: Arc<ProxyState>,
}

impl TransferEngine {
    pub fn new(sessions: SessionStore, listener: Arc<UdpSocket>, state: Arc<ProxyState>) -> Self {
        Self {
            sessions,
            listener,
            state,
        }
    }

    pub async fn execute_transfer(
        &self,
        client_addr: SocketAddr,
        target_server_name: &str,
    ) -> Result<()> {
        let start = std::time::Instant::now();
        let target_server = self
            .state
            .get_server(target_server_name)
            .context("Target server not found")?;

        if target_server.free_slots() <= 0 {
            anyhow::bail!(
                "Transfer rejected — target server '{}' is full ({}/{} players, {} bot slots reserved)",
                target_server_name,
                target_server.player_count,
                target_server.effective_max(),
                target_server.bot_reserve(),
            );
        }

        let new_backend_name = target_server.server_id.clone();

        info!(
            "Transfer {} → {} (retry method)",
            client_addr, new_backend_name
        );

        // Snapshot seq/ack/challenge from the active session.
        let (last_backend_seq, last_client_seq, challenge) = {
            let session = self
                .sessions
                .get_session(&client_addr)
                .context("Session not found for client")?;
            let backend_seq = session.channel.last_backend_seq.load(Ordering::Acquire);
            let client_seq = session.channel.last_client_seq.load(Ordering::Acquire);
            let chal = session.channel.channel_challenge.load(Ordering::Acquire);
            (backend_seq, client_seq, chal)
        };

        if challenge == 0 {
            warn!(
                "Channel challenge not yet captured for {} — retry packet will have no challenge flag. \
                 Client may drop it if it expects PACKET_FLAG_CHALLENGE.",
                client_addr
            );
        }
        debug!(
            "Snapshot: backend_seq={}, client_seq={}, challenge=0x{:08X}",
            last_backend_seq, last_client_seq, challenge
        );

        // Store the transfer intent so the proxy knows where to route
        // this client when it reconnects.
        self.sessions
            .set_transfer_intent(client_addr.ip(), new_backend_name.clone());

        // Craft the retry command packet.
        let retry_seq = last_backend_seq.wrapping_add(1);
        let retry_pkt = build_retry_command(retry_seq, last_client_seq, challenge);

        // Set pending_retry BEFORE sending so the fixup is active for any
        // packets that arrive between send and disconnect.
        self.sessions.set_pending_retry(&client_addr, true);

        // Send multiple copies to tolerate UDP loss.
        send_with_retries(
            &self.listener,
            client_addr,
            &retry_pkt,
            RETRY_COPIES,
            RETRY_INTERVAL,
        )
        .await;

        info!(
            "Sent retry command to {} (seq={}, {}x) — target: {}",
            client_addr, retry_seq, RETRY_COPIES, new_backend_name
        );

        metrics::counter!("transfers_total", "result" => "retry_sent", "target" => new_backend_name.clone()).increment(1);
        metrics::histogram!("transfer_duration_seconds", "target" => new_backend_name)
            .record(start.elapsed().as_secs_f64());

        Ok(())
    }
}
