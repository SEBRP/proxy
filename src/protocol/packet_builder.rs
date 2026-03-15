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

pub fn build_challenge_request() -> Vec<u8> {
    let mut pkt = Vec::with_capacity(32);
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::A2sGetChallenge as u8);
    pkt.extend_from_slice(b"connect\0");
    pkt.extend_from_slice(&24i32.to_le_bytes());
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
