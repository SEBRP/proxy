/// Internal report types used by the daemon client connection loop.
#[derive(Debug)]
pub(crate) enum ClientReport {
    Connect(ClientConnectReport),
    Disconnect(ClientDisconnectReport),
}

#[derive(Debug)]
pub(crate) struct ClientConnectReport {
    pub steam_id_64: String,
    pub client_ip: String,
    pub client_port: u32,
    pub backend_server_id: String,
}

#[derive(Debug)]
pub(crate) struct ClientDisconnectReport {
    pub steam_id_64: String,
}
