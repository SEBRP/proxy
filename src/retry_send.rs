//! Shared UDP retry-send utility.
//!
//! Both the relay task (redirect) and the transfer engine need to send
//! a packet multiple times with a short interval for UDP reliability.
//! CNetChan deduplicates by sequence number so repeats are harmless.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::net::UdpSocket;

/// Send `packet` to `dest` via `socket` exactly `copies` times,
/// sleeping `interval` between each send.
///
/// Returns an error immediately if any send fails.
pub async fn send_with_retries(
    socket: &UdpSocket,
    dest: SocketAddr,
    packet: &[u8],
    copies: u32,
    interval: Duration,
) -> std::io::Result<()> {
    for i in 0..copies {
        socket.send_to(packet, dest).await?;
        if i + 1 < copies {
            tokio::time::sleep(interval).await;
        }
    }
    Ok(())
}
