use std::net::SocketAddr;

#[derive(Debug, Clone)]
pub struct KickPopup {
    pub player_addr: SocketAddr,
    pub player_display: String,
    pub current_server: String,
}
