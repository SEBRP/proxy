# sv-proxy — TODO

60 tests (36 unit + 24 integration), zero warnings.

---

## Open

- fix log scrolling, it just doesnt work
- add metric for connection time of clients, show for currently connected & mean over last day or so in grafana
- remove the simple Total Session Count, it doesnt add any value (shown in tui top & perhaps metrics?)
- make proxy also send the sv_location so the flag is shown in the server list aswell as the sv_loadingurl (https://www.porn-hub.at/sleekloadl/) so the client sees it

---

## Later

- if proxy is full / capped at max_players, send rejection with message and info to try another proxy entry if we have multiple
