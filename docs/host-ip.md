# Host PC IP (`db/sdk/develop/ip`)

- `sdbd` requires an exact IPv4 match. There is no fallback. With `.35` configured, `.198` is dropped, and vice versa.
- On the S90C/Tizen 7, `vconftool set -f -t string db/sdk/develop/ip <ip>` affected new connections immediately without reboot. An already-open connection stayed alive. The value persists across reboot. Other models and firmwares are reported to require a restart.
- `vconftool set` without `-f` fails with `Key already exist. Use -f option to force update`. The sdbd plugin has a key-changed callback matching the live update.
- `vconftool set -s LABEL` does not tag the client. The script calls `buxton2ctl set-write-priv`, so it replaces the key write privilege with `LABEL`. The factory write privilege of `db/sdk/develop/ip` is `http://tizen.org/privilege/internal/default/public`. With another privilege, an app `vconf_set_str` call fails with errno 9. Restore the privilege with `buxton2ctl set-write-priv system db/sdk/develop/ip http://tizen.org/privilege/internal/default/public`.
- Busy or disposed connections and wrong-IP connections are indistinguishable on the wire. Both close with no SDB frame: FIN ~1–4 ms passive, RST ~4–5 ms on active `CNXN`.

The TV app override and crash recovery are in [loopback.md](loopback.md).
