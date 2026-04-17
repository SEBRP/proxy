use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use tokio::net::UdpSocket;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Identity};
use tracing::{debug, info, warn};

use crate::config::{Config, DaemonConfig};
use crate::proto;
use crate::session::SessionStore;
use crate::transfer::TransferEngine;

use super::events::{apply_full_config, event_type_label, handle_event};
use super::{ClientReport, DaemonClientHandle, DaemonClientStatus};

const RECONNECT_DELAY: Duration = Duration::from_secs(5);

pub(crate) async fn daemon_client_loop(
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
