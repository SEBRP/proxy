use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use arc_swap::ArcSwap;
use tokio::net::UdpSocket;
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::protocol::{self, SeqTranslator};
use crate::session::SessionStore;

const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

const SIGNON_RESET_COPIES: u32 = 3;
const SIGNON_RESET_INTERVAL: Duration = Duration::from_millis(50);
const OOB_BUF_SIZE: usize = 4096;
const MAX_PACKET_SIZE: usize = 1500;

#[derive(Clone)]
pub struct TransferEngine {
    sessions: SessionStore,
    listener: Arc<UdpSocket>,
    config: Arc<ArcSwap<Config>>,
    handshake_timeout: Duration,
}

impl TransferEngine {
    pub fn new(
        sessions: SessionStore,
        listener: Arc<UdpSocket>,
        config: Arc<ArcSwap<Config>>,
    ) -> Self {
        Self {
            sessions,
            listener,
            config,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
        }
    }

    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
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
        let new_backend_addr = target_server.socket_addr();
        let new_backend_name = target_server.name.clone();

        info!(
            "Transfer {} → {} ({})",
            client_addr, new_backend_name, new_backend_addr
        );

        let (last_backend_seq, last_client_seq, cached_connect) = {
            let session = self
                .sessions
                .get_session(&client_addr)
                .context("Session not found for client")?;

            let backend_seq = session.last_backend_seq.load(Ordering::Acquire);
            let client_seq = session.last_client_seq.load(Ordering::Acquire);
            let connect = session.cached_connect_payload.lock().unwrap().clone();

            (backend_seq, client_seq, connect)
        };

        debug!(
            "Snapshot: backend_seq={}, client_seq={}",
            last_backend_seq, last_client_seq
        );

        self.sessions.set_transferring(&client_addr, true);
        self.sessions.abort_relay(&client_addr);

        // Signon reset: triggers client loading screen.
        // Send multiple copies to tolerate UDP packet loss.
        // CNetChan deduplicates by sequence number.
        let reset_seq = last_backend_seq.wrapping_add(1);
        let reset_pkt = protocol::build_signon_reset(reset_seq, last_client_seq);

        for i in 0..SIGNON_RESET_COPIES {
            self.listener
                .send_to(&reset_pkt, client_addr)
                .await
                .context("Failed to send signon reset to client")?;
            if i + 1 < SIGNON_RESET_COPIES {
                tokio::time::sleep(SIGNON_RESET_INTERVAL).await;
            }
        }

        info!(
            "Sent signon reset to {} (seq={}, {}x)",
            client_addr, reset_seq, SIGNON_RESET_COPIES
        );

        // Bind a fresh ephemeral socket for the new backend so there are
        // no leftover packets from the old connection in the recv buffer.
        let new_socket = Arc::new(
            UdpSocket::bind("0.0.0.0:0")
                .await
                .context("Failed to bind new backend socket for transfer")?,
        );
        let new_port = new_socket.local_addr()?.port();

        if let Some(ref connect_payload) = cached_connect {
            match self
                .oob_handshake(&new_socket, new_backend_addr, connect_payload)
                .await
            {
                Ok(()) => {
                    info!(
                        "OOB handshake with {} succeeded via :{}",
                        new_backend_addr, new_port
                    );
                }
                Err(e) => {
                    // Can't roll back: the signon reset already moved the
                    // client to SIGNONSTATE_CONNECTED and the old relay is
                    // aborted. Disconnect cleanly so the player sees an error.
                    let reason = format!("Transfer failed: {}", e);
                    error!("OOB handshake failed: {:#}. Disconnecting client.", e);

                    metrics::counter!("transfers_total", "result" => "failed", "target" => new_backend_name.clone()).increment(1);
                    metrics::histogram!("transfer_duration_seconds", "target" => new_backend_name.clone()).record(start.elapsed().as_secs_f64());

                    let disconnect_seq = reset_seq.wrapping_add(1);
                    let disconnect_pkt = protocol::build_channel_disconnect(
                        disconnect_seq,
                        last_client_seq,
                        &reason,
                    );
                    let _ = self
                        .listener
                        .send_to(&disconnect_pkt, client_addr)
                        .await;

                    self.sessions.remove(&client_addr);
                    bail!("Transfer failed: OOB handshake with new backend: {:#}", e);
                }
            }
        } else {
            warn!(
                "No cached connect payload for {} — disconnecting (cannot handshake without auth ticket)",
                client_addr
            );
            metrics::counter!("transfers_total", "result" => "failed", "target" => new_backend_name.clone()).increment(1);
            metrics::histogram!("transfer_duration_seconds", "target" => new_backend_name.clone()).record(start.elapsed().as_secs_f64());
            let reason = "Transfer failed: no cached auth ticket";
            let disconnect_pkt = protocol::build_channel_disconnect(
                reset_seq.wrapping_add(1),
                last_client_seq,
                reason,
            );
            let _ = self
                .listener
                .send_to(&disconnect_pkt, client_addr)
                .await;

            self.sessions.remove(&client_addr);
            bail!("Transfer failed: no cached connect payload for {}", client_addr);
        }

        // The injected reset used seq = last_backend_seq + 1.
        // New backend starts from seq 1, so its seq N should appear
        // as (last_backend_seq + 1 + N) to the client.
        let old_translator = self.sessions.get_translator(&client_addr);
        let _raw_last_backend_seq = if old_translator.is_identity() {
            last_backend_seq
        } else {
            // last_backend_seq was already translated; get the raw value
            last_backend_seq.wrapping_sub(old_translator.outgoing_offset)
        };

        let new_outgoing_offset = last_backend_seq.wrapping_add(1);
        let new_incoming_offset = new_outgoing_offset;

        let new_translator = SeqTranslator::new(new_outgoing_offset, new_incoming_offset);
        debug!("New {}", new_translator);

        // ── Step 7: Spawn new reverse relay ────────────────────────────
        let relay_task = {
            let backend_socket = new_socket.clone();
            let listener = self.listener.clone();
            let client = client_addr;
            let translator = new_translator;
            let expected_backend = new_backend_addr;
            let last_backend_seq_atomic = self
                .sessions
                .get_last_backend_seq_atomic(&client_addr)
                .context("Session disappeared during transfer")?;
            let sessions = self.sessions.clone();

            tokio::spawn(async move {
                let result = std::panic::AssertUnwindSafe(async {
                    let mut buf = [0u8; MAX_PACKET_SIZE];
                    loop {
                        match backend_socket.recv_from(&mut buf).await {
                            Ok((len, from)) => {
                                if from != expected_backend {
                                    debug!(
                                        "Dropping stale packet from {} on relay for {}",
                                        from, client
                                    );
                                    continue;
                                }
                                let pkt = &mut buf[..len];

                                if protocol::is_channel(pkt) {
                                    let raw_seq = protocol::read_seq(pkt);
                                    last_backend_seq_atomic.store(
                                        raw_seq.wrapping_add(translator.outgoing_offset),
                                        Ordering::Release,
                                    );
                                }

                                translator.translate_to_client(pkt);

                                if let Err(e) = listener.send_to(pkt, client).await {
                                    debug!("Reverse relay send error: {}", e);
                                    break;
                                }
                                metrics::counter!("packets_relayed_total", "direction" => "backend_to_client").increment(1);
                                metrics::counter!("bytes_relayed_total", "direction" => "backend_to_client").increment(len as u64);
                            }
                            Err(e) => {
                                debug!("Reverse relay recv error: {}", e);
                                break;
                            }
                        }
                    }
                });
                if let Err(panic) = futures::FutureExt::catch_unwind(result).await {
                    let msg = panic
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| panic.downcast_ref::<String>().map(|s| s.as_str()))
                        .unwrap_or("unknown");
                    tracing::error!("Transfer relay for {} panicked: {}", client, msg);
                    metrics::counter!("relay_panics_total").increment(1);
                    sessions.remove(&client);
                }
            })
        };


        self.sessions.complete_transfer(
            &client_addr,
            new_backend_addr,
            new_backend_name.clone(),
            new_socket,
            relay_task,
            new_translator,
        );

        info!(
            "Transfer complete: {} is now on {} ({})",
            client_addr, new_backend_name, new_backend_addr
        );

        metrics::counter!("transfers_total", "result" => "ok", "target" => new_backend_name.clone()).increment(1);
        metrics::histogram!("transfer_duration_seconds", "target" => new_backend_name.clone()).record(start.elapsed().as_secs_f64());

        Ok(())
    }

    async fn oob_handshake(
        &self,
        socket: &UdpSocket,
        backend_addr: SocketAddr,
        cached_connect_payload: &[u8],
    ) -> Result<()> {
        let mut buf = [0u8; OOB_BUF_SIZE];

        let challenge_req = protocol::build_challenge_request();
        socket
            .send_to(&challenge_req, backend_addr)
            .await
            .context("Failed to send challenge request")?;

        debug!("Sent challenge request to {}", backend_addr);

        let challenge = tokio::time::timeout(self.handshake_timeout, async {
            loop {
                let (len, from) = match socket.recv_from(&mut buf).await {
                    Ok(v) => v,
                    Err(e) => {
                        warn!("Handshake recv error (challenge phase): {}", e);
                        return Err(e.into());
                    }
                };
                if from != backend_addr {
                    debug!("Handshake: ignoring packet from {} (expected {})", from, backend_addr);
                    continue;
                }
                let data = &buf[..len];
                if let Some(c) = protocol::parse_challenge_response(data) {
                    return Ok::<i32, anyhow::Error>(c);
                }
                debug!(
                    "Handshake: ignoring non-challenge packet from backend: {}",
                    protocol::describe_packet(data),
                );
            }
        })
        .await
        .context("Timeout waiting for challenge response from backend")?
        .context("Error receiving challenge response")?;

        debug!("Received challenge {} from {}", challenge, backend_addr);

        let connect_pkt = protocol::build_connect_with_challenge(cached_connect_payload, challenge)
            .context("Cached connect payload too short to contain challenge field")?;

        socket
            .send_to(&connect_pkt, backend_addr)
            .await
            .context("Failed to send connect packet")?;

        debug!("Sent connect packet to {}", backend_addr);

        tokio::time::timeout(self.handshake_timeout, async {
            loop {
                let (len, from) = match socket.recv_from(&mut buf).await {
                    Ok(v) => v,
                    Err(e) => {
                        warn!("Handshake recv error (acceptance phase): {}", e);
                        return Err(e.into());
                    }
                };
                if from != backend_addr {
                    debug!("Handshake: ignoring packet from {} (expected {})", from, backend_addr);
                    continue;
                }
                let data = &buf[..len];
                info!(
                    "Handshake acceptance: received {} from {}",
                    protocol::describe_packet(data),
                    from,
                );
                if protocol::is_connection_accepted(data) {
                    return Ok::<(), anyhow::Error>(());
                }
                if protocol::is_connection_rejected(data) {
                    let reason = protocol::rejection_reason(data)
                        .unwrap_or_else(|| "unknown".to_string());
                    bail!("Backend rejected connection: {}", reason);
                }
                warn!(
                    "Handshake: unexpected packet from backend during acceptance: {}",
                    protocol::describe_packet(data),
                );
            }
        })
        .await
        .context("Timeout waiting for connection acceptance from backend")?
        .context("Error during connection acceptance")?;

        debug!("Connection accepted by {}", backend_addr);
        Ok(())
    }
}
