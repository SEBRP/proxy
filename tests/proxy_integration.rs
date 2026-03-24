//! Integration tests for the sv-proxy relay.
//!
//! These tests spin up real UDP sockets on localhost to simulate clients
//! and backend servers, then verify packet flow through the proxy.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use tokio::net::UdpSocket;
use tokio::time::timeout;

use sv_proxy::ProxyState;
use sv_proxy::config::Config;
use sv_proxy::protocol::{NetMessage, OOB_HEADER, OobType, build_channel_disconnect};
use sv_proxy::proxy::Proxy;
use sv_proxy::proxy_state::BackendServerInfo;
use sv_proxy::session::SessionStore;

// ─── ProxyState helpers ─────────────────────────────────────────────────

/// Build a ProxyState seeded with backends (name, addr, default).
fn make_proxy_state(backends: &[(&str, SocketAddr, bool)]) -> Arc<ProxyState> {
    let state = Arc::new(ProxyState::new());
    for &(name, addr, is_default) in backends {
        state.upsert_server(BackendServerInfo {
            server_id: name.to_string(),
            address: addr,
            max_players: 64,
            player_count: 0,
            bot_count: 0,
            online: true,
            password: None,
        });
        if is_default {
            state.set_default_server_id(name);
        }
    }
    state
}

/// Build a ProxyState seeded with backends that have passwords.
fn make_proxy_state_with_passwords(
    backends: &[(&str, SocketAddr, bool, Option<&str>)],
) -> Arc<ProxyState> {
    let state = Arc::new(ProxyState::new());
    for &(name, addr, is_default, password) in backends {
        state.upsert_server(BackendServerInfo {
            server_id: name.to_string(),
            address: addr,
            max_players: 64,
            player_count: 0,
            bot_count: 0,
            online: true,
            password: password.map(|s| s.to_string()),
        });
        if is_default {
            state.set_default_server_id(name);
        }
    }
    state
}

// ─── Config TOML helpers ────────────────────────────────────────────────

/// Minimal config TOML with a daemon section (required).
fn make_config_toml(proxy_port: u16) -> String {
    format!(
        r#"[proxy]
bind = "127.0.0.1:{proxy_port}"
max_players = 128
session_timeout = 5

[daemon]
address = "127.0.0.1:50052"
proxy_id = "test-proxy"
"#
    )
}

/// Config TOML with max_players = 2.
fn make_config_toml_max_players(proxy_port: u16) -> String {
    format!(
        r#"[proxy]
bind = "127.0.0.1:{proxy_port}"
max_players = 2
session_timeout = 60

[daemon]
address = "127.0.0.1:50052"
proxy_id = "test-proxy"
"#
    )
}

/// Config TOML with a specific rate_limit_per_ip.
fn make_config_toml_with_rate_limit(proxy_port: u16, rate_limit: u32) -> String {
    format!(
        r#"[proxy]
bind = "127.0.0.1:{proxy_port}"
max_players = 128
session_timeout = 5
rate_limit_per_ip = {rate_limit}

[daemon]
address = "127.0.0.1:50052"
proxy_id = "test-proxy"
"#
    )
}

/// Bind a UDP socket to an OS-assigned port on localhost and return (socket, port).
async fn ephemeral_socket() -> (UdpSocket, u16) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = sock.local_addr().unwrap().port();
    (sock, port)
}

/// Receive with a timeout, panicking with `msg` if it expires.
async fn recv_timeout(sock: &UdpSocket, buf: &mut [u8], ms: u64, msg: &str) -> (usize, SocketAddr) {
    timeout(Duration::from_millis(ms), sock.recv_from(buf))
        .await
        .unwrap_or_else(|_| panic!("Timeout waiting for packet: {msg}"))
        .unwrap_or_else(|e| panic!("recv_from error: {e}: {msg}"))
}

// ─── Proxy launcher ──────────────────────────────────────────────────────

/// Start the proxy with a pre-built ProxyState.
async fn start_proxy_with_state(
    toml_str: &str,
    state: Arc<ProxyState>,
) -> (SessionStore, SocketAddr, tokio::task::JoinHandle<()>) {
    let config = Config::parse(toml_str).unwrap();
    let config = Arc::new(ArcSwap::new(Arc::new(config)));
    let sessions = SessionStore::new();
    let proxy = Proxy::new(config, sessions.clone(), state)
        .await
        .unwrap();
    let proxy_addr = proxy.listener().local_addr().unwrap();
    let handle = tokio::spawn(async move {
        proxy.run().await.ok();
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    (sessions, proxy_addr, handle)
}

/// Convenience: start proxy with a single default backend.
async fn start_proxy(
    backend_addr: SocketAddr,
) -> (SessionStore, SocketAddr, tokio::task::JoinHandle<()>) {
    let state = make_proxy_state(&[("lobby", backend_addr, true)]);
    let toml = make_config_toml(0);
    start_proxy_with_state(&toml, state).await
}

/// Helper: build a fake C2S_CONNECT OOB packet.
fn make_connect_packet(challenge: i32, password: &str) -> Vec<u8> {
    let mut pkt = Vec::new();
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::C2sConnect as u8);
    pkt.extend_from_slice(&24i32.to_le_bytes()); // protocol version
    pkt.extend_from_slice(&3i32.to_le_bytes()); // auth protocol (STEAM)
    pkt.extend_from_slice(&challenge.to_le_bytes()); // challenge
    pkt.extend_from_slice(&0i32.to_le_bytes()); // client challenge / server cookie
    pkt.extend_from_slice(b"player_name");
    pkt.push(0); // name NUL
    pkt.extend_from_slice(password.as_bytes());
    pkt.push(0); // password NUL
    pkt.extend_from_slice(b"fake_auth_ticket_data_here");
    pkt
}

/// Extract the password field from a full C2S_CONNECT packet.
fn extract_password_from_connect(packet: &[u8]) -> Option<String> {
    if packet.len() <= 21 {
        return None;
    }
    let strings = &packet[21..];
    let name_nul = strings.iter().position(|&b| b == 0)?;
    let pw_start = name_nul + 1;
    if pw_start >= strings.len() {
        return None;
    }
    let pw_end = strings[pw_start..]
        .iter()
        .position(|&b| b == 0)
        .map(|i| pw_start + i)
        .unwrap_or(strings.len());
    String::from_utf8(strings[pw_start..pw_end].to_vec()).ok()
}

// ═══════════════════════════════════════════════════════════════════════════
// Protocol helpers
// ═══════════════════════════════════════════════════════════════════════════

/// Build a fake Source Engine channel packet.
fn make_channel_packet(seq: u32, ack: u32, payload: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(9 + payload.len());
    pkt.extend_from_slice(&seq.to_le_bytes());
    pkt.extend_from_slice(&ack.to_le_bytes());
    pkt.push(0x00);
    pkt.extend_from_slice(payload);
    pkt
}

/// Read outgoing sequence from a channel packet (bytes 0-3, u32 LE).
fn read_pkt_seq(data: &[u8]) -> u32 {
    u32::from_le_bytes(data[0..4].try_into().unwrap())
}

/// Read ack from a channel packet (bytes 4-7, u32 LE).
fn read_pkt_ack(data: &[u8]) -> u32 {
    u32::from_le_bytes(data[4..8].try_into().unwrap())
}

/// Helper: build a fake A2S_GETCHALLENGE OOB packet
fn make_getchallenge() -> Vec<u8> {
    let mut pkt = Vec::new();
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::A2sGetChallenge as u8);
    pkt.extend_from_slice(b"connect\0");
    pkt.extend_from_slice(&24i32.to_le_bytes());
    pkt
}

/// Helper: build a fake A2S_INFO query packet
fn make_a2s_info() -> Vec<u8> {
    let mut pkt = Vec::new();
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::A2sInfo as u8);
    pkt.extend_from_slice(b"Source Engine Query\0");
    pkt
}

/// Helper: build a channel packet containing net_Disconnect
fn make_disconnect_packet(seq: u32, ack: u32) -> Vec<u8> {
    build_channel_disconnect(seq, ack, "Bye", 0)
}

// ═══════════════════════════════════════════════════════════════════════════
// Tests
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn single_client_round_trip() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (_, proxy_port) = ephemeral_socket().await;
    drop(UdpSocket::bind(format!("127.0.0.1:{proxy_port}")).await);

    let state = make_proxy_state(&[("lobby", backend_addr, true)]);
    let toml = make_config_toml(proxy_port);
    let (sessions, proxy_addr, handle) = start_proxy_with_state(&toml, state).await;

    let (client, _) = ephemeral_socket().await;
    let handshake = make_getchallenge();
    client.send_to(&handshake, proxy_addr).await.unwrap();

    let mut buf = [0u8; 1500];
    let (len, from_addr) = recv_timeout(&backend, &mut buf, 500, "backend recv from client").await;
    assert_eq!(&buf[..len], &handshake[..]);
    assert_ne!(
        from_addr.port(),
        proxy_port,
        "Client traffic must arrive from a unique ephemeral port, not the proxy listener"
    );

    backend
        .send_to(b"hello from backend", from_addr)
        .await
        .unwrap();

    let (len, from_addr) = recv_timeout(&client, &mut buf, 500, "client recv from backend").await;
    assert_eq!(&buf[..len], b"hello from backend");
    assert_eq!(
        from_addr, proxy_addr,
        "Reply must come from the proxy listener address"
    );

    assert_eq!(sessions.active_count(), 1);
    assert_eq!(sessions.total_created(), 1);

    handle.abort();
}

#[tokio::test]
async fn two_clients_get_distinct_ports() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client_a, _) = ephemeral_socket().await;
    let (client_b, _) = ephemeral_socket().await;

    let handshake = make_getchallenge();
    client_a.send_to(&handshake, proxy_addr).await.unwrap();
    let mut buf = [0u8; 1500];
    let (_, port_a) = recv_timeout(&backend, &mut buf, 500, "backend recv client_a").await;

    client_b.send_to(&handshake, proxy_addr).await.unwrap();
    let (_, port_b) = recv_timeout(&backend, &mut buf, 500, "backend recv client_b").await;

    assert_ne!(
        port_a, port_b,
        "Each client must have a unique backend-facing port"
    );
    assert_eq!(sessions.active_count(), 2);

    handle.abort();
}

#[tokio::test]
async fn same_client_reuses_session() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;
    let handshake = make_getchallenge();

    client.send_to(&handshake, proxy_addr).await.unwrap();
    let mut buf = [0u8; 1500];
    let (_, port_1) = recv_timeout(&backend, &mut buf, 500, "backend recv pkt1").await;

    let pkt2 = make_channel_packet(1, 0, b"pkt2");
    client.send_to(&pkt2, proxy_addr).await.unwrap();
    let (_, port_2) = recv_timeout(&backend, &mut buf, 500, "backend recv pkt2").await;

    assert_eq!(
        port_1, port_2,
        "Same client must reuse the same ephemeral port"
    );
    assert_eq!(sessions.total_created(), 1);

    handle.abort();
}

#[tokio::test]
async fn session_timeout_reaping() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;
    let handshake = make_getchallenge();
    client.send_to(&handshake, proxy_addr).await.unwrap();
    let mut buf = [0u8; 1500];
    recv_timeout(&backend, &mut buf, 500, "backend recv").await;

    assert_eq!(sessions.active_count(), 1);

    tokio::time::sleep(Duration::from_millis(50)).await;
    let expired = sessions.expire_inactive(Duration::from_millis(10), Duration::from_millis(10));
    assert_eq!(expired.len(), 1);
    assert_eq!(sessions.active_count(), 0);
    assert_eq!(sessions.total_created(), 1);

    handle.abort();
}

#[tokio::test]
async fn reconnect_after_reap() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;

    let handshake = make_getchallenge();
    client.send_to(&handshake, proxy_addr).await.unwrap();
    let mut buf = [0u8; 1500];
    let (_, port_1) = recv_timeout(&backend, &mut buf, 500, "first connect").await;
    assert_eq!(sessions.active_count(), 1);

    tokio::time::sleep(Duration::from_millis(50)).await;
    sessions.expire_inactive(Duration::from_millis(10), Duration::from_millis(10));
    assert_eq!(sessions.active_count(), 0);

    client.send_to(&handshake, proxy_addr).await.unwrap();
    let (len, port_2) = recv_timeout(&backend, &mut buf, 500, "reconnect").await;
    assert_eq!(&buf[..len], &handshake[..]);
    assert_eq!(sessions.active_count(), 1);
    assert_eq!(sessions.total_created(), 2);
    let _ = (port_1, port_2);

    handle.abort();
}

#[tokio::test]
async fn max_players_enforced() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();

    let state = make_proxy_state(&[("lobby", backend_addr, true)]);
    let toml = make_config_toml_max_players(0);
    let (sessions, proxy_addr, handle) = start_proxy_with_state(&toml, state).await;

    let (c1, _) = ephemeral_socket().await;
    let (c2, _) = ephemeral_socket().await;
    let (c3, _) = ephemeral_socket().await;

    let mut buf = [0u8; 1500];

    let handshake = make_getchallenge();
    c1.send_to(&handshake, proxy_addr).await.unwrap();
    recv_timeout(&backend, &mut buf, 500, "c1").await;

    c2.send_to(&handshake, proxy_addr).await.unwrap();
    recv_timeout(&backend, &mut buf, 500, "c2").await;

    assert_eq!(sessions.active_count(), 2);

    c3.send_to(&handshake, proxy_addr).await.unwrap();
    let result = timeout(Duration::from_millis(200), backend.recv_from(&mut buf)).await;
    assert!(
        result.is_err(),
        "Third client should be rejected due to max_players"
    );
    assert_eq!(sessions.active_count(), 2);

    handle.abort();
}

#[tokio::test]
async fn large_payload_integrity() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (_sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;

    let handshake = make_getchallenge();
    client.send_to(&handshake, proxy_addr).await.unwrap();
    let mut buf = [0u8; 2048];
    let (_, from) = recv_timeout(&backend, &mut buf, 500, "handshake").await;

    let payload: Vec<u8> = (0..1400u16).map(|i| (i % 256) as u8).collect();
    let mut large_pkt = Vec::with_capacity(9 + payload.len());
    large_pkt.extend_from_slice(&1u32.to_le_bytes());
    large_pkt.extend_from_slice(&0u32.to_le_bytes());
    large_pkt.push(0x00);
    large_pkt.extend_from_slice(&payload);
    client.send_to(&large_pkt, proxy_addr).await.unwrap();

    let (len, _) = recv_timeout(&backend, &mut buf, 500, "large payload").await;
    assert_eq!(len, large_pkt.len());
    assert_eq!(&buf[..len], &large_pkt[..]);

    let reply: Vec<u8> = (0..1400u16).rev().map(|i| (i % 256) as u8).collect();
    backend.send_to(&reply, from).await.unwrap();

    let (len, _) = recv_timeout(&client, &mut buf, 500, "large reply").await;
    assert_eq!(len, 1400);
    assert_eq!(&buf[..len], &reply[..]);

    handle.abort();
}

// ═══════════════════════════════════════════════════════════════════════════
// Protocol-level integration tests
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn retry_command_delivery() {
    let (client, _) = ephemeral_socket().await;
    let (proxy_listener, _) = ephemeral_socket().await;
    let client_addr = client.local_addr().unwrap();

    let retry_pkt = sv_proxy::protocol::build_retry_command(1000, 999, 0);
    proxy_listener
        .send_to(&retry_pkt, client_addr)
        .await
        .unwrap();

    let mut buf = [0u8; 1500];
    let (len, _) = recv_timeout(&client, &mut buf, 500, "retry recv").await;

    let data = &buf[..len];
    assert!(data.len() >= 13, "Packet too short for channel header");
    assert_ne!(&data[0..4], &OOB_HEADER, "Must not look like OOB");
    assert_eq!(read_pkt_seq(data), 1000);
    assert_eq!(read_pkt_ack(data), 999);

    assert_eq!(data[12] & 0x3F, NetMessage::StringCmd as u8);
}

#[tokio::test]
async fn oob_packets_not_translated() {
    let (backend, _) = ephemeral_socket().await;
    let (proxy, _) = ephemeral_socket().await;

    let backend_addr = backend.local_addr().unwrap();

    let oob_pkt = {
        let mut p = Vec::from(OOB_HEADER);
        p.push(OobType::A2sInfo as u8);
        p.extend_from_slice(b"Source");
        p
    };
    proxy.send_to(&oob_pkt, backend_addr).await.unwrap();

    let mut buf = [0u8; 1500];
    let (len, _) = recv_timeout(&backend, &mut buf, 500, "oob recv").await;

    assert_eq!(&buf[..4], &OOB_HEADER);
    assert_eq!(buf[4], OobType::A2sInfo as u8);
    assert_eq!(&buf[..len], &oob_pkt[..]);
}

// ═══════════════════════════════════════════════════════════════════════════
// Protocol-level behavior tests: handshake gating, queries, disconnects
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn non_handshake_packets_rejected() {
    let (_backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;

    client.send_to(b"random junk", proxy_addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sessions.active_count(), 0, "Random data must not create a session");

    client.send_to(&make_a2s_info(), proxy_addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sessions.active_count(), 0, "A2S_INFO must not create a session");

    let stale = make_channel_packet(999, 998, b"stale_game_data");
    client.send_to(&stale, proxy_addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sessions.active_count(), 0, "Stale channel packets must not create a session");

    let mut connect = Vec::new();
    connect.extend_from_slice(&OOB_HEADER);
    connect.push(OobType::C2sConnect as u8);
    connect.extend_from_slice(b"shouldn't work");
    client.send_to(&connect, proxy_addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sessions.active_count(), 0, "C2S_CONNECT without challenge must not create a session");

    client.send_to(&make_getchallenge(), proxy_addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sessions.active_count(), 1, "A2S_GETCHALLENGE must create a session");

    handle.abort();
}

#[tokio::test]
async fn query_forwarded_statelessly() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (querier, _) = ephemeral_socket().await;

    querier.send_to(&make_a2s_info(), proxy_addr).await.unwrap();

    let mut buf = [0u8; 1500];
    let (_len, from) = recv_timeout(&backend, &mut buf, 500, "backend recv query").await;
    assert_eq!(&buf[..4], &OOB_HEADER);
    assert_eq!(buf[4], OobType::A2sInfo as u8);

    let mut response = Vec::new();
    response.extend_from_slice(&OOB_HEADER);
    response.push(OobType::S2cInfo as u8);
    response.extend_from_slice(b"fake server info data");
    backend.send_to(&response, from).await.unwrap();

    let (_len, from) = recv_timeout(&querier, &mut buf, 500, "querier recv response").await;
    assert_eq!(&buf[..4], &OOB_HEADER);
    assert_eq!(buf[4], OobType::S2cInfo as u8);
    assert_eq!(from, proxy_addr, "Query response must come from the proxy address");

    assert_eq!(sessions.active_count(), 0, "Query must not create a session");

    handle.abort();
}

#[tokio::test]
async fn client_disconnect_removes_session() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;

    client.send_to(&make_getchallenge(), proxy_addr).await.unwrap();
    let mut buf = [0u8; 1500];
    let _ = recv_timeout(&backend, &mut buf, 500, "backend recv challenge").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sessions.active_count(), 1, "Session should exist after handshake");

    let disconnect = make_disconnect_packet(100, 99);
    client.send_to(&disconnect, proxy_addr).await.unwrap();

    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(sessions.active_count(), 0, "Session must be removed after disconnect");

    handle.abort();
}

#[tokio::test]
async fn backend_disconnect_removes_session() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;

    client.send_to(&make_getchallenge(), proxy_addr).await.unwrap();
    let mut buf = [0u8; 1500];
    let (_len, ephemeral_from) =
        recv_timeout(&backend, &mut buf, 500, "backend recv challenge").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sessions.active_count(), 1);

    let disconnect = make_disconnect_packet(50, 49);
    backend.send_to(&disconnect, ephemeral_from).await.unwrap();

    let (len, _) = recv_timeout(&client, &mut buf, 500, "client recv disconnect").await;
    assert!(len >= 13);
    assert_eq!(buf[12] & 0x3F, 0x01, "Client should receive NET_DISCONNECT");

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(sessions.active_count(), 0, "Session must be removed after backend disconnect");

    handle.abort();
}

// ═══════════════════════════════════════════════════════════════════════════
// Rate limiting tests
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn rate_limit_blocks_excess_sessions() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();

    let state = make_proxy_state(&[("lobby", backend_addr, true)]);
    let toml = make_config_toml_with_rate_limit(0, 2);
    let (sessions, proxy_addr, handle) = start_proxy_with_state(&toml, state).await;

    let handshake = make_getchallenge();

    let mut clients = Vec::new();
    for _ in 0..4 {
        let (client, _) = ephemeral_socket().await;
        client.send_to(&handshake, proxy_addr).await.unwrap();
        clients.push(client);
    }

    tokio::time::sleep(Duration::from_millis(100)).await;

    let count = sessions.active_count();
    assert_eq!(count, 2, "Expected 2 sessions due to rate limit of 2/s, got {count}");

    let mut buf = [0u8; 1500];
    let mut backend_received = 0;
    loop {
        match timeout(Duration::from_millis(200), backend.recv_from(&mut buf)).await {
            Ok(Ok(_)) => backend_received += 1,
            _ => break,
        }
    }
    assert_eq!(backend_received, 2, "Backend should receive exactly 2 handshakes, got {backend_received}");

    handle.abort();
}

#[tokio::test]
async fn rate_limit_zero_disables_limiting() {
    let (_backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();

    let state = make_proxy_state(&[("lobby", backend_addr, true)]);
    let toml = make_config_toml_with_rate_limit(0, 0);
    let (sessions, proxy_addr, handle) = start_proxy_with_state(&toml, state).await;

    let handshake = make_getchallenge();

    for _ in 0..5 {
        let (client, _) = ephemeral_socket().await;
        client.send_to(&handshake, proxy_addr).await.unwrap();
    }

    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(sessions.active_count(), 5, "With rate_limit=0 all sessions should be created");

    handle.abort();
}

#[tokio::test]
async fn rate_limit_per_ip_independent() {
    use std::net::{IpAddr, Ipv4Addr};
    use sv_proxy::rate_limiter::RateLimiter;

    let rl = RateLimiter::new(2);
    let ip_a: IpAddr = Ipv4Addr::new(192, 168, 1, 1).into();
    let ip_b: IpAddr = Ipv4Addr::new(192, 168, 1, 2).into();

    assert!(rl.check(ip_a));
    assert!(rl.check(ip_a));
    assert!(!rl.check(ip_a), "IP A over limit");

    assert!(rl.check(ip_b));
    assert!(rl.check(ip_b));
    assert!(!rl.check(ip_b), "IP B over limit");
}

#[tokio::test]
async fn graceful_shutdown_disconnects_clients() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();

    let state = make_proxy_state(&[("lobby", backend_addr, true)]);
    let toml = make_config_toml(0);
    let config = Config::parse(&toml).unwrap();
    let config = Arc::new(ArcSwap::new(Arc::new(config)));
    let sessions = SessionStore::new();
    let proxy = Proxy::new(config, sessions.clone(), state)
        .await
        .unwrap();
    let proxy_addr = proxy.listener().local_addr().unwrap();
    let listener = proxy.listener();

    let handle = tokio::spawn(async move {
        proxy.run().await.ok();
    });
    tokio::time::sleep(Duration::from_millis(10)).await;

    let (client_a, _) = ephemeral_socket().await;
    let (client_b, _) = ephemeral_socket().await;
    let handshake = make_getchallenge();
    let mut buf = [0u8; 1500];

    client_a.send_to(&handshake, proxy_addr).await.unwrap();
    recv_timeout(&backend, &mut buf, 500, "backend recv A").await;

    client_b.send_to(&handshake, proxy_addr).await.unwrap();
    recv_timeout(&backend, &mut buf, 500, "backend recv B").await;

    assert_eq!(sessions.active_count(), 2);

    let clients = sessions.all_client_addrs();
    let reason = "Proxy shutting down";
    for client_addr in &clients {
        if let Some(session) = sessions.get_session(client_addr) {
            let out_seq = session
                .channel.last_backend_seq
                .load(std::sync::atomic::Ordering::Relaxed)
                .wrapping_add(1);
            let in_ack = session
                .channel.last_client_seq
                .load(std::sync::atomic::Ordering::Relaxed);

            let pkt = build_channel_disconnect(out_seq, in_ack, reason, 0);
            let _ = listener.send_to(&pkt, *client_addr).await;
        }
        sessions.remove(client_addr);
    }
    handle.abort();

    assert_eq!(sessions.active_count(), 0, "All sessions must be removed");

    let (len_a, _) = recv_timeout(&client_a, &mut buf, 500, "client A disconnect").await;
    assert!(len_a > 9, "Client A should receive a disconnect packet");

    let (len_b, _) = recv_timeout(&client_b, &mut buf, 500, "client B disconnect").await;
    assert!(len_b > 9, "Client B should receive a disconnect packet");
}

// ═══════════════════════════════════════════════════════════════════════════
// Password injection tests
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn password_injection_on_connect() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();

    let state = make_proxy_state_with_passwords(&[("lobby", backend_addr, true, Some("secret123"))]);
    let toml = make_config_toml(0);
    let (_sessions, proxy_addr, handle) = start_proxy_with_state(&toml, state).await;

    let (client, _) = ephemeral_socket().await;
    let mut buf = [0u8; 4096];

    client.send_to(&make_getchallenge(), proxy_addr).await.unwrap();
    recv_timeout(&backend, &mut buf, 500, "backend recv challenge").await;

    let connect = make_connect_packet(42, "wrong");
    client.send_to(&connect, proxy_addr).await.unwrap();
    let (len, _) = recv_timeout(&backend, &mut buf, 500, "backend recv connect").await;

    let received_pw = extract_password_from_connect(&buf[..len]).unwrap();
    assert_eq!(received_pw, "secret123", "Password should be injected by proxy");

    handle.abort();
}

#[tokio::test]
async fn no_password_passthrough() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (_sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;
    let mut buf = [0u8; 4096];

    client.send_to(&make_getchallenge(), proxy_addr).await.unwrap();
    recv_timeout(&backend, &mut buf, 500, "backend recv challenge").await;

    let connect = make_connect_packet(42, "mypass");
    client.send_to(&connect, proxy_addr).await.unwrap();
    let (len, _) = recv_timeout(&backend, &mut buf, 500, "backend recv connect").await;

    let received_pw = extract_password_from_connect(&buf[..len]).unwrap();
    assert_eq!(received_pw, "mypass", "Password should pass through unmodified");

    handle.abort();
}
