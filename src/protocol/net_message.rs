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
