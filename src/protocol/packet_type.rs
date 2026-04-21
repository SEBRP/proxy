/// Discriminated classification of a raw Source Engine UDP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Packet {
    /// Out-of-band connectionless packet with known type byte.
    Oob(super::oob_type::OobType),
    /// Out-of-band packet with unrecognised type byte.
    OobUnknown(u8),
    /// Multi-packet split payload (header 0xFFFFFFFE).
    Split,
    /// In-band channel packet with seq/ack/flags.
    Channel,
    /// Too short or unrecognisable.
    Unknown,
}
