# Metrics Reference

sv-proxy exposes a Prometheus-compatible `/metrics` endpoint when `metrics_bind` is set in `config.toml`. This document describes every metric, its type, labels, and — most importantly — how to interpret it in practice.

## Enabling Metrics

```toml
[proxy]
metrics_bind = "0.0.0.0:9100"
```

Metrics are then available at `http://<host>:9100/metrics` and can be scraped by Prometheus, VictoriaMetrics, Grafana Agent, or any compatible collector.

---

## Latency Histograms

These are the primary metrics for answering "how much overhead does the proxy add?"

### `packet_relay_seconds`

| | |
|---|---|
| **Type** | Histogram |
| **Labels** | `direction` = `client_to_backend` \| `backend_to_client` |
| **Unit** | Seconds |
| **Source** | `proxy.rs` (client→backend), `relay.rs` (backend→client) |

**What it measures:** The wall-clock time between the proxy receiving a packet on one side and sending it out the other side. This is the latency the proxy *adds* on top of the network path.

**How to interpret:**

- **p50 / p99 under load** — The primary health indicator. A healthy proxy should show p50 well under 1 ms and p99 under a few milliseconds. If p99 climbs above 5–10 ms, the proxy is becoming a bottleneck.
- **Split by direction** — `client_to_backend` latency includes packet classification, session lookup, and optional rate-limiter checks. `backend_to_client` latency includes sequence number tracking and session lookup. If one direction is consistently slower, that narrows down which code path needs optimization.
- **Under contention** — If latency rises when `sessions_active` increases, it may indicate lock contention in the session store or the relay task pool saturating the tokio runtime.

**Useful PromQL:**

```promql
# p99 proxy-added latency, per direction, over 5 minutes
histogram_quantile(0.99, rate(packet_relay_seconds_bucket[5m]))

# Mean proxy-added latency
rate(packet_relay_seconds_sum[5m]) / rate(packet_relay_seconds_count[5m])
```

---

### `query_relay_seconds`

| | |
|---|---|
| **Type** | Histogram |
| **Labels** | — |
| **Unit** | Seconds |
| **Source** | `proxy.rs` (`handle_stateless_query`) |

**What it measures:** The full round-trip time for an A2S/OOB query: from the moment the proxy receives the query packet to the moment it sends the backend's response back to the querier. This includes network time to/from the backend.

**How to interpret:**

- This is *not* just proxy overhead — it includes the backend's processing time and network RTT to the backend. Compare it with `packet_relay_seconds` to separate proxy overhead from backend response time.
- Elevated values usually mean the backend is slow to respond (busy server, high tick utilization) rather than a proxy issue.
- If queries are timing out entirely (no response recorded), the backend may be unreachable — cross-reference with `health_checks_total`.

**Useful PromQL:**

```promql
# Median query round-trip
histogram_quantile(0.5, rate(query_relay_seconds_bucket[5m]))
```

---

### `transfer_duration_seconds`

| | |
|---|---|
| **Type** | Histogram |
| **Labels** | `target` (backend address) |
| **Unit** | Seconds |
| **Source** | `transfer.rs` |

**What it measures:** Wall-clock duration of a server transfer — from the moment the signon reset is sent to the client until the new relay is spawned and the transfer is considered complete.

**How to interpret:**

- Transfers involve a multi-step handshake (signon reset → client reconnect → challenge → connect → signon). Typical durations depend heavily on the client's network conditions.
- **High values** may indicate packet loss during the transfer handshake (the signon reset is sent 3×, but subsequent steps are not retried by the proxy).
- **Split by target** — If one backend consistently has slower transfers, it may be overloaded or have higher latency from the proxy host.
- A transfer that never completes won't record a duration — monitor `transfers_total{result="failed"}` for those.

**Useful PromQL:**

```promql
# p95 transfer duration per target
histogram_quantile(0.95, sum by (target, le)(rate(transfer_duration_seconds_bucket[1h])))
```

---

### `session_duration_seconds`

| | |
|---|---|
| **Type** | Histogram |
| **Labels** | — |
| **Unit** | Seconds |
| **Source** | `session.rs` (`SessionStore::remove`, `expire_inactive`) |

**What it measures:** How long a session existed from creation to removal. Removal can happen due to: client disconnect, backend disconnect, health-check kick, idle reap, or shutdown.

**How to interpret:**

- The distribution of session durations tells you about player behavior. A spike at very short durations (< 5 s) suggests clients are connecting and immediately disconnecting — possibly bots, port scanners, or a misconfigured client.
- A spike at exactly the reap timeout (default: 60 s) means sessions are being cleaned up because the client went silent (network drop, crash, alt-F4 without graceful disconnect).
- Long-tail sessions (hours) are normal for active players.
- Combine with `disconnects_total` by reason to understand *why* sessions end at particular durations.

**Useful PromQL:**

```promql
# Median session duration
histogram_quantile(0.5, rate(session_duration_seconds_bucket[1h]))

# Sessions lasting less than 10 seconds (possible junk connections)
# Compare count of short buckets to total
```

---

## Throughput Counters

These tell you how much traffic the proxy is handling.

### `packets_relayed_total`

| | |
|---|---|
| **Type** | Counter |
| **Labels** | `direction` = `client_to_backend` \| `backend_to_client` |
| **Source** | `proxy.rs`, `relay.rs` |

**What it measures:** Total number of UDP packets relayed since process start.

**How to interpret:**

- `rate(packets_relayed_total[1m])` gives you packets per second — the fundamental throughput metric.
- Source Engine servers typically send 66 packets/sec per client (at 66 tick). With 32 players, expect ~2,112 pps backend→client per server, plus the client→backend direction (usually lower rate due to client cmdrate).
- If `backend_to_client` rate drops while `sessions_active` stays constant, the backend may be stalling.
- Compare both directions: a large asymmetry beyond the expected tickrate/cmdrate ratio may indicate packet loss on one path.

**Useful PromQL:**

```promql
# Packets per second by direction
rate(packets_relayed_total[1m])
```

---

### `bytes_relayed_total`

| | |
|---|---|
| **Type** | Counter |
| **Labels** | `direction` = `client_to_backend` \| `backend_to_client` |
| **Source** | `proxy.rs`, `relay.rs` |

**What it measures:** Total bytes relayed (UDP payload, not including IP/UDP headers).

**How to interpret:**

- `rate(bytes_relayed_total[1m])` gives you bandwidth in bytes/sec. Multiply by 8 for bits/sec.
- Source Engine packets max out at 1,260 bytes (default `net_maxroutable`). Average packet sizes of 400–800 bytes are typical during gameplay.
- Average packet size: `rate(bytes_relayed_total[1m]) / rate(packets_relayed_total[1m])`. A sudden drop in average packet size may indicate the server is sending mostly empty/keepalive packets.

**Useful PromQL:**

```promql
# Bandwidth in Mbit/s
rate(bytes_relayed_total[5m]) * 8 / 1000000
```

---

### `queries_forwarded_total`

| | |
|---|---|
| **Type** | Counter |
| **Labels** | — |
| **Source** | `proxy.rs` |

**What it measures:** Number of A2S_INFO / A2S_PLAYER / A2S_RULES and other OOB queries forwarded to the default backend.

**How to interpret:**

- High query rates are normal if the server is listed in the Steam server browser — every client viewing the server list sends A2S_INFO queries.
- A sudden spike may indicate a query flood (reflection attack or misbehaving scanner). If combined with rising `rate_limited_total`, the rate limiter is doing its job.
- This counter only tracks queries *forwarded* — queries dropped by the rate limiter are not counted here.

---

## Session Metrics

### `sessions_active`

| | |
|---|---|
| **Type** | Gauge |
| **Labels** | — |
| **Source** | `session.rs` |

**What it measures:** Current number of active sessions (live snapshot, not cumulative).

**How to interpret:**

- This is your player count as seen by the proxy. It should closely track the sum of players across all backends.
- A gradual climb without corresponding drops may indicate session leaks (sessions not being reaped). Check `sessions_reaped_total` to verify the reaper is running.
- Sudden drops to zero mean mass disconnection — correlate with `disconnects_total{reason="health"}` or `disconnects_total{reason="shutdown"}`.

---

### `sessions_active_per_server`

| | |
|---|---|
| **Type** | Gauge |
| **Labels** | `server` (backend address) |
| **Source** | `session.rs` |

**What it measures:** Active sessions broken down by which backend the player is currently connected to.

**How to interpret:**

- Shows load distribution across backends. Useful for verifying that transfers are moving players to the intended servers.
- After a health-check failure kicks players, the affected server's gauge drops to zero while `disconnects_total{reason="health"}` spikes.

---

### `sessions_created_total`

| | |
|---|---|
| **Type** | Counter |
| **Labels** | `server` (backend address) |
| **Source** | `session.rs` |

**What it measures:** Cumulative sessions created per backend.

**How to interpret:**

- `rate(sessions_created_total[5m])` tells you the connection rate. Useful for capacity planning.
- If one server has disproportionately more session creations, it's the default backend (where new connections land).

---

### `sessions_reaped_total`

| | |
|---|---|
| **Type** | Counter |
| **Labels** | — |
| **Source** | `session.rs` |

**What it measures:** Sessions removed by the idle reaper (no packets received within the timeout).

**How to interpret:**

- Some reaping is normal (clients that crash or lose network without sending a disconnect). A small background rate is expected.
- A sudden spike means many clients went silent simultaneously — possibly a network partition between clients and the proxy.
- If `sessions_reaped_total` is high relative to `sessions_created_total`, clients may be having connectivity issues.

---

## Transfer & Disconnect Counters

### `transfers_total`

| | |
|---|---|
| **Type** | Counter |
| **Labels** | `result` = `ok` \| `failed`, `target` (backend address) |
| **Source** | `transfer.rs` |

**What it measures:** Transfer attempts and their outcomes.

**How to interpret:**

- `transfers_total{result="failed"}` is the critical one — any sustained failure rate needs investigation. Check logs for the specific failure reason.
- Compare `ok` vs `failed` rates per target to identify if a specific backend is causing transfer failures.

---

### `disconnects_total`

| | |
|---|---|
| **Type** | Counter |
| **Labels** | `reason` = `client` \| `backend` \| `health` \| `shutdown` |
| **Source** | `proxy.rs`, `relay.rs`, `health.rs` |

**What it measures:** Why sessions ended, categorized by the initiating party.

**How to interpret:**

| Reason | Meaning |
|--------|---------|
| `client` | Client sent a disconnect packet — normal leave. |
| `backend` | Backend sent a disconnect packet — usually a kick or server crash/restart. |
| `health` | Health checker detected the backend is down and forcibly disconnected all its clients. |
| `shutdown` | The proxy is shutting down gracefully and disconnected everyone. |

- A spike in `backend` disconnects often means a server crashed or restarted. Correlate with `health_checks_total{result="fail"}`.
- A spike in `health` disconnects means the proxy's health checker intervened — the backend failed multiple consecutive probes.
- The ratio of `client` to `backend` disconnects tells you whether players are leaving voluntarily or being kicked.

---

### `rate_limited_total`

| | |
|---|---|
| **Type** | Counter |
| **Labels** | — |
| **Source** | `proxy.rs` |

**What it measures:** Packets from new (sessionless) source IPs that were dropped because the IP exceeded the rate limit.

**How to interpret:**

- A background rate of occasional hits is normal (port scanners, retried connections).
- A sustained high rate indicates an attack or misconfigured client hammering the proxy. The rate limiter is protecting the backends.
- This does *not* count packets from already-established sessions — those bypass the rate limiter.

---

### `relay_panics_total`

| | |
|---|---|
| **Type** | Counter |
| **Labels** | — |
| **Source** | `relay.rs` |

**What it measures:** Backend→client relay tasks that panicked. Each panic tears down only the affected session.

**How to interpret:**

- This should be **zero**. Any non-zero value indicates a bug in the relay code path.
- Because relays are wrapped in `catch_unwind`, a panic kills only one session rather than the whole process. Still, investigate the logs immediately — the panic message and backtrace are logged at ERROR level.

---

## Health & Operations

### `health_checks_total`

| | |
|---|---|
| **Type** | Counter |
| **Labels** | `server` (backend address), `result` = `ok` \| `fail` |
| **Source** | `health.rs` |

**What it measures:** Results of periodic A2S_INFO health probes sent to each backend.

**How to interpret:**

- `rate(health_checks_total{result="fail"}[5m]) > 0` for a server means it's unhealthy or unreachable.
- The health checker requires multiple consecutive failures before acting (disconnecting clients). Occasional single failures are normal (UDP packet loss).
- Track the fail ratio: `rate(health_checks_total{result="fail"}[5m]) / rate(health_checks_total[5m])` — anything above ~10% is concerning.

**Useful PromQL:**

```promql
# Fail ratio per server
rate(health_checks_total{result="fail"}[5m])
  / on(server) rate(health_checks_total[5m])
```

---

### `config_reloads_total`

| | |
|---|---|
| **Type** | Counter |
| **Labels** | `result` = `ok` \| `error` |
| **Source** | `sv-proxy.rs` |

**What it measures:** Outcomes of SIGHUP-triggered config reloads.

**How to interpret:**

- `config_reloads_total{result="error"}` means the new config failed validation and the old config remains active. Check logs for the parse/validation error.
- Useful for verifying that automated config management (Ansible, etc.) is applying changes successfully.

---

### `process_start_time_seconds`

| | |
|---|---|
| **Type** | Gauge |
| **Labels** | — |
| **Unit** | Unix timestamp (seconds) |
| **Source** | `sv-proxy.rs` |

**What it measures:** The Unix timestamp at which the proxy process started.

**How to interpret:**

- This metric exists primarily for computing uptime: `time() - process_start_time_seconds`.
- A change in this value in a time series means the process restarted.
- Useful for alerting on unexpected restarts: `changes(process_start_time_seconds[1h]) > 0`.

**Useful PromQL:**

```promql
# Process uptime in hours
(time() - process_start_time_seconds) / 3600
```

---

## Grafana Dashboard Tips

A few suggested panels for a Grafana dashboard:

1. **Proxy Latency** — `histogram_quantile(0.99, rate(packet_relay_seconds_bucket{direction="client_to_backend"}[5m]))` — line graph, alert if > 5 ms.
2. **Active Players** — `sessions_active` — stat panel or gauge.
3. **Players per Server** — `sessions_active_per_server` — stacked bar or table.
4. **Throughput** — `rate(bytes_relayed_total[5m]) * 8 / 1e6` — line graph in Mbit/s.
5. **Transfer Success Rate** — `rate(transfers_total{result="ok"}[1h]) / rate(transfers_total[1h])` — stat panel, alert if < 100%.
6. **Backend Health** — `health_checks_total{result="fail"}` rate per server — heatmap or table with red/green.
7. **Disconnect Reasons** — `rate(disconnects_total[5m])` stacked by reason — area chart.
8. **Uptime** — `(time() - process_start_time_seconds) / 3600` — stat panel in hours.
