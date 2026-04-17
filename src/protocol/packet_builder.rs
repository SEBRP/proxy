use super::bits::BitWriter;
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

/// Crafts a channel packet containing `NET_StringCmd("retry")`.
/// The client executes `retry`, triggering a full Disconnect() → reconnect
/// cycle which generates a fresh Steam auth ticket.
///
/// Src: engine/net_chan.cpp CNetChan::ProcessMessages (StringCmd handler)
pub fn build_retry_command(out_seq: u32, in_ack: u32, challenge: u32) -> Vec<u8> {
    let mut bits = BitWriter::new();
    bits.write_bits(NetMessage::StringCmd as u32, NETMSG_TYPE_BITS);
    for &b in b"retry" {
        bits.write_bits(b as u32, 8);
    }
    bits.write_bits(0, 8); // NUL terminator

    build_channel_packet(out_seq, in_ack, challenge, &bits.finish())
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
