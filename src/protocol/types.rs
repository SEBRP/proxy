use std::fmt;

/// Caps recv buffer size; larger datagrams are truncated by the OS.
/// Src: engine/net_ws.cpp NET_MAX_MESSAGE
pub const MAX_PACKET_SIZE: usize = 1500;

// ── Source Engine packet framing ────────────────────────────────────
// Src: engine/net_chan.cpp, engine/net_ws.cpp in Source SDK 2013
//      https://developer.valvesoftware.com/wiki/Server_queries

pub const OOB_HEADER: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];

/// Source Engine writes split header as little-endian i32 `-2` (0xFFFFFFFE).
pub const SPLIT_HEADER: [u8; 4] = [0xFE, 0xFF, 0xFF, 0xFF];

/// GMod / modern Source clients reject S2C_CHALLENGE without this magic,
/// showing "Server has not updated to the most recent version" and never
/// sending C2S_CONNECT.
/// Src: engine/baseserver.cpp CBaseServer::ReplyChallenge (writes magic),
///      engine/cl_main.cpp CClientState::ConnectionStart (validates it).
pub const S2C_MAGICVERSION: i32 = 0x5A4F4933_u32 as i32;

// ── C2S_CONNECT payload layout (after OOB header + type byte) ───────
// Src: engine/cl_main.cpp CClientState::SendConnectPacket
//
//  Offset 0: protocol_version  (i32)
//  Offset 4: auth_protocol     (i32)
//  Offset 8: server_challenge   (i32)   ← CONNECT_CHALLENGE_OFFSET
//  Offset 12: client_challenge  (i32)
//  Offset 16: name\0 password\0 …       ← CONNECT_STRINGS_OFFSET

/// Byte offset of server_challenge inside a C2S_CONNECT payload.
pub const CONNECT_CHALLENGE_OFFSET: usize = 8;

/// Byte offset past the four i32 fixed fields where the NUL-terminated
/// name and password strings begin.
pub const CONNECT_STRINGS_OFFSET: usize = 16;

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
// Src: engine/baseserver.cpp CBaseServer::ProcessConnectionlessPacket
//      https://developer.valvesoftware.com/wiki/Server_queries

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

/// Needed by `rewrite_info_port` to locate the port field in S2C_INFO.
/// Src: https://developer.valvesoftware.com/wiki/Server_queries#Response_Format
pub const EDF_PORT: u8 = 0x80;

// ── Channel (in-band) net message types ─────────────────────────────
// Src: engine/net_chan.h, public/inetmsghandler.h in Source SDK 2013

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

/// Source Engine packs net message types into 6 bits.
/// Src: engine/net_chan.cpp CNetChan::ProcessMessages
pub const NETMSG_TYPE_BITS: u32 = 6;

// ── Signon states ───────────────────────────────────────────────────
// Src: public/const.h SIGNONSTATE_* in Source SDK 2013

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
// Src: engine/net_chan.h PACKET_FLAG_* in Source SDK 2013

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct PacketFlags: u8 {
        const RELIABLE   = 1 << 0;
        const COMPRESSED = 1 << 1;
        const ENCRYPTED  = 1 << 2;
        const SPLIT      = 1 << 3;
        const CHOKED     = 1 << 4;
        const CHALLENGE  = 1 << 5;
    }
}

impl PacketFlags {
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
