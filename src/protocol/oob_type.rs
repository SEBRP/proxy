use std::fmt;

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
