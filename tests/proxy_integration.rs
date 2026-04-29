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
use sv_proxy::session::{SessionPhase, SessionStore};
use sv_proxy::state::BackendServerInfo;

// ─── Helpers ────────────────────────────────────────────────────────────────

/// Build a ProxyState seeded with backends (server_id, addr, is_default, password).
fn make_proxy_state(backends: &[(&str, SocketAddr, bool, Option<&str>)]) -> Arc<ProxyState> {
    let state = Arc::new(ProxyState::new());
    for &(name, addr, is_default, password) in backends {
        state.upsert_server(BackendServerInfo {
            server_id: name.to_string(),
            address: addr,
            max_players: 64,
            player_count: 0,
            bot_count: 0,
            password: password.map(|s| s.to_string()),
        });
        if is_default {
            state.set_default_server_id(name);
        }
    }
    state
}

fn make_config_toml(proxy_port: u16) -> String {
    format!(
        r#"[proxy]
bind = "127.0.0.1:{proxy_port}"
max_players = 128
session_timeout = 5

[daemon]
address = "127.0.0.1:50052"
proxy_id = "test-proxy"
public_address = "127.0.0.1:{proxy_port}"
"#
    )
}

fn make_config_toml_max_players(proxy_port: u16, max: u32) -> String {
    format!(
        r#"[proxy]
bind = "127.0.0.1:{proxy_port}"
max_players = {max}
session_timeout = 60

[daemon]
address = "127.0.0.1:50052"
proxy_id = "test-proxy"
public_address = "127.0.0.1:{proxy_port}"
"#
    )
}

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
public_address = "127.0.0.1:{proxy_port}"
"#
    )
}

/// Bind a UDP socket to an OS-assigned port on localhost.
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

/// Start the proxy with a pre-built ProxyState.
async fn start_proxy_with_state(
    toml_str: &str,
    state: Arc<ProxyState>,
) -> (SessionStore, SocketAddr, tokio::task::JoinHandle<()>) {
    let config = Config::parse(toml_str).unwrap();
    let config = Arc::new(ArcSwap::new(Arc::new(config)));
    let sessions = SessionStore::new();
    let proxy = Proxy::new(config, sessions.clone(), state).await.unwrap();
    let proxy_addr = proxy.listener().local_addr().unwrap();
    let handle = tokio::spawn(async move {
        proxy.run().await.ok();
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    (sessions, proxy_addr, handle)
}

/// Start proxy with a single default backend, no password.
async fn start_proxy(
    backend_addr: SocketAddr,
) -> (SessionStore, SocketAddr, tokio::task::JoinHandle<()>) {
    let state = make_proxy_state(&[("lobby", backend_addr, true, None)]);
    start_proxy_with_state(&make_config_toml(0), state).await
}

fn make_getchallenge() -> Vec<u8> {
    let mut pkt = Vec::from(OOB_HEADER);
    pkt.push(OobType::A2sGetChallenge as u8);
    pkt.extend_from_slice(b"connect\0");
    pkt.extend_from_slice(&24i32.to_le_bytes());
    pkt
}

fn make_a2s_info() -> Vec<u8> {
    let mut pkt = Vec::from(OOB_HEADER);
    pkt.push(OobType::A2sInfo as u8);
    pkt.extend_from_slice(b"Source Engine Query\0");
    pkt
}

fn make_channel_packet(seq: u32, ack: u32, payload: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(9 + payload.len());
    pkt.extend_from_slice(&seq.to_le_bytes());
    pkt.extend_from_slice(&ack.to_le_bytes());
    pkt.push(0x00);
    pkt.extend_from_slice(payload);
    pkt
}

/// Build a fake C2S_CONNECT OOB packet with a well-formed auth ticket so
/// `extract_steam_id_64_from_packet` succeeds.
fn make_connect_packet(challenge: i32, password: &str) -> Vec<u8> {
    // A fake but structurally valid Steam auth ticket: SteamID64 at offset 0
    // followed by padding to reach the minimum length of 12 bytes.
    let steam_id: u64 = 0x0110000100000001; // universe=1, type=1, instance=1, id=1
    let mut ticket = Vec::with_capacity(12);
    ticket.extend_from_slice(&steam_id.to_le_bytes()); // 8 bytes
    ticket.extend_from_slice(&[0u8; 4]);               // 4 bytes padding → total 12

    let mut pkt = Vec::from(OOB_HEADER);
    pkt.push(OobType::C2sConnect as u8);
    pkt.extend_from_slice(&24i32.to_le_bytes()); // protocol version
    pkt.extend_from_slice(&3i32.to_le_bytes());  // auth protocol (STEAM)
    pkt.extend_from_slice(&challenge.to_le_bytes());
    pkt.extend_from_slice(&0i32.to_le_bytes());  // client challenge
    pkt.extend_from_slice(b"player_name\0");
    pkt.extend_from_slice(password.as_bytes());
    pkt.push(0);
    pkt.extend_from_slice(b"24\0");              // game_version\0
    pkt.extend_from_slice(&(ticket.len() as u16).to_le_bytes()); // ticket_len u16 LE
    pkt.extend_from_slice(&ticket);
    pkt
}

/// Extract the password field from a C2S_CONNECT packet.
/// Layout: OOB_HEADER(4) + type(1) + proto_ver(4) + auth(4) + challenge(4) + client_chal(4)
///         = 21 bytes before the name string.
fn extract_password_from_connect(packet: &[u8]) -> Option<String> {
    let strings = packet.get(21..)?;
    let name_nul = strings.iter().position(|&b| b == 0)?;
    let pw_start = name_nul + 1;
    let pw_end = strings
        .get(pw_start..)?
        .iter()
        .position(|&b| b == 0)
        .map(|i| pw_start + i)
        .unwrap_or(strings.len());
    String::from_utf8(strings[pw_start..pw_end].to_vec()).ok()
}

// ═══════════════════════════════════════════════════════════════════════════
// Session lifecycle
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn single_client_round_trip() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;
    let handshake = make_getchallenge();
    client.send_to(&handshake, proxy_addr).await.unwrap();

    let mut buf = [0u8; 1500];
    let (len, from) = recv_timeout(&backend, &mut buf, 500, "backend recv handshake").await;
    assert_eq!(&buf[..len], &handshake[..]);
    assert_ne!(
        from.port(),
        proxy_addr.port(),
        "traffic must arrive from an ephemeral port"
    );

    backend.send_to(b"hello from backend", from).await.unwrap();
    let (len, from) = recv_timeout(&client, &mut buf, 500, "client recv reply").await;
    assert_eq!(&buf[..len], b"hello from backend");
    assert_eq!(from, proxy_addr, "reply must come from proxy listener");

    assert_eq!(sessions.active_count(), 1);
    handle.abort();
}

#[tokio::test]
async fn two_clients_get_distinct_backend_ports() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client_a, _) = ephemeral_socket().await;
    let (client_b, _) = ephemeral_socket().await;
    let handshake = make_getchallenge();
    let mut buf = [0u8; 1500];

    client_a.send_to(&handshake, proxy_addr).await.unwrap();
    let (_, port_a) = recv_timeout(&backend, &mut buf, 500, "backend recv A").await;

    client_b.send_to(&handshake, proxy_addr).await.unwrap();
    let (_, port_b) = recv_timeout(&backend, &mut buf, 500, "backend recv B").await;

    assert_ne!(
        port_a, port_b,
        "each client must have a unique backend-facing port"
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
    let mut buf = [0u8; 1500];

    client
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    let (_, port_1) = recv_timeout(&backend, &mut buf, 500, "pkt1").await;

    client
        .send_to(&make_channel_packet(1, 0, b"data"), proxy_addr)
        .await
        .unwrap();
    let (_, port_2) = recv_timeout(&backend, &mut buf, 500, "pkt2").await;

    assert_eq!(
        port_1, port_2,
        "same client must reuse the same ephemeral port"
    );
    assert_eq!(
        sessions.active_count(),
        1,
        "must not create a second session"
    );
    handle.abort();
}

#[tokio::test]
async fn session_timeout_reaping() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;
    client
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    let mut buf = [0u8; 1500];
    recv_timeout(&backend, &mut buf, 500, "backend recv").await;
    assert_eq!(sessions.active_count(), 1);

    // Transition to Active so expire_inactive uses the idle timeout (not the phase deadline).
    let client_addr = client.local_addr().unwrap();
    if let Some(session) = sessions.get_session(&client_addr) {
        session.transition(SessionPhase::Active);
    }

    tokio::time::sleep(Duration::from_millis(50)).await;
    let expired = sessions.expire_inactive(Duration::from_millis(10));
    assert_eq!(expired.len(), 1);
    assert_eq!(sessions.active_count(), 0);
    handle.abort();
}

#[tokio::test]
async fn reconnect_after_reap() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;
    let handshake = make_getchallenge();
    let mut buf = [0u8; 1500];

    client.send_to(&handshake, proxy_addr).await.unwrap();
    recv_timeout(&backend, &mut buf, 500, "first connect").await;

    // Transition to Active so expire_inactive uses the idle timeout (not the phase deadline).
    let client_addr = client.local_addr().unwrap();
    if let Some(session) = sessions.get_session(&client_addr) {
        session.transition(SessionPhase::Active);
    }

    tokio::time::sleep(Duration::from_millis(50)).await;
    sessions.expire_inactive(Duration::from_millis(10));
    assert_eq!(sessions.active_count(), 0);

    client.send_to(&handshake, proxy_addr).await.unwrap();
    let (len, _) = recv_timeout(&backend, &mut buf, 500, "reconnect").await;
    assert_eq!(&buf[..len], &handshake[..]);
    assert_eq!(sessions.active_count(), 1);
    handle.abort();
}

#[tokio::test]
async fn client_disconnect_removes_session() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;
    client
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    let mut buf = [0u8; 1500];
    recv_timeout(&backend, &mut buf, 500, "backend recv").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sessions.active_count(), 1);

    client
        .send_to(&build_channel_disconnect(100, 99, "Bye", 0), proxy_addr)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        sessions.active_count(),
        0,
        "session must be removed after client disconnect"
    );
    handle.abort();
}

#[tokio::test]
async fn backend_disconnect_removes_session() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;
    client
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    let mut buf = [0u8; 1500];
    let (_, from) = recv_timeout(&backend, &mut buf, 500, "backend recv").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sessions.active_count(), 1);

    backend
        .send_to(&build_channel_disconnect(50, 49, "kick", 0), from)
        .await
        .unwrap();

    let (len, _) = recv_timeout(&client, &mut buf, 500, "client recv disconnect").await;
    assert!(len >= 13);
    assert_eq!(buf[12] & 0x3F, 0x01, "client should receive NET_DISCONNECT");

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        sessions.active_count(),
        0,
        "session must be removed after backend disconnect"
    );
    handle.abort();
}

// ═══════════════════════════════════════════════════════════════════════════
// Access control
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn non_handshake_packets_rejected() {
    let (_backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (sessions, proxy_addr, handle) = start_proxy(backend_addr).await;
    let (client, _) = ephemeral_socket().await;

    for pkt in [
        b"random junk".to_vec(),
        make_a2s_info(),
        make_channel_packet(999, 998, b"stale"),
    ] {
        client.send_to(&pkt, proxy_addr).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        sessions.active_count(),
        0,
        "no session must be created for non-handshake packets"
    );

    client
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        sessions.active_count(),
        1,
        "A2S_GETCHALLENGE must create a session"
    );

    handle.abort();
}

#[tokio::test]
async fn max_players_enforced() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let state = make_proxy_state(&[("lobby", backend_addr, true, None)]);
    let (sessions, proxy_addr, handle) =
        start_proxy_with_state(&make_config_toml_max_players(0, 2), state).await;

    let mut buf = [0u8; 1500];
    let handshake = make_getchallenge();

    let (c1, _) = ephemeral_socket().await;
    c1.send_to(&handshake, proxy_addr).await.unwrap();
    recv_timeout(&backend, &mut buf, 500, "c1").await;

    let (c2, _) = ephemeral_socket().await;
    c2.send_to(&handshake, proxy_addr).await.unwrap();
    recv_timeout(&backend, &mut buf, 500, "c2").await;

    assert_eq!(sessions.active_count(), 2);

    let (c3, _) = ephemeral_socket().await;
    c3.send_to(&handshake, proxy_addr).await.unwrap();
    let result = timeout(Duration::from_millis(200), backend.recv_from(&mut buf)).await;
    assert!(
        result.is_err(),
        "third client must be rejected at max_players"
    );
    assert_eq!(sessions.active_count(), 2);

    handle.abort();
}

#[tokio::test]
async fn rate_limit_blocks_excess_connections() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let state = make_proxy_state(&[("lobby", backend_addr, true, None)]);
    let (sessions, proxy_addr, handle) =
        start_proxy_with_state(&make_config_toml_with_rate_limit(0, 2), state).await;

    let handshake = make_getchallenge();
    for _ in 0..4 {
        let (client, _) = ephemeral_socket().await;
        client.send_to(&handshake, proxy_addr).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    let count = sessions.active_count();
    assert_eq!(
        count, 2,
        "rate limit of 2/s must cap sessions at 2, got {count}"
    );

    let mut buf = [0u8; 1500];
    let mut received = 0;
    loop {
        match timeout(Duration::from_millis(200), backend.recv_from(&mut buf)).await {
            Ok(Ok(_)) => received += 1,
            _ => break,
        }
    }
    assert_eq!(
        received, 2,
        "backend must receive exactly 2 handshakes, got {received}"
    );
    handle.abort();
}

// ═══════════════════════════════════════════════════════════════════════════
// Packet integrity
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn large_payload_integrity() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (_sessions, proxy_addr, handle) = start_proxy(backend_addr).await;
    let (client, _) = ephemeral_socket().await;

    client
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    let mut buf = [0u8; 2048];
    let (_, from) = recv_timeout(&backend, &mut buf, 500, "handshake").await;

    let payload: Vec<u8> = (0..1400u16).map(|i| (i % 256) as u8).collect();
    let large_pkt = make_channel_packet(1, 0, &payload);
    client.send_to(&large_pkt, proxy_addr).await.unwrap();

    let (len, _) = recv_timeout(&backend, &mut buf, 500, "large payload").await;
    assert_eq!(&buf[..len], &large_pkt[..]);

    let reply: Vec<u8> = (0..1400u16).rev().map(|i| (i % 256) as u8).collect();
    backend.send_to(&reply, from).await.unwrap();
    let (len, _) = recv_timeout(&client, &mut buf, 500, "large reply").await;
    assert_eq!(&buf[..len], &reply[..]);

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
    let (_, from) = recv_timeout(&backend, &mut buf, 500, "backend recv query").await;
    assert_eq!(buf[4], OobType::A2sInfo as u8);

    let mut response = Vec::from(OOB_HEADER);
    response.push(OobType::S2cInfo as u8);
    response.extend_from_slice(b"fake server info");
    backend.send_to(&response, from).await.unwrap();

    let (_, from) = recv_timeout(&querier, &mut buf, 500, "querier recv").await;
    assert_eq!(buf[4], OobType::S2cInfo as u8);
    assert_eq!(
        from, proxy_addr,
        "query response must come from proxy address"
    );
    assert_eq!(
        sessions.active_count(),
        0,
        "query must not create a session"
    );

    handle.abort();
}

#[tokio::test]
async fn retry_command_has_correct_seq_and_payload() {
    // Verify build_retry_command produces a channel packet with a "retry" StringCmd.
    let pkt = sv_proxy::protocol::build_retry_command(1000, 999, 0);
    assert_eq!(u32::from_le_bytes(pkt[0..4].try_into().unwrap()), 1000);
    assert_eq!(u32::from_le_bytes(pkt[4..8].try_into().unwrap()), 999);
    assert_eq!(pkt[12] & 0x3F, NetMessage::StringCmd as u8);
}

// ═══════════════════════════════════════════════════════════════════════════
// Password injection
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn password_injection_on_connect() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let state = make_proxy_state(&[("lobby", backend_addr, true, Some("secret123"))]);
    let (_sessions, proxy_addr, handle) = start_proxy_with_state(&make_config_toml(0), state).await;

    let (client, _) = ephemeral_socket().await;
    let mut buf = [0u8; 4096];

    client
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    recv_timeout(&backend, &mut buf, 500, "handshake").await;

    client
        .send_to(&make_connect_packet(42, "wrong"), proxy_addr)
        .await
        .unwrap();
    let (len, _) = recv_timeout(&backend, &mut buf, 500, "connect").await;
    assert_eq!(
        extract_password_from_connect(&buf[..len]).unwrap(),
        "secret123",
        "proxy must inject the server password"
    );
    handle.abort();
}

#[tokio::test]
async fn no_password_passthrough() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let (_sessions, proxy_addr, handle) = start_proxy(backend_addr).await;

    let (client, _) = ephemeral_socket().await;
    let mut buf = [0u8; 4096];

    client
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    recv_timeout(&backend, &mut buf, 500, "handshake").await;

    client
        .send_to(&make_connect_packet(42, "mypass"), proxy_addr)
        .await
        .unwrap();
    let (len, _) = recv_timeout(&backend, &mut buf, 500, "connect").await;
    assert_eq!(
        extract_password_from_connect(&buf[..len]).unwrap(),
        "mypass",
        "client password must pass through unmodified when server has no password"
    );
    handle.abort();
}

// ═══════════════════════════════════════════════════════════════════════════
// Graceful shutdown
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn graceful_shutdown_disconnects_clients() {
    let (backend, backend_port) = ephemeral_socket().await;
    let backend_addr: SocketAddr = format!("127.0.0.1:{backend_port}").parse().unwrap();
    let state = make_proxy_state(&[("lobby", backend_addr, true, None)]);

    let config = Config::parse(&make_config_toml(0)).unwrap();
    let config = Arc::new(ArcSwap::new(Arc::new(config)));
    let sessions = SessionStore::new();
    let proxy = Proxy::new(config, sessions.clone(), state).await.unwrap();
    let proxy_addr = proxy.listener().local_addr().unwrap();
    let listener = proxy.listener();
    let handle = tokio::spawn(async move {
        proxy.run().await.ok();
    });
    tokio::time::sleep(Duration::from_millis(10)).await;

    let (client_a, _) = ephemeral_socket().await;
    let (client_b, _) = ephemeral_socket().await;
    let mut buf = [0u8; 1500];

    client_a
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    recv_timeout(&backend, &mut buf, 500, "backend A").await;
    client_b
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    recv_timeout(&backend, &mut buf, 500, "backend B").await;
    assert_eq!(sessions.active_count(), 2);

    // Simulate graceful shutdown: disconnect each client then remove sessions.
    for addr in sessions.all_client_addrs() {
        if let Some(session) = sessions.get_session(&addr) {
            let out_seq = session
                .channel
                .last_backend_seq
                .load(std::sync::atomic::Ordering::Relaxed)
                .wrapping_add(1);
            let in_ack = session
                .channel
                .last_client_seq
                .load(std::sync::atomic::Ordering::Relaxed);
            let pkt = build_channel_disconnect(out_seq, in_ack, "Proxy shutting down", 0);
            let _ = listener.send_to(&pkt, addr).await;
        }
        sessions.remove(&addr);
    }
    handle.abort();

    assert_eq!(
        sessions.active_count(),
        0,
        "all sessions must be removed on shutdown"
    );

    let (len_a, _) = recv_timeout(&client_a, &mut buf, 500, "client A disconnect").await;
    assert!(len_a > 9, "client A should receive a disconnect packet");
    let (len_b, _) = recv_timeout(&client_b, &mut buf, 500, "client B disconnect").await;
    assert!(len_b > 9, "client B should receive a disconnect packet");
}
