use super::seq::BitWriter;
use super::types::*;

const CONNECT_CHALLENGE_OFFSET: usize = 8;

pub fn build_signon_reset(out_seq: u32, in_ack: u32) -> Vec<u8> {
    let mut packet = Vec::with_capacity(16);
    packet.extend_from_slice(&out_seq.to_le_bytes());
    packet.extend_from_slice(&in_ack.to_le_bytes());
    packet.push(0x00);

    let mut bits = BitWriter::new();
    bits.write_bits(NetMessage::SignonState as u32, NETMSG_TYPE_BITS);
    bits.write_bits(SignonState::Connected as u32, 8);
    bits.write_bits((-1i32) as u32, 32);

    packet.extend_from_slice(&bits.finish());
    packet
}

/// `client_challenge` must match the value stored in the cached `C2S_CONNECT` payload
/// (payload bytes 12–15).  The backend echoes it in `S2C_CHALLENGE` and then verifies
/// the same value is present in the subsequent `C2S_CONNECT`; if they differ it rejects
/// with `GameUI_ServerRejectBadChallenge`.
pub fn build_challenge_request(client_challenge: i32) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(18);
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::A2sGetChallenge as u8);
    pkt.extend_from_slice(b"connect\0");
    pkt.extend_from_slice(&client_challenge.to_le_bytes());
    pkt
}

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

pub fn build_oob_reject(reason: &str) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(6 + reason.len());
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::S2cReject as u8);
    pkt.extend_from_slice(reason.as_bytes());
    pkt.push(0);
    pkt
}

/// Build a `S2C_REJECT` packet that includes the server challenge.
/// GMod clients verify the challenge before showing the reject popup —
/// use this (not `build_oob_reject`) when rejecting after a challenge handshake.
pub fn build_oob_reject_with_challenge(server_challenge: i32, reason: &str) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(9 + reason.len() + 1);
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::S2cReject as u8);
    pkt.extend_from_slice(&server_challenge.to_le_bytes());
    pkt.extend_from_slice(reason.as_bytes());
    pkt.push(0);
    pkt
}

/// Build a minimal `S2C_CHALLENGE` (type `'A'`) for Steam auth protocol 3.
///
/// Layout:
///   OOB header (4) | type 'A' (1) | server_challenge (4) | client_challenge (4)
///   | auth_protocol=3 (4) | steam_id (8) | is_secure (1)
///
/// The client stores `server_challenge` as its `m_nChallengeNr` so that a
/// subsequent `S2C_REJECT` containing the same value is accepted.
/// `steam_id` should be the server's real Steam ID (from `SteamAuthHandle::steam_id()`);
/// pass `0` when Steam auth is not running (client will treat it as a non-Steam server).
pub fn build_s2c_challenge(server_challenge: i32, client_challenge: i32, steam_id: u64) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(22);
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::S2cChallenge as u8);
    pkt.extend_from_slice(&server_challenge.to_le_bytes());
    pkt.extend_from_slice(&client_challenge.to_le_bytes());
    pkt.extend_from_slice(&3i32.to_le_bytes()); // auth_protocol = Steam (3)
    pkt.extend_from_slice(&steam_id.to_le_bytes()); // server Steam ID
    pkt.push(0); // is_secure = false
    pkt
}

/// Extract the client challenge from an `A2S_GETCHALLENGE` ('q') packet.
/// Layout: OOB header (4) | 'q' (1) | "connect\0" (8) | client_challenge (4)
pub fn extract_getchallenge_client_challenge(data: &[u8]) -> Option<i32> {
    if data.len() < 17 {
        return None;
    }
    Some(i32::from_le_bytes(data[13..17].try_into().ok()?))
}

/// Extract the echoed server challenge from a `C2S_CONNECT` packet payload.
/// Payload layout (after the 5-byte OOB header+type):
///   protocol_version (4) | auth_protocol (4) | server_challenge (4) | ...
pub fn extract_connect_challenge(data: &[u8]) -> Option<i32> {
    // data[0..5] = OOB header + type, data[5..] = payload
    // payload[8..12] = server_challenge
    if data.len() < 17 {
        return None;
    }
    Some(i32::from_le_bytes(data[13..17].try_into().ok()?))
}

/// GMod App ID on Steam.
const GMOD_APP_ID: u16 = 4000;

/// Source Engine protocol version (17 = Source Engine).
const SOURCE_PROTOCOL_VERSION: u8 = 17;

fn push_cstring(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
}

/// Build an `S2C_INFO` response (reply to A2S_INFO) with a real player count.
///
/// Steam SDK always reports 0 players because the proxy has no auth sessions.
/// Use this to answer A2S_INFO directly with `SessionStore::active_count()`.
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
    pkt.push(OobType::S2cInfo as u8); // 'I'
    pkt.push(SOURCE_PROTOCOL_VERSION);
    push_cstring(&mut pkt, name);     // server name
    push_cstring(&mut pkt, map);      // map
    push_cstring(&mut pkt, "garrysmod"); // folder
    push_cstring(&mut pkt, gamemode); // game description — "Game" column in server browser
    pkt.extend_from_slice(&GMOD_APP_ID.to_le_bytes());
    pkt.push(players);
    pkt.push(max_players);
    pkt.push(0);    // bots
    pkt.push(b'd'); // dedicated server
    #[cfg(target_os = "windows")]
    pkt.push(b'w');
    #[cfg(not(target_os = "windows"))]
    pkt.push(b'l');
    pkt.push(0);    // no password
    pkt.push(1);    // VAC secured
    push_cstring(&mut pkt, version);
    pkt.push(EDF_PORT);
    pkt.extend_from_slice(&port.to_le_bytes());
    pkt
}

pub fn build_channel_disconnect(out_seq: u32, in_ack: u32, reason: &str) -> Vec<u8> {
    let mut packet = Vec::with_capacity(64);
    packet.extend_from_slice(&out_seq.to_le_bytes());
    packet.extend_from_slice(&in_ack.to_le_bytes());
    packet.push(0x00);

    let mut bits = BitWriter::new();
    bits.write_bits(NetMessage::Disconnect as u32, NETMSG_TYPE_BITS);
    for &b in reason.as_bytes() {
        bits.write_bits(b as u32, 8);
    }
    bits.write_bits(0, 8);

    packet.extend_from_slice(&bits.finish());
    packet
}
