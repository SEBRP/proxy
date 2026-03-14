use std::fmt;

/// Standard UDP MTU for Source Engine.
pub const MAX_PACKET_SIZE: usize = 1500;

// ── Source Engine packet framing ────────────────────────────────────
// Reference: https://developer.valvesoftware.com/wiki/Server_queries
//            https://developer.valvesoftware.com/wiki/Source_RCON_Protocol
//            engine/net_chan.cpp, engine/net_ws.cpp in Source SDK 2013

pub const OOB_HEADER: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];

/// Source Engine writes split header as little-endian i32 `-2` (0xFFFFFFFE).
pub const SPLIT_HEADER: [u8; 4] = [0xFE, 0xFF, 0xFF, 0xFF];

// ── Top-level packet classification ─────────────────────────────────

/// Discriminated classification of a raw Source Engine UDP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Packet {
    /// Out-of-band connectionless packet with known type byte.
    Oob(OobType),
    /// Out-of-band packet with unrecognised type byte.
    OobUnknown(u8),
    /// Multi-packet split payload (header 0xFFFFFFFE).
    Split,
    /// In-band channel packet with seq/ack/flags.
    Channel,
    /// Too short or unrecognisable.
    Unknown,
}

// ── OOB packet types (connectionless) ───────────────────────────────
// Reference: https://developer.valvesoftware.com/wiki/Server_queries
//            engine/baseserver.cpp :: CBaseServer::ProcessConnectionlessPacket

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum OobType {
    A2sGetChallenge = b'q',
    S2cChallenge = b'A',
    C2sConnect = b'k',
    S2cConnection = b'B',
    S2cReject = b'9',
    A2sInfo = b'T',
    A2sPlayer = b'U',
    A2sRules = b'V',
    S2cInfo = b'I',
}

impl OobType {
    /// Whether this is a server-query packet (A2S_INFO, A2S_PLAYER, A2S_RULES).
    pub fn is_query(self) -> bool {
        matches!(self, Self::A2sInfo | Self::A2sPlayer | Self::A2sRules)
    }

    /// Whether this is part of the connection handshake.
    pub fn is_handshake(self) -> bool {
        matches!(
            self,
            Self::A2sGetChallenge
                | Self::S2cChallenge
                | Self::C2sConnect
                | Self::S2cConnection
                | Self::S2cReject
        )
    }
}

impl TryFrom<u8> for OobType {
    type Error = u8;
    fn try_from(b: u8) -> Result<Self, u8> {
        match b {
            b'q' => Ok(Self::A2sGetChallenge),
            b'A' => Ok(Self::S2cChallenge),
            b'k' => Ok(Self::C2sConnect),
            b'B' => Ok(Self::S2cConnection),
            b'9' => Ok(Self::S2cReject),
            b'T' => Ok(Self::A2sInfo),
            b'U' => Ok(Self::A2sPlayer),
            b'V' => Ok(Self::A2sRules),
            b'I' => Ok(Self::S2cInfo),
            other => Err(other),
        }
    }
}

impl fmt::Display for OobType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::A2sGetChallenge => write!(f, "A2S_GETCHALLENGE"),
            Self::S2cChallenge => write!(f, "S2C_CHALLENGE"),
            Self::C2sConnect => write!(f, "C2S_CONNECT"),
            Self::S2cConnection => write!(f, "S2C_CONNECTION"),
            Self::S2cReject => write!(f, "S2C_REJECT"),
            Self::A2sInfo => write!(f, "A2S_INFO"),
            Self::A2sPlayer => write!(f, "A2S_PLAYER"),
            Self::A2sRules => write!(f, "A2S_RULES"),
            Self::S2cInfo => write!(f, "S2C_INFO"),
        }
    }
}

/// Extra Data Flag — port field present in A2S_INFO response.
pub const EDF_PORT: u8 = 0x80;

// ── Channel (in-band) net message types ─────────────────────────────
// Reference: engine/net_chan.h :: INetMessage enumeration
//            public/inetmsghandler.h in Source SDK 2013

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum NetMessage {
    Nop = 0,
    Disconnect = 1,
    File = 2,
    Tick = 3,
    StringCmd = 4,
    SetConVar = 5,
    SignonState = 6,
}

impl TryFrom<u8> for NetMessage {
    type Error = u8;
    fn try_from(b: u8) -> Result<Self, u8> {
        match b {
            0 => Ok(Self::Nop),
            1 => Ok(Self::Disconnect),
            2 => Ok(Self::File),
            3 => Ok(Self::Tick),
            4 => Ok(Self::StringCmd),
            5 => Ok(Self::SetConVar),
            6 => Ok(Self::SignonState),
            other => Err(other),
        }
    }
}

/// Number of bits used to encode the net message type in Source Engine's bit stream.
pub const NETMSG_TYPE_BITS: u32 = 6;

// ── Signon states ───────────────────────────────────────────────────
// Reference: public/const.h :: SIGNONSTATE_* in Source SDK 2013

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SignonState {
    None = 0,
    Challenge = 1,
    Connected = 2,
    New = 3,
    Prespawn = 4,
    Spawn = 5,
    Full = 6,
}

impl TryFrom<u8> for SignonState {
    type Error = u8;
    fn try_from(b: u8) -> Result<Self, u8> {
        match b {
            0 => Ok(Self::None),
            1 => Ok(Self::Challenge),
            2 => Ok(Self::Connected),
            3 => Ok(Self::New),
            4 => Ok(Self::Prespawn),
            5 => Ok(Self::Spawn),
            6 => Ok(Self::Full),
            other => Err(other),
        }
    }
}

// ── Channel packet flags ────────────────────────────────────────────
// Reference: engine/net_chan.h :: PACKET_FLAG_* in Source SDK 2013

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketFlags(pub u8);

impl PacketFlags {
    pub const RELIABLE: Self = Self(1 << 0);
    pub const COMPRESSED: Self = Self(1 << 1);
    pub const ENCRYPTED: Self = Self(1 << 2);
    pub const SPLIT: Self = Self(1 << 3);
    pub const CHOKED: Self = Self(1 << 4);
    pub const CHALLENGE: Self = Self(1 << 5);

    #[inline]
    pub const fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 == flag.0
    }

    /// Human-readable flag names for logging (e.g. "REL|CHOKE").
    pub fn describe(self) -> String {
        let mut names = Vec::new();
        if self.contains(Self::RELIABLE) {
            names.push("REL");
        }
        if self.contains(Self::COMPRESSED) {
            names.push("COMP");
        }
        if self.contains(Self::ENCRYPTED) {
            names.push("ENC");
        }
        if self.contains(Self::SPLIT) {
            names.push("SPLIT");
        }
        if self.contains(Self::CHOKED) {
            names.push("CHOKE");
        }
        if self.contains(Self::CHALLENGE) {
            names.push("CHAL");
        }
        if names.is_empty() {
            "none".to_string()
        } else {
            names.join("|")
        }
    }
}

impl From<u8> for PacketFlags {
    fn from(b: u8) -> Self {
        Self(b)
    }
}

impl std::ops::BitOr for PacketFlags {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitAnd for PacketFlags {
    type Output = Self;
    #[inline]
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}
