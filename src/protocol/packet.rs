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

/// Returns the parsed OOB type, or `None` if the packet is not OOB
/// or the type byte is unrecognised.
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

/// Best-effort: only detects disconnect in unreliable channel packets.
/// Reliable packets have variable-length subchannel headers that shift
/// the payload offset, so we skip those — the session reaper catches them.
#[inline]
pub fn sniff_disconnect(data: &[u8]) -> bool {
    if classify(data) != Packet::Channel {
        return false;
    }
    let flags = PacketFlags::from(data[8]);
    if flags.contains(PacketFlags::RELIABLE) {
        return false;
    }
    // Optional header fields shift the payload start:
    //   - CHOKED  (0x10): +1 byte (choked packet count)
    //   - CHALLENGE (0x20): +4 bytes (challenge number)
    let mut payload_start: usize = 9;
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
    Some(i32::from_le_bytes(data[5..9].try_into().ok()?))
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
        && data[9] == b'#'  // '#' is GMod's localisation prefix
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

/// S2C_INFO layout after `FF FF FF FF 49`:
///   protocol(u8), name(str0), map(str0), folder(str0), game(str0),
///   app_id(u16), players(u8), max(u8), bots(u8),
///   type(u8), env(u8), vis(u8), vac(u8), version(str0), edf(u8)
///   if edf & 0x80: port(u16 LE) ← rewritten here
pub fn rewrite_info_port(data: &mut [u8], new_port: u16) -> bool {
    if data.len() < 6 || oob_type(data) != Some(OobType::S2cInfo) {
        return false;
    }

    let mut pos: usize = 5;

    if pos >= data.len() {
        return false;
    }
    pos += 1; // protocol: u8

    for _ in 0..4 {
        match skip_nul_string(data, pos) {
            Some(p) => pos = p,
            None => return false,
        }
    }

    // app_id(u16) + players(u8) + max(u8) + bots(u8)
    // + type(u8) + env(u8) + vis(u8) + vac(u8) = 9 bytes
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

/// Byte offset where the NUL-terminated strings begin inside a
/// `C2S_CONNECT` payload.  Layout before this point:
///   protocol_version(i32) + auth_protocol(i32) + challenge(i32) + client_challenge(i32) = 16 bytes.
const CONNECT_STRINGS_OFFSET: usize = 16;

/// Replace the password field inside a `C2S_CONNECT` **payload**
/// (i.e. the bytes returned by [`extract_connect_payload`], *without*
/// the 5-byte OOB header).
///
/// Returns the modified payload, or `None` if the payload is too short
/// or the name/password NUL terminators cannot be found.
pub fn replace_connect_password(payload: &[u8], new_password: &str) -> Option<Vec<u8>> {
    if payload.len() <= CONNECT_STRINGS_OFFSET {
        return None;
    }

    // name\0 starts at offset 16
    let strings = &payload[CONNECT_STRINGS_OFFSET..];
    let name_nul = strings.iter().position(|&b| b == 0)?;
    let pw_start = CONNECT_STRINGS_OFFSET + name_nul + 1;
    if pw_start >= payload.len() {
        return None;
    }

    // Find the old password's NUL terminator.
    let old_pw_nul = payload[pw_start..]
        .iter()
        .position(|&b| b == 0)
        .map(|i| pw_start + i)?;

    // Rebuild: [everything before pw_start][new_password\0][everything after old NUL]
    let mut out = Vec::with_capacity(payload.len() + new_password.len());
    out.extend_from_slice(&payload[..pw_start]);
    out.extend_from_slice(new_password.as_bytes());
    out.push(0);
    if old_pw_nul + 1 < payload.len() {
        out.extend_from_slice(&payload[old_pw_nul + 1..]);
    }
    Some(out)
}

/// Replace the password inside a **full** `C2S_CONNECT` packet (including
/// the 4-byte OOB header and type byte).  Returns `None` if the packet
/// is not a valid `C2S_CONNECT` or the password field cannot be located.
pub fn inject_connect_password(packet: &[u8], new_password: &str) -> Option<Vec<u8>> {
    let payload = extract_connect_payload(packet)?;
    let new_payload = replace_connect_password(&payload, new_password)?;
    let mut out = Vec::with_capacity(5 + new_payload.len());
    out.extend_from_slice(&OOB_HEADER);
    out.push(OobType::C2sConnect as u8);
    out.extend_from_slice(&new_payload);
    Some(out)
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
            let flags = PacketFlags::from(data[8]);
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
