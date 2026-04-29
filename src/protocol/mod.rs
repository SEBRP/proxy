mod bits;
mod net_message;
mod oob_type;
mod packet;
mod packet_builder;
mod packet_flags;
mod packet_type;

// Re-export public API explicitly so the module surface is clear.
pub use bits::{BitWriter, read_channel_challenge};
pub use net_message::NetMessage;
pub use oob_type::OobType;
pub use packet::{
    classify, describe_packet, extract_connect_payload, extract_steam_id_64,
    extract_steam_id_64_from_packet, hex_prefix, inject_connect_password, oob_type,
    parse_challenge_response, read_ack, read_seq, rejection_reason, replace_connect_password,
    rewrite_info_port, sniff_disconnect, write_ack, write_seq,
};
pub use packet_builder::{
    build_a2s_info_response, build_channel_disconnect, build_oob_reject_with_challenge,
    build_retry_command, build_s2c_challenge, extract_connect_challenge,
    extract_getchallenge_client_challenge,
};
pub use packet_flags::PacketFlags;
pub use packet_type::Packet;
pub use crate::constants::{
    CONNECT_STRINGS_OFFSET, EDF_PORT, MAX_PACKET_SIZE, NETMSG_TYPE_BITS, OOB_HEADER,
    S2C_MAGICVERSION, SPLIT_HEADER,
};
