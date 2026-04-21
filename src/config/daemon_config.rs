use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct DaemonConfig {
    /// Daemon gRPC address (e.g. `"127.0.0.1:50052"`).
    pub address: String,
    /// Unique identifier for this proxy instance.
    pub proxy_id: String,
    /// Public address (ip:port) players use to connect to this proxy.
    /// Sent to the daemon so other proxies and game servers can reference it
    /// in rejection messages (e.g. "try connecting to 1.2.3.4:27015 instead").
    pub public_address: String,
    /// TLS configuration. When omitted, connects without TLS (for
    /// local Docker networks).
    #[serde(default)]
    pub tls: Option<DaemonTlsConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DaemonTlsConfig {
    /// Path to the CA certificate (PEM) that signed the daemon's cert.
    pub ca_cert: String,
    /// Path to the proxy's client certificate (PEM).
    pub cert: String,
    /// Path to the proxy's private key (PEM).
    pub key: String,
    /// Expected server name in the daemon's certificate.
    pub server_name: String,
}
