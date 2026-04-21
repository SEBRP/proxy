use std::time::Instant;

use crate::constants::HANDSHAKE_DEADLINE;

/// The lifecycle phase of a player session.
///
/// Each phase that has a natural deadline carries it inline, eliminating the
/// need for scattered `AtomicBool` flags and `channel_challenge == 0` sentinels.
/// Transitions are:
///
/// ```text
/// Handshaking → Connecting → Active
///                          ↘ PendingRedirect → Transferring
/// ```
///
/// The reaper uses `is_expired()` for non-Active phases, and `last_activity`
/// for `Active` — no special-casing needed.
#[derive(Debug, Clone)]
pub enum SessionPhase {
    /// A2S_GETCHALLENGE received, waiting for C2S_CONNECT.
    Handshaking { deadline: Instant },
    /// C2S_CONNECT received and forwarded, SteamID extracted.
    /// Waiting for first channel packet (challenge capture).
    Connecting { steam_id_64: u64, deadline: Instant },
    /// Routing mismatch detected — redirect retry will be sent once
    /// the channel challenge is captured.
    PendingRedirect {
        steam_id_64: u64,
        target: String,
        deadline: Instant,
    },
    /// Fully connected and playing.
    Active,
    /// Retry packet sent; waiting for client to disconnect and reconnect
    /// to the new backend.
    Transferring { target: String, deadline: Instant },
}

impl SessionPhase {
    /// Returns `true` if this phase has a deadline and it has passed.
    /// `Active` sessions never expire via this method — use `last_activity`.
    pub fn is_expired(&self) -> bool {
        match self {
            Self::Active => false,
            Self::Handshaking { deadline }
            | Self::Connecting { deadline, .. }
            | Self::PendingRedirect { deadline, .. }
            | Self::Transferring { deadline, .. } => Instant::now() >= *deadline,
        }
    }

    /// Short string label used in metrics (`session_phase_total{phase}`).
    pub fn label(&self) -> &'static str {
        match self {
            Self::Handshaking { .. } => "handshaking",
            Self::Connecting { .. } => "connecting",
            Self::PendingRedirect { .. } => "pending_redirect",
            Self::Active => "active",
            Self::Transferring { .. } => "transferring",
        }
    }
}

impl Default for SessionPhase {
    fn default() -> Self {
        Self::Handshaking {
            deadline: Instant::now() + HANDSHAKE_DEADLINE,
        }
    }
}
