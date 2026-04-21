use std::net::SocketAddr;

#[derive(Debug, Clone)]
pub struct TransferTarget {
    pub name: String,
    pub address: String,
    pub players: usize,
    pub max_players: u32,
}

impl TransferTarget {
    /// A target is selectable when the server has room.
    pub fn is_available(&self) -> bool {
        self.players < self.max_players as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupState {
    /// Choosing which server to transfer to.
    Selecting,
    /// Asking "are you sure?" before executing.
    Confirming,
}

#[derive(Debug, Clone)]
pub struct TransferPopup {
    pub player_addr: SocketAddr,
    pub player_display: String,
    pub current_server: String,
    pub targets: Vec<TransferTarget>,
    pub cursor: usize,
    pub state: PopupState,
}
