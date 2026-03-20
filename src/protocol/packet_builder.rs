use super::seq::BitWriter;
use super::types::*;

/// Source Engine CRC16: CRC32 folded to 16 bits via XOR.
/// Src: engine/net_chan.cpp CNetChan::BufferToShortChecksum
fn crc16(data: &[u8]) -> u16 {
    let crc = crc32fast::hash(data);
    (crc ^ (crc >> 16)) as u16
}

/// Assemble a channel packet with the correct Source Engine header:
///   [seq:4][ack:4][flags:1][checksum:2][relState:1][challenge:4?][payload]
///
/// The checksum covers everything after itself (relState onward).
/// Src: engine/net_chan.cpp CNetChan::SendDatagram / ProcessPacketHeader
fn build_channel_packet(
    out_seq: u32,
    in_ack: u32,
    challenge: u32,
    payload: &[u8],
) -> Vec<u8> {
    let has_challenge = challenge != 0;
    let flags = if has_challenge {
        PacketFlags::CHALLENGE.bits()
    } else {
        0x00
    };

    // Build the post-checksum portion first so we can compute the CRC.
    let rel_state: u8 = 0; // no pending reliable data
    let mut after_checksum = Vec::with_capacity(1 + 4 + payload.len());
    after_checksum.push(rel_state);
    if has_challenge {
        after_checksum.extend_from_slice(&challenge.to_le_bytes());
    }
    after_checksum.extend_from_slice(payload);

    let checksum = crc16(&after_checksum);

    let mut packet = Vec::with_capacity(9 + 2 + after_checksum.len());
    packet.extend_from_slice(&out_seq.to_le_bytes());
    packet.extend_from_slice(&in_ack.to_le_bytes());
    packet.push(flags);
    packet.extend_from_slice(&checksum.to_le_bytes());
    packet.extend_from_slice(&after_checksum);
    packet
}

/// Resets the client to SIGNONSTATE_CONNECTED, triggering the loading
/// screen so we can handshake with a new backend behind the scenes.
///
/// When `challenge != 0`, the CHALLENGE flag is set and the 4-byte
/// challenge value is included so the client doesn't silently drop the
/// packet.
///
/// Src: engine/baseclientstate.cpp CBaseClientState::SetSignonState
///      engine/net_chan.cpp CNetChan::ProcessPacketHeader (challenge)
pub fn build_signon_reset(out_seq: u32, in_ack: u32, challenge: u32) -> Vec<u8> {
    let mut bits = BitWriter::new();
    bits.write_bits(NetMessage::SignonState as u32, NETMSG_TYPE_BITS);
    bits.write_bits(SignonState::Connected as u32, 8);
    // -1 tells the client to accept any server_count.
    bits.write_bits((-1i32) as u32, 32);

    build_channel_packet(out_seq, in_ack, challenge, &bits.finish())
}

/// The backend cross-checks client_challenge between A2S_GETCHALLENGE
/// and C2S_CONNECT; a mismatch causes GameUI_ServerRejectBadChallenge.
/// Src: engine/baseserver.cpp CBaseServer::ConnectClient
///      engine/baseclientstate.cpp CBaseClientState::CheckForResend
pub fn build_challenge_request(client_challenge: i32) -> Vec<u8> {
    // A2S_GETCHALLENGE layout: OOB(4) + type(1) + client_challenge(4) + padding_string
    let mut pkt = Vec::with_capacity(20);
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::A2sGetChallenge as u8);
    pkt.extend_from_slice(&client_challenge.to_le_bytes());
    pkt.extend_from_slice(b"0000000000\0");
    pkt
}

/// Stamps a fresh server_challenge into the cached C2S_CONNECT payload
/// so the backend accepts it after a transfer.
pub fn build_connect_with_challenge(
    cached_connect_payload: &[u8],
    new_challenge: i32,
) -> Option<Vec<u8>> {
    if cached_connect_payload.len() < CONNECT_CHALLENGE_OFFSET + 4 {
        return None;
    }

    let mut payload = cached_connect_payload.to_vec();
    payload[CONNECT_CHALLENGE_OFFSET..CONNECT_CHALLENGE_OFFSET + 4]
        .copy_from_slice(&new_challenge.to_le_bytes());

    let mut pkt = Vec::with_capacity(5 + payload.len());
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::C2sConnect as u8);
    pkt.extend_from_slice(&payload);
    Some(pkt)
}

pub fn build_oob_reject_with_challenge(server_challenge: i32, reason: &str) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(9 + reason.len() + 1);
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::S2cReject as u8);
    pkt.extend_from_slice(&server_challenge.to_le_bytes());
    pkt.extend_from_slice(reason.as_bytes());
    pkt.push(0);
    pkt
}

/// Mirrors the real SRCDS S2C_CHALLENGE so GMod clients accept it and
/// proceed to C2S_CONNECT.  The client stores `server_challenge` as
/// `m_nChallengeNr` — a later S2C_REJECT must echo it or the popup is
/// silently dropped.
/// Src: engine/baseserver.cpp CBaseServer::ReplyChallenge,
///      engine/cl_main.cpp  CClientState::ConnectionStart.
pub fn build_s2c_challenge(server_challenge: i32, client_challenge: i32, steam_id: u64) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(39);
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::S2cChallenge as u8);
    // Required by modern clients — see S2C_MAGICVERSION doc.
    pkt.extend_from_slice(&S2C_MAGICVERSION.to_le_bytes());
    pkt.extend_from_slice(&server_challenge.to_le_bytes());
    pkt.extend_from_slice(&client_challenge.to_le_bytes());
    // Steam auth (3) — client skips legacy Steam2 ticket paths.
    pkt.extend_from_slice(&3i32.to_le_bytes());
    // No Steam2 encryption key; unused but expected by the reader.
    pkt.extend_from_slice(&0u16.to_le_bytes());
    pkt.extend_from_slice(&steam_id.to_le_bytes());
    // VAC flag — clients respect server-browser "secure" filter on this.
    pkt.push(1);
    // Cookie checked by CClientState; "000000" is the SRCDS default.
    pkt.extend_from_slice(b"000000\0");
    pkt
}

pub fn extract_getchallenge_client_challenge(data: &[u8]) -> Option<i32> {
    // A2S_GETCHALLENGE layout: OOB(4) + type(1) + client_challenge(4) + padding_string
    // Src: engine/baseclientstate.cpp CBaseClientState::CheckForResend
    if data.len() < 9 {
        return None;
    }
    Some(i32::from_le_bytes(data[5..9].try_into().ok()?))
}

pub fn extract_connect_challenge(data: &[u8]) -> Option<i32> {
    // OOB(4) + type(1) + protocol_version(4) + auth_protocol(4) = 13;
    // server_challenge sits at bytes 13..17.
    if data.len() < 17 {
        return None;
    }
    Some(i32::from_le_bytes(data[13..17].try_into().ok()?))
}

const GMOD_APP_ID: u16 = 4000;
const SOURCE_PROTOCOL_VERSION: u8 = 17;

fn push_cstring(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
}

/// Builds an S2C_INFO so the proxy can report accurate player counts.
/// Steam SDK always reports 0 because the proxy has no auth sessions.
/// Src: https://developer.valvesoftware.com/wiki/Server_queries#Response_Format
pub fn build_a2s_info_response(
    name: &str,
    map: &str,
    gamemode: &str,
    players: u8,
    max_players: u8,
    version: &str,
    port: u16,
) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(128);
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::S2cInfo as u8);
    pkt.push(SOURCE_PROTOCOL_VERSION);
    push_cstring(&mut pkt, name);
    push_cstring(&mut pkt, map);
    push_cstring(&mut pkt, "garrysmod");
    // "Game" column in the server browser.
    push_cstring(&mut pkt, gamemode);
    pkt.extend_from_slice(&GMOD_APP_ID.to_le_bytes());
    pkt.push(players);
    pkt.push(max_players);
    pkt.push(0); // bots
    pkt.push(b'd'); // dedicated
    #[cfg(target_os = "windows")]
    pkt.push(b'w');
    #[cfg(not(target_os = "windows"))]
    pkt.push(b'l');
    pkt.push(0); // no password
    pkt.push(1); // VAC secured
    push_cstring(&mut pkt, version);
    pkt.push(EDF_PORT);
    pkt.extend_from_slice(&port.to_le_bytes());
    pkt
}

pub fn build_channel_disconnect(
    out_seq: u32,
    in_ack: u32,
    reason: &str,
    challenge: u32,
) -> Vec<u8> {
    let mut bits = BitWriter::new();
    bits.write_bits(NetMessage::Disconnect as u32, NETMSG_TYPE_BITS);
    for &b in reason.as_bytes() {
        bits.write_bits(b as u32, 8);
    }
    bits.write_bits(0, 8);

    build_channel_packet(out_seq, in_ack, challenge, &bits.finish())
}
