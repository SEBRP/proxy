# Metrics Reference

Prometheus-compatible `/metrics` endpoint. Enable with `metrics_bind` in `config.toml`:

```toml
[proxy]
metrics_bind = "0.0.0.0:9100"
```

---

## All Metrics

| Metric | Type | Labels | What it monitors |
|---|---|---|---|
| `packet_relay_seconds` | Histogram | `direction` (`client_to_backend`, `backend_to_client`) | Per-packet proxy-added latency (recv → send). The primary overhead indicator. |
| `query_relay_seconds` | Histogram | — | Full A2S query round-trip (proxy → backend → proxy → querier). Includes backend processing time. |
| `transfer_duration_seconds` | Histogram | `target` (server name) | Wall-clock time of a transfer (signon reset → new relay spawned). |
| `session_duration_seconds` | Histogram | — | Lifetime of a session from creation to removal (any cause). |
| `packets_relayed_total` | Counter | `direction` | Total UDP packets relayed. |
| `bytes_relayed_total` | Counter | `direction` | Total UDP payload bytes relayed (excludes IP/UDP headers). |
| `queries_handled_total` | Counter | `handler` (`proxy`, `steam`, `backend`) | A2S/OOB queries handled. `proxy` = A2S_INFO answered directly, `steam` = handled by Steamworks SDK, `backend` = forwarded to default backend. |
| `sessions_active` | Gauge | — | Current live session count. Updated on every insert/remove, not polled. |
| `sessions_active_per_server` | Gauge | `server` (server name) | Sessions per backend. Updated on every insert/remove. |
| `sessions_created_total` | Counter | `server` | Cumulative sessions created per backend. |
| `sessions_reaped_total` | Counter | — | Sessions removed by idle reaper (client went silent). |
| `transfers_total` | Counter | `result` (`ok`, `failed`), `target` | Transfer attempts and outcomes. |
| `disconnects_total` | Counter | `reason` (`client`, `backend`, `health`, `kick`, `shutdown`) | Session endings by cause. |
| `connections_rejected_offline_total` | Counter | — | Clients rejected because all backends were offline. |
| `rate_limited_total` | Counter | — | Handshake packets dropped by per-IP rate limiter. |
| `relay_panics_total` | Counter | — | Relay task panics (should be zero; indicates a bug). |
| `health_checks_total` | Counter | `server`, `result` (`ok`, `fail`) | Backend A2S_INFO probe results. |
| `config_reloads_total` | Counter | `result` (`ok`, `error`) | SIGHUP config reload outcomes. |
| `process_start_time_seconds` | Gauge | — | Unix timestamp of process start (for uptime calculation). |

---

## Grafana Panels

| Panel | Metric | Visualization |
|---|---|---|
| Proxy Latency (p99) | `histogram_quantile(0.99, rate(packet_relay_seconds_bucket[5m]))` | Line graph, alert > 5ms |
| Active Players | `sessions_active` | Stat / gauge |
| Players per Server | `sessions_active_per_server` | Stacked bar or table |
| Throughput (Mbit/s) | `rate(bytes_relayed_total[5m]) * 8 / 1e6` | Line graph |
| Packets/sec | `rate(packets_relayed_total[1m])` | Line graph by direction |
| Transfer Success Rate | `rate(transfers_total{result="ok"}[1h]) / rate(transfers_total[1h])` | Stat, alert < 100% |
| Transfer Duration (p95) | `histogram_quantile(0.95, rate(transfer_duration_seconds_bucket[1h]))` | Line graph by target |
| Backend Health | `rate(health_checks_total{result="fail"}[5m])` per server | Table, red/green |
| Disconnect Reasons | `rate(disconnects_total[5m])` by reason | Stacked area |
| Session Duration | `histogram_quantile(0.5, rate(session_duration_seconds_bucket[1h]))` | Line graph |
| Rate Limiting | `rate(rate_limited_total[5m])` | Line graph, alert on sustained spikes |
| Query Handlers | `rate(queries_handled_total[5m])` by handler | Stacked area |
| Uptime | `(time() - process_start_time_seconds) / 3600` | Stat (hours) |
