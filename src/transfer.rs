use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail};
use arc_swap::ArcSwap;
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::health::{ServerHealthMap, ServerStatus};
use crate::protocol::build_retry_command;
use crate::session::SessionStore;

/// How many copies of the retry packet to send (UDP loss tolerance).
/// CNetChan deduplicates by sequence number so repeats are harmless.
const RETRY_COPIES: u32 = 3;
const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

#[derive(Clone, Debug)]
pub struct TransferEngine {
    sessions: SessionStore,
    listener: Arc<UdpSocket>,
    config: Arc<ArcSwap<Config>>,
    health_map: ServerHealthMap,
}

impl TransferEngine {
    pub fn new(
        sessions: SessionStore,
        listener: Arc<UdpSocket>,
        config: Arc<ArcSwap<Config>>,
        health_map: ServerHealthMap,
    ) -> Self {
        Self {
            sessions,
            listener,
            config,
            health_map,
        }
    }

    pub async fn execute_transfer(
        &self,
        client_addr: SocketAddr,
        target_server_name: &str,
    ) -> Result<()> {
        let start = std::time::Instant::now();
        let cfg = self.config.load();
        let target_server = cfg
            .servers
            .iter()
            .find(|s| s.name == target_server_name)
            .context("Target server not found in config")?;

        let target_status = self
            .health_map
            .get(target_server_name)
            .map(|v| *v)
            .unwrap_or(ServerStatus::Unknown);
        if target_status == ServerStatus::Offline {
            bail!(
                "Target server '{}' is offline — aborting transfer",
                target_server_name
            );
        }

        let new_backend_name = target_server.name.clone();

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
            let backend_seq = session.last_backend_seq.load(Ordering::Acquire);
            let client_seq = session.last_client_seq.load(Ordering::Acquire);
            let chal = session.channel_challenge.load(Ordering::Acquire);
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
        // out_seq = last_backend_seq + 1 so the client accepts it as the
        // next packet in the sequence.
        // in_ack = last_client_seq to echo what we last saw from the client.
        let retry_seq = last_backend_seq.wrapping_add(1);
        let retry_pkt = build_retry_command(retry_seq, last_client_seq, challenge);

        // Set pending_retry BEFORE sending so the fixup is active for any
        // packets that arrive between send and disconnect.
        self.sessions.set_pending_retry(&client_addr, true);

        // Send multiple copies to tolerate UDP loss.
        for i in 0..RETRY_COPIES {
            self.listener
                .send_to(&retry_pkt, client_addr)
                .await
                .context("Failed to send retry command to client")?;
            if i + 1 < RETRY_COPIES {
                tokio::time::sleep(RETRY_INTERVAL).await;
            }
        }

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
