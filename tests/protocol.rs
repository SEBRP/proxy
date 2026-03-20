use sv_proxy::protocol::*;

#[test]
fn oob_detection() {
    let oob = [0xFF, 0xFF, 0xFF, 0xFF, b'q', 0x00];
    assert!(matches!(
        classify(&oob),
        Packet::Oob(OobType::A2sGetChallenge)
    ));
    assert_eq!(oob_type(&oob), Some(OobType::A2sGetChallenge));

    let channel = [0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    assert!(matches!(classify(&channel), Packet::Channel));
}

#[test]
fn split_detection() {
    let split = [0xFE, 0xFF, 0xFF, 0xFF, 0x01, 0x00, 0x00, 0x00, 0x00];
    assert!(matches!(classify(&split), Packet::Split));

    let big_endian = [0xFF, 0xFF, 0xFF, 0xFE, 0x01, 0x00, 0x00, 0x00, 0x00];
    assert!(!matches!(classify(&big_endian), Packet::Split));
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

    let mut pkt = vec![0u8; 16];
    write_seq(&mut pkt, 1);
    write_ack(&mut pkt, 50);
    pkt[8] = 0x00;
    t.translate_to_client(&mut pkt);
    assert_eq!(read_seq(&pkt), 5001);
    assert_eq!(read_ack(&pkt), 50);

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
fn translator_challenge_swap_to_client() {
    // Non-RELIABLE packet with CHALLENGE flag: challenge at byte 9..13
    let old_chal: u32 = 0xAAAAAAAA;
    let new_chal: u32 = 0xBBBBBBBB;
    let t = SeqTranslator::new_with_challenge(100, 100, old_chal, new_chal);

    let mut pkt = vec![0u8; 20];
    write_seq(&mut pkt, 5);
    write_ack(&mut pkt, 10);
    pkt[8] = PacketFlags::CHALLENGE.bits(); // 0x20
    pkt[9..13].copy_from_slice(&new_chal.to_le_bytes());
    pkt[13] = 0x03; // payload (e.g. net_Tick)

    t.translate_to_client(&mut pkt);

    // seq should be offset
    assert_eq!(read_seq(&pkt), 105);
    // challenge should be swapped from backend → client
    assert_eq!(u32::from_le_bytes(pkt[9..13].try_into().unwrap()), old_chal);
    // payload untouched
    assert_eq!(pkt[13], 0x03);
}

#[test]
fn translator_challenge_swap_to_backend() {
    let old_chal: u32 = 0xAAAAAAAA;
    let new_chal: u32 = 0xBBBBBBBB;
    let t = SeqTranslator::new_with_challenge(100, 100, old_chal, new_chal);

    let mut pkt = vec![0u8; 20];
    write_seq(&mut pkt, 500);
    write_ack(&mut pkt, 200);
    pkt[8] = PacketFlags::CHALLENGE.bits();
    pkt[9..13].copy_from_slice(&old_chal.to_le_bytes());

    t.translate_to_backend(&mut pkt);

    // ack should be offset
    assert_eq!(read_ack(&pkt), 100);
    // challenge should be swapped from client → backend
    assert_eq!(u32::from_le_bytes(pkt[9..13].try_into().unwrap()), new_chal);
}

#[test]
fn translator_challenge_swap_with_choke() {
    // CHOKE|CHALLENGE: choked_count at byte 9, challenge at byte 10..14
    let old_chal: u32 = 0x12345678;
    let new_chal: u32 = 0xDEADBEEF;
    let t = SeqTranslator::new_with_challenge(0, 0, old_chal, new_chal);

    let mut pkt = vec![0u8; 20];
    write_seq(&mut pkt, 1);
    write_ack(&mut pkt, 1);
    pkt[8] = (PacketFlags::CHOKED | PacketFlags::CHALLENGE).bits();
    pkt[9] = 0x02; // choked count
    pkt[10..14].copy_from_slice(&new_chal.to_le_bytes());

    t.translate_to_client(&mut pkt);

    // challenge swapped, choked count preserved
    assert_eq!(pkt[9], 0x02);
    assert_eq!(u32::from_le_bytes(pkt[10..14].try_into().unwrap()), old_chal);
}

#[test]
fn translator_no_swap_when_challenges_equal() {
    let chal: u32 = 0xAAAAAAAA;
    let t = SeqTranslator::new_with_challenge(100, 100, chal, chal);

    let mut pkt = vec![0u8; 20];
    write_seq(&mut pkt, 5);
    write_ack(&mut pkt, 10);
    pkt[8] = PacketFlags::CHALLENGE.bits();
    pkt[9..13].copy_from_slice(&chal.to_le_bytes());

    t.translate_to_client(&mut pkt);

    // seq offset but challenge unchanged
    assert_eq!(read_seq(&pkt), 105);
    assert_eq!(u32::from_le_bytes(pkt[9..13].try_into().unwrap()), chal);
}

#[test]
fn read_channel_challenge_simple() {
    use sv_proxy::protocol::read_channel_challenge;
    let mut pkt = vec![0u8; 20];
    write_seq(&mut pkt, 1);
    write_ack(&mut pkt, 1);
    pkt[8] = PacketFlags::CHALLENGE.bits();
    pkt[9..13].copy_from_slice(&0xCAFEBABEu32.to_le_bytes());

    assert_eq!(read_channel_challenge(&pkt), Some(0xCAFEBABE));
}

#[test]
fn read_channel_challenge_no_flag() {
    use sv_proxy::protocol::read_channel_challenge;
    let mut pkt = vec![0u8; 16];
    write_seq(&mut pkt, 1);
    write_ack(&mut pkt, 1);
    pkt[8] = 0x00;

    assert_eq!(read_channel_challenge(&pkt), None);
}

#[test]
fn bit_writer_signon_reset() {
    let mut w = BitWriter::new();
    w.write_bits(NetMessage::SignonState as u32, NETMSG_TYPE_BITS);
    w.write_bits(SignonState::Connected as u32, 8);
    w.write_bits((-1i32) as u32, 32);

    assert_eq!(w.bit_len(), 46);
    let bytes = w.finish();
    assert_eq!(bytes.len(), 6);

    assert_eq!(bytes[0], 0x86);
    assert_eq!(bytes[1], 0xC0);
    assert_eq!(bytes[2], 0xFF);
    assert_eq!(bytes[3], 0xFF);
    assert_eq!(bytes[4], 0xFF);
    assert_eq!(bytes[5], 0x3F);
}

#[test]
fn signon_reset_packet_no_challenge() {
    let pkt = build_signon_reset(1000, 999, 0);
    assert_eq!(pkt.len(), 15);
    assert_eq!(read_seq(&pkt), 1000);
    assert_eq!(read_ack(&pkt), 999);
    assert_eq!(pkt[8], 0x00);
    assert_eq!(pkt[9], 0x86);
}

#[test]
fn signon_reset_packet_with_challenge() {
    let pkt = build_signon_reset(1000, 999, 0xDEADBEEF);
    assert_eq!(pkt.len(), 19); // 15 + 4 (challenge)
    assert_eq!(read_seq(&pkt), 1000);
    assert_eq!(read_ack(&pkt), 999);
    assert_eq!(pkt[8], PacketFlags::CHALLENGE.bits());
    // challenge bytes at 9..13
    assert_eq!(u32::from_le_bytes(pkt[9..13].try_into().unwrap()), 0xDEADBEEF);
    // payload starts at 13
    assert_eq!(pkt[13], 0x86);
}

#[test]
fn challenge_request_format() {
    let pkt = build_challenge_request(0);
    assert!(matches!(
        classify(&pkt),
        Packet::Oob(OobType::A2sGetChallenge)
    ));
    assert_eq!(oob_type(&pkt), Some(OobType::A2sGetChallenge));
    // The challenge request layout is: OOB_HEADER (4) + type (1) + client_challenge (4) + padding (11)
    // The padding string is "000000000\0" (11 bytes)
    assert_eq!(&pkt[10..20], b"000000000\0");
}

#[test]
fn parse_challenge_with_magic() {
    // Modern SRCDS format: magic + server_challenge + ...
    let mut pkt = Vec::new();
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::S2cChallenge as u8);
    pkt.extend_from_slice(&S2C_MAGICVERSION.to_le_bytes());
    pkt.extend_from_slice(&12345i32.to_le_bytes());
    pkt.extend_from_slice(&[0; 16]);

    assert_eq!(parse_challenge_response(&pkt), Some(12345));
}

#[test]
fn parse_challenge_legacy() {
    // Legacy format without magic: server_challenge as first field
    let mut pkt = Vec::new();
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::S2cChallenge as u8);
    pkt.extend_from_slice(&67890i32.to_le_bytes());
    pkt.extend_from_slice(&[0; 16]);

    assert_eq!(parse_challenge_response(&pkt), Some(67890));
}

#[test]
fn connect_payload_extraction_and_rebuild() {
    let mut connect = Vec::new();
    connect.extend_from_slice(&OOB_HEADER);
    connect.push(OobType::C2sConnect as u8);
    connect.extend_from_slice(&24i32.to_le_bytes());
    connect.extend_from_slice(&3i32.to_le_bytes());
    connect.extend_from_slice(&99999i32.to_le_bytes());
    connect.extend_from_slice(b"PlayerName\0");
    connect.extend_from_slice(b"\0");
    connect.extend_from_slice(b"some_auth_ticket_data");

    let payload = extract_connect_payload(&connect).unwrap();
    assert_eq!(payload.len(), connect.len() - 5);

    let rebuilt = build_connect_with_challenge(&payload, 55555).unwrap();
    assert!(matches!(
        classify(&rebuilt),
        Packet::Oob(OobType::C2sConnect)
    ));
    assert_eq!(oob_type(&rebuilt), Some(OobType::C2sConnect));

    // Challenge sits at byte offset 8 within the connect payload
    let new_payload = &rebuilt[5..];
    let new_challenge = i32::from_le_bytes(new_payload[8..12].try_into().unwrap());
    assert_eq!(new_challenge, 55555);
    assert_eq!(&new_payload[..4], &24i32.to_le_bytes());
}

#[test]
fn connection_accepted_rejected() {
    let accepted = vec![
        0xFF,
        0xFF,
        0xFF,
        0xFF,
        OobType::S2cConnection as u8,
        0,
        0,
        0,
    ];
    assert_eq!(oob_type(&accepted), Some(OobType::S2cConnection));
    assert_ne!(oob_type(&accepted), Some(OobType::S2cReject));

    let mut rejected = vec![0xFF, 0xFF, 0xFF, 0xFF, OobType::S2cReject as u8];
    rejected.extend_from_slice(b"Server full\0");
    assert_eq!(oob_type(&rejected), Some(OobType::S2cReject));
    assert_ne!(oob_type(&rejected), Some(OobType::S2cConnection));
    assert_eq!(rejection_reason(&rejected).unwrap(), "Server full");
}

#[test]
fn sniff_disconnect_unreliable() {
    let mut pkt = vec![0u8; 16];
    pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
    pkt[8] = 0x00;
    pkt[9] = 0x01;
    assert!(sniff_disconnect(&pkt));
}

#[test]
fn sniff_disconnect_choked_not_false_positive() {
    let mut pkt = vec![0u8; 16];
    pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
    pkt[8] = PacketFlags::CHOKED.bits();
    pkt[9] = 0x01;
    pkt[10] = 0x03;
    assert!(
        !sniff_disconnect(&pkt),
        "Choked count of 1 must not be mistaken for NET_DISCONNECT"
    );
}

#[test]
fn sniff_disconnect_choked_real_disconnect() {
    let mut pkt = vec![0u8; 16];
    pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
    pkt[8] = PacketFlags::CHOKED.bits();
    pkt[9] = 0x02;
    pkt[10] = 0x01;
    assert!(sniff_disconnect(&pkt));
}

#[test]
fn sniff_disconnect_challenge_not_false_positive() {
    let pkt: Vec<u8> = vec![
        0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x20, 0xC1, 0x6D, 0x01, 0xFD, 0x23, 0xDA,
        0x71,
    ];
    assert!(
        !sniff_disconnect(&pkt),
        "Challenge bytes must not be mistaken for NET_DISCONNECT"
    );
}

#[test]
fn sniff_disconnect_challenge_real_disconnect() {
    let mut pkt = vec![0u8; 18];
    pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
    pkt[8] = PacketFlags::CHALLENGE.bits();
    pkt[9..13].copy_from_slice(&[0xAB, 0xCD, 0xEF, 0x12]);
    pkt[13] = 0x01;
    assert!(sniff_disconnect(&pkt));
}

#[test]
fn sniff_disconnect_choked_and_challenge() {
    let mut pkt = vec![0u8; 18];
    pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
    pkt[8] = (PacketFlags::CHOKED | PacketFlags::CHALLENGE).bits();
    pkt[9] = 0x01;
    pkt[10..14].copy_from_slice(&[0x01, 0x00, 0x00, 0x00]);
    pkt[14] = 0x03;
    assert!(!sniff_disconnect(&pkt));

    pkt[14] = 0x01;
    assert!(sniff_disconnect(&pkt));
}

#[test]
fn sniff_disconnect_split_packet_not_false_positive() {
    let pkt: Vec<u8> = vec![
        0xFE, 0xFF, 0xFF, 0xFF, 0x02, 0x00, 0x00, 0x00, 0x04, 0x01, 0xE0, 0x04, 0x42, 0x70, 0x17,
        0x42,
    ];
    assert!(
        matches!(classify(&pkt), Packet::Split),
        "Must be recognized as a split packet"
    );
    assert!(
        !matches!(classify(&pkt), Packet::Channel),
        "Split packets must not be classified as channel"
    );
    assert!(
        !sniff_disconnect(&pkt),
        "Split packets must not trigger disconnect detection"
    );
}

#[test]
fn sniff_disconnect_reliable_skipped() {
    let mut pkt = vec![0u8; 16];
    pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
    pkt[8] = PacketFlags::RELIABLE.bits();
    pkt[9] = 0x01;
    assert!(
        !sniff_disconnect(&pkt),
        "Should not detect disconnect in reliable packets"
    );
}

#[test]
fn sniff_disconnect_non_disconnect() {
    let mut pkt = vec![0u8; 16];
    pkt[0..4].copy_from_slice(&100u32.to_le_bytes());
    pkt[4..8].copy_from_slice(&99u32.to_le_bytes());
    pkt[8] = 0x00;
    pkt[9] = 0x03;
    assert!(!sniff_disconnect(&pkt));
}

#[test]
fn sniff_disconnect_oob_not_detected() {
    let oob = vec![0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0, 0, 0, 0, 0];
    assert!(!sniff_disconnect(&oob));
}

#[test]
fn classify_connection_start() {
    let getchallenge = vec![0xFF, 0xFF, 0xFF, 0xFF, b'q', 0, 0, 0];
    assert_eq!(oob_type(&getchallenge), Some(OobType::A2sGetChallenge));

    let info_query = vec![0xFF, 0xFF, 0xFF, 0xFF, b'T', 0, 0, 0];
    assert_ne!(oob_type(&info_query), Some(OobType::A2sGetChallenge));

    let channel = vec![0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    assert!(matches!(classify(&channel), Packet::Channel));
    assert_eq!(oob_type(&channel), None);
}

#[test]
fn query_detection() {
    let info = vec![0xFF, 0xFF, 0xFF, 0xFF, b'T', 0];
    assert!(oob_type(&info).is_some_and(|t| t.is_query()));

    let player = vec![0xFF, 0xFF, 0xFF, 0xFF, b'U', 0];
    assert!(oob_type(&player).is_some_and(|t| t.is_query()));

    let rules = vec![0xFF, 0xFF, 0xFF, 0xFF, b'V', 0];
    assert!(oob_type(&rules).is_some_and(|t| t.is_query()));

    let challenge = vec![0xFF, 0xFF, 0xFF, 0xFF, b'q', 0];
    assert!(!oob_type(&challenge).is_some_and(|t| t.is_query()));

    let channel = vec![0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    assert!(!oob_type(&channel).is_some_and(|t| t.is_query()));
}

fn build_fake_s2c_info(backend_port: u16) -> Vec<u8> {
    let mut pkt = Vec::new();
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::S2cInfo as u8);
    pkt.push(17);
    pkt.extend_from_slice(b"Test Server\0");
    pkt.extend_from_slice(b"gm_construct\0");
    pkt.extend_from_slice(b"garrysmod\0");
    pkt.extend_from_slice(b"Garry's Mod\0");
    pkt.extend_from_slice(&4000u16.to_le_bytes());
    pkt.extend_from_slice(&[12, 64, 0]);
    pkt.extend_from_slice(&[b'd', b'l', 0, 1]);
    pkt.extend_from_slice(b"2024.06.12\0");
    pkt.push(0x80 | 0x10);
    pkt.extend_from_slice(&backend_port.to_le_bytes());
    pkt.extend_from_slice(&12345678u64.to_le_bytes());
    pkt
}

#[test]
fn rewrite_info_port_success() {
    let mut pkt = build_fake_s2c_info(27016);
    assert_eq!(oob_type(&pkt), Some(OobType::S2cInfo));

    let result = rewrite_info_port(&mut pkt, 27015);
    assert!(result, "Should successfully rewrite port");

    let check = build_fake_s2c_info(27015);
    assert_eq!(pkt, check, "Packet should now have port 27015");
}

#[test]
fn rewrite_info_port_no_edf_port() {
    let mut pkt = Vec::new();
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::S2cInfo as u8);
    pkt.push(17);
    pkt.extend_from_slice(b"Srv\0");
    pkt.extend_from_slice(b"map\0");
    pkt.extend_from_slice(b"gmod\0");
    pkt.extend_from_slice(b"GMod\0");
    pkt.extend_from_slice(&4000u16.to_le_bytes());
    pkt.extend_from_slice(&[0, 64, 0, b'd', b'l', 0, 1]);
    pkt.extend_from_slice(b"1.0\0");
    pkt.push(0x10);
    pkt.extend_from_slice(&999u64.to_le_bytes());

    let original = pkt.clone();
    let result = rewrite_info_port(&mut pkt, 27015);
    assert!(!result, "Should return false when no port field in EDF");
    assert_eq!(pkt, original, "Packet should be unchanged");
}

#[test]
fn rewrite_info_port_not_info_response() {
    let mut pkt = vec![0xFF, 0xFF, 0xFF, 0xFF, b'T', 0, 0, 0];
    assert!(!rewrite_info_port(&mut pkt, 27015));

    let mut chan = vec![0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
    assert!(!rewrite_info_port(&mut chan, 27015));
}

#[test]
fn rewrite_info_port_truncated() {
    let mut pkt = vec![0xFF, 0xFF, 0xFF, 0xFF, OobType::S2cInfo as u8, 17];
    pkt.extend_from_slice(b"S\0M\0F\0G\0");
    assert!(!rewrite_info_port(&mut pkt, 27015));
}

// ── Hardening: no function panics on empty, short, or truncated input ──

#[test]
fn no_panic_on_empty_input() {
    let empty: &[u8] = &[];

    assert!(matches!(classify(empty), Packet::Unknown));
    assert!(!oob_type(empty).is_some_and(|t| t.is_query()));
    assert!(!oob_type(empty).is_some_and(|t| t.is_handshake()));
    assert_eq!(oob_type(empty), None);
    assert!(!sniff_disconnect(empty));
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
    let four_oob = [0xFF, 0xFF, 0xFF, 0xFF];

    assert!(matches!(classify(&one), Packet::Unknown));
    assert!(matches!(classify(&three), Packet::Unknown));
    // 4 bytes with OOB header but no type byte → Unknown (not enough for Oob)
    assert!(matches!(classify(&four_oob), Packet::Unknown));
    assert_eq!(oob_type(&four_oob), None);
    assert!(!oob_type(&four_oob).is_some_and(|t| t.is_query()));
    assert!(!oob_type(&four_oob).is_some_and(|t| t.is_handshake()));
    assert!(!sniff_disconnect(&one));
    assert!(!sniff_disconnect(&[0u8; 8]));

    assert_eq!(oob_type(&three), None);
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
    let mut a = vec![0xFF, 0xFF, 0xFF, 0xFF, OobType::S2cInfo as u8];
    assert!(!rewrite_info_port(&mut a, 27015));

    let mut b = vec![0xFF, 0xFF, 0xFF, 0xFF, OobType::S2cInfo as u8, 17];
    assert!(!rewrite_info_port(&mut b, 27015));

    let mut c = vec![0xFF, 0xFF, 0xFF, 0xFF, OobType::S2cInfo as u8, 17];
    c.extend_from_slice(b"S\0M\0");
    assert!(!rewrite_info_port(&mut c, 27015));

    let mut d = vec![0xFF, 0xFF, 0xFF, 0xFF, OobType::S2cInfo as u8, 17];
    d.extend_from_slice(b"S\0M\0F\0G\0");
    assert!(!rewrite_info_port(&mut d, 27015));

    let mut e = vec![0xFF, 0xFF, 0xFF, 0xFF, OobType::S2cInfo as u8, 17];
    e.extend_from_slice(b"S\0M\0F\0G\0");
    e.extend_from_slice(&4000u16.to_le_bytes());
    e.extend_from_slice(&[12, 64, 0, b'd', b'l', 0, 1]);
    e.extend_from_slice(b"1.0\0");
    assert!(!rewrite_info_port(&mut e, 27015));

    let mut f = e.clone();
    f.push(EDF_PORT);
    assert!(!rewrite_info_port(&mut f, 27015));

    let mut g = f.clone();
    g.push(0x00);
    assert!(!rewrite_info_port(&mut g, 27015));
}

// ── classify() specific tests ──

#[test]
fn classify_unknown_oob_type() {
    let pkt = [0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x00]; // 0x01 is not a known OobType
    assert!(matches!(classify(&pkt), Packet::OobUnknown(0x01)));
}

#[test]
fn classify_all_oob_variants() {
    for &(byte, expected) in &[
        (b'q', OobType::A2sGetChallenge),
        (b'A', OobType::S2cChallenge),
        (b'k', OobType::C2sConnect),
        (b'B', OobType::S2cConnection),
        (b'9', OobType::S2cReject),
        (b'T', OobType::A2sInfo),
        (b'U', OobType::A2sPlayer),
        (b'V', OobType::A2sRules),
        (b'I', OobType::S2cInfo),
    ] {
        let pkt = [0xFF, 0xFF, 0xFF, 0xFF, byte, 0x00];
        assert_eq!(classify(&pkt), Packet::Oob(expected));
    }
}

#[test]
fn packet_flags_describe() {
    assert_eq!(PacketFlags::empty().describe(), "none");
    assert_eq!(PacketFlags::RELIABLE.describe(), "REL");
    assert_eq!(
        (PacketFlags::RELIABLE | PacketFlags::CHOKED).describe(),
        "REL|CHOKE"
    );
    assert_eq!(
        (PacketFlags::RELIABLE
            | PacketFlags::COMPRESSED
            | PacketFlags::ENCRYPTED
            | PacketFlags::SPLIT
            | PacketFlags::CHOKED
            | PacketFlags::CHALLENGE)
            .describe(),
        "REL|COMP|ENC|SPLIT|CHOKE|CHAL"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// Password injection unit tests
// ═══════════════════════════════════════════════════════════════════════════

/// Build a minimal C2S_CONNECT payload (without OOB header) containing
/// the given name and password fields.
fn make_payload(name: &str, password: &str) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&24i32.to_le_bytes()); // protocol version
    p.extend_from_slice(&3i32.to_le_bytes()); // auth protocol
    p.extend_from_slice(&42i32.to_le_bytes()); // challenge
    p.extend_from_slice(&0i32.to_le_bytes()); // client challenge
    p.extend_from_slice(name.as_bytes());
    p.push(0);
    p.extend_from_slice(password.as_bytes());
    p.push(0);
    p.extend_from_slice(b"remaining_auth_data");
    p
}

fn make_full_packet(name: &str, password: &str) -> Vec<u8> {
    let payload = make_payload(name, password);
    let mut pkt = Vec::with_capacity(5 + payload.len());
    pkt.extend_from_slice(&OOB_HEADER);
    pkt.push(OobType::C2sConnect as u8);
    pkt.extend_from_slice(&payload);
    pkt
}

fn extract_pw_from_payload(payload: &[u8]) -> Option<String> {
    let strings = payload.get(16..)?;
    let name_nul = strings.iter().position(|&b| b == 0)?;
    let pw_start = name_nul + 1;
    let pw_end = strings
        .get(pw_start..)?
        .iter()
        .position(|&b| b == 0)
        .map(|i| pw_start + i)?;
    String::from_utf8(strings[pw_start..pw_end].to_vec()).ok()
}

#[test]
fn replace_connect_password_basic() {
    let payload = make_payload("Player1", "old_pass");
    let result = replace_connect_password(&payload, "new_secret").unwrap();
    assert_eq!(extract_pw_from_payload(&result).unwrap(), "new_secret");

    // Name should be unchanged
    let name_start = 16;
    let name_end = result[name_start..].iter().position(|&b| b == 0).unwrap() + name_start;
    assert_eq!(&result[name_start..name_end], b"Player1");

    // Remaining data after password should be preserved
    let pw_nul = result[name_end + 1..].iter().position(|&b| b == 0).unwrap() + name_end + 1;
    assert_eq!(&result[pw_nul + 1..], b"remaining_auth_data");
}

#[test]
fn replace_connect_password_empty_to_value() {
    let payload = make_payload("Player1", "");
    let result = replace_connect_password(&payload, "injected").unwrap();
    assert_eq!(extract_pw_from_payload(&result).unwrap(), "injected");
    assert!(result.len() > payload.len()); // grew by "injected" - ""
}

#[test]
fn replace_connect_password_value_to_empty() {
    let payload = make_payload("Player1", "long_password_here");
    let result = replace_connect_password(&payload, "").unwrap();
    assert_eq!(extract_pw_from_payload(&result).unwrap(), "");
    assert!(result.len() < payload.len()); // shrunk
}

#[test]
fn replace_connect_password_preserves_challenge() {
    let payload = make_payload("Player1", "old");
    let result = replace_connect_password(&payload, "new_password").unwrap();
    // Challenge at offset 8..12 should be unchanged
    assert_eq!(&result[8..12], &42i32.to_le_bytes());
}

#[test]
fn replace_connect_password_too_short_returns_none() {
    // Payload shorter than CONNECT_STRINGS_OFFSET (16 bytes)
    let short = vec![0u8; 10];
    assert!(replace_connect_password(&short, "pw").is_none());
}

#[test]
fn replace_connect_password_no_name_nul_returns_none() {
    // 16-byte header + "name" with no NUL terminator
    let mut payload = vec![0u8; 16];
    payload.extend_from_slice(b"no_nul_here");
    // No NUL byte at all
    assert!(replace_connect_password(&payload, "pw").is_none());
}

#[test]
fn inject_connect_password_full_packet() {
    let pkt = make_full_packet("TestPlayer", "original");
    let injected = inject_connect_password(&pkt, "replaced").unwrap();

    // Should still be a valid C2S_CONNECT
    assert_eq!(oob_type(&injected), Some(OobType::C2sConnect));

    // Extract payload and check password
    let payload = extract_connect_payload(&injected).unwrap();
    assert_eq!(extract_pw_from_payload(&payload).unwrap(), "replaced");
}

#[test]
fn inject_connect_password_non_connect_returns_none() {
    // An A2S_INFO packet — not C2S_CONNECT
    let mut pkt = Vec::from(OOB_HEADER);
    pkt.push(OobType::A2sInfo as u8);
    pkt.extend_from_slice(b"Source Engine Query\0");
    assert!(inject_connect_password(&pkt, "pw").is_none());
}
