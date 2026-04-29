//! Centralised constants for the proxy.
//!
//! Every magic number, duration, and tuning knob lives here so modules
//! can `use crate::constants::*` instead of scattering `const` declarations.

use std::time::Duration;

// ── Protocol ────────────────────────────────────────────────────────

/// Caps recv buffer size; larger datagrams are truncated by the OS.
/// Src: engine/net_ws.cpp NET_MAX_MESSAGE
pub const MAX_PACKET_SIZE: usize = 1500;

pub const OOB_HEADER: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];

/// Source Engine writes split header as little-endian i32 `-2` (0xFFFFFFFE).
pub const SPLIT_HEADER: [u8; 4] = [0xFE, 0xFF, 0xFF, 0xFF];

/// GMod / modern Source clients reject S2C_CHALLENGE without this magic.
/// Src: engine/baseserver.cpp CBaseServer::ReplyChallenge
pub const S2C_MAGICVERSION: i32 = 0x5A4F4933_u32 as i32;

/// Byte offset past the four i32 fixed fields where the NUL-terminated
/// name and password strings begin in C2S_CONNECT.
pub const CONNECT_STRINGS_OFFSET: usize = 16;

/// Needed by `rewrite_info_port` to locate the port field in S2C_INFO.
pub const EDF_PORT: u8 = 0x80;

/// Source Engine packs net message types into 6 bits.
pub const NETMSG_TYPE_BITS: u32 = 6;

/// GMod App ID used in A2S_INFO responses.
pub const GMOD_APP_ID: u16 = 4000;

/// Source protocol version used in A2S_INFO responses.
pub const SOURCE_PROTOCOL_VERSION: u8 = 17;

// ── Session lifecycle ───────────────────────────────────────────────

/// Default handshake deadline — if we don't see C2S_CONNECT within 30 s
/// the session is reaped.
pub const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(30);

/// Default connecting deadline — challenge must be captured within 10 s of
/// C2S_CONNECT, after which the session is zombie.
pub const CONNECT_DEADLINE: Duration = Duration::from_secs(10);

/// Safety-net deadline for the `Transferring` phase — if the client never
/// disconnects after receiving the retry packet, the session is reaped.
/// Must be ≤ `proxy.transfer_intent_ttl` so the session is gone before the
/// routing intent expires.  Default matches the intent TTL default (30 s).
pub const TRANSFER_DEADLINE: Duration = Duration::from_secs(30);

// ── Rate limiter ────────────────────────────────────────────────────

pub const RATE_LIMITER_CLEANUP_INTERVAL: Duration = Duration::from_secs(30);
pub const RATE_LIMITER_ENTRY_TTL: Duration = Duration::from_secs(60);

// ── Relay / Transfer ────────────────────────────────────────────────

/// How many copies of the retry packet to send (UDP loss tolerance).
/// CNetChan deduplicates by sequence number so repeats are harmless.
pub const RETRY_COPIES: u32 = 5;
pub const RETRY_INTERVAL: Duration = Duration::from_millis(50);

// ── Routing ─────────────────────────────────────────────────────────

/// How long a known-player entry survives after the player disconnects.
pub const KNOWN_PLAYER_TTL: Duration = Duration::from_secs(2 * 60 * 60);

// ── Rejection ───────────────────────────────────────────────────────

/// How long a pending rejection challenge entry lives before it is stale.
pub const OFFLINE_CHALLENGE_TTL: Duration = Duration::from_secs(30);

// ── Daemon ──────────────────────────────────────────────────────────

pub const DAEMON_RECONNECT_DELAY: Duration = Duration::from_secs(5);

// ── Worker respawn ───────────────────────────────────────────────────

/// Initial backoff before respawning a crashed relay worker.
pub const WORKER_RESPAWN_BASE_DELAY: Duration = Duration::from_millis(500);
/// Maximum backoff between respawn attempts (doubles each failure).
pub const WORKER_RESPAWN_MAX_DELAY: Duration = Duration::from_secs(30);
/// Number of fast failures within `WORKER_RESPAWN_WINDOW` before giving up.
pub const WORKER_MAX_FAST_FAILURES: u32 = 5;
/// Window within which failures are counted as "fast" (crash loop detection).
pub const WORKER_RESPAWN_WINDOW: Duration = Duration::from_secs(10);

// ── Steam auth ──────────────────────────────────────────────────────

/// How often we pump Steam callbacks and check for the hostname.
pub const STEAM_CALLBACK_INTERVAL: Duration = Duration::from_millis(100);

/// How often we refresh the hostname (player count may change).
pub const STEAM_HOSTNAME_UPDATE_INTERVAL: Duration = Duration::from_secs(5);

// ── TUI ─────────────────────────────────────────────────────────────

pub const TUI_TICK_RATE_MS: u64 = 250;
pub const TUI_MAX_LOG_LINES: usize = 1000;

// ── Maintenance ─────────────────────────────────────────────────────

/// How often the background task cleans up rejection challenges, transfer
/// intents, known-player entries, and cache age.
pub const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);

// ── State ───────────────────────────────────────────────────────────

/// Minimum number of slots always reserved for bots on every game server.
pub const BOT_SLOT_RESERVE: i32 = 20;
