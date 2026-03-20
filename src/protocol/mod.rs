mod packet;
mod packet_builder;
mod seq;
mod types;

// Re-export public API explicitly so the module surface is clear.
pub use packet::{
    classify, describe_packet, extract_connect_payload, hex_prefix, inject_connect_password,
    oob_type, parse_challenge_response, read_ack, read_seq, rejection_reason,
    replace_connect_password, rewrite_info_port, sniff_disconnect, write_ack, write_seq,
};
pub use packet_builder::{
    build_a2s_info_response, build_challenge_request, build_channel_disconnect,
    build_connect_with_challenge, build_oob_reject_with_challenge, build_s2c_challenge,
    build_signon_reset, extract_connect_challenge, extract_getchallenge_client_challenge,
};
pub use seq::{BitWriter, SeqTranslator, read_channel_challenge};
pub use types::{
    CONNECT_CHALLENGE_OFFSET, CONNECT_STRINGS_OFFSET, EDF_PORT, MAX_PACKET_SIZE, NETMSG_TYPE_BITS,
    NetMessage, OOB_HEADER, OobType, Packet, PacketFlags, S2C_MAGICVERSION, SPLIT_HEADER,
    SignonState,
};
