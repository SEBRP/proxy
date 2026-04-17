use std::sync::Arc;

use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

use crate::daemon::reporting::disconnect_backend_clients;
use crate::daemon::DaemonClientHandle;
use crate::proto;
use crate::state::{BackendServerInfo, OtherProxy, ProxyState, RoutingRuleEntry};
use crate::session::SessionStore;
use crate::transfer::TransferEngine;

pub async fn handle_event(
    handle: &DaemonClientHandle,
    event: &proto::ProxyEvent,
    sessions: &SessionStore,
    listener: &Arc<UdpSocket>,
    transfer_engine: &TransferEngine,
) {
    let state = handle.state();
    let Some(ref inner) = event.event else {
        return;
    };

    match inner {
        proto::proxy_event::Event::ServerStatus(update) => {
            debug!(
                "Daemon event: ServerStatusUpdate {} players={}/{}",
                update.server_id, update.player_count, update.max_players
            );
            state.update_server_status(
                &update.server_id,
                update.player_count,
                update.bot_count,
                update.max_players,
            );
        }

        proto::proxy_event::Event::ServerRemoved(update) => {
            info!("Daemon event: ServerRemovedUpdate {}", update.server_id);
            if let Some(removed) = state.remove_server(&update.server_id) {
                disconnect_backend_clients(
                    sessions, listener, removed.address, &update.server_id,
                )
                .await;
            }
        }

        proto::proxy_event::Event::ServerConfig(update) => {
            if let Some(ref server) = update.server {
                debug!("Daemon event: ServerConfigUpdate {}", server.server_id);
                if let Some(info) = parse_backend_server(server) {
                    state.upsert_server(info);
                }
            }
        }

        proto::proxy_event::Event::RoutingRules(update) => {
            debug!(
                "Daemon event: RoutingRulesUpdate ({} rules)",
                update.rules.len()
            );
            let rules = update
                .rules
                .iter()
                .map(|r| RoutingRuleEntry {
                    steam_id_64: r.steam_id_64.clone(),
                    target_server_id: r.target_server_id.clone(),
                    priority: r.priority,
                    ttl_seconds: r.ttl_seconds,
                })
                .collect();
            state.set_routing_rules(rules);
        }

        proto::proxy_event::Event::FullConfig(update) => {
            if let Some(ref config) = update.config {
                debug!(
                    "Daemon event: FullConfigUpdate ({} servers)",
                    config.servers.len()
                );
                apply_full_config(state, config);
            }
        }

        proto::proxy_event::Event::ProxyList(update) => {
            debug!(
                "Daemon event: ProxyListUpdate ({} proxies)",
                update.proxies.len()
            );
            apply_proxy_list(state, &update.proxies);
        }

        proto::proxy_event::Event::TransferCmd(cmd) => {
            info!(
                "Daemon event: TransferCommand {} → {}",
                cmd.steam_id_64, cmd.target_server_id
            );
            let steam_id: u64 = match cmd.steam_id_64.parse() {
                Ok(id) => id,
                Err(_) => {
                    warn!("TransferCommand: invalid SteamID64 '{}'", cmd.steam_id_64);
                    return;
                }
            };
            match sessions.find_by_steam_id(steam_id) {
                Some(client_addr) => {
                    match transfer_engine
                        .execute_transfer(client_addr, &cmd.target_server_id)
                        .await
                    {
                        Ok(()) => info!(
                            "Transfer executed: {} ({}) → {}",
                            cmd.steam_id_64, client_addr, cmd.target_server_id
                        ),
                        Err(e) => warn!(
                            "Transfer failed for {} ({}): {}",
                            cmd.steam_id_64, client_addr, e
                        ),
                    }
                }
                None => {
                    warn!(
                        "TransferCommand: no session found for SteamID64 {}",
                        cmd.steam_id_64
                    );
                }
            }
        }
    }
}

pub fn event_type_label(event: &proto::ProxyEvent) -> &'static str {
    match &event.event {
        Some(proto::proxy_event::Event::ServerStatus(_)) => "server_status",
        Some(proto::proxy_event::Event::ServerConfig(_)) => "server_config",
        Some(proto::proxy_event::Event::RoutingRules(_)) => "routing_rules",
        Some(proto::proxy_event::Event::FullConfig(_)) => "full_config",
        Some(proto::proxy_event::Event::TransferCmd(_)) => "transfer_cmd",
        Some(proto::proxy_event::Event::ServerRemoved(_)) => "server_removed",
        Some(proto::proxy_event::Event::ProxyList(_)) => "proxy_list",
        None => "unknown",
    }
}

pub fn apply_full_config(state: &ProxyState, config: &proto::ProxyConfig) {
    let servers: Vec<BackendServerInfo> = config
        .servers
        .iter()
        .filter_map(parse_backend_server)
        .collect();
    let server_count = servers.len();
    state.replace_all_servers(servers);

    if !config.default_server_id.is_empty() {
        state.set_default_server_id(&config.default_server_id);
    }
    if !config.offline_message.is_empty() {
        state.set_offline_message(&config.offline_message);
    }

    let rules: Vec<RoutingRuleEntry> = config
        .routing_rules
        .iter()
        .map(|r| RoutingRuleEntry {
            steam_id_64: r.steam_id_64.clone(),
            target_server_id: r.target_server_id.clone(),
            priority: r.priority,
            ttl_seconds: r.ttl_seconds,
        })
        .collect();
    let rule_count = rules.len();
    state.set_routing_rules(rules);

    apply_proxy_list(state, &config.proxies);

    info!(
        "Applied full config: {} servers, default='{}', {} routing rules, {} other proxies",
        server_count, config.default_server_id, rule_count, config.proxies.len()
    );
}

fn apply_proxy_list(state: &ProxyState, proxies: &[proto::ProxyInfo]) {
    let list: Vec<OtherProxy> = proxies
        .iter()
        .map(|p| OtherProxy {
            proxy_id: p.proxy_id.clone(),
            address: p.address.clone(),
        })
        .collect();
    state.set_other_proxies(list);
}

pub fn parse_backend_server(server: &proto::BackendServer) -> Option<BackendServerInfo> {
    let address = match server.address.parse::<std::net::SocketAddr>() {
        Ok(addr) => addr,
        Err(e) => {
            warn!(
                "Failed to parse server address '{}' for '{}': {}",
                server.address, server.server_id, e
            );
            return None;
        }
    };

    Some(BackendServerInfo {
        server_id: server.server_id.clone(),
        address,
        max_players: server.max_players,
        player_count: server.player_count,
        bot_count: server.bot_count,
        password: if server.password.is_empty() {
            None
        } else {
            Some(server.password.clone())
        },
    })
}
