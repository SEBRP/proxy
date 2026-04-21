use std::net::SocketAddr;

#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub client_addr: SocketAddr,
    pub backend_addr: SocketAddr,
    pub backend_name: String,
    pub connected_secs: u64,
    pub steam_id_64: u64,
}

/// A snapshot of a fully-authenticated session, used to re-report
/// connected clients to the daemon after a reconnect.
#[derive(Debug, Clone)]
pub struct ConnectedClientSnapshot {
    pub steam_id_64: u64,
    pub client_ip: String,
    pub client_port: u16,
    pub backend_server_id: String,
}
