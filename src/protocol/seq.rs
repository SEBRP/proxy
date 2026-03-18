use std::fmt;

use super::packet::{classify, read_ack, read_seq, write_ack, write_seq};
use super::types::Packet;

/// After a backend transfer, old and new backends have independent seq
/// spaces.  This translator offsets seq/ack so the client sees a
/// continuous stream despite the backend switch.
///
/// Src: engine/net_chan.cpp CNetChan::ProcessPacket (seq/ack validation)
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
        if self.is_identity() || !matches!(classify(packet), Packet::Channel) {
            return;
        }
        let seq = read_seq(packet);
        write_seq(packet, seq.wrapping_add(self.outgoing_offset));
    }

    #[inline]
    pub fn translate_to_backend(&self, packet: &mut [u8]) {
        if self.is_identity() || !matches!(classify(packet), Packet::Channel) {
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
