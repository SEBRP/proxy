#[derive(Debug, Clone)]
pub struct ServerRow {
    pub name: String,
    pub address: String,
    pub players: usize,
    pub max_players: u32,
    pub is_default: bool,
}
