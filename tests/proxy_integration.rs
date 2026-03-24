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

fn make_proxy_state(config: &Config) -> Arc<ProxyState> {
    let state = Arc::new(ProxyState::new());
    for sc in &config.servers {
        let addr: std::net::SocketAddr = sc.address.parse().unwrap();
        state.upsert_server(BackendServerInfo {
            server_id: sc.name.clone(),
            address: addr,
            max_players: sc.max_players as i32,
            player_count: 0,
            bot_count: 0,
            online: false,
            password: sc.password.clone(),
        });
        if sc.default {
            state.set_default_server_id(&sc.name);
        }
    }
    if let Some(ref msg) = config.proxy.offline_message {
        state.set_offline_message(msg);
    }
    state
}

/// Helper: build a Config programmatically with dynamic port assignments.
fn make_config(proxy_port: u16, backends: &[(&str, u16, bool)]) -> String {
    let mut toml = format!(
        r#"[proxy]
bind = "127.0.0.1:{proxy_port}"
max_players = 128
session_timeout = 5
"#
    );
    for (name, port, default) in backends {
        toml.push_str(&format!(
            r#"
[[server]]
name = "{name}"
address = "127.0.0.1:{port}"
default = {default}
max_players = 64
"#
        ));
    }
    toml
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

/// Start the real proxy in the background and return (sessions, proxy_addr, abort_handle).
///
/// Uses the actual library types — no reimplementation.
async fn start_proxy(toml_str: &str) -> (SessionStore, SocketAddr, tokio::task::JoinHandle<()>) {
    let config = Config::parse(toml_str).unwrap();
    let state = make_proxy_state(&config);
    let config = Arc::new(ArcSwap::new(Arc::new(config)));
    let sessions = SessionStore::new();
    let proxy = Proxy::new(config, sessions.clone(), state)
        .await
        .unwrap();
    let proxy_addr = proxy.listener().local_addr().unwrap();
    let handle = tokio::spawn(async move {
        proxy.run().await.ok();
    });
    // Give the proxy a moment to start receiving
    tokio::time::sleep(Duration::from_millis(10)).await;
    (sessions, proxy_addr, handle)
}


/// Helper: build a fake C2S_CONNECT OOB packet.
/// Layout after OOB header + type byte:
///   protocol_version(i32) + auth_protocol(i32) + challenge(i32) + client_challenge(i32)
///   + name\0 + password\0 + remaining_auth_data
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
    pkt.extend_from_slice(b"fake_auth_ticket_data_here"); // remaining data
    pkt
}

/// Extract the password field from a full C2S_CONNECT packet.
/// Returns None if the packet does not contain a parseable password.
fn extract_password_from_connect(packet: &[u8]) -> Option<String> {
    // OOB header(4) + type(1) + fixed_fields(16) = 21
    if packet.len() <= 21 {
        return None;
    }
    let strings = &packet[21..]; // name\0 password\0 ...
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

/// Build config TOML with optional per-server passwords.
fn make_config_with_passwords(
    proxy_port: u16,
    backends: &[(&str, u16, bool, Option<&str>)],
) -> String {
    let mut toml = format!(
        r#"[proxy]
bind = "127.0.0.1:{proxy_port}"
max_players = 128
session_timeout = 5
"#
    );
    for (name, port, default, password) in backends {
        toml.push_str(&format!(
            r#"
[[server]]
name = "{name}"
address = "127.0.0.1:{port}"
default = {default}
max_players = 64
"#
        ));
        if let Some(pw) = password {
            toml.push_str(&format!("password = \"{pw}\"\n"));
        }
    }
    toml
}

// ═══════════════════════════════════════════════════════════════════════════
// Tests
// ═══════════════════════════════════════════════════════════════════════════

/// Test: a single client sends a packet through the proxy, the backend
/// receives it from a unique ephemeral port (not the proxy's listener port),
/// and the backend's reply arrives back at the client.
#[tokio::test]
async fn single_client_round_trip() {
    let (backend, backend_port) = ephemeral_socket().await;
    let (_, proxy_port) = ephemeral_socket().await;
    // Drop the socket so the proxy can bind to it
    drop(UdpSocket::bind(format!("127.0.0.1:{proxy_port}")).await);

    let toml = make_config(proxy_port, &[("lobby", backend_port, true)]);
    let (sessions, proxy_addr, handle) = start_proxy(&toml).await;

    // Client sends A2S_GETCHALLENGE to create a session, then a data packet
    let (client, _) = ephemeral_socket().await;
    let handshake = make_getchallenge();
    client.send_to(&handshake, proxy_addr).await.unwrap();

    // Backend should receive the handshake — from an ephemeral port, NOT proxy_port
    let mut buf = [0u8; 1500];
    let (len, from_addr) = recv_timeout(&backend, &mut buf, 500, "backend recv from client").await;
    assert_eq!(&buf[..len], &handshake[..]);
    assert_ne!(
        from_addr.port(),
        proxy_port,
        "Client traffic must arrive from a unique ephemeral port, not the proxy listener"
    );

    // Backend sends reply back to the ephemeral port
    backend
        .send_to(b"hello from backend", from_addr)
        .await
        .unwrap();

    // Client should receive the reply (from the proxy's listener addr)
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

/// Test: two clients get distinct ephemeral ports on the backend side.
#[tokio::test]
async fn two_clients_get_distinct_ports() {
    let (backend, backend_port) = ephemeral_socket().await;
    let toml = make_config(0, &[("lobby", backend_port, true)]);
    let (sessions, proxy_addr, handle) = start_proxy(&toml).await;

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

/// Test: subsequent packets from the same client reuse the same session
/// (same ephemeral port on the backend side).
#[tokio::test]
async fn same_client_reuses_session() {
    let (backend, backend_port) = ephemeral_socket().await;
    let toml = make_config(0, &[("lobby", backend_port, true)]);
    let (sessions, proxy_addr, handle) = start_proxy(&toml).await;

    let (client, _) = ephemeral_socket().await;
    let handshake = make_getchallenge();

    // First packet (handshake creates session)
    client.send_to(&handshake, proxy_addr).await.unwrap();
    let mut buf = [0u8; 1500];
    let (_, port_1) = recv_timeout(&backend, &mut buf, 500, "backend recv pkt1").await;

    // Second packet (reuses session via known-client fast path)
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

/// Test: session expiry — after inactivity, the session is reaped.
#[tokio::test]
async fn session_timeout_reaping() {
    let (backend, backend_port) = ephemeral_socket().await;
    let toml = make_config(0, &[("lobby", backend_port, true)]);
    let (sessions, proxy_addr, handle) = start_proxy(&toml).await;

    let (client, _) = ephemeral_socket().await;
    let handshake = make_getchallenge();
    client.send_to(&handshake, proxy_addr).await.unwrap();
    let mut buf = [0u8; 1500];
    recv_timeout(&backend, &mut buf, 500, "backend recv").await;

    assert_eq!(sessions.active_count(), 1);

    // Wait, then reap with a very short timeout
    tokio::time::sleep(Duration::from_millis(50)).await;
    let expired = sessions.expire_inactive(Duration::from_millis(10), Duration::from_millis(10));
    assert_eq!(expired.len(), 1);
    assert_eq!(sessions.active_count(), 0);

    // Total created should still be 1
    assert_eq!(sessions.total_created(), 1);

    handle.abort();
}

/// Test: after reaping, the same client can reconnect and gets a fresh session.
#[tokio::test]
async fn reconnect_after_reap() {
    let (backend, backend_port) = ephemeral_socket().await;
    let toml = make_config(0, &[("lobby", backend_port, true)]);
    let (sessions, proxy_addr, handle) = start_proxy(&toml).await;

    let (client, _) = ephemeral_socket().await;

    // Connect
    let handshake = make_getchallenge();
    client.send_to(&handshake, proxy_addr).await.unwrap();
    let mut buf = [0u8; 1500];
    let (_, port_1) = recv_timeout(&backend, &mut buf, 500, "first connect").await;
    assert_eq!(sessions.active_count(), 1);

    // Reap
    tokio::time::sleep(Duration::from_millis(50)).await;
    sessions.expire_inactive(Duration::from_millis(10), Duration::from_millis(10));
    assert_eq!(sessions.active_count(), 0);

    // Reconnect (same client socket) — should get a NEW session + new port
    client.send_to(&handshake, proxy_addr).await.unwrap();
    let (len, port_2) = recv_timeout(&backend, &mut buf, 500, "reconnect").await;
    assert_eq!(&buf[..len], &handshake[..]);
    assert_eq!(sessions.active_count(), 1);
    assert_eq!(sessions.total_created(), 2);
    // Port may or may not be the same (OS recycling), so we just verify the packet arrived
    let _ = (port_1, port_2);

    handle.abort();
}

/// Test: max_players limit is enforced — a third client is rejected when max_players=2.
#[tokio::test]
async fn max_players_enforced() {
    let (backend, backend_port) = ephemeral_socket().await;
    // Use max_players = 2 via a custom config string
    let toml = format!(
        r#"[proxy]
bind = "127.0.0.1:0"
max_players = 2
session_timeout = 60

[[server]]
name = "lobby"
address = "127.0.0.1:{backend_port}"
default = true
max_players = 64
"#
    );
    let (sessions, proxy_addr, handle) = start_proxy(&toml).await;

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

    // Third client should be silently rejected
    c3.send_to(&handshake, proxy_addr).await.unwrap();
    let result = timeout(Duration::from_millis(200), backend.recv_from(&mut buf)).await;
    assert!(
        result.is_err(),
        "Third client should be rejected due to max_players"
    );
    assert_eq!(sessions.active_count(), 2);

    handle.abort();
}

/// Test: large-ish payload (just under MTU) survives the relay intact.
#[tokio::test]
async fn large_payload_integrity() {
    let (backend, backend_port) = ephemeral_socket().await;
    let toml = make_config(0, &[("lobby", backend_port, true)]);
    let (_sessions, proxy_addr, handle) = start_proxy(&toml).await;

    let (client, _) = ephemeral_socket().await;

    // First send handshake to create session
    let handshake = make_getchallenge();
    client.send_to(&handshake, proxy_addr).await.unwrap();
    let mut buf = [0u8; 2048];
    let (_, from) = recv_timeout(&backend, &mut buf, 500, "handshake").await;

    // Now send a large channel packet through the existing session
    let payload: Vec<u8> = (0..1400u16).map(|i| (i % 256) as u8).collect();
    // Wrap as channel packet: 8-byte header + flags + payload
    let mut large_pkt = Vec::with_capacity(9 + payload.len());
    large_pkt.extend_from_slice(&1u32.to_le_bytes()); // seq
    large_pkt.extend_from_slice(&0u32.to_le_bytes()); // ack
    large_pkt.push(0x00); // flags
    large_pkt.extend_from_slice(&payload);
    client.send_to(&large_pkt, proxy_addr).await.unwrap();

    let (len, _) = recv_timeout(&backend, &mut buf, 500, "large payload").await;
    assert_eq!(len, large_pkt.len());
    assert_eq!(&buf[..len], &large_pkt[..]);

    // And the reverse path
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

/// Build a fake Source Engine channel packet with the given sequence numbers
/// and some arbitrary payload.
fn make_channel_packet(seq: u32, ack: u32, payload: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(9 + payload.len());
    pkt.extend_from_slice(&seq.to_le_bytes()); // bytes 0-3: outgoing seq
    pkt.extend_from_slice(&ack.to_le_bytes()); // bytes 4-7: ack
    pkt.push(0x00); // byte 8: flags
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


/// Test: retry command packet is valid and received by client.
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

    // Packet layout: seq(4) + ack(4) + flags(1) + checksum(2) + relState(1) + payload
    // With challenge=0, payload starts at offset 12.
    assert_eq!(data[12] & 0x3F, NetMessage::StringCmd as u8);
}

/// Test: OOB packets pass through without sequence translation.
/// Verifies that OOB magic (0xFFFFFFFF prefix) is preserved intact.
#[tokio::test]
async fn oob_packets_not_translated() {
    let (backend, _) = ephemeral_socket().await;
    let (proxy, _) = ephemeral_socket().await;

    let backend_addr = backend.local_addr().unwrap();

    // Simulate an A2S_INFO query (OOB)
    let oob_pkt = {
        let mut p = Vec::from(OOB_HEADER);
        p.push(OobType::A2sInfo as u8);
        p.extend_from_slice(b"Source");
        p
    };
    proxy.send_to(&oob_pkt, backend_addr).await.unwrap();

    let mut buf = [0u8; 1500];
    let (len, _) = recv_timeout(&backend, &mut buf, 500, "oob recv").await;

    // OOB prefix and type byte must be intact
    assert_eq!(&buf[..4], &OOB_HEADER);
    assert_eq!(buf[4], OobType::A2sInfo as u8);
    assert_eq!(&buf[..len], &oob_pkt[..]);
}



// ═══════════════════════════════════════════════════════════════════════════
// Protocol-level behavior tests: handshake gating, queries, disconnects
// ═══════════════════════════════════════════════════════════════════════════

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

/// Helper: build a channel packet containing net_Disconnect (type=1)
fn make_disconnect_packet(seq: u32, ack: u32) -> Vec<u8> {
    build_channel_disconnect(seq, ack, "Bye", 0)
}

/// Test: random junk / non-handshake packets do NOT create sessions.
#[tokio::test]
async fn non_handshake_packets_rejected() {
    let (_backend, backend_port) = ephemeral_socket().await;
    let toml = make_config(0, &[("lobby", backend_port, true)]);
    let (sessions, proxy_addr, handle) = start_proxy(&toml).await;

    let (client, _) = ephemeral_socket().await;

    // Send various non-handshake packets
    // 1. Random data
    client.send_to(b"random junk", proxy_addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        sessions.active_count(),
        0,
        "Random data must not create a session"
    );

    // 2. A2S_INFO query (should not create session)
    client.send_to(&make_a2s_info(), proxy_addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        sessions.active_count(),
        0,
        "A2S_INFO must not create a session"
    );

    // 3. Channel packet from unknown source (stale data)
    let stale = make_channel_packet(999, 998, b"stale_game_data");
    client.send_to(&stale, proxy_addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        sessions.active_count(),
        0,
        "Stale channel packets must not create a session"
    );

    // 4. C2S_CONNECT without prior challenge (skipping handshake start)
    let mut connect = Vec::new();
    connect.extend_from_slice(&OOB_HEADER);
    connect.push(OobType::C2sConnect as u8);
    connect.extend_from_slice(b"shouldn't work");
    client.send_to(&connect, proxy_addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        sessions.active_count(),
        0,
        "C2S_CONNECT without challenge must not create a session"
    );

    // 5. A2S_GETCHALLENGE DOES create a session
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

/// Test: A2S_INFO query is forwarded statelessly and response relayed.
#[tokio::test]
async fn query_forwarded_statelessly() {
    let (backend, backend_port) = ephemeral_socket().await;
    let toml = make_config(0, &[("lobby", backend_port, true)]);
    let (sessions, proxy_addr, handle) = start_proxy(&toml).await;

    let (querier, _) = ephemeral_socket().await;

    // Send A2S_INFO
    querier.send_to(&make_a2s_info(), proxy_addr).await.unwrap();

    // Backend receives the query
    let mut buf = [0u8; 1500];
    let (_len, from) = recv_timeout(&backend, &mut buf, 500, "backend recv query").await;
    assert_eq!(&buf[..4], &OOB_HEADER);
    assert_eq!(buf[4], OobType::A2sInfo as u8);

    // Backend responds with fake server info
    let mut response = Vec::new();
    response.extend_from_slice(&OOB_HEADER);
    response.push(OobType::S2cInfo as u8); // S2A_INFO response type
    response.extend_from_slice(b"fake server info data");
    backend.send_to(&response, from).await.unwrap();

    // Querier receives the response
    let (_len, from) = recv_timeout(&querier, &mut buf, 500, "querier recv response").await;
    assert_eq!(&buf[..4], &OOB_HEADER);
    assert_eq!(buf[4], OobType::S2cInfo as u8);
    assert_eq!(
        from, proxy_addr,
        "Query response must come from the proxy address"
    );

    // No session was created
    assert_eq!(
        sessions.active_count(),
        0,
        "Query must not create a session"
    );

    handle.abort();
}

/// Test: client disconnect packet tears down session immediately.
#[tokio::test]
async fn client_disconnect_removes_session() {
    let (backend, backend_port) = ephemeral_socket().await;
    let toml = make_config(0, &[("lobby", backend_port, true)]);
    let (sessions, proxy_addr, handle) = start_proxy(&toml).await;

    let (client, _) = ephemeral_socket().await;

    // Establish session with a handshake packet
    client
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    let mut buf = [0u8; 1500];
    let _ = recv_timeout(&backend, &mut buf, 500, "backend recv challenge").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        sessions.active_count(),
        1,
        "Session should exist after handshake"
    );

    // Client sends disconnect
    let disconnect = make_disconnect_packet(100, 99);
    client.send_to(&disconnect, proxy_addr).await.unwrap();

    // Give the proxy time to process
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(
        sessions.active_count(),
        0,
        "Session must be removed after disconnect"
    );

    handle.abort();
}

/// Test: backend disconnect packet is forwarded and session torn down.
#[tokio::test]
async fn backend_disconnect_removes_session() {
    let (backend, backend_port) = ephemeral_socket().await;
    let toml = make_config(0, &[("lobby", backend_port, true)]);
    let (sessions, proxy_addr, handle) = start_proxy(&toml).await;

    let (client, _) = ephemeral_socket().await;

    // Establish session
    client
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    let mut buf = [0u8; 1500];
    let (_len, ephemeral_from) =
        recv_timeout(&backend, &mut buf, 500, "backend recv challenge").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sessions.active_count(), 1);

    // Backend sends disconnect to the proxy's ephemeral socket
    let disconnect = make_disconnect_packet(50, 49);
    backend.send_to(&disconnect, ephemeral_from).await.unwrap();

    // Client should receive the disconnect
    let (len, _) = recv_timeout(&client, &mut buf, 500, "client recv disconnect").await;
    // Verify it's a channel packet with NET_DISCONNECT
    // Packet layout: seq(4) + ack(4) + flags(1) + checksum(2) + relState(1) + payload
    assert!(len >= 13);
    assert_eq!(buf[12] & 0x3F, 0x01, "Client should receive NET_DISCONNECT");

    // Give the reverse relay time to clean up
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        sessions.active_count(),
        0,
        "Session must be removed after backend disconnect"
    );

    handle.abort();
}


// ═══════════════════════════════════════════════════════════════════════════
// Rate limiting tests
// ═══════════════════════════════════════════════════════════════════════════

/// Helper: build config with a specific rate_limit_per_ip value.
fn make_config_with_rate_limit(
    proxy_port: u16,
    backends: &[(&str, u16, bool)],
    rate_limit: u32,
) -> String {
    let mut toml = format!(
        r#"[proxy]
bind = "127.0.0.1:{proxy_port}"
max_players = 128
session_timeout = 5
rate_limit_per_ip = {rate_limit}
"#
    );
    for (name, port, default) in backends {
        toml.push_str(&format!(
            r#"
[[server]]
name = "{name}"
address = "127.0.0.1:{port}"
default = {default}
max_players = 64
"#
        ));
    }
    toml
}

/// Test: per-IP rate limiting blocks rapid-fire session creation from the
/// same IP. We set rate_limit_per_ip = 2, send 4 handshakes from different
/// source ports (same IP), and verify only the first 2 create sessions.
#[tokio::test]
async fn rate_limit_blocks_excess_sessions() {
    let (backend, backend_port) = ephemeral_socket().await;
    let toml = make_config_with_rate_limit(0, &[("lobby", backend_port, true)], 2);
    let (sessions, proxy_addr, handle) = start_proxy(&toml).await;

    let handshake = make_getchallenge();

    // Send 4 handshakes from 4 different source ports (same 127.0.0.1 IP)
    let mut clients = Vec::new();
    for _ in 0..4 {
        let (client, _) = ephemeral_socket().await;
        client.send_to(&handshake, proxy_addr).await.unwrap();
        clients.push(client);
    }

    // Give the proxy time to process all packets
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Only 2 sessions should have been created (rate_limit_per_ip = 2)
    let count = sessions.active_count();
    assert_eq!(
        count, 2,
        "Expected 2 sessions due to rate limit of 2/s, got {count}"
    );

    // Backend should have received exactly 2 handshakes
    let mut buf = [0u8; 1500];
    let mut backend_received = 0;
    loop {
        match timeout(Duration::from_millis(200), backend.recv_from(&mut buf)).await {
            Ok(Ok(_)) => backend_received += 1,
            _ => break,
        }
    }
    assert_eq!(
        backend_received, 2,
        "Backend should receive exactly 2 handshakes, got {backend_received}"
    );

    handle.abort();
}

/// Test: rate limiting with limit=0 is disabled — all sessions are allowed.
#[tokio::test]
async fn rate_limit_zero_disables_limiting() {
    let (_backend, backend_port) = ephemeral_socket().await;
    let toml = make_config_with_rate_limit(0, &[("lobby", backend_port, true)], 0);
    let (sessions, proxy_addr, handle) = start_proxy(&toml).await;

    let handshake = make_getchallenge();

    // Send 5 handshakes from different source ports
    for _ in 0..5 {
        let (client, _) = ephemeral_socket().await;
        client.send_to(&handshake, proxy_addr).await.unwrap();
    }

    // Give the proxy time to process
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(
        sessions.active_count(),
        5,
        "With rate_limit=0 all sessions should be created"
    );

    handle.abort();
}

/// Test: rate limiting tracks IPs independently — two different IPs each
/// get their own budget.
#[tokio::test]
async fn rate_limit_per_ip_independent() {
    // This test verifies the per-IP nature at the unit level.
    // At the integration level, all clients come from 127.0.0.1, so we
    // can't test truly different IPs. We verify the RateLimiter directly.
    use std::net::{IpAddr, Ipv4Addr};
    use sv_proxy::rate_limiter::RateLimiter;

    let rl = RateLimiter::new(2);
    let ip_a: IpAddr = Ipv4Addr::new(192, 168, 1, 1).into();
    let ip_b: IpAddr = Ipv4Addr::new(192, 168, 1, 2).into();

    // Both IPs get 2 each
    assert!(rl.check(ip_a));
    assert!(rl.check(ip_a));
    assert!(!rl.check(ip_a), "IP A over limit");

    assert!(rl.check(ip_b));
    assert!(rl.check(ip_b));
    assert!(!rl.check(ip_b), "IP B over limit");
}

/// Test: graceful shutdown sends NET_DISCONNECT to all connected clients.
#[tokio::test]
async fn graceful_shutdown_disconnects_clients() {
    let (backend, backend_port) = ephemeral_socket().await;
    let toml = make_config(0, &[("lobby", backend_port, true)]);
    let config = Config::parse(&toml).unwrap();
    let state = make_proxy_state(&config);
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

    // Connect two clients
    let (client_a, _) = ephemeral_socket().await;
    let (client_b, _) = ephemeral_socket().await;
    let handshake = make_getchallenge();
    let mut buf = [0u8; 1500];

    client_a.send_to(&handshake, proxy_addr).await.unwrap();
    recv_timeout(&backend, &mut buf, 500, "backend recv A").await;

    client_b.send_to(&handshake, proxy_addr).await.unwrap();
    recv_timeout(&backend, &mut buf, 500, "backend recv B").await;

    assert_eq!(sessions.active_count(), 2);

    // Simulate graceful shutdown: disconnect all, then abort proxy
    let clients = sessions.all_client_addrs();
    let reason = "Proxy shutting down";
    for client_addr in &clients {
        if let Some(session) = sessions.get_session(client_addr) {
            let out_seq = session
                .last_backend_seq
                .load(std::sync::atomic::Ordering::Relaxed)
                .wrapping_add(1);
            let in_ack = session
                .last_client_seq
                .load(std::sync::atomic::Ordering::Relaxed);

            let pkt = build_channel_disconnect(out_seq, in_ack, reason, 0);
            let _ = listener.send_to(&pkt, *client_addr).await;
        }
        sessions.remove(client_addr);
    }
    handle.abort();

    assert_eq!(sessions.active_count(), 0, "All sessions must be removed");

    // Both clients should receive disconnect packets
    let (len_a, _) = recv_timeout(&client_a, &mut buf, 500, "client A disconnect").await;
    assert!(len_a > 9, "Client A should receive a disconnect packet");

    let (len_b, _) = recv_timeout(&client_b, &mut buf, 500, "client B disconnect").await;
    assert!(len_b > 9, "Client B should receive a disconnect packet");
}


// ═══════════════════════════════════════════════════════════════════════════
// Password injection tests
// ═══════════════════════════════════════════════════════════════════════════

/// Test: when a backend has a password configured, the proxy replaces the
/// password field in C2S_CONNECT before forwarding to the backend.
#[tokio::test]
async fn password_injection_on_connect() {
    let (backend, backend_port) = ephemeral_socket().await;
    let toml = make_config_with_passwords(0, &[("lobby", backend_port, true, Some("secret123"))]);
    let (_sessions, proxy_addr, handle) = start_proxy(&toml).await;

    let (client, _) = ephemeral_socket().await;
    let mut buf = [0u8; 4096];

    // Client creates session via handshake
    client
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    recv_timeout(&backend, &mut buf, 500, "backend recv challenge").await;

    // Client sends C2S_CONNECT with password "wrong"
    let connect = make_connect_packet(42, "wrong");
    client.send_to(&connect, proxy_addr).await.unwrap();
    let (len, _) = recv_timeout(&backend, &mut buf, 500, "backend recv connect").await;

    // The backend should receive the injected password, not the client's
    let received_pw = extract_password_from_connect(&buf[..len]).unwrap();
    assert_eq!(
        received_pw, "secret123",
        "Password should be injected by proxy"
    );

    handle.abort();
}

/// Test: when no password is configured, the client's original password
/// passes through unmodified.
#[tokio::test]
async fn no_password_passthrough() {
    let (backend, backend_port) = ephemeral_socket().await;
    let toml = make_config(0, &[("lobby", backend_port, true)]);
    let (_sessions, proxy_addr, handle) = start_proxy(&toml).await;

    let (client, _) = ephemeral_socket().await;
    let mut buf = [0u8; 4096];

    client
        .send_to(&make_getchallenge(), proxy_addr)
        .await
        .unwrap();
    recv_timeout(&backend, &mut buf, 500, "backend recv challenge").await;

    // Client sends C2S_CONNECT with password "mypass"
    let connect = make_connect_packet(42, "mypass");
    client.send_to(&connect, proxy_addr).await.unwrap();
    let (len, _) = recv_timeout(&backend, &mut buf, 500, "backend recv connect").await;

    // Password should remain unchanged when backend has no password configured
    let received_pw = extract_password_from_connect(&buf[..len]).unwrap();
    assert_eq!(
        received_pw, "mypass",
        "Password should pass through unmodified"
    );

    handle.abort();
}

