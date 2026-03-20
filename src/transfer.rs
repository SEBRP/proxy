use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use arc_swap::ArcSwap;
use tokio::net::UdpSocket;
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::health::{ServerHealthMap, ServerStatus};
use crate::protocol::{
    OobType, SeqTranslator, build_challenge_request, build_channel_disconnect,
    build_connect_with_challenge, build_signon_reset, describe_packet, hex_prefix, oob_type,
    parse_challenge_response, rejection_reason, replace_connect_password,
};
use crate::relay::spawn_backend_relay;
use crate::session::SessionStore;

const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

const SIGNON_RESET_COPIES: u32 = 3;
const SIGNON_RESET_INTERVAL: Duration = Duration::from_millis(50);
const OOB_BUF_SIZE: usize = 2048;

#[derive(Clone, Debug)]
pub struct TransferEngine {
    sessions: SessionStore,
    listener: Arc<UdpSocket>,
    config: Arc<ArcSwap<Config>>,
    health_map: ServerHealthMap,
    handshake_timeout: Duration,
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

        let new_backend_addr = target_server.socket_addr();
        let new_backend_name = target_server.name.clone();
        let target_password = target_server.password.clone();

        info!(
            "Transfer {} → {} ({})",
            client_addr, new_backend_name, new_backend_addr
        );

        let cached_connect = {
            let session = self
                .sessions
                .get_session(&client_addr)
                .context("Session not found for client")?;
            session.cached_connect_payload.lock().unwrap().clone()
        };

        self.sessions.set_transferring(&client_addr, true);

        // Capture old backend info before aborting the relay — the socket
        // is still alive at this point but will be replaced later by
        // complete_transfer().
        let old_backend_socket = self.sessions.get_backend_socket(&client_addr);
        let old_backend_addr = self.sessions.get_backend_addr(&client_addr);

        // Abort relay BEFORE reading sequence numbers — the relay task on
        // another thread can forward packets between the read and the
        // abort, making the signon reset seq stale.  The client would
        // silently drop the stale reset and never enter the loading
        // screen, causing a timeout.
        self.sessions.abort_relay(&client_addr);

        let (last_backend_seq, last_client_seq, old_challenge) = {
            let session = self
                .sessions
                .get_session(&client_addr)
                .context("Session not found for client (after relay abort)")?;
            let backend_seq = session.last_backend_seq.load(Ordering::Acquire);
            let client_seq = session.last_client_seq.load(Ordering::Acquire);
            let chal = session.channel_challenge.load(Ordering::Acquire);
            (backend_seq, client_seq, chal)
        };

        if old_challenge == 0 {
            warn!(
                "Channel challenge not yet captured for {} — signon reset will have no challenge flag. \
                 Client may drop it if it expects PACKET_FLAG_CHALLENGE.",
                client_addr
            );
        }
        debug!(
            "Snapshot: backend_seq={}, client_seq={}, challenge=0x{:08X}",
            last_backend_seq, last_client_seq, old_challenge
        );

        // Gracefully disconnect from the old backend so it frees the
        // player slot immediately instead of waiting for sv_timeout (60s).
        // Without this the old backend keeps sending to a dead socket and
        // GMod Lua hooks like PlayerDisconnected fire 60s late.
        if let (Some(old_socket), Some(old_addr)) = (&old_backend_socket, old_backend_addr) {
            let disconnect_pkt = build_channel_disconnect(
                last_backend_seq.wrapping_add(1),
                0,
                "Player transferred to another server",
                old_challenge,
            );
            if let Err(e) = old_socket.send_to(&disconnect_pkt, old_addr).await {
                warn!(
                    "Failed to send disconnect to old backend {}: {}",
                    old_addr, e
                );
            } else {
                debug!("Sent disconnect to old backend {}", old_addr);
            }
        }

        // Send multiple copies to tolerate UDP loss.
        // CNetChan deduplicates by sequence number so repeats are harmless.
        let reset_seq = last_backend_seq.wrapping_add(1);
        let reset_pkt = build_signon_reset(reset_seq, last_client_seq, old_challenge);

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

        // Fresh socket avoids leftover packets from the old backend.
        let new_socket = Arc::new(
            UdpSocket::bind("0.0.0.0:0")
                .await
                .context("Failed to bind new backend socket for transfer")?,
        );
        let new_port = new_socket.local_addr()?.port();

        let connect_payload = match cached_connect {
            Some(ref p) => p,
            None => {
                warn!(
                    "No cached connect payload for {} — disconnecting (cannot handshake without auth ticket)",
                    client_addr
                );
                metrics::counter!("transfers_total", "result" => "failed", "target" => new_backend_name.clone()).increment(1);
                metrics::histogram!("transfer_duration_seconds", "target" => new_backend_name.clone())
                    .record(start.elapsed().as_secs_f64());
                let reason = "Transfer failed: no cached auth ticket";
                let disconnect_pkt =
                    build_channel_disconnect(reset_seq.wrapping_add(1), last_client_seq, reason, old_challenge);
                let _ = self.listener.send_to(&disconnect_pkt, client_addr).await;

                self.sessions.remove(&client_addr);
                bail!(
                    "Transfer failed: no cached connect payload for {}",
                    client_addr
                );
            }
        };

        // Inject target backend's password if configured.
        let pw_modified;
        let handshake_payload = if let Some(ref pw) = target_password {
            pw_modified = replace_connect_password(connect_payload, pw);
            pw_modified.as_ref().unwrap_or(connect_payload)
        } else {
            connect_payload
        };
        let new_server_challenge = match self
            .oob_handshake(&new_socket, new_backend_addr, handshake_payload)
            .await
        {
            Ok(c) => {
                info!(
                    "OOB handshake with {} succeeded via :{} (challenge=0x{:08X})",
                    new_backend_addr, new_port, c as u32
                );
                c
            }
            Err(e) => {
                // Can't roll back: the signon reset already moved the
                // client past the point of no return and the old relay
                // is aborted.
                let reason = format!("Transfer failed: {}", e);
                error!("OOB handshake failed: {:#}. Disconnecting client.", e);

                metrics::counter!("transfers_total", "result" => "failed", "target" => new_backend_name.clone()).increment(1);
                metrics::histogram!("transfer_duration_seconds", "target" => new_backend_name.clone()).record(start.elapsed().as_secs_f64());

                let disconnect_seq = reset_seq.wrapping_add(1);
                let disconnect_pkt =
                    build_channel_disconnect(disconnect_seq, last_client_seq, &reason, old_challenge);
                let _ = self.listener.send_to(&disconnect_pkt, client_addr).await;

                self.sessions.remove(&client_addr);
                bail!("Transfer failed: OOB handshake with new backend: {:#}", e);
            }
        };

        // The signon reset consumed seq slot (last_backend_seq + 1).
        // New backend starts from seq 1, so backend_seq_offset = last_backend_seq + 1.
        // Client keeps its own seq counter (~last_client_seq), and the new
        // backend expects client seq starting from 0, so client_seq_offset = last_client_seq.
        let backend_seq_offset = last_backend_seq.wrapping_add(1);
        let client_seq_offset = last_client_seq;

        let new_backend_challenge = new_server_challenge as u32;
        let new_translator = SeqTranslator::new_with_challenge(
            backend_seq_offset,
            client_seq_offset,
            old_challenge,
            new_backend_challenge,
        );
        debug!("New {}", new_translator);

        let (last_backend_seq_atomic, channel_challenge_arc) = match self
            .sessions
            .get_session(&client_addr)
        {
            Some(session) => (
                session.last_backend_seq.clone(),
                session.channel_challenge.clone(),
            ),
            None => {
                // Client disconnected while the OOB handshake was in
                // progress.  The new backend accepted us, so send it a
                // disconnect to free the slot immediately.
                warn!(
                    "Session disappeared during transfer — client likely disconnected mid-handshake"
                );
                let disconnect_pkt =
                    build_channel_disconnect(1, 0, "Client disconnected during transfer", new_backend_challenge);
                let _ = new_socket.send_to(&disconnect_pkt, new_backend_addr).await;
                metrics::counter!("transfers_total", "result" => "client_gone", "target" => new_backend_name.clone()).increment(1);
                bail!("Session disappeared during transfer for {}", client_addr);
            }
        };

        let relay_task = spawn_backend_relay(
            new_socket.clone(),
            self.listener.clone(),
            client_addr,
            new_backend_addr,
            self.sessions.clone(),
            last_backend_seq_atomic,
            new_translator,
            channel_challenge_arc,
        );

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
        metrics::histogram!("transfer_duration_seconds", "target" => new_backend_name.clone())
            .record(start.elapsed().as_secs_f64());

        Ok(())
    }

    /// Perform the OOB challenge/connect handshake with a backend.
    /// Returns the `server_challenge` — this is used as the new
    /// backend's netchannel challenge (`CNetChan::m_ChallengeNr`).
    async fn oob_handshake(
        &self,
        socket: &UdpSocket,
        backend_addr: SocketAddr,
        cached_connect_payload: &[u8],
    ) -> Result<i32> {
        let mut buf = [0u8; OOB_BUF_SIZE];

        // Backend cross-checks client_challenge between A2S_GETCHALLENGE
        // and C2S_CONNECT; must use the cached value so they agree.
        let client_challenge = cached_connect_payload
            .get(12..16)
            .and_then(|b| b.try_into().ok())
            .map(i32::from_le_bytes)
            .unwrap_or(0);

        debug!(
            "Transfer handshake: payload len={}, payload[0..16]={}, client_challenge=0x{:08X} ({})",
            cached_connect_payload.len(),
            hex_prefix(
                &cached_connect_payload[..cached_connect_payload.len().min(16)],
                16
            ),
            client_challenge as u32,
            client_challenge,
        );

        let challenge_req = build_challenge_request(client_challenge);
        debug!(
            "A2S_GETCHALLENGE raw ({} bytes): {}",
            challenge_req.len(),
            hex_prefix(&challenge_req, challenge_req.len())
        );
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
                    debug!(
                        "Handshake: ignoring packet from {} (expected {})",
                        from, backend_addr
                    );
                    continue;
                }
                let data = &buf[..len];
                if let Some(c) = parse_challenge_response(data) {
                    debug!(
                        "S2C_CHALLENGE raw ({} bytes): {}",
                        data.len(),
                        hex_prefix(data, data.len())
                    );
                    return Ok::<i32, anyhow::Error>(c);
                }
                debug!(
                    "Handshake: ignoring non-challenge packet from backend: {}",
                    describe_packet(data),
                );
            }
        })
        .await
        .context("Timeout waiting for challenge response from backend")?
        .context("Error receiving challenge response")?;

        debug!(
            "Received server_challenge=0x{:08X} ({}) from {}",
            challenge as u32, challenge, backend_addr
        );

        let connect_pkt = build_connect_with_challenge(cached_connect_payload, challenge)
            .context("Cached connect payload too short to contain challenge field")?;

        debug!(
            "C2S_CONNECT raw ({} bytes): {}",
            connect_pkt.len(),
            hex_prefix(&connect_pkt, connect_pkt.len().min(24))
        );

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
                    debug!(
                        "Handshake: ignoring packet from {} (expected {})",
                        from, backend_addr
                    );
                    continue;
                }
                let data = &buf[..len];
                info!(
                    "Handshake acceptance: received {} from {}",
                    describe_packet(data),
                    from,
                );
                match oob_type(data) {
                    Some(OobType::S2cConnection) => return Ok::<(), anyhow::Error>(()),
                    Some(OobType::S2cReject) => {
                        debug!(
                            "S2C_REJECT raw ({} bytes): {}",
                            data.len(),
                            hex_prefix(data, data.len())
                        );
                        let reason =
                            rejection_reason(data).unwrap_or_else(|| "unknown".to_string());
                        bail!("Backend rejected connection: {}", reason);
                    }
                    _ => {
                        warn!(
                            "Handshake: unexpected packet from backend during acceptance: {}",
                            describe_packet(data),
                        );
                    }
                }
            }
        })
        .await
        .context("Timeout waiting for connection acceptance from backend")?
        .context("Error during connection acceptance")?;

        debug!("Connection accepted by {}", backend_addr);
        Ok(challenge)
    }
}
