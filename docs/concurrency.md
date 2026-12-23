# Concurrency, reconnect and lock behavior

Unless a page gives a different unit and firmware, the SDB, TV session and [autostart](https://github.com/TizenForge/platform/blob/main/docs/autostart.md) measurements use a Samsung `GQ55S90CATXZG` (S90C, model code `23_PONTUSM_QD`) on Tizen `7.0.0` (`T-PTMCDEUC-REL-202408210126`), `sdbd` 3.0.48 and plugin 3.8.5, on 2026-12-15. Other models and firmwares differ, especially around the appinstall `.NET` gate and the Tizen 10 `vddebugmenu` path.

## Measurements

Measured with independent raw clients from one host (`.35` allowed, `.198` rejected unless configured).

| Behavior | Observation |
|---|---|
| Second host connection | Accepted at TCP then closed with no SDB frame. The first connection keeps working. Effectively one host transport slot; same-source clients are mutually exclusive. |
| Duplicate `CNXN` on a live connection | Device replies `CNXN`. Existing streams silently stop; new streams still work. |
| Many streams on one connection | 128 concurrent `shell:0 getduid` streams all succeeded (3.17 s total). 32 concurrent `vd_appinstall` streams completed (261 ms). Mixed `sync:` and shell worked. No drop or limit at 128. |
| Concurrent installs | Two `vd_appinstall` streams queue in the TV app manager (same or different package). The queued stream prints `Work is queuing. Don't stop the process.` / `Waiting for ready to work. Don't stop the process.`. Both finish in 2.2–6.3 s. |
| Restricted shell concurrency | Mixed whitelisted streams finished in ~80–115 ms (3/3). |
| Reconnect after close | Dispose window is real: retry needed in 3/10 idle trials and 1/5 open-stream trials. Success observed up to ~38 ms after close. A 40 ms pause after close plus connect retry covers it in practice. The connect handshake retries a reset or closed socket for up to 5 s, which covers the 3 s idle release of a Vetro tunnel. |
| sdbd logs | No journal records. `dlogutil` had no sdbd output and `/home/owner/share/sdbdlog` did not exist. |

## Design consequences

- One transport per TV per process, with streams multiplexed by local ID. Never open a second connection for concurrent work.
- Hold the host lock for the whole connection lifetime. Release only after socket shutdown, reader cleanup and the 40 ms dispose pause.
- Retry connect and `CNXN` on `ConnectionReset`, `BrokenPipe`, `UnexpectedEof` or `ConnectionAborted`. Never re-send `CNXN` on a live connection.
- Immediate close means "busy or wrong Host PC IP". Do not claim to distinguish them.
- The lock path is shared with `tizenforge` and TV apps: `TIZENFORGE_SDB_LOCK` (exact private path), `TIZENFORGE_STATE_DIR` (`<dir>/sdb.lock`), TV `/opt/usr/home/owner/share/tizenforge/sdb.lock` (shared `0666` in `0777`), workstation `$XDG_CACHE_HOME/tv-sdb/lock` or `$HOME/.cache/tv-sdb/lock`, and the fallback `temp_dir()/tv-sdb.lock`. Same-thread re-entry fails. Connection acquisition waits up to 120 s; `lock_host` waits without a timeout.
