use std::fmt;

pub const OOB_HEADER: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];
/// Source Engine writes split header as little-endian i32 `-2` (0xFFFFFFFE).
pub const SPLIT_HEADER: [u8; 4] = [0xFE, 0xFF, 0xFF, 0xFF];

pub const A2S_GETCHALLENGE: u8 = b'q';
pub const S2C_CHALLENGE: u8 = b'A';
pub const C2S_CONNECT: u8 = b'k';
pub const S2C_CONNECTION: u8 = b'B';
pub const S2C_REJECT: u8 = b'9';
pub const A2S_INFO: u8 = b'T';
pub const A2S_PLAYER: u8 = b'U';
pub const A2S_RULES: u8 = b'V';
pub const S2C_INFO: u8 = b'I';

const EDF_PORT: u8 = 0x80;
#[allow(dead_code)]
const EDF_STEAMID: u8 = 0x10;
#[allow(dead_code)]
const EDF_SPECTATOR: u8 = 0x40;
#[allow(dead_code)]
const EDF_KEYWORDS: u8 = 0x20;
#[allow(dead_code)]
const EDF_GAMEID: u8 = 0x01;

pub const NET_NOP: u8 = 0;
pub const NET_DISCONNECT: u8 = 1;
pub const NET_FILE: u8 = 2;
pub const NET_TICK: u8 = 3;
pub const NET_STRINGCMD: u8 = 4;
pub const NET_SETCONVAR: u8 = 5;
pub const NET_SIGNONSTATE: u8 = 6;
pub const NETMSG_TYPE_BITS: u32 = 6;

pub const SIGNONSTATE_NONE: u8 = 0;
pub const SIGNONSTATE_CHALLENGE: u8 = 1;
pub const SIGNONSTATE_CONNECTED: u8 = 2;
pub const SIGNONSTATE_NEW: u8 = 3;
pub const SIGNONSTATE_PRESPAWN: u8 = 4;
pub const SIGNONSTATE_SPAWN: u8 = 5;
pub const SIGNONSTATE_FULL: u8 = 6;

pub const PACKET_FLAG_RELIABLE: u8 = 1 << 0;
pub const PACKET_FLAG_COMPRESSED: u8 = 1 << 1;
pub const PACKET_FLAG_ENCRYPTED: u8 = 1 << 2;
pub const PACKET_FLAG_SPLIT: u8 = 1 << 3;
pub const PACKET_FLAG_CHOKED: u8 = 1 << 4;
pub const PACKET_FLAG_CHALLENGE: u8 = 1 << 5;

#[inline]
pub fn is_oob(data: &[u8]) -> bool {
    data.len() >= 5 && data[0..4] == OOB_HEADER
}

#[inline]
pub fn is_split(data: &[u8]) -> bool {
    data.len() >= 4 && data[0..4] == SPLIT_HEADER
}

#[inline]
pub fn is_channel(data: &[u8]) -> bool {
    data.len() >= 9 && !is_oob(data) && !is_split(data)
}

#[inline]
pub fn oob_type(data: &[u8]) -> u8 {
    data.get(4).copied().unwrap_or(0)
}

#[inline]
pub fn is_query(data: &[u8]) -> bool {
    is_oob(data) && matches!(oob_type(data), A2S_INFO | A2S_PLAYER | A2S_RULES)
}

#[inline]
pub fn is_handshake(data: &[u8]) -> bool {
    is_oob(data)
        && matches!(
            oob_type(data),
            A2S_GETCHALLENGE | S2C_CHALLENGE | C2S_CONNECT | S2C_CONNECTION | S2C_REJECT
        )
}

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

/// Translates sequence numbers between client and backend sequence spaces
/// after a backend transfer.
///
/// - backend→client: `seq += outgoing_offset` (bytes 0–3)
/// - client→backend: `ack -= incoming_offset` (bytes 4–7)
#[derive(Debug, Clone, Copy)]
pub struct SeqTranslator {
    pub outgoing_offset: u32,
    pub incoming_offset: u32,
}

impl SeqTranslator {
    pub const ZERO: Self = Self {
        outgoing_offset: 0,
        incoming_offset: 0,
    };

    pub fn new(outgoing_offset: u32, incoming_offset: u32) -> Self {
        Self {
            outgoing_offset,
            incoming_offset,
        }
    }

    #[inline]
    pub fn is_identity(&self) -> bool {
        self.outgoing_offset == 0 && self.incoming_offset == 0
    }

    #[inline]
    pub fn translate_to_client(&self, packet: &mut [u8]) {
        if self.is_identity() || !is_channel(packet) {
            return;
        }
        let seq = read_seq(packet);
        write_seq(packet, seq.wrapping_add(self.outgoing_offset));
    }

    #[inline]
    pub fn translate_to_backend(&self, packet: &mut [u8]) {
        if self.is_identity() || !is_channel(packet) {
            return;
        }
        let ack = read_ack(packet);
        write_ack(packet, ack.wrapping_sub(self.incoming_offset));
    }
}

impl Default for SeqTranslator {
    fn default() -> Self {
        Self::ZERO
    }
}

impl fmt::Display for SeqTranslator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SeqTranslator(out+{}, in-{})",
            self.outgoing_offset, self.incoming_offset
        )
    }
}

pub struct BitWriter {
    buf: Vec<u8>,
    bit_pos: usize,
}

impl BitWriter {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            bit_pos: 0,
        }
    }

    pub fn write_bits(&mut self, value: u32, num_bits: u32) {
        for i in 0..num_bits {
            let bit = (value >> i) & 1;
            let byte_idx = self.bit_pos / 8;
            let bit_idx = self.bit_pos % 8;

            if byte_idx >= self.buf.len() {
                self.buf.push(0);
            }

            if bit == 1 {
                self.buf[byte_idx] |= 1 << bit_idx;
            }

            self.bit_pos += 1;
        }
    }

    pub fn finish(self) -> Vec<u8> {
        self.buf
    }

    pub fn bit_len(&self) -> usize {
        self.bit_pos
    }
}

/// The client keeps its UDP socket, CNetChan, Steam auth, and mounted content
/// but destroys entities/Lua state and shows a loading screen.
pub fn build_signon_reset(out_seq: u32, in_ack: u32) -> Vec<u8> {
    let mut packet = Vec::with_capacity(16);
    packet.extend_from_slice(&out_seq.to_le_bytes());
    packet.extend_from_slice(&in_ack.to_le_bytes());
    packet.push(0x00);

    let mut bits = BitWriter::new();
    bits.write_bits(NET_SIGNONSTATE as u32, NETMSG_TYPE_BITS);
    bits.write_bits(SIGNONSTATE_CONNECTED as u32, 8);
    bits.write_bits((-1i32) as u32, 32);

    packet.extend_from_slice(&bits.finish());
    packet
}

pub fn build_challenge_request() -> Vec<u8> {
    let mut pkt = Vec::with_capacity(32);
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(A2S_GETCHALLENGE);
    pkt.extend_from_slice(b"connect\0");
    pkt.extend_from_slice(&24i32.to_le_bytes());
    pkt
}

pub fn parse_challenge_response(data: &[u8]) -> Option<i32> {
    if data.len() < 9 || !is_oob(data) || oob_type(data) != S2C_CHALLENGE {
        return None;
    }
    Some(i32::from_le_bytes(data[5..9].try_into().ok()?))
}

pub fn extract_connect_payload(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 6 || !is_oob(data) || oob_type(data) != C2S_CONNECT {
        return None;
    }
    Some(data[5..].to_vec())
}

const CONNECT_CHALLENGE_OFFSET: usize = 8;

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
    pkt.push(C2S_CONNECT);
    pkt.extend_from_slice(&payload);
    Some(pkt)
}

pub fn is_connection_accepted(data: &[u8]) -> bool {
    is_oob(data) && data.len() >= 5 && oob_type(data) == S2C_CONNECTION
}

pub fn is_connection_rejected(data: &[u8]) -> bool {
    is_oob(data) && data.len() >= 5 && oob_type(data) == S2C_REJECT
}

pub fn rejection_reason(data: &[u8]) -> Option<String> {
    if !is_connection_rejected(data) || data.len() <= 5 {
        return None;
    }
    let reason_bytes = &data[5..];
    let end = reason_bytes.iter().position(|&b| b == 0).unwrap_or(reason_bytes.len());
    String::from_utf8_lossy(&reason_bytes[..end])
        .to_string()
        .into()
}

pub fn build_oob_disconnect() -> Vec<u8> {
    // No standard OOB disconnect in Source Engine; backend times out on its own.
    Vec::new()
}

pub fn build_channel_disconnect(out_seq: u32, in_ack: u32, reason: &str) -> Vec<u8> {
    let mut packet = Vec::with_capacity(64);
    packet.extend_from_slice(&out_seq.to_le_bytes());
    packet.extend_from_slice(&in_ack.to_le_bytes());
    packet.push(0x00);

    let mut bits = BitWriter::new();
    bits.write_bits(NET_DISCONNECT as u32, NETMSG_TYPE_BITS);
    for &b in reason.as_bytes() {
        bits.write_bits(b as u32, 8);
    }
    bits.write_bits(0, 8);

    packet.extend_from_slice(&bits.finish());
    packet
}

/// Best-effort: only detects disconnect in unreliable packets.
/// Reliable packets have variable-length subchannel headers that shift
/// the payload offset, so we skip those — the session reaper catches them.
#[inline]
pub fn sniff_disconnect(data: &[u8]) -> bool {
    if !is_channel(data) {
        return false;
    }
    if data[8] & PACKET_FLAG_RELIABLE != 0 {
        return false;
    }
    // Message payload starts after byte 8 (flags).  Optional header fields
    // shift the payload start:
    //   - CHOKED  (0x10): +1 byte (choked packet count)
    //   - CHALLENGE (0x20): +4 bytes (challenge number)
    let mut payload_start: usize = 9;
    if data[8] & PACKET_FLAG_CHOKED != 0 {
        payload_start += 1;
    }
    if data[8] & PACKET_FLAG_CHALLENGE != 0 {
        payload_start += 4;
    }
    if data.len() <= payload_start {
        return false;
    }
    (data[payload_start] & 0x3F) == NET_DISCONNECT
}

#[inline]
pub fn is_connection_start(data: &[u8]) -> bool {
    is_oob(data) && oob_type(data) == A2S_GETCHALLENGE
}

/// Human-readable packet type description for logging.
pub fn describe_packet(data: &[u8]) -> String {
    if data.len() < 4 {
        return format!("tiny({} bytes)", data.len());
    }
    if is_oob(data) {
        let t = oob_type(data);
        let name = match t {
            A2S_GETCHALLENGE => "A2S_GETCHALLENGE",
            S2C_CHALLENGE => "S2C_CHALLENGE",
            C2S_CONNECT => "C2S_CONNECT",
            S2C_CONNECTION => "S2C_CONNECTION",
            S2C_REJECT => "S2C_REJECT",
            A2S_INFO => "A2S_INFO",
            A2S_PLAYER => "A2S_PLAYER",
            A2S_RULES => "A2S_RULES",
            S2C_INFO => "S2C_INFO",
            _ => "OOB_UNKNOWN",
        };
        format!("OOB:{}(0x{:02X}, {} bytes)", name, t, data.len())
    } else if is_split(data) {
        format!("SPLIT({} bytes)", data.len())
    } else if is_channel(data) {
        let seq = read_seq(data);
        let ack = read_ack(data);
        let flags = data[8];
        let mut flag_names = Vec::new();
        if flags & PACKET_FLAG_RELIABLE != 0 { flag_names.push("REL"); }
        if flags & PACKET_FLAG_COMPRESSED != 0 { flag_names.push("COMP"); }
        if flags & PACKET_FLAG_ENCRYPTED != 0 { flag_names.push("ENC"); }
        if flags & PACKET_FLAG_SPLIT != 0 { flag_names.push("SPLIT"); }
        if flags & PACKET_FLAG_CHOKED != 0 { flag_names.push("CHOKE"); }
        if flags & PACKET_FLAG_CHALLENGE != 0 { flag_names.push("CHAL"); }
        let f = if flag_names.is_empty() { "none".to_string() } else { flag_names.join("|") };
        format!("CHAN(seq={}, ack={}, flags={}, {} bytes)", seq, ack, f, data.len())
    } else {
        format!("UNKNOWN({} bytes, header={:02X?})", data.len(), &data[..data.len().min(4)])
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

fn skip_nul_string(data: &[u8], pos: usize) -> Option<usize> {
    data.get(pos..)?.iter().position(|&b| b == 0).map(|i| pos + i + 1)
}

/// S2C_INFO layout after `FF FF FF FF 49`:
///   protocol(u8), name(str0), map(str0), folder(str0), game(str0),
///   app_id(u16), players(u8), max(u8), bots(u8),
///   type(u8), env(u8), vis(u8), vac(u8), version(str0), edf(u8)
///   if edf & 0x80: port(u16 LE) ← rewritten here
pub fn rewrite_info_port(data: &mut [u8], new_port: u16) -> bool {
    if data.len() < 6 || !is_oob(data) || oob_type(data) != S2C_INFO {
        return false;
    }

    let mut pos: usize = 5;

    if pos >= data.len() { return false; }
    pos += 1; // protocol: u8

    for _ in 0..4 {
        match skip_nul_string(data, pos) {
            Some(p) => pos = p,
            None => return false,
        }
    }

    // app_id(u16) + players(u8) + max(u8) + bots(u8)
    // + type(u8) + env(u8) + vis(u8) + vac(u8) = 9 bytes
    if pos + 9 > data.len() { return false; }
    pos += 9;

    match skip_nul_string(data, pos) {
        Some(p) => pos = p,
        None => return false,
    }

    if pos >= data.len() { return false; }
    let edf = data[pos];
    pos += 1;

    if edf & EDF_PORT != 0 {
        if pos + 2 > data.len() { return false; }
        data[pos..pos + 2].copy_from_slice(&new_port.to_le_bytes());
        return true;
    }

    false
}

#[inline]
pub fn is_info_response(data: &[u8]) -> bool {
    is_oob(data) && oob_type(data) == S2C_INFO
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oob_detection() {
        let oob = [0xFF, 0xFF, 0xFF, 0xFF, b'q', 0x00];
        assert!(is_oob(&oob));
        assert!(!is_channel(&oob));
        assert_eq!(oob_type(&oob), b'q');

        let channel = [0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert!(!is_oob(&channel));
        assert!(is_channel(&channel));
    }

    #[test]
    fn split_detection() {
        // Little-endian i32 -2 = 0xFFFFFFFE = [0xFE, 0xFF, 0xFF, 0xFF]
        let split = [0xFE, 0xFF, 0xFF, 0xFF, 0x01, 0x00, 0x00, 0x00, 0x00];
        assert!(is_split(&split));
        assert!(!is_oob(&split));
        assert!(!is_channel(&split));

        // Big-endian ordering must NOT match (old bug)
        let big_endian = [0xFF, 0xFF, 0xFF, 0xFE, 0x01, 0x00, 0x00, 0x00, 0x00];
        assert!(!is_split(&big_endian));
    }

    #[test]
    fn seq_read_write() {
        let mut pkt = [0u8; 16];
        write_seq(&mut pkt, 42);
        write_ack(&mut pkt, 99);
        assert_eq!(read_seq(&pkt), 42);
        assert_eq!(read_ack(&pkt), 99);
    }

    #[test]
    fn translator_identity() {
        let t = SeqTranslator::ZERO;
        assert!(t.is_identity());

        let mut pkt = [0u8; 16];
        write_seq(&mut pkt, 100);
        write_ack(&mut pkt, 200);
        t.translate_to_client(&mut pkt);
        t.translate_to_backend(&mut pkt);
        assert_eq!(read_seq(&pkt), 100);
        assert_eq!(read_ack(&pkt), 200);
    }

    #[test]
    fn translator_offset() {
        let t = SeqTranslator::new(5000, 5000);

        // Backend→client: seq 1 → 5001
        let mut pkt = vec![0u8; 16];
        write_seq(&mut pkt, 1);
        write_ack(&mut pkt, 50);
        pkt[8] = 0x00;
        t.translate_to_client(&mut pkt);
        assert_eq!(read_seq(&pkt), 5001);
        assert_eq!(read_ack(&pkt), 50);

        // Client→backend: ack 5001 → 1
        let mut pkt = vec![0u8; 16];
        write_seq(&mut pkt, 500);
        write_ack(&mut pkt, 5001);
        pkt[8] = 0x00;
        t.translate_to_backend(&mut pkt);
        assert_eq!(read_seq(&pkt), 500);
        assert_eq!(read_ack(&pkt), 1);
    }

    #[test]
    fn translator_wrapping() {
        let t = SeqTranslator::new(u32::MAX - 10, u32::MAX - 10);

        let mut pkt = vec![0u8; 16];
        write_seq(&mut pkt, 20);
        pkt[8] = 0x00;
        t.translate_to_client(&mut pkt);
        // 20 + (4294967285) should wrap
        assert_eq!(read_seq(&pkt), 20_u32.wrapping_add(u32::MAX - 10));
    }

    #[test]
    fn translator_skips_oob() {
        let t = SeqTranslator::new(5000, 5000);
        let mut oob = vec![0xFF, 0xFF, 0xFF, 0xFF, b'q', 0, 0, 0, 0, 0, 0, 0, 0];
        let original = oob.clone();
        t.translate_to_client(&mut oob);
        assert_eq!(oob, original, "OOB packets must not be modified");
    }

    #[test]
    fn bit_writer_signon_reset() {
        let mut w = BitWriter::new();
        w.write_bits(NET_SIGNONSTATE as u32, NETMSG_TYPE_BITS); // 6 bits: value 6
        w.write_bits(SIGNONSTATE_CONNECTED as u32, 8); // 8 bits: value 2
        w.write_bits((-1i32) as u32, 32); // 32 bits: 0xFFFFFFFF

        assert_eq!(w.bit_len(), 46);
        let bytes = w.finish();
        assert_eq!(bytes.len(), 6); // ceil(46/8) = 6

        // Verify byte 0: bits 0-5 = type 6, bits 6-7 = state bits 0-1
        assert_eq!(bytes[0], 0x86);
        assert_eq!(bytes[1], 0xC0);
        assert_eq!(bytes[2], 0xFF);
        assert_eq!(bytes[3], 0xFF);
        assert_eq!(bytes[4], 0xFF);
        // Byte 5: spawn bits 26-31 (6 bits), remaining 2 bits zero
        assert_eq!(bytes[5], 0x3F);
    }

    #[test]
    fn signon_reset_packet() {
        let pkt = build_signon_reset(1000, 999);
        assert_eq!(pkt.len(), 15);
        assert_eq!(read_seq(&pkt), 1000);
        assert_eq!(read_ack(&pkt), 999);
        assert_eq!(pkt[8], 0x00);
        assert_eq!(pkt[9], 0x86);
    }

    #[test]
    fn challenge_request_format() {
        let pkt = build_challenge_request();
        assert!(is_oob(&pkt));
        assert_eq!(oob_type(&pkt), A2S_GETCHALLENGE);
        assert_eq!(&pkt[5..13], b"connect\0");
    }

    #[test]
    fn parse_challenge() {
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&OOB_HEADER);
        pkt.push(S2C_CHALLENGE);
        pkt.extend_from_slice(&12345i32.to_le_bytes());
        pkt.extend_from_slice(&[0; 16]);

        assert_eq!(parse_challenge_response(&pkt), Some(12345));
    }

    #[test]
    fn connect_payload_extraction_and_rebuild() {
        let mut connect = Vec::new();
        connect.extend_from_slice(&OOB_HEADER);
        connect.push(C2S_CONNECT);
        connect.extend_from_slice(&24i32.to_le_bytes());
        connect.extend_from_slice(&3i32.to_le_bytes());
        connect.extend_from_slice(&99999i32.to_le_bytes());
        connect.extend_from_slice(b"PlayerName\0");
        connect.extend_from_slice(b"\0");
        connect.extend_from_slice(b"some_auth_ticket_data");

        let payload = extract_connect_payload(&connect).unwrap();
        assert_eq!(payload.len(), connect.len() - 5);

        // Rebuild with new challenge
        let rebuilt = build_connect_with_challenge(&payload, 55555).unwrap();
        assert!(is_oob(&rebuilt));
        assert_eq!(oob_type(&rebuilt), C2S_CONNECT);

        // Verify the challenge was replaced
        let new_payload = &rebuilt[5..];
        let new_challenge = i32::from_le_bytes(
            new_payload[CONNECT_CHALLENGE_OFFSET..CONNECT_CHALLENGE_OFFSET + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(new_challenge, 55555);
        assert_eq!(&new_payload[..4], &24i32.to_le_bytes());
    }

    #[test]
    fn connection_accepted_rejected() {
        let accepted = vec![0xFF, 0xFF, 0xFF, 0xFF, S2C_CONNECTION, 0, 0, 0];
        assert!(is_connection_accepted(&accepted));
        assert!(!is_connection_rejected(&accepted));

        let mut rejected = vec![0xFF, 0xFF, 0xFF, 0xFF, S2C_REJECT];
        rejected.extend_from_slice(b"Server full\0");
        assert!(is_connection_rejected(&rejected));
        assert!(!is_connection_accepted(&rejected));
        assert_eq!(rejection_reason(&rejected).unwrap(), "Server full");
    }

    #[test]
    fn sniff_disconnect_unreliable() {
        // Build an unreliable channel packet with net_Disconnect (type 1) as first message.
        // Byte 9 lower 6 bits = 0b000001 = 0x01
        let mut pkt = vec![0u8; 16];
        // seq=100, ack=99, flags=0 (unreliable)
        pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
        pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
        pkt[8] = 0x00;
        pkt[9] = 0x01; // NET_DISCONNECT in lower 6 bits
        assert!(sniff_disconnect(&pkt));
    }

    #[test]
    fn sniff_disconnect_choked_not_false_positive() {
        // Choked packet with choked_count=1 must NOT be detected as disconnect.
        // Byte 9 is the choked count here, not the message type.
        let mut pkt = vec![0u8; 16];
        pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
        pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
        pkt[8] = PACKET_FLAG_CHOKED; // 0x10
        pkt[9] = 0x01; // choked count = 1 (NOT a disconnect!)
        pkt[10] = 0x03; // actual message type: NET_TICK
        assert!(!sniff_disconnect(&pkt), "Choked count of 1 must not be mistaken for NET_DISCONNECT");
    }

    #[test]
    fn sniff_disconnect_choked_real_disconnect() {
        // Choked packet where the actual payload IS a disconnect.
        let mut pkt = vec![0u8; 16];
        pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
        pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
        pkt[8] = PACKET_FLAG_CHOKED;
        pkt[9] = 0x02; // choked count = 2
        pkt[10] = 0x01; // NET_DISCONNECT in lower 6 bits
        assert!(sniff_disconnect(&pkt));
    }

    #[test]
    fn sniff_disconnect_challenge_not_false_positive() {
        // Reproduces the real-world bug: PACKET_FLAG_CHALLENGE (0x20) inserts
        // 4 challenge bytes before the payload.  Without accounting for this,
        // a challenge value like 0xC1 (& 0x3F == 1 == NET_DISCONNECT) causes
        // a false positive.
        //
        // Real packet from logs:
        // 03 00 00 00 01 00 00 00 20 C1 6D 01 FD 23 DA 71
        let pkt: Vec<u8> = vec![
            0x03, 0x00, 0x00, 0x00, // seq = 3
            0x01, 0x00, 0x00, 0x00, // ack = 1
            0x20,                   // flags = CHALLENGE
            0xC1, 0x6D, 0x01, 0xFD, // challenge bytes (NOT message data)
            0x23, 0xDA, 0x71,       // actual payload (0x23 = not disconnect)
        ];
        assert!(!sniff_disconnect(&pkt), "Challenge bytes must not be mistaken for NET_DISCONNECT");
    }

    #[test]
    fn sniff_disconnect_challenge_real_disconnect() {
        // CHALLENGE flag set, but the actual payload (after 4 challenge bytes)
        // IS a disconnect.
        let mut pkt = vec![0u8; 18];
        pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
        pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
        pkt[8] = PACKET_FLAG_CHALLENGE; // 0x20
        pkt[9..13].copy_from_slice(&[0xAB, 0xCD, 0xEF, 0x12]); // challenge
        pkt[13] = 0x01; // NET_DISCONNECT at actual payload start
        assert!(sniff_disconnect(&pkt));
    }

    #[test]
    fn sniff_disconnect_choked_and_challenge() {
        // Both CHOKED and CHALLENGE flags: +1 (choked count) +4 (challenge)
        // = payload starts at byte 14.
        let mut pkt = vec![0u8; 18];
        pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
        pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
        pkt[8] = PACKET_FLAG_CHOKED | PACKET_FLAG_CHALLENGE; // 0x30
        pkt[9] = 0x01;  // choked count (NOT disconnect!)
        pkt[10..14].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]); // challenge (first byte = 0x01, NOT disconnect!)
        pkt[14] = 0x03; // actual payload: NET_TICK, not disconnect
        assert!(!sniff_disconnect(&pkt));

        // Same but real disconnect at byte 14
        pkt[14] = 0x01; // NET_DISCONNECT
        assert!(sniff_disconnect(&pkt));
    }

    #[test]
    fn sniff_disconnect_split_packet_not_false_positive() {
        // Reproduces the real-world bug: a split packet (0xFE 0xFF 0xFF 0xFF)
        // was misidentified as a channel packet because SPLIT_HEADER was wrong.
        // Exact packet from production logs (first 16 bytes):
        let pkt: Vec<u8> = vec![
            0xFE, 0xFF, 0xFF, 0xFF, // split header (LE i32 -2)
            0x02, 0x00, 0x00, 0x00, // split payload
            0x04,                   // more split payload
            0x01, 0xE0, 0x04, 0x42, 0x70, 0x17, 0x42, // data
        ];
        assert!(is_split(&pkt), "Must be recognized as a split packet");
        assert!(!is_channel(&pkt), "Split packets must not be classified as channel");
        assert!(!sniff_disconnect(&pkt), "Split packets must not trigger disconnect detection");
    }

    #[test]
    fn sniff_disconnect_reliable_skipped() {
        // Reliable packet — we don't attempt to parse it
        let mut pkt = vec![0u8; 16];
        pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
        pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
        pkt[8] = PACKET_FLAG_RELIABLE;
        pkt[9] = 0x01;
        assert!(!sniff_disconnect(&pkt), "Should not detect disconnect in reliable packets");
    }

    #[test]
    fn sniff_disconnect_non_disconnect() {
        // Unreliable packet with net_Tick (type 3) as first message
        let mut pkt = vec![0u8; 16];
        pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
        pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
        pkt[8] = 0x00;
        pkt[9] = 0x03; // NET_TICK
        assert!(!sniff_disconnect(&pkt));
    }

    #[test]
    fn sniff_disconnect_oob_not_detected() {
        // OOB packet should not be detected as disconnect
        let oob = vec![0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0, 0, 0, 0, 0];
        assert!(!sniff_disconnect(&oob));
    }

    #[test]
    fn is_connection_start_valid() {
        let getchallenge = vec![0xFF, 0xFF, 0xFF, 0xFF, b'q', 0, 0, 0];
        assert!(is_connection_start(&getchallenge));

        // A2S_INFO is NOT a connection start
        let info_query = vec![0xFF, 0xFF, 0xFF, 0xFF, b'T', 0, 0, 0];
        assert!(!is_connection_start(&info_query));

        // Channel packets are not connection starts
        let channel = vec![0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert!(!is_connection_start(&channel));
    }

    #[test]
    fn query_detection() {
        let info = vec![0xFF, 0xFF, 0xFF, 0xFF, b'T', 0];
        assert!(is_query(&info));

        let player = vec![0xFF, 0xFF, 0xFF, 0xFF, b'U', 0];
        assert!(is_query(&player));

        let rules = vec![0xFF, 0xFF, 0xFF, 0xFF, b'V', 0];
        assert!(is_query(&rules));

        let challenge = vec![0xFF, 0xFF, 0xFF, 0xFF, b'q', 0];
        assert!(!is_query(&challenge));

        let channel = vec![0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert!(!is_query(&channel));
    }

    fn build_fake_s2c_info(backend_port: u16) -> Vec<u8> {
        let mut pkt = Vec::new();
        // OOB header + S2C_INFO type
        pkt.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, S2C_INFO]);
        // protocol
        pkt.push(17);
        // name\0
        pkt.extend_from_slice(b"Test Server\0");
        // map\0
        pkt.extend_from_slice(b"gm_construct\0");
        // folder\0
        pkt.extend_from_slice(b"garrysmod\0");
        // game\0
        pkt.extend_from_slice(b"Garry's Mod\0");
        // steam_app_id: u16 LE (4000 = GMod)
        pkt.extend_from_slice(&4000u16.to_le_bytes());
        // players, max_players, bots
        pkt.extend_from_slice(&[12, 64, 0]);
        // server_type('d'), environment('l'), visibility(0=public), vac(1)
        pkt.extend_from_slice(&[b'd', b'l', 0, 1]);
        // version\0
        pkt.extend_from_slice(b"2024.06.12\0");
        // EDF: 0x80 (port present) | 0x10 (steamid present)
        pkt.push(0x80 | 0x10);
        // port: u16 LE
        pkt.extend_from_slice(&backend_port.to_le_bytes());
        // steamid: u64 LE (fake)
        pkt.extend_from_slice(&12345678u64.to_le_bytes());
        pkt
    }

    #[test]
    fn rewrite_info_port_success() {
        let mut pkt = build_fake_s2c_info(27016);
        // Verify original port is 27016
        assert!(is_info_response(&pkt));

        let result = rewrite_info_port(&mut pkt, 27015);
        assert!(result, "Should successfully rewrite port");

        // Rebuild to verify — parse the port field back
        let check = build_fake_s2c_info(27015);
        assert_eq!(pkt, check, "Packet should now have port 27015");
    }

    #[test]
    fn rewrite_info_port_no_edf_port() {
        // Build a response with EDF that has steamid but NO port flag
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, S2C_INFO]);
        pkt.push(17);
        pkt.extend_from_slice(b"Srv\0");
        pkt.extend_from_slice(b"map\0");
        pkt.extend_from_slice(b"gmod\0");
        pkt.extend_from_slice(b"GMod\0");
        pkt.extend_from_slice(&4000u16.to_le_bytes());
        pkt.extend_from_slice(&[0, 64, 0, b'd', b'l', 0, 1]);
        pkt.extend_from_slice(b"1.0\0");
        pkt.push(0x10); // EDF: steamid only, no port
        pkt.extend_from_slice(&999u64.to_le_bytes());

        let original = pkt.clone();
        let result = rewrite_info_port(&mut pkt, 27015);
        assert!(!result, "Should return false when no port field in EDF");
        assert_eq!(pkt, original, "Packet should be unchanged");
    }

    #[test]
    fn rewrite_info_port_not_info_response() {
        // A2S_INFO query (type 'T', not 'I')
        let mut pkt = vec![0xFF, 0xFF, 0xFF, 0xFF, b'T', 0, 0, 0];
        assert!(!rewrite_info_port(&mut pkt, 27015));

        // Channel packet
        let mut chan = vec![0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert!(!rewrite_info_port(&mut chan, 27015));
    }

    #[test]
    fn rewrite_info_port_truncated() {
        // Truncated packet — missing EDF/port
        let mut pkt = vec![0xFF, 0xFF, 0xFF, 0xFF, S2C_INFO, 17];
        pkt.extend_from_slice(b"S\0M\0F\0G\0"); // 4 strings
        // Missing the rest of the fixed fields
        assert!(!rewrite_info_port(&mut pkt, 27015));
    }

    // ── Hardening: no function panics on empty, short, or truncated input ──

    #[test]
    fn no_panic_on_empty_input() {
        let empty: &[u8] = &[];

        assert!(!is_oob(empty));
        assert!(!is_split(empty));
        assert!(!is_channel(empty));
        assert!(!is_query(empty));
        assert!(!is_handshake(empty));
        assert!(!is_connection_start(empty));
        assert!(!is_connection_accepted(empty));
        assert!(!is_connection_rejected(empty));
        assert!(!is_info_response(empty));
        assert!(!sniff_disconnect(empty));
        assert_eq!(oob_type(empty), 0);
        assert_eq!(read_seq(empty), 0);
        assert_eq!(read_ack(empty), 0);
        assert_eq!(parse_challenge_response(empty), None);
        assert_eq!(extract_connect_payload(empty), None);
        assert_eq!(build_connect_with_challenge(&[], 0), None);
        assert_eq!(rejection_reason(empty), None);
        assert!(!rewrite_info_port(&mut vec![], 27015));
    }

    #[test]
    fn no_panic_on_short_input() {
        let one = [0x42u8];
        let three = [0xFF, 0xFF, 0xFF];
        // OOB header present but type byte missing
        let four_oob = [0xFF, 0xFF, 0xFF, 0xFF];

        assert!(!is_oob(&one));
        assert!(!is_oob(&three));
        assert!(!is_oob(&four_oob));
        assert!(!is_query(&four_oob));
        assert!(!is_handshake(&four_oob));
        assert!(!is_connection_start(&four_oob));
        assert!(!is_connection_accepted(&four_oob));
        assert!(!is_info_response(&four_oob));
        assert!(!is_channel(&one));
        assert!(!sniff_disconnect(&one));
        assert!(!sniff_disconnect(&[0u8; 8]));

        assert_eq!(oob_type(&three), 0);
        assert_eq!(read_seq(&one), 0);
        assert_eq!(read_ack(&[0u8; 4]), 0);

        assert_eq!(parse_challenge_response(&four_oob), None);
        assert_eq!(extract_connect_payload(&four_oob), None);
        assert_eq!(rejection_reason(&four_oob), None);
    }

    #[test]
    fn write_seq_ack_noop_on_short_buffer() {
        let mut buf2 = [0u8; 2];
        write_seq(&mut buf2, 0xDEADBEEF);
        assert_eq!(buf2, [0, 0], "too short for write_seq");

        let mut buf6 = [0u8; 6];
        write_ack(&mut buf6, 0xDEADBEEF);
        assert_eq!(buf6, [0; 6], "too short for write_ack");
    }

    #[test]
    fn translator_noop_on_short_packets() {
        let t = SeqTranslator::new(100, 100);
        let mut short = [0u8; 4];
        let original = short;
        t.translate_to_client(&mut short);
        t.translate_to_backend(&mut short);
        assert_eq!(short, original);
    }

    #[test]
    fn rewrite_info_port_truncated_at_each_stage() {
        // Just header + type, no protocol byte
        let mut a = vec![0xFF, 0xFF, 0xFF, 0xFF, S2C_INFO];
        assert!(!rewrite_info_port(&mut a, 27015));

        // Protocol byte present but no strings
        let mut b = vec![0xFF, 0xFF, 0xFF, 0xFF, S2C_INFO, 17];
        assert!(!rewrite_info_port(&mut b, 27015));

        // Only 2 of 4 strings present
        let mut c = vec![0xFF, 0xFF, 0xFF, 0xFF, S2C_INFO, 17];
        c.extend_from_slice(b"S\0M\0");
        assert!(!rewrite_info_port(&mut c, 27015));

        // All 4 strings but missing fixed fields
        let mut d = vec![0xFF, 0xFF, 0xFF, 0xFF, S2C_INFO, 17];
        d.extend_from_slice(b"S\0M\0F\0G\0");
        assert!(!rewrite_info_port(&mut d, 27015));

        // Fixed fields present but truncated before EDF
        let mut e = vec![0xFF, 0xFF, 0xFF, 0xFF, S2C_INFO, 17];
        e.extend_from_slice(b"S\0M\0F\0G\0");
        e.extend_from_slice(&4000u16.to_le_bytes());
        e.extend_from_slice(&[12, 64, 0, b'd', b'l', 0, 1]);
        e.extend_from_slice(b"1.0\0");
        // EDF byte missing
        assert!(!rewrite_info_port(&mut e, 27015));

        // EDF says port present but port bytes missing
        let mut f = e.clone();
        f.push(EDF_PORT);
        assert!(!rewrite_info_port(&mut f, 27015));

        // Only 1 port byte present
        let mut g = f.clone();
        g.push(0x00);
        assert!(!rewrite_info_port(&mut g, 27015));
    }
}
