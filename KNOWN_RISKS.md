# sv-proxy — Known Risks & Edge Cases

> Potential problems with the thin proxy approach, ranked by likelihood of occurrence during real-world deployment.

---

## Almost Certain to Hit

### 1. Steam Auth Ticket Rejection on Transfer

The proxy replays the client's original auth ticket (cached from the initial `C2S_CONNECT`) to backend B during the OOB handshake. However, Steam's `BeginAuthSession()` validates tickets per-server — the ticket contains the original server's SteamID. Backend B may reject it because the ticket wasn't issued for it.

SRCDS calls `ISteamGameServer::BeginAuthSession()` which checks with Steam's backend. If Steam sees the same ticket authenticated on two different game servers simultaneously, it may invalidate it entirely, kicking the player from both.

**Impact:** Transfer fails. Player gets kicked with an auth error.

**Workaround:** Backend B would need `-insecure` or a custom server-side plugin that skips `BeginAuthSession`. This breaks VAC and breaks Steam's "currently playing on" status.

**Must be tested** against a real Steam-authenticated SRCDS before any deployment.

### 2. Client-Side Prediction Desync After Transfer

The client's prediction state (movement, weapon spread, entity interpolation) is built on entity state from backend A. After the signon reset, backend B sends fresh entity baselines — but the client's prediction code may briefly extrapolate using stale physics state before the first full snapshot arrives.

**Impact:** Players see rubber-banding, teleportation, or brief visual glitches on the new server for 1–3 seconds.

**Mitigation:** This is the same desync that occurs on a normal `changelevel`. The engine handles it — but it's not perfectly smooth.

### 3. Lua Initialization Order

Backend B sees a fresh player connection. `GM:PlayerInitialSpawn`, `GM:PlayerLoadout`, etc. fire server-side. But the client-side Lua VM was **not** reset — it still has variables, hooks, net receivers, and VGUI panels from backend A.

If backend B sends different `lua_run` or net messages expecting a clean client Lua state:
- VGUI panels may stack (old panels from A still exist)
- Hooks may double-fire (A's hooks + B's hooks)
- Net message handlers may conflict or be missing
- Global variables carry stale values

**Impact:** Silent Lua errors, visual bugs, broken UI, or inconsistent game state.

**Mitigation:** The gamemode on each backend should explicitly clean up client-side state on `InitPostEntity` or be designed to be idempotent. A shared Lua library across backends helps.

---

## Likely Under Load

### 4. Sequence Number Overflow During Multi-Transfer

> **Status: Won't fix** — Only relevant after 50+ transfers in a single session. Typical GMod usage involves 1–3 transfers. The wrapping arithmetic is correct; the theoretical engine sanity-check threshold has never been observed in practice.

Sequence offsets accumulate across transfers. Each transfer adds approximately `last_backend_seq` to the cumulative outgoing offset. The implementation uses `u32::wrapping_add`, so arithmetic overflow is handled — but the gap between the client's expected seq and the backend's actual seq grows with each transfer.

If any Source Engine sanity check rejects packets with sequence numbers that seem "too far ahead" of what's expected, the connection dies silently.

**Impact:** After many transfers (50+), potential netchannel desync.

**Mitigation:** Monitor cumulative offset size. Consider disconnecting and reconnecting clients after N transfers if instability is observed.

### 5. Reliable Message Loss During Transfer Window

> **Status: Partially mitigated** — Signon reset is sent 3× with 50ms spacing to tolerate UDP loss. The remaining edge case (in-flight reliable messages from old backend) requires a drain period that adds 100–200ms transfer latency for a scenario that rarely causes visible issues.

**Signon reset delivery:** The injected `net_SignonState(CONNECTED)` packet is sent as unreliable UDP. If it's lost, the client never sees the loading screen and keeps expecting entity snapshots from backend A — which are no longer coming. The connection appears frozen with no error message.

**In-flight reliable messages:** If backend A had reliable messages in-flight (string table updates, Lua net messages, file chunks) that hadn't been ACK'd when the relay was aborted, they're silently dropped. The client's reliable message state becomes inconsistent — it may be waiting for a retransmit that never comes.

**Impact:** Frozen client (if reset lost) or corrupted reliable state (if messages were in-flight).

**Mitigation:** Could implement retry logic for the signon reset (send it 2–3 times). For reliable messages, a brief drain period before aborting the old relay would help but adds transfer latency.

### 6. Netchannel Flow Control Mismatch

Source's netchannel tracks packet loss rate, choke percentage, and adjusts send rates accordingly. After transfer:
- Backend B's netchannel starts fresh (thinks loss = 0%, choke = 0%)
- The client's netchannel still has the old flow control state from backend A

The rate negotiation is asymmetric until it converges. During this window (a few seconds), backend B may send at too high a rate (causing packet loss) or too low a rate (causing stutter).

**Impact:** Brief period of elevated packet loss or visual stutter after transfer.

**Mitigation:** Self-correcting over 2–5 seconds as the netchannel's running averages update.

---

## Edge Cases That Matter

### 7. Split Packets Across Transfer Boundary

> **Status: Won't fix** — The signon reset forces `SIGNONSTATE_CONNECTED` which reinitializes the client's netchannel, clearing split reassembly buffers. The theoretical collision (new backend reusing the same split sequence ID) is extremely unlikely since the new backend starts from a different sequence space.

Source splits packets larger than ~1260 bytes using the `0xFFFFFFFE` header across multiple UDP datagrams. If a large packet from backend A was partially received (some fragments arrived, others didn't) when the relay was aborted, the client holds a partial split packet buffer.

The split reassembly layer will eventually time out or reset — but during that window, valid packets from backend B that happen to reuse the same split sequence ID may be incorrectly rejected or merged with stale data.

**Impact:** Rare. One corrupted packet after transfer, causing a brief visual glitch or dropped reliable message.

### 8. File Transfers Interrupted

If the client was mid-download of a file from backend A via the netchannel's subchannel file transfer system (not HTTP FastDL), the transfer breaks the download. Backend B has no knowledge of the partial transfer.

The client may:
- Hang waiting for remaining file chunks
- Crash if the download state is corrupted by the signon reset
- Fail to load required resources

**Impact:** Broken map load or missing models if not using FastDL.

**Mitigation:** Use `sv_downloadurl` (FastDL/HTTP) on all backends so file transfers happen via HTTP, not the netchannel. This is standard practice anyway.

### 9. Voice Chat State Corruption

Source's voice codec (CELT/Opus) maintains per-player codec state. After transfer, backend B assigns new internal player indices. The client's voice playback buffers reference old player indices from backend A.

**Impact:** Brief voice corruption, silence, or hearing the wrong player's voice for a few seconds until codec state resets.

### 10. Server Configuration Differences

If backends have different values for `sv_allowdownload`, `sv_allowupload`, `sv_cheats`, tick rate, or other negotiated settings, the client's cached configuration is stale after transfer. The engine assumes these don't change mid-session.

**Impact:** Subtle behavioral differences. Custom sprays may fail, rate limits may be wrong, tick timing may drift until the client's state converges.

---

## Architectural Concerns

### 11. Single Point of Failure

> **Status: Mitigated** — Graceful shutdown on SIGTERM/SIGINT implemented. Relay worker tasks wrapped in `catch_unwind` so a single panic cleans up the affected session without crashing the process. Protocol parsing hardened against malformed input.

The proxy is a single process. If it crashes or panics, **every** player connection across **all** backend servers dies instantly. Unlike SRCDS crashing (which only affects one server's players), a proxy crash is catastrophic — it takes down the entire cluster simultaneously.

**Mitigation options:**
- Run the proxy with a process supervisor (systemd, Docker restart policy)
- Implement graceful panic handling (`catch_unwind` on critical paths)
- Consider running redundant proxy instances behind a load balancer (complex — state is per-proxy)
- Extensive testing and fuzzing before production deployment

### 12. Added Latency

Every packet takes an extra userspace hop in each direction:

```
Without proxy:  client ─── kernel ─── srcds
With proxy:     client ─── kernel ─── proxy ─── kernel ─── srcds
```

On a same-host deployment, this adds ~0.1–0.5ms per direction (~0.2–1.0ms round-trip). For a game running at 66 tick (15ms per tick), this is a ~3–7% increase in effective latency. Players with already-marginal ping (80–100ms) may notice the difference.

Cross-host deployments add network hops on top of this.

**Mitigation:** Keep proxy and backends on the same physical host. Use `SO_REUSEPORT` and `io_uring` for minimum kernel overhead. The added latency is inherent to the proxy architecture.

### 13. Client IP Masking

> **Status: Planned** — Will be addressed with a server-side Lua plugin that receives real client IPs from the proxy. The gamemode is under our control.

All backends see `127.0.0.1:ephemeral` (or the proxy's IP) as every player's source address. This breaks:

| Feature | How it breaks |
|---------|--------------|
| IP bans | Backend can't ban by client IP |
| GeoIP | All players appear from localhost |
| Anti-cheat | IP-based detection fails |
| Server logs | All connections from same IP |
| Rate limiting | Per-IP limits don't work |
| RCON `status` | Shows proxy IP for all players |

**Mitigation:** Requires a server-side plugin that receives the real client IP from the proxy (via RCON command, custom net message, or shared memory) and overrides the engine's stored client IP. No standard Source Engine mechanism exists for this.

---

## Risk Matrix

| # | Risk | Probability | Severity | Workaround Available? |
|---|------|-------------|----------|-----------------------|
| 1 | Steam auth rejection | **High** | **Critical** | Partial (`-insecure`) |
| 2 | Prediction desync | **High** | Low | Self-correcting |
| 3 | Lua state conflict | **High** | Medium | Gamemode design |
| 4 | Seq overflow (multi-transfer) | Low | High | Monitoring |
| 5 | Reliable message loss | Medium | **High** | Retry logic (not impl.) |
| 6 | Flow control mismatch | Medium | Low | Self-correcting |
| 7 | Split packet corruption | Low | Low | Self-correcting |
| 8 | File transfer interrupted | Low | Medium | Use FastDL |
| 9 | Voice corruption | Medium | Low | Self-correcting |
| 10 | Config differences | Low | Low | Standardize configs |
| 11 | Single point of failure | Low (per event) | **Critical** | Supervisor + testing |
| 12 | Added latency | **Certain** | Low–Medium | Same-host deployment |
| 13 | Client IP masking | **Certain** | Medium | Server-side plugin |

**Highest priority for testing:** #1 (auth rejection) — this is a hard blocker that cannot be worked around cleanly. Must be tested against a real Steam-authenticated SRCDS before investing further in the transfer system.
