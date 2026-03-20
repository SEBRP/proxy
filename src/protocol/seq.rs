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
    pub outgoing_offset: u32,
    pub incoming_offset: u32,
    /// Challenge the client expects (from the original connection).
    pub client_challenge: u32,
    /// Challenge the current backend expects.
    pub backend_challenge: u32,
}

impl SeqTranslator {
    pub const ZERO: Self = Self {
        outgoing_offset: 0,
        incoming_offset: 0,
        client_challenge: 0,
        backend_challenge: 0,
    };

    pub fn new(outgoing_offset: u32, incoming_offset: u32) -> Self {
        Self {
            outgoing_offset,
            incoming_offset,
            client_challenge: 0,
            backend_challenge: 0,
        }
    }

    pub fn new_with_challenge(
        outgoing_offset: u32,
        incoming_offset: u32,
        client_challenge: u32,
        backend_challenge: u32,
    ) -> Self {
        Self {
            outgoing_offset,
            incoming_offset,
            client_challenge,
            backend_challenge,
        }
    }

    #[inline]
    pub fn is_identity(&self) -> bool {
        self.outgoing_offset == 0
            && self.incoming_offset == 0
            && self.client_challenge == self.backend_challenge
    }

    #[inline]
    fn needs_challenge_swap(&self) -> bool {
        self.client_challenge != self.backend_challenge
            && self.client_challenge != 0
            && self.backend_challenge != 0
    }

    /// Backend→Client: offset seq, swap challenge (backend→client).
    #[inline]
    pub fn translate_to_client(&self, packet: &mut [u8]) {
        if !matches!(classify(packet), Packet::Channel) {
            return;
        }
        if self.outgoing_offset != 0 {
            let seq = read_seq(packet);
            write_seq(packet, seq.wrapping_add(self.outgoing_offset));
        }
        if self.needs_challenge_swap() {
            swap_challenge(packet, self.backend_challenge, self.client_challenge);
        }
    }

    /// Client→Backend: offset ack, swap challenge (client→backend).
    #[inline]
    pub fn translate_to_backend(&self, packet: &mut [u8]) {
        if !matches!(classify(packet), Packet::Channel) {
            return;
        }
        if self.incoming_offset != 0 {
            let ack = read_ack(packet);
            write_ack(packet, ack.wrapping_sub(self.incoming_offset));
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
        if self.needs_challenge_swap() {
            write!(
                f,
                "SeqTranslator(out+{}, in-{}, chal 0x{:08X}→0x{:08X})",
                self.outgoing_offset, self.incoming_offset,
                self.client_challenge, self.backend_challenge,
            )
        } else {
            write!(
                f,
                "SeqTranslator(out+{}, in-{})",
                self.outgoing_offset, self.incoming_offset
            )
        }
    }
}

// ── Challenge swap ──────────────────────────────────────────────────

/// Find the challenge in a channel packet and replace `expected` with
/// `replacement`.  Works for both RELIABLE and non-RELIABLE packets by
/// locating the challenge at the correct bit offset.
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

    if let Some(bit_off) = find_challenge_bit_offset(packet) {
        let current = read_bits_u32(packet, bit_off);
        if current == expected {
            write_bits_u32(packet, bit_off, replacement);
        } else {
            tracing::warn!(
                "Challenge swap: expected 0x{:08X} at bit {}, found 0x{:08X} (flags=0x{:02X}, len={})",
                expected, bit_off, current, flags.bits(), packet.len(),
            );
        }
    } else {
        tracing::warn!(
            "Challenge swap: could not locate challenge (flags=0x{:02X}, len={})",
            flags.bits(), packet.len(),
        );
    }
}

/// Locate the bit offset of the 4-byte challenge value inside a channel
/// packet.  Returns `None` if the packet is too short or corrupt.
///
/// Packet layout after [seq:4][ack:4][flags:1] = 72 bits:
///   if RELIABLE:  2×(1-bit present + subchannel data if present)
///   if CHOKED:    8-bit choked count
///   if CHALLENGE: 32-bit challenge  ← we want this offset
///
/// For non-RELIABLE packets the positions are byte-aligned (trivial).
/// For RELIABLE packets the subchannel data is bit-oriented, so we
/// parse just enough to skip past it.
///
/// Src: engine/net_chan.cpp CNetChan::ProcessPacketHeader
///      engine/net_chan.cpp CNetChan::ReadSubChannelData
fn find_challenge_bit_offset(packet: &[u8]) -> Option<usize> {
    let flags = PacketFlags::from_bits_truncate(packet[8]);
    if !flags.contains(PacketFlags::CHALLENGE) {
        return None;
    }

    // Start after [seq:4][ack:4][flags:1] = byte 9, bit 72
    let mut bit_pos: usize = 72;

    if flags.contains(PacketFlags::RELIABLE) {
        let mut reader = BitReader::new(packet, bit_pos);
        // MAX_STREAMS = 2 (FRAG_NORMAL_STREAM, FRAG_FILE_STREAM)
        for stream in 0..2u32 {
            let has_data = reader.read_bit()?;
            if has_data != 0 {
                reader.read_bit()?; // reliable state toggle
                // ReadSubChannelData fields:
                // startFragment: MAX_FILE_SIZE_BITS - FRAGMENT_BITS = 26 - 8 = 18
                let start_fragment = reader.read_bits(18)?;
                // numFragments: 3 bits
                let num_fragments = reader.read_bits(3)?;

                if start_fragment == 0 {
                    if stream == 0 {
                        // FRAG_NORMAL_STREAM: isCompressed(1) + uncompressedSize(26)
                        reader.read_bit()?;
                        reader.read_bits(26)?;
                    } else {
                        // FRAG_FILE_STREAM: transferID(32) + filename(NUL string)
                        reader.read_bits(32)?;
                        reader.read_string()?;
                        // optional compression: if next bit is 1, read 26 more
                        if reader.read_bit()? != 0 {
                            reader.read_bits(26)?;
                        }
                    }
                }

                // Skip fragment payload: numFragments * FRAGMENT_SIZE(256) * 8 bits
                let payload_bits = (num_fragments as usize) * 256 * 8;
                reader.skip(payload_bits)?;
            }
        }
        bit_pos = reader.pos();
    }

    if flags.contains(PacketFlags::CHOKED) {
        bit_pos += 8; // choked count
    }

    // Verify we have room for 32 challenge bits
    if bit_pos + 32 > packet.len() * 8 {
        return None;
    }

    Some(bit_pos)
}

/// Read the channel challenge from a packet.  Returns `None` if the
/// packet has no CHALLENGE flag or is too short.
pub fn read_channel_challenge(packet: &[u8]) -> Option<u32> {
    if packet.len() < 10 || !matches!(classify(packet), Packet::Channel) {
        return None;
    }
    let flags = PacketFlags::from_bits_truncate(packet[8]);
    if !flags.contains(PacketFlags::CHALLENGE) {
        return None;
    }
    let bit_off = find_challenge_bit_offset(packet)?;
    Some(read_bits_u32(packet, bit_off))
}

// ── Bit-level helpers (LSB-first, matching Source Engine) ────────────

/// Read 32 bits at an arbitrary bit offset (LSB-first).
#[inline]
fn read_bits_u32(data: &[u8], bit_offset: usize) -> u32 {
    let mut value: u32 = 0;
    for i in 0..32 {
        let byte_idx = (bit_offset + i) / 8;
        let bit_idx = (bit_offset + i) % 8;
        if byte_idx < data.len() && data[byte_idx] & (1 << bit_idx) != 0 {
            value |= 1 << i;
        }
    }
    value
}

/// Write 32 bits at an arbitrary bit offset (LSB-first).
#[inline]
fn write_bits_u32(data: &mut [u8], bit_offset: usize, value: u32) {
    for i in 0..32 {
        let byte_idx = (bit_offset + i) / 8;
        let bit_idx = (bit_offset + i) % 8;
        if byte_idx < data.len() {
            if value & (1 << i) != 0 {
                data[byte_idx] |= 1 << bit_idx;
            } else {
                data[byte_idx] &= !(1 << bit_idx);
            }
        }
    }
}

/// Minimal bit reader for parsing Source Engine packet headers.
/// Reads LSB-first, matching `CBitRead` / `bf_read` in the SDK.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8], start_bit: usize) -> Self {
        Self {
            data,
            pos: start_bit,
        }
    }

    fn pos(&self) -> usize {
        self.pos
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.pos / 8;
        if byte_idx >= self.data.len() {
            return None;
        }
        let bit_idx = self.pos % 8;
        let val = (self.data[byte_idx] >> bit_idx) & 1;
        self.pos += 1;
        Some(val as u32)
    }

    fn read_bits(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        if n > 32 {
            return None;
        }
        let mut value: u32 = 0;
        for i in 0..n {
            let bit = self.read_bit()?;
            value |= bit << i;
        }
        Some(value)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        let end = self.pos + n;
        if end > self.data.len() * 8 {
            return None;
        }
        self.pos = end;
        Some(())
    }

    /// Read a NUL-terminated string (byte by byte via bit reader).
    fn read_string(&mut self) -> Option<()> {
        loop {
            let byte = self.read_bits(8)? as u8;
            if byte == 0 {
                return Some(());
            }
        }
    }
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
