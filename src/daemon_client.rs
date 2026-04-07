//! gRPC client for the connector daemon.
//!
//! Runs on a dedicated OS thread (same pattern as [`steam_auth`](crate::steam_auth)).
//! Connects to the daemon, calls `RegisterProxy`, then subscribes to a
//! long-lived event stream.  Events update the shared [`ProxyState`].
//!
//! When the daemon is unreachable the proxy keeps using cached state
//! (last-known server list, routing rules, etc.) and reconnects with
//! exponential back-off capped at 5 s.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use tokio::net::UdpSocket;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Identity};
use tracing::{debug, info, warn};

use crate::config::{Config, DaemonConfig};
use crate::proto;
use crate::protocol::build_channel_disconnect;
use crate::proxy_state::{BackendServerInfo, OtherProxy, ProxyState, RoutingRuleEntry};
use crate::session::SessionStore;
use crate::transfer::TransferEngine;

const RECONNECT_DELAY: Duration = Duration::from_secs(5);

// ── Status enum ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DaemonClientStatus {
    Stopped = 0,
    Connecting = 1,
    Connected = 2,
    Reconnecting = 3,
    Error = 4,
}

impl TryFrom<u8> for DaemonClientStatus {
    type Error = u8;
    fn try_from(b: u8) -> Result<Self, u8> {
        match b {
            0 => Ok(Self::Stopped),
            1 => Ok(Self::Connecting),
            2 => Ok(Self::Connected),
            3 => Ok(Self::Reconnecting),
            4 => Ok(Self::Error),
            other => Err(other),
        }
    }
}

impl std::fmt::Display for DaemonClientStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => write!(f, "stopped"),
            Self::Connecting => write!(f, "connecting"),
            Self::Connected => write!(f, "connected"),
            Self::Reconnecting => write!(f, "reconnecting"),
            Self::Error => write!(f, "error"),
        }
    }
}

// ── Handle (shared with proxy, TUI, etc.) ────────────────────────────

/// Thread-safe handle to the daemon gRPC client.
#[derive(Clone)]
pub struct DaemonClientHandle {
    inner: Arc<DaemonClientInner>,
}

struct DaemonClientInner {
    state: Arc<ProxyState>,
    status: AtomicU8,
    stop: AtomicBool,
    report_tx: tokio::sync::mpsc::UnboundedSender<ClientReport>,
}

#[derive(Debug)]
enum ClientReport {
    Connect(ClientConnectReport),
    Disconnect(ClientDisconnectReport),
}

#[derive(Debug)]
struct ClientConnectReport {
    steam_id_64: String,
    client_ip: String,
    client_port: u32,
    backend_server_id: String,
}

#[derive(Debug)]
struct ClientDisconnectReport {
    steam_id_64: String,
}

impl DaemonClientHandle {
    pub fn status(&self) -> DaemonClientStatus {
        DaemonClientStatus::try_from(self.inner.status.load(Ordering::Relaxed))
            .unwrap_or(DaemonClientStatus::Stopped)
    }

    fn set_status(&self, s: DaemonClientStatus) {
        self.inner.status.store(s as u8, Ordering::Relaxed);
    }

    pub fn state(&self) -> &Arc<ProxyState> {
        &self.inner.state
    }

    /// Queue a client connect report for the daemon.  Best-effort: if the
    /// channel is closed the report is silently dropped.
    pub fn report_client_connect(
        &self,
        steam_id_64: &str,
        client_ip: &str,
        client_port: u32,
        backend_server_id: &str,
    ) {
        let _ = self.inner.report_tx.send(ClientReport::Connect(ClientConnectReport {
            steam_id_64: steam_id_64.to_string(),
            client_ip: client_ip.to_string(),
            client_port,
            backend_server_id: backend_server_id.to_string(),
        }));
    }

    /// Queue a client disconnect report for the daemon.
    pub fn report_client_disconnect(&self, steam_id_64: &str) {
        let _ = self.inner.report_tx.send(ClientReport::Disconnect(ClientDisconnectReport {
            steam_id_64: steam_id_64.to_string(),
        }));
    }

    pub fn request_stop(&self) {
        self.inner.stop.store(true, Ordering::Release);
    }

    fn is_stop_requested(&self) -> bool {
        self.inner.stop.load(Ordering::Acquire)
    }
}

// ── Spawn ────────────────────────────────────────────────────────────

/// Create the handle and spawn the background gRPC client thread.
pub fn spawn_daemon_client(
    config: Arc<ArcSwap<Config>>,
    state: Arc<ProxyState>,
    mut sessions: SessionStore,
    listener: Arc<UdpSocket>,
) -> DaemonClientHandle {
    let (report_tx, report_rx) = tokio::sync::mpsc::unbounded_channel();

    // Wire session removal → disconnect reports.
    // When SessionStore.remove() is called, it sends the SteamID64 through
    // `disconnect_tx`.  A bridge task converts those into ClientReport::Disconnect
    // messages on the main report channel.
    let (disconnect_tx, mut disconnect_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
    sessions.set_disconnect_tx(disconnect_tx);
    let report_tx_clone = report_tx.clone();
    tokio::spawn(async move {
        while let Some(steam_id) = disconnect_rx.recv().await {
            let _ = report_tx_clone.send(ClientReport::Disconnect(ClientDisconnectReport {
                steam_id_64: steam_id.to_string(),
            }));
        }
    });

    let handle = DaemonClientHandle {
        inner: Arc::new(DaemonClientInner {
            state,
            status: AtomicU8::new(DaemonClientStatus::Stopped as u8),
            stop: AtomicBool::new(false),
            report_tx,
        }),
    };

    let h = handle.clone();
    let rt = tokio::runtime::Handle::current();

    std::thread::Builder::new()
        .name("daemon-client".into())
        .spawn(move || {
            rt.block_on(daemon_client_loop(h, config, sessions, listener, report_rx));
        })
        .expect("Failed to spawn daemon-client thread");

    info!("Daemon client thread spawned");
    handle
}

// ── Main loop (runs on dedicated OS thread via block_on) ─────────────

async fn daemon_client_loop(
    handle: DaemonClientHandle,
    config: Arc<ArcSwap<Config>>,
    sessions: SessionStore,
    listener: Arc<UdpSocket>,
    mut report_rx: tokio::sync::mpsc::UnboundedReceiver<ClientReport>,
) {
    loop {
        if handle.is_stop_requested() {
            info!("Daemon client: stop requested");
            handle.set_status(DaemonClientStatus::Stopped);
            return;
        }

        let cfg = config.load();
        let daemon_cfg = cfg.daemon.clone();

        handle.set_status(DaemonClientStatus::Connecting);
        info!("Daemon client: connecting to {}", daemon_cfg.address);

        match connect_and_run(&handle, &daemon_cfg, &sessions, &listener, &mut report_rx).await {
            Ok(()) => {
                info!("Daemon client: stream ended normally");
            }
            Err(e) => {
                warn!("Daemon client: connection error: {}", e);
            }
        }

        handle.inner.state.set_daemon_connected(false);
        handle.set_status(DaemonClientStatus::Reconnecting);
        metrics::gauge!("daemon_connected").set(0.0);
        metrics::counter!("daemon_reconnects_total").increment(1);

        info!(
            "Daemon client: reconnecting in {}s",
            RECONNECT_DELAY.as_secs()
        );

        // Interruptible sleep so we can stop quickly.
        let deadline = tokio::time::Instant::now() + RECONNECT_DELAY;
        loop {
            if handle.is_stop_requested() {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

// ── Connect + register + subscribe ───────────────────────────────────

async fn connect_and_run(
    handle: &DaemonClientHandle,
    daemon_cfg: &DaemonConfig,
    sessions: &SessionStore,
    listener: &Arc<UdpSocket>,
    report_rx: &mut tokio::sync::mpsc::UnboundedReceiver<ClientReport>,
) -> anyhow::Result<()> {
    let channel = build_channel(daemon_cfg).await?;
    let mut client = proto::proxy_service_client::ProxyServiceClient::new(channel);

    // ── RegisterProxy ────────────────────────────────────────────────
    let register_resp = client
        .register_proxy(proto::RegisterProxyRequest {
            proxy_id: daemon_cfg.proxy_id.clone(),
            proxy_address: daemon_cfg.public_address.clone(),
        })
        .await?
        .into_inner();

    let session_id = register_resp.session_id;
    info!(
        "Daemon client: registered as '{}', session={}",
        daemon_cfg.proxy_id, session_id
    );

    // Apply initial config snapshot.
    if let Some(config) = register_resp.config {
        apply_full_config(handle.state(), &config);
    }

    handle.inner.state.set_daemon_connected(true);
    handle.set_status(DaemonClientStatus::Connected);
    metrics::gauge!("daemon_connected").set(1.0);

    // ── Re-report already-connected clients ──────────────────────────
    // On a fresh registration (first connect or reconnect after daemon
    // restart) the daemon's ProxyEntry has empty connected_steam_ids.
    // Re-report every session that already completed the handshake so
    // the daemon's player count and routing stay accurate.
    let existing = sessions.connected_clients_snapshot();
    if !existing.is_empty() {
        info!(
            "Daemon client: re-reporting {} already-connected client(s) to new session",
            existing.len()
        );
        for c in existing {
            if let Err(e) = client
                .report_client_connect(proto::ReportClientConnectRequest {
                    session_id: session_id.clone(),
                    steam_id_64: c.steam_id_64.to_string(),
                    client_ip: c.client_ip,
                    client_port: c.client_port as u32,
                    backend_server_id: c.backend_server_id,
                })
                .await
            {
                warn!("Daemon client: re-report connect failed: {}", e);
            }
        }
    }

    // ── Subscribe ────────────────────────────────────────────────────
    let mut stream = client
        .subscribe(proto::ProxySubscribeRequest {
            session_id: session_id.clone(),
        })
        .await?
        .into_inner();

    let mut report_client = client.clone();
    let report_session_id = session_id.clone();

    let transfer_engine = TransferEngine::new(
        sessions.clone(),
        listener.clone(),
        handle.state().clone(),
    );

    // ── Event loop ───────────────────────────────────────────────────
    loop {
        tokio::select! {
            event = stream.message() => {
                match event {
                    Ok(Some(proxy_event)) => {
                        metrics::counter!("daemon_events_received_total",
                            "event_type" => event_type_label(&proxy_event))
                            .increment(1);
                        handle_event(handle, &proxy_event, sessions, listener, &transfer_engine).await;
                    }
                    Ok(None) => {
                        info!("Daemon client: subscribe stream closed by daemon");
                        return Ok(());
                    }
                    Err(e) => {
                        warn!("Daemon client: subscribe stream error: {}", e);
                        return Err(e.into());
                    }
                }
            }
            report = report_rx.recv() => {
                match report {
                    Some(ClientReport::Connect(r)) => {
                        if let Err(e) = report_client.report_client_connect(
                            proto::ReportClientConnectRequest {
                                session_id: report_session_id.clone(),
                                steam_id_64: r.steam_id_64,
                                client_ip: r.client_ip,
                                client_port: r.client_port,
                                backend_server_id: r.backend_server_id,
                            }
                        ).await {
                            debug!("Daemon client: report_client_connect failed: {}", e);
                        }
                    }
                    Some(ClientReport::Disconnect(r)) => {
                        if let Err(e) = report_client.report_client_disconnect(
                            proto::ReportClientDisconnectRequest {
                                session_id: report_session_id.clone(),
                                steam_id_64: r.steam_id_64,
                            }
                        ).await {
                            debug!("Daemon client: report_client_disconnect failed: {}", e);
                        }
                    }
                    None => {}
                }
            }
        }

        if handle.is_stop_requested() {
            return Ok(());
        }
    }
}

// ── Channel / TLS setup ──────────────────────────────────────────────

async fn build_channel(cfg: &DaemonConfig) -> anyhow::Result<Channel> {
    let endpoint = if let Some(ref tls) = cfg.tls {
        let ca_pem = std::fs::read_to_string(&tls.ca_cert)
            .map_err(|e| anyhow::anyhow!("Failed to read CA cert '{}': {}", tls.ca_cert, e))?;
        let cert_pem = std::fs::read_to_string(&tls.cert)
            .map_err(|e| anyhow::anyhow!("Failed to read client cert '{}': {}", tls.cert, e))?;
        let key_pem = std::fs::read_to_string(&tls.key)
            .map_err(|e| anyhow::anyhow!("Failed to read client key '{}': {}", tls.key, e))?;

        let tls_config = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(ca_pem))
            .identity(Identity::from_pem(cert_pem, key_pem))
            .domain_name(&tls.server_name);

        Channel::from_shared(format!("https://{}", cfg.address))?
            .tls_config(tls_config)?
    } else {
        Channel::from_shared(format!("http://{}", cfg.address))?
    };

    let channel = endpoint
        .connect_timeout(Duration::from_secs(10))
        .connect()
        .await?;

    Ok(channel)
}

// ── Event handlers ───────────────────────────────────────────────────

async fn handle_event(
    handle: &DaemonClientHandle,
    event: &proto::ProxyEvent,
    sessions: &SessionStore,
    listener: &Arc<UdpSocket>,
    transfer_engine: &TransferEngine,
) {
    let state = handle.state();
    let Some(ref inner) = event.event else {
        return;
    };

    match inner {
        proto::proxy_event::Event::ServerStatus(update) => {
            debug!(
                "Daemon event: ServerStatusUpdate {} players={}/{}",
                update.server_id, update.player_count, update.max_players
            );

            state.update_server_status(
                &update.server_id,
                update.player_count,
                update.bot_count,
                update.max_players,
            );
        }

        proto::proxy_event::Event::ServerRemoved(update) => {
            info!("Daemon event: ServerRemovedUpdate {}", update.server_id);

            if let Some(removed) = state.remove_server(&update.server_id) {
                disconnect_backend_clients(
                    sessions,
                    listener,
                    removed.address,
                    &update.server_id,
                )
                .await;
            }
        }

        proto::proxy_event::Event::ServerConfig(update) => {
            if let Some(ref server) = update.server {
                debug!("Daemon event: ServerConfigUpdate {}", server.server_id);
                if let Some(info) = parse_backend_server(server) {
                    state.upsert_server(info);
                }
            }
        }

        proto::proxy_event::Event::RoutingRules(update) => {
            debug!(
                "Daemon event: RoutingRulesUpdate ({} rules)",
                update.rules.len()
            );
            let rules = update
                .rules
                .iter()
                .map(|r| RoutingRuleEntry {
                    steam_id_64: r.steam_id_64.clone(),
                    target_server_id: r.target_server_id.clone(),
                    priority: r.priority,
                    ttl_seconds: r.ttl_seconds,
                })
                .collect();
            state.set_routing_rules(rules);
        }

        proto::proxy_event::Event::FullConfig(update) => {
            if let Some(ref config) = update.config {
                debug!(
                    "Daemon event: FullConfigUpdate ({} servers)",
                    config.servers.len()
                );
                apply_full_config(state, config);
            }
        }

        proto::proxy_event::Event::ProxyList(update) => {
            debug!(
                "Daemon event: ProxyListUpdate ({} proxies)",
                update.proxies.len()
            );
            apply_proxy_list(state, &update.proxies);
        }

        proto::proxy_event::Event::TransferCmd(cmd) => {
            info!(
                "Daemon event: TransferCommand {} → {}",
                cmd.steam_id_64, cmd.target_server_id
            );

            let steam_id: u64 = match cmd.steam_id_64.parse() {
                Ok(id) => id,
                Err(_) => {
                    warn!("TransferCommand: invalid SteamID64 '{}'", cmd.steam_id_64);
                    return;
                }
            };

            match sessions.find_by_steam_id(steam_id) {
                Some(client_addr) => {
                    match transfer_engine
                        .execute_transfer(client_addr, &cmd.target_server_id)
                        .await
                    {
                        Ok(()) => {
                            info!(
                                "Transfer executed: {} ({}) → {}",
                                cmd.steam_id_64, client_addr, cmd.target_server_id
                            );
                        }
                        Err(e) => {
                            warn!(
                                "Transfer failed for {} ({}): {}",
                                cmd.steam_id_64, client_addr, e
                            );
                        }
                    }
                }
                None => {
                    warn!(
                        "TransferCommand: no session found for SteamID64 {}",
                        cmd.steam_id_64
                    );
                }
            }
        }
    }
}

// ── Helpers ──────────────────────────────────────────────────────────

fn apply_full_config(state: &ProxyState, config: &proto::ProxyConfig) {
    let servers: Vec<BackendServerInfo> = config
        .servers
        .iter()
        .filter_map(parse_backend_server)
        .collect();
    let server_count = servers.len();
    state.replace_all_servers(servers);

    if !config.default_server_id.is_empty() {
        state.set_default_server_id(&config.default_server_id);
    }
    if !config.offline_message.is_empty() {
        state.set_offline_message(&config.offline_message);
    }

    let rules: Vec<RoutingRuleEntry> = config
        .routing_rules
        .iter()
        .map(|r| RoutingRuleEntry {
            steam_id_64: r.steam_id_64.clone(),
            target_server_id: r.target_server_id.clone(),
            priority: r.priority,
            ttl_seconds: r.ttl_seconds,
        })
        .collect();
    let rule_count = rules.len();
    state.set_routing_rules(rules);

    apply_proxy_list(state, &config.proxies);

    info!(
        "Applied full config: {} servers, default='{}', {} routing rules, {} other proxies",
        server_count, config.default_server_id, rule_count, config.proxies.len()
    );
}

fn apply_proxy_list(state: &ProxyState, proxies: &[proto::ProxyInfo]) {
    let list: Vec<OtherProxy> = proxies
        .iter()
        .map(|p| OtherProxy {
            proxy_id: p.proxy_id.clone(),
            address: p.address.clone(),
        })
        .collect();
    state.set_other_proxies(list);
}

fn parse_backend_server(server: &proto::BackendServer) -> Option<BackendServerInfo> {
    let address = match server.address.parse::<std::net::SocketAddr>() {
        Ok(addr) => addr,
        Err(e) => {
            warn!(
                "Failed to parse server address '{}' for '{}': {}",
                server.address, server.server_id, e
            );
            return None;
        }
    };

    Some(BackendServerInfo {
        server_id: server.server_id.clone(),
        address,
        max_players: server.max_players,
        player_count: server.player_count,
        bot_count: server.bot_count,
        password: if server.password.is_empty() {
            None
        } else {
            Some(server.password.clone())
        },
    })
}

fn event_type_label(event: &proto::ProxyEvent) -> &'static str {
    match &event.event {
        Some(proto::proxy_event::Event::ServerStatus(_)) => "server_status",
        Some(proto::proxy_event::Event::ServerConfig(_)) => "server_config",
        Some(proto::proxy_event::Event::RoutingRules(_)) => "routing_rules",
        Some(proto::proxy_event::Event::FullConfig(_)) => "full_config",
        Some(proto::proxy_event::Event::TransferCmd(_)) => "transfer_cmd",
        Some(proto::proxy_event::Event::ServerRemoved(_)) => "server_removed",
        Some(proto::proxy_event::Event::ProxyList(_)) => "proxy_list",
        None => "unknown",
    }
}

/// Disconnect all clients connected to a backend that went offline.
async fn disconnect_backend_clients(
    sessions: &SessionStore,
    listener: &Arc<UdpSocket>,
    backend_addr: std::net::SocketAddr,
    backend_name: &str,
) {
    let clients = sessions.sessions_for_backend(backend_addr);
    if clients.is_empty() {
        return;
    }

    let reason = format!("Server '{}' went offline", backend_name);
    warn!(
        "Backend '{}' went offline — disconnecting {} client(s)",
        backend_name,
        clients.len()
    );

    for client_addr in &clients {
        if sessions.is_pending_retry(client_addr) {
            debug!(
                "Skipping pending-retry session {} during backend disconnect",
                client_addr
            );
            continue;
        }
        if let Some(session) = sessions.get_session(client_addr) {
            let out_seq = session
                .channel.last_backend_seq
                .load(Ordering::Relaxed)
                .wrapping_add(1);
            let in_ack = session.channel.last_client_seq.load(Ordering::Relaxed);
            let chal = session.channel.channel_challenge.load(Ordering::Relaxed);

            let pkt = build_channel_disconnect(out_seq, in_ack, &reason, chal);
            let _ = listener.send_to(&pkt, *client_addr).await;
        }

        sessions.remove(client_addr);
        metrics::counter!("disconnects_total", "reason" => "daemon_offline").increment(1);
        info!(
            "Disconnected client {} (backend {} offline)",
            client_addr, backend_name
        );
    }
}
