use std::fmt;

use super::packet::{classify, read_ack, read_seq, write_ack, write_seq};
use super::types::{Packet, PacketFlags};

/// After a backend transfer, old and new backends have independent seq
/// spaces.  This translator offsets seq/ack so the client sees a
/// continuous stream despite the backend switch.
///
/// The channel challenge also differs between old and new backends.
/// Source Engine validates the challenge on every channel packet — a
/// mismatch causes a silent drop.  The translator swaps the challenge
/// value in both directions so both sides see the challenge they expect.
///
/// Src: engine/net_chan.cpp CNetChan::ProcessPacket (seq/ack validation)
///      engine/net_chan.cpp CNetChan::ProcessPacketHeader (challenge check)
#[derive(Debug, Clone, Copy)]
pub struct SeqTranslator {
    /// Offset added to backend seq / subtracted from client ack.
    /// This is the backend's sequence-number space shift.
    pub backend_seq_offset: u32,
    /// Offset added to backend ack / subtracted from client seq.
    /// This is the client's sequence-number space shift.
    pub client_seq_offset: u32,
    /// Challenge the client expects (from the original connection).
    pub client_challenge: u32,
    /// Challenge the current backend expects.
    pub backend_challenge: u32,
}

impl SeqTranslator {
    pub const ZERO: Self = Self {
        backend_seq_offset: 0,
        client_seq_offset: 0,
        client_challenge: 0,
        backend_challenge: 0,
    };

    pub fn new_with_challenge(
        backend_seq_offset: u32,
        client_seq_offset: u32,
        client_challenge: u32,
        backend_challenge: u32,
    ) -> Self {
        Self {
            backend_seq_offset,
            client_seq_offset,
            client_challenge,
            backend_challenge,
        }
    }

    #[inline]
    pub fn is_identity(&self) -> bool {
        self.backend_seq_offset == 0
            && self.client_seq_offset == 0
            && self.client_challenge == self.backend_challenge
    }

    #[inline]
    fn needs_challenge_swap(&self) -> bool {
        self.client_challenge != self.backend_challenge
            && self.client_challenge != 0
            && self.backend_challenge != 0
    }

    /// Backend→Client: seq+offset, ack+offset, swap challenge.
    #[inline]
    pub fn translate_to_client(&self, packet: &mut [u8]) {
        if !matches!(classify(packet), Packet::Channel) {
            return;
        }
        if self.backend_seq_offset != 0 {
            let seq = read_seq(packet);
            write_seq(packet, seq.wrapping_add(self.backend_seq_offset));
        }
        if self.client_seq_offset != 0 {
            let ack = read_ack(packet);
            write_ack(packet, ack.wrapping_add(self.client_seq_offset));
        }
        if self.needs_challenge_swap() {
            swap_challenge(packet, self.backend_challenge, self.client_challenge);
        }
    }

    /// Client→Backend: seq-offset, ack-offset, swap challenge.
    #[inline]
    pub fn translate_to_backend(&self, packet: &mut [u8]) {
        if !matches!(classify(packet), Packet::Channel) {
            return;
        }
        if self.client_seq_offset != 0 {
            let seq = read_seq(packet);
            write_seq(packet, seq.wrapping_sub(self.client_seq_offset));
        }
        if self.backend_seq_offset != 0 {
            let ack = read_ack(packet);
            write_ack(packet, ack.wrapping_sub(self.backend_seq_offset));
        }
        if self.needs_challenge_swap() {
            swap_challenge(packet, self.client_challenge, self.backend_challenge);
        }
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
            "SeqTranslator(backend_seq+{}, client_seq+{}",
            self.backend_seq_offset, self.client_seq_offset,
        )?;
        if self.needs_challenge_swap() {
            write!(
                f,
                ", chal 0x{:08X}→0x{:08X}",
                self.client_challenge, self.backend_challenge,
            )?;
        }
        write!(f, ")")
    }
}

// ── Challenge swap ──────────────────────────────────────────────────

/// Find the challenge in a channel packet and replace `expected` with
/// `replacement`.
///
/// Src: engine/net_chan.cpp CNetChan::ProcessPacketHeader
fn swap_challenge(packet: &mut [u8], expected: u32, replacement: u32) {
    if packet.len() < 10 {
        return;
    }
    let flags = PacketFlags::from_bits_truncate(packet[8]);
    if !flags.contains(PacketFlags::CHALLENGE) {
        return;
    }

    if let Some(off) = find_challenge_byte_offset(packet) {
        let current = read_u32_le(packet, off);
        if current == expected {
            write_u32_le(packet, off, replacement);
        } else {
            tracing::warn!(
                "Challenge swap: expected 0x{:08X} at byte {}, found 0x{:08X} (flags=0x{:02X}, len={})",
                expected, off, current, flags.bits(), packet.len(),
            );
        }
    } else {
        tracing::warn!(
            "Challenge swap: could not locate challenge (flags=0x{:02X}, len={})",
            flags.bits(), packet.len(),
        );
    }
}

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
    Some(read_u32_le(packet, off))
}

// ── Byte-level helpers ──────────────────────────────────────────────

/// Read a little-endian u32 at a byte offset.
#[inline]
fn read_u32_le(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        data[offset..offset + 4]
            .try_into()
            .expect("slice too short for u32"),
    )
}

/// Write a little-endian u32 at a byte offset.
#[inline]
fn write_u32_le(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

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
