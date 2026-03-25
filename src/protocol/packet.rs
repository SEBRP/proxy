use tracing::{debug, warn};

use super::types::*;

// ── Packet classification ───────────────────────────────────────────

/// Classify a raw UDP buffer into a typed packet variant.
pub fn classify(data: &[u8]) -> Packet {
    if data.len() >= 5 && data[0..4] == OOB_HEADER {
        return match OobType::try_from(data[4]) {
            Ok(t) => Packet::Oob(t),
            Err(b) => Packet::OobUnknown(b),
        };
    }
    if data.len() >= 4 && data[0..4] == SPLIT_HEADER {
        return Packet::Split;
    }
    if data.len() >= 9 {
        return Packet::Channel;
    }
    Packet::Unknown
}

/// `None` if not OOB or type byte is unrecognised.
#[inline]
pub fn oob_type(data: &[u8]) -> Option<OobType> {
    match classify(data) {
        Packet::Oob(t) => Some(t),
        _ => None,
    }
}

// ── Sequence / ack field access ─────────────────────────────────────

#[inline]
pub fn read_seq(data: &[u8]) -> u32 {
    data.get(..4)
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map(u32::from_le_bytes)
        .unwrap_or(0)
}

#[inline]
pub fn read_ack(data: &[u8]) -> u32 {
    data.get(4..8)
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map(u32::from_le_bytes)
        .unwrap_or(0)
}

#[inline]
pub fn write_seq(data: &mut [u8], seq: u32) {
    if let Some(slot) = data.get_mut(..4) {
        slot.copy_from_slice(&seq.to_le_bytes());
    }
}

#[inline]
pub fn write_ack(data: &mut [u8], ack: u32) {
    if let Some(slot) = data.get_mut(4..8) {
        slot.copy_from_slice(&ack.to_le_bytes());
    }
}

// ── Packet inspection ───────────────────────────────────────────────

/// Reliable packets have variable-length subchannel headers that shift
/// the payload offset, making reliable disconnect sniffing unreliable —
/// the session reaper handles those instead.
/// Src: engine/net_chan.cpp CNetChan::ProcessPacketHeader (flag layout)
#[inline]
pub fn sniff_disconnect(data: &[u8]) -> bool {
    if classify(data) != Packet::Channel {
        return false;
    }
    let flags = PacketFlags::from_bits_truncate(data[8]);
    if flags.contains(PacketFlags::RELIABLE) {
        return false;
    }
    // Header after flags: checksum(2) + relState(1) + [choked(1)] + [challenge(4)]
    let mut payload_start: usize = 9 + 2 + 1; // flags + checksum + relState
    if flags.contains(PacketFlags::CHOKED) {
        payload_start += 1;
    }
    if flags.contains(PacketFlags::CHALLENGE) {
        payload_start += 4;
    }
    if data.len() <= payload_start {
        return false;
    }
    // The lower 6 bits of the first payload byte encode the net message type.
    matches!(
        NetMessage::try_from(data[payload_start] & 0x3F),
        Ok(NetMessage::Disconnect)
    )
}

pub fn parse_challenge_response(data: &[u8]) -> Option<i32> {
    if data.len() < 9 || oob_type(data) != Some(OobType::S2cChallenge) {
        return None;
    }
    // SRCDS prepends S2C_MAGICVERSION before the challenge since ~2013.
    // Without this offset adjustment the proxy reads the magic as the
    // challenge value, causing GameUI_ServerRejectBadChallenge on connect.
    // Src: engine/baseserver.cpp CBaseServer::ReplyChallenge
    let first = i32::from_le_bytes(data[5..9].try_into().ok()?);
    if first == S2C_MAGICVERSION && data.len() >= 13 {
        Some(i32::from_le_bytes(data[9..13].try_into().ok()?))
    } else {
        Some(first)
    }
}

pub fn extract_connect_payload(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 6 || oob_type(data) != Some(OobType::C2sConnect) {
        return None;
    }
    Some(data[5..].to_vec())
}

pub fn rejection_reason(data: &[u8]) -> Option<String> {
    if oob_type(data) != Some(OobType::S2cReject) || data.len() <= 5 {
        return None;
    }
    // SRCDS prepends a 4-byte server_challenge before the reason string.
    // Detect this by checking whether the byte at offset 9 looks like the
    // start of a reason string (ASCII or '#' localisation key) while offset
    // 5 does not.  If so, skip the 4-byte challenge prefix.
    let start = if data.len() > 9
        && data[5] > 0x7F   // non-ASCII → likely part of a LE int32
        && data[9] == b'#'
    // '#' is GMod's localisation prefix
    {
        9
    } else {
        5
    };
    let reason_bytes = &data[start..];
    let end = reason_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(reason_bytes.len());
    String::from_utf8_lossy(&reason_bytes[..end])
        .to_string()
        .into()
}

// ── A2S_INFO port rewriting ─────────────────────────────────────────

fn skip_nul_string(data: &[u8], pos: usize) -> Option<usize> {
    data.get(pos..)?
        .iter()
        .position(|&b| b == 0)
        .map(|i| pos + i + 1)
}

/// Rewrites the port in an S2C_INFO response so clients connect to the
/// proxy rather than the backend's real port.
/// Src: https://developer.valvesoftware.com/wiki/Server_queries#Response_Format
pub fn rewrite_info_port(data: &mut [u8], new_port: u16) -> bool {
    if data.len() < 6 || oob_type(data) != Some(OobType::S2cInfo) {
        return false;
    }

    let mut pos: usize = 5;

    if pos >= data.len() {
        return false;
    }
    pos += 1; // protocol

    // Skip 4 NUL-terminated strings (name, map, folder, game).
    for _ in 0..4 {
        match skip_nul_string(data, pos) {
            Some(p) => pos = p,
            None => return false,
        }
    }

    // app_id(2) + players(1) + max(1) + bots(1) + type(1) + env(1) + vis(1) + vac(1)
    if pos + 9 > data.len() {
        return false;
    }
    pos += 9;

    match skip_nul_string(data, pos) {
        Some(p) => pos = p,
        None => return false,
    }

    if pos >= data.len() {
        return false;
    }
    let edf = data[pos];
    pos += 1;

    if edf & EDF_PORT != 0 {
        if pos + 2 > data.len() {
            return false;
        }
        data[pos..pos + 2].copy_from_slice(&new_port.to_le_bytes());
        return true;
    }

    false
}

// ── Password injection ──────────────────────────────────────────────

/// Replace the password field inside a C2S_CONNECT payload (without the
/// 5-byte OOB header).  Lets the proxy inject a backend-specific password
/// so backends can be password-protected from direct joins.
pub fn replace_connect_password(payload: &[u8], new_password: &str) -> Option<Vec<u8>> {
    if payload.len() <= CONNECT_STRINGS_OFFSET {
        return None;
    }

    // name\0 starts at CONNECT_STRINGS_OFFSET
    let strings = &payload[CONNECT_STRINGS_OFFSET..];
    let name_nul = strings.iter().position(|&b| b == 0)?;
    let pw_start = CONNECT_STRINGS_OFFSET + name_nul + 1;
    if pw_start >= payload.len() {
        return None;
    }

    let old_pw_nul = payload[pw_start..]
        .iter()
        .position(|&b| b == 0)
        .map(|i| pw_start + i)?;

    let mut out = Vec::with_capacity(payload.len() + new_password.len());
    out.extend_from_slice(&payload[..pw_start]);
    out.extend_from_slice(new_password.as_bytes());
    out.push(0);
    if old_pw_nul + 1 < payload.len() {
        out.extend_from_slice(&payload[old_pw_nul + 1..]);
    }
    Some(out)
}

/// Same as `replace_connect_password` but operates on a full C2S_CONNECT
/// packet (with OOB header).
pub fn inject_connect_password(packet: &[u8], new_password: &str) -> Option<Vec<u8>> {
    let payload = extract_connect_payload(packet)?;
    let new_payload = replace_connect_password(&payload, new_password)?;
    let mut out = Vec::with_capacity(5 + new_payload.len());
    out.extend_from_slice(&OOB_HEADER);
    out.push(OobType::C2sConnect as u8);
    out.extend_from_slice(&new_payload);
    Some(out)
}

// ── SteamID extraction ──────────────────────────────────────────────

/// Extract the SteamID64 from a C2S_CONNECT **payload** (without the 5-byte
/// OOB header).
///
/// Layout after the 4 fixed i32 fields (CONNECT_STRINGS_OFFSET = 16):
///   name\0  password\0  game_version\0  auth_ticket_len(u32 LE)  auth_ticket…
///
/// The auth ticket starts with a GC token length (u32 LE) followed by the
/// GC token itself.  Within the GC token the SteamID64 sits at offset 4
/// (after a 4-byte token header).
///
/// Returns `None` on any parse failure — callers should route to the default
/// server when extraction fails.
pub fn extract_steam_id_64(payload: &[u8]) -> Option<u64> {
    if payload.len() <= CONNECT_STRINGS_OFFSET {
        debug!(
            "SteamID extraction failed: payload too short ({} bytes, need > {})",
            payload.len(),
            CONNECT_STRINGS_OFFSET
        );
        return None;
    }
    let strings = &payload[CONNECT_STRINGS_OFFSET..];

    debug!(
        "SteamID extraction: payload {} bytes, strings region {} bytes, first 64 bytes: {:02x?}",
        payload.len(),
        strings.len(),
        &strings[..strings.len().min(64)],
    );

    // Skip name\0
    let Some(name_end) = strings.iter().position(|&b| b == 0) else {
        debug!("SteamID extraction failed: no NUL terminator for name");
        return None;
    };
    let name = String::from_utf8_lossy(&strings[..name_end]);
    let after_name = name_end + 1;

    // Skip password\0
    let Some(pw_bytes) = strings.get(after_name..) else {
        debug!("SteamID extraction failed: no bytes after name");
        return None;
    };
    let Some(pw_end) = pw_bytes.iter().position(|&b| b == 0) else {
        debug!("SteamID extraction failed: no NUL terminator for password");
        return None;
    };
    let after_pw = after_name + pw_end + 1;

    // Skip game_version\0  (e.g. "24.12.10\0")
    let Some(ver_bytes) = strings.get(after_pw..) else {
        debug!("SteamID extraction failed: no bytes after password");
        return None;
    };
    let Some(ver_end) = ver_bytes.iter().position(|&b| b == 0) else {
        debug!("SteamID extraction failed: no NUL terminator for game_version");
        return None;
    };
    let game_version = String::from_utf8_lossy(&ver_bytes[..ver_end]);
    let after_ver = after_pw + ver_end + 1;

    debug!(
        "C2S_CONNECT strings: name={:?}, game_version={:?}, ticket starts at offset {}",
        name, game_version, CONNECT_STRINGS_OFFSET + after_ver,
    );

    // auth_ticket_len (u16 LE) — Source engine writes this as a short
    // in CBaseClient::SendConnectPacket.
    let ticket_start = CONNECT_STRINGS_OFFSET + after_ver;
    if ticket_start + 2 > payload.len() {
        debug!(
            "SteamID extraction failed: no room for auth_ticket_len at offset {} (payload {} bytes)",
            ticket_start,
            payload.len()
        );
        return None;
    }
    let ticket_len =
        u16::from_le_bytes(payload[ticket_start..ticket_start + 2].try_into().ok()?) as usize;
    let ticket_data_start = ticket_start + 2;
    if ticket_data_start + ticket_len > payload.len() || ticket_len < 12 {
        debug!(
            "SteamID extraction failed: auth ticket invalid (ticket_len={}, available={}, need >= 12)",
            ticket_len,
            payload.len().saturating_sub(ticket_data_start)
        );
        return None;
    }
    let ticket = &payload[ticket_data_start..ticket_data_start + ticket_len];

    // GC token: length(u32 LE) + token data.
    // The SteamID64 is at offset 4 within the GC token (after a 4-byte header).
    let gc_token_len = u32::from_le_bytes(ticket[..4].try_into().ok()?) as usize;
    if gc_token_len < 12 || 4 + gc_token_len > ticket.len() {
        debug!(
            "SteamID extraction failed: GC token invalid (gc_token_len={}, ticket_len={})",
            gc_token_len,
            ticket.len()
        );
        return None;
    }
    let gc_token = &ticket[4..4 + gc_token_len];

    // GC token layout: header(4 bytes) + steam_id_64(u64 LE) + ...
    if gc_token.len() < 12 {
        debug!(
            "SteamID extraction failed: GC token too short ({} bytes, need 12)",
            gc_token.len()
        );
        return None;
    }
    let steam_id = u64::from_le_bytes(gc_token[4..12].try_into().ok()?);

    // Sanity: valid Steam IDs for individual accounts start with 0x0110000100000000.
    // Universe(8) = 1, Type(4) = 1, Instance(20) = 1, AccountID(32).
    if steam_id == 0 {
        warn!("SteamID extraction returned 0 — auth ticket may be malformed");
        return None;
    }

    debug!(
        "SteamID extraction OK: {} (name={:?}, version={:?}, ticket_len={})",
        steam_id, name, game_version, ticket_len
    );

    Some(steam_id)
}

/// Same as `extract_steam_id_64` but operates on a full C2S_CONNECT packet
/// (with OOB header).
pub fn extract_steam_id_64_from_packet(data: &[u8]) -> Option<u64> {
    let payload = extract_connect_payload(data)?;
    extract_steam_id_64(&payload)
}

// ── Logging helpers ─────────────────────────────────────────────────

/// Human-readable packet type description for logging.
pub fn describe_packet(data: &[u8]) -> String {
    match classify(data) {
        Packet::Oob(t) => format!("OOB:{}(0x{:02X}, {} bytes)", t, t as u8, data.len()),
        Packet::OobUnknown(b) => format!("OOB:UNKNOWN(0x{:02X}, {} bytes)", b, data.len()),
        Packet::Split => format!("SPLIT({} bytes)", data.len()),
        Packet::Channel => {
            let seq = read_seq(data);
            let ack = read_ack(data);
            let flags = PacketFlags::from_bits_truncate(data[8]);
            format!(
                "CHAN(seq={}, ack={}, flags={}, {} bytes)",
                seq,
                ack,
                flags.describe(),
                data.len()
            )
        }
        Packet::Unknown => format!(
            "UNKNOWN({} bytes, header={:02X?})",
            data.len(),
            &data[..data.len().min(4)]
        ),
    }
}

/// Hex dump of the first N bytes of a packet, for diagnostic logging.
pub fn hex_prefix(data: &[u8], n: usize) -> String {
    data.iter()
        .take(n)
        .map(|b| format!("{:02X}", b))
        .collect::<Vec<_>>()
        .join(" ")
}
