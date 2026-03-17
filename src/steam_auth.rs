//! Steam Game Server registration via the Steamworks SDK.
//!
//! When enabled, the proxy registers with Steam's master servers so it
//! appears in the GMod server browser.  No actual SRCDS process is
//! spawned — we use the Steamworks Game Server API directly with
//! **GameSocketShare** mode so all UDP traffic flows through the
//! proxy's existing listener socket.
//!
//! The module exposes [`SteamAuthHandle`] which is shared with the
//! proxy's packet loop: incoming OOB packets are handed to Steam via
//! `handle_incoming_packet`, and outgoing responses are drained via
//! `get_next_outgoing_packet`.

use std::cell::RefCell;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use steamworks::{Server, ServerMode, SteamServerConnectFailure, SteamServersConnected, SteamServersDisconnected, QUERY_PORT_SHARED};
use tokio::net::UdpSocket;
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::session::SessionStore;

/// How often we pump Steam callbacks and update the hostname.
const CALLBACK_INTERVAL: Duration = Duration::from_millis(100);

/// How often we refresh the hostname (player count may change).
const HOSTNAME_UPDATE_INTERVAL: Duration = Duration::from_secs(5);

/// GMod App ID.
const GMOD_APP_ID: u32 = 4000;

// ── Public handle shared with the proxy ─────────────────────────────

/// Status of the Steam auth subsystem, displayed in the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteamAuthStatus {
    /// Not started yet.
    Stopped,
    /// Initializing / logging on.
    Starting,
    /// Logged on and advertising.
    Online,
    /// Failed to initialize or lost connection.
    Error,
}

impl std::fmt::Display for SteamAuthStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped => write!(f, "stopped"),
            Self::Starting => write!(f, "starting"),
            Self::Online => write!(f, "online"),
            Self::Error => write!(f, "error"),
        }
    }
}

/// Thread-safe handle to the Steam Game Server subsystem.
///
/// Shared between:
/// - The proxy packet loop (feeds packets via [`feed_packet`], drains
///   responses via [`drain_outgoing`])
/// - The background callback thread (pumps Steam callbacks)
/// - The TUI (reads status, triggers restart)
#[derive(Clone)]
pub struct SteamAuthHandle {
    inner: Arc<SteamAuthInner>,
}

struct SteamAuthInner {
    /// The Steamworks Server object.  Wrapped in a std Mutex because
    /// the underlying C API is not truly thread-safe — we serialize all
    /// access.
    server: std::sync::Mutex<Option<Server>>,
    status: std::sync::atomic::AtomicU8,
    /// Signals the callback loop to stop (for restart / shutdown).
    stop: AtomicBool,
    /// Current connected player count — written by the proxy, read by
    /// the hostname updater.
    player_count: AtomicU32,
}

impl SteamAuthHandle {
    pub fn status(&self) -> SteamAuthStatus {
        match self.inner.status.load(Ordering::Relaxed) {
            1 => SteamAuthStatus::Starting,
            2 => SteamAuthStatus::Online,
            3 => SteamAuthStatus::Error,
            _ => SteamAuthStatus::Stopped,
        }
    }

    fn set_status(&self, s: SteamAuthStatus) {
        let v = match s {
            SteamAuthStatus::Stopped => 0,
            SteamAuthStatus::Starting => 1,
            SteamAuthStatus::Online => 2,
            SteamAuthStatus::Error => 3,
        };
        self.inner.status.store(v, Ordering::Relaxed);
    }

    /// Update the player count used for hostname placeholders.
    pub fn set_player_count(&self, count: u32) {
        self.inner.player_count.store(count, Ordering::Relaxed);
    }

    /// Feed an incoming OOB packet from a client to the Steam SDK.
    /// Returns `true` if Steam recognised the packet (and will produce
    /// an outgoing response), `false` if it should be handled normally.
    pub fn feed_packet(&self, data: &[u8], from: SocketAddr) -> bool {
        let from_v4 = match from {
            SocketAddr::V4(v4) => v4,
            _ => return false,
        };
        let guard = self.inner.server.lock().unwrap();
        if let Some(ref server) = *guard {
            server.handle_incoming_packet(data, from_v4)
        } else {
            false
        }
    }

    /// Drain outgoing packets queued by the Steam SDK and send them
    /// via the provided socket.  Called from the proxy's packet loop
    /// or from the callback thread.
    pub async fn drain_outgoing(&self, socket: &UdpSocket) {
        let mut buf = vec![0u8; 16384];
        let packets = {
            let guard = self.inner.server.lock().unwrap();
            if let Some(ref server) = *guard {
                // get_next_outgoing_packet takes Fn (not FnMut), so we
                // use RefCell to collect packets from the closure.
                let collected = RefCell::new(Vec::<(SocketAddrV4, Vec<u8>)>::new());
                server.get_next_outgoing_packet(&mut buf, |addr, data| {
                    collected.borrow_mut().push((addr, data.to_vec()));
                });
                collected.into_inner()
            } else {
                return;
            }
        };

        for (addr, data) in packets {
            let dest = SocketAddr::V4(addr);
            if let Err(e) = socket.send_to(&data, dest).await {
                debug!("Steam auth: failed to send outgoing packet to {}: {}", dest, e);
            }
        }
    }

    /// Signal the background loop to stop.  Used for restart and shutdown.
    pub fn request_stop(&self) {
        self.inner.stop.store(true, Ordering::Release);
    }

    /// Whether a stop has been requested.
    pub fn is_stop_requested(&self) -> bool {
        self.inner.stop.load(Ordering::Acquire)
    }
}

// ── Initialization & background loop ────────────────────────────────

/// Create the handle and spawn the background tasks.
///
/// Returns `None` if `[steam_auth]` is not configured.
pub fn spawn_steam_auth(
    config: Arc<ArcSwap<Config>>,
    _sessions: SessionStore,
    listener: Arc<UdpSocket>,
) -> Option<SteamAuthHandle> {
    let cfg = config.load();
    cfg.steam_auth.as_ref()?;

    let handle = SteamAuthHandle {
        inner: Arc::new(SteamAuthInner {
            server: std::sync::Mutex::new(None),
            status: std::sync::atomic::AtomicU8::new(0),
            stop: AtomicBool::new(false),
            player_count: AtomicU32::new(0),
        }),
    };

    let h = handle.clone();
    let cfg2 = config.clone();
    let listener2 = listener.clone();

    // The Steamworks SDK callback pump must run on a dedicated OS thread
    // (it's not async-safe and must not be blocked by the tokio runtime).
    std::thread::Builder::new()
        .name("steam-auth".into())
        .spawn(move || {
            steam_auth_thread(h, cfg2, listener2);
        })
        .expect("Failed to spawn steam-auth thread");

    Some(handle)
}

/// Restart the Steam auth subsystem (e.g. after config reload).
pub fn restart_steam_auth(
    handle: &SteamAuthHandle,
    config: Arc<ArcSwap<Config>>,
    listener: Arc<UdpSocket>,
) {
    // Signal the old loop to stop.
    handle.request_stop();

    // Reset state for the new loop.
    let h = handle.clone();

    std::thread::Builder::new()
        .name("steam-auth".into())
        .spawn(move || {
            // Wait briefly for the old loop to notice the stop signal
            // and release the Server object.
            std::thread::sleep(Duration::from_millis(500));

            // Reset stop flag for the new loop.
            h.inner.stop.store(false, Ordering::Release);
            steam_auth_thread(h, config, listener);
        })
        .expect("Failed to spawn steam-auth thread");
}

fn steam_auth_thread(
    handle: SteamAuthHandle,
    config: Arc<ArcSwap<Config>>,
    listener: Arc<UdpSocket>,
) {
    handle.set_status(SteamAuthStatus::Starting);

    let cfg = config.load();
    let steam_cfg = match cfg.steam_auth.as_ref() {
        Some(c) => c.clone(),
        None => {
            warn!("Steam auth: [steam_auth] section missing from config, not starting");
            handle.set_status(SteamAuthStatus::Stopped);
            return;
        }
    };

    let game_port = cfg
        .proxy
        .bind
        .parse::<SocketAddr>()
        .map(|a| a.port())
        .unwrap_or(27015);

    // Log environment details to help diagnose init failures.
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<unknown>".into());
    let appid_exists = std::path::Path::new("steam_appid.txt").exists();
    let steamclient_exists = std::path::Path::new("/root/.steam/sdk64/steamclient.so").exists();
    let lib_steamclient_exists = std::path::Path::new("/usr/local/lib/steamclient.so").exists();
    let lib_steam_api_exists = std::path::Path::new("/usr/local/lib/libsteam_api.so").exists();

    info!(
        cwd,
        appid_exists,
        steamclient_exists,
        lib_steamclient_exists,
        lib_steam_api_exists,
        game_port,
        gslt_set = !steam_cfg.gslt.is_empty(),
        "Initializing Steam Game Server (GameSocketShare mode)"
    );

    let (server, _single_client) = match Server::init(
        Ipv4Addr::UNSPECIFIED,
        game_port,
        QUERY_PORT_SHARED,
        ServerMode::AuthenticationAndSecure,
        "1.0.0",
    ) {
        Ok(s) => {
            info!("Steam Game Server SDK initialized successfully");
            s
        }
        Err(e) => {
            error!(
                ?e,
                cwd,
                appid_exists,
                steamclient_exists,
                "Steam Game Server init failed — check that steam_appid.txt and steamclient.so are present"
            );
            handle.set_status(SteamAuthStatus::Error);
            return;
        }
    };

    // Configure server metadata.
    server.set_product("garrysmod");
    server.set_mod_dir("garrysmod");
    server.set_game_description("Garry's Mod");
    server.set_dedicated_server(true);

    let max_players = steam_cfg.effective_max_players(cfg.proxy.max_players);
    server.set_max_players(max_players as i32);
    server.set_map_name(&steam_cfg.map);
    server.set_game_tags(&steam_cfg.gamemode);

    let initial_hostname = steam_cfg.resolve_hostname(0, max_players);
    server.set_server_name(&initial_hostname);

    // Register callbacks for connection status logging.
    // These fire during run_callbacks() in the loop below.
    let _cb_connected = server.register_callback(|_: SteamServersConnected| {
        info!("Steam auth: connected to Steam master servers — server is now listed");
    });
    let _cb_disconnected = server.register_callback(|e: SteamServersDisconnected| {
        warn!("Steam auth: disconnected from Steam master servers (reason: {:?})", e.reason);
    });
    let _cb_failure = server.register_callback(|e: SteamServerConnectFailure| {
        error!(
            "Steam auth: connection to Steam master servers failed (reason: {:?}, still_retrying: {})",
            e.reason, e.still_retrying
        );
    });

    // Log on with GSLT.
    if steam_cfg.gslt.is_empty() {
        info!("Steam auth: logging on anonymously (no GSLT)");
        server.log_on_anonymous();
    } else {
        info!("Steam auth: logging on with GSLT");
        server.log_on(&steam_cfg.gslt);
    }

    // NOTE: set_advertise_server_active is called here optimistically.
    // The SteamServersConnected callback above will log when Steam actually
    // confirms the server is listed. If logon fails, SteamServerConnectFailure
    // will fire instead.
    server.set_advertise_server_active(true);

    // Store the server object so the proxy can feed packets.
    {
        let mut guard = handle.inner.server.lock().unwrap();
        *guard = Some(server);
    }

    handle.set_status(SteamAuthStatus::Online);
    info!("Steam Game Server registered — hostname: \"{}\" — waiting for Steam master server connection", initial_hostname);
    metrics::counter!("steam_auth_starts_total").increment(1);

    // ── Callback pump loop ──────────────────────────────────────────
    let mut hostname_timer = std::time::Instant::now();
    let mut last_player_count: u32 = 0;

    // We need a tokio runtime handle to call async drain_outgoing.
    // The listener was created inside the tokio runtime, so we can
    // get a handle to it.
    let rt = tokio::runtime::Handle::try_current()
        .or_else(|_| {
            // If we're on a bare thread, try to get a runtime handle
            // from the environment.  This shouldn't happen in practice
            // since we spawn from within tokio context.
            Err(())
        });

    loop {
        if handle.is_stop_requested() {
            info!("Steam auth: stop requested, shutting down");
            break;
        }

        // Pump callbacks (must be called frequently).
        {
            let guard = handle.inner.server.lock().unwrap();
            if let Some(ref server) = *guard {
                server.run_callbacks();
            }
        }

        // Drain outgoing packets.
        if let Ok(ref rt) = rt {
            let h = handle.clone();
            let sock = listener.clone();
            rt.block_on(async { h.drain_outgoing(&sock).await });
        }

        // Periodically update the hostname with live player count.
        if hostname_timer.elapsed() >= HOSTNAME_UPDATE_INTERVAL {
            hostname_timer = std::time::Instant::now();

            let current_players = handle.inner.player_count.load(Ordering::Relaxed);
            let cfg = config.load();
            if let Some(ref steam_cfg) = cfg.steam_auth {
                let max_p = steam_cfg.effective_max_players(cfg.proxy.max_players);

                // Only call set_server_name if the count actually changed.
                if current_players != last_player_count {
                    last_player_count = current_players;
                    let hostname = steam_cfg.resolve_hostname(current_players, max_p);
                    let guard = handle.inner.server.lock().unwrap();
                    if let Some(ref server) = *guard {
                        server.set_server_name(&hostname);
                        server.set_max_players(max_p as i32);
                        debug!("Steam auth: hostname updated to \"{}\"", hostname);
                    }
                }
            }
        }

        std::thread::sleep(CALLBACK_INTERVAL);
    }

    // Shutdown: de-advertise and drop the Server (triggers
    // SteamGameServer_Shutdown internally).
    {
        let mut guard = handle.inner.server.lock().unwrap();
        if let Some(server) = guard.take() {
            server.set_advertise_server_active(false);
            drop(server);
        }
    }

    handle.set_status(SteamAuthStatus::Stopped);
    info!("Steam Game Server shut down");
}
