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
