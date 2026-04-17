use super::packet::classify;
use super::types::{Packet, PacketFlags};

// ── Channel challenge reading ──────────────────────────────────────

/// Locate the byte offset of the 4-byte challenge value inside a
/// channel packet.  Returns `None` if the packet is too short.
///
/// Header layout (Source Engine multiplayer):
///   [seq:4][ack:4][flags:1][checksum:2][relState:1][choked:1?][challenge:4?]
///
/// Src: engine/net_chan.cpp CNetChan::ProcessPacketHeader
fn find_challenge_byte_offset(packet: &[u8]) -> Option<usize> {
    let flags = PacketFlags::from_bits_truncate(packet[8]);
    if !flags.contains(PacketFlags::CHALLENGE) {
        return None;
    }

    // seq(4) + ack(4) + flags(1) + checksum(2) + relState(1) = 12
    let mut off: usize = 12;

    if flags.contains(PacketFlags::CHOKED) {
        off += 1;
    }

    if off + 4 > packet.len() {
        return None;
    }

    Some(off)
}

/// Read the channel challenge from a packet.  Returns `None` if the
/// packet has no CHALLENGE flag or is too short.
pub fn read_channel_challenge(packet: &[u8]) -> Option<u32> {
    if packet.len() < 16 || !matches!(classify(packet), Packet::Channel) {
        return None;
    }
    let flags = PacketFlags::from_bits_truncate(packet[8]);
    if !flags.contains(PacketFlags::CHALLENGE) {
        return None;
    }
    let off = find_challenge_byte_offset(packet)?;
    Some(u32::from_le_bytes(
        packet[off..off + 4]
            .try_into()
            .expect("slice too short for u32"),
    ))
}

// ── BitWriter ──────────────────────────────────────────────────────

/// Source Engine writes bits LSB-first within each byte.
/// Src: tier1/bitbuf.cpp CBitWrite::WriteUBitLong
pub struct BitWriter {
    buf: Vec<u8>,
    bit_pos: usize,
}

impl Default for BitWriter {
    fn default() -> Self {
        Self {
            buf: Vec::new(),
            bit_pos: 0,
        }
    }
}

impl BitWriter {
    pub fn new() -> Self {
        Self::default()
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
