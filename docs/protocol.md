# SDB wire and service behavior

Findings from probing Samsung TV `sdbd` on TCP port `26101`, plus the constraints they impose. The wire format and client API live in `tizenforge-sdb`. This page records what is not obvious from reading that code.

## Non-obvious protocol behavior

- The S90C replies to `CNXN` with protocol version `0x02000000`, a payload limit of `262044`, and a banner `"device::GQ55S90CATXZG::0\0"`. The client caps the usable payload at the smaller of its own advertised value and the device value.
- Stream IDs are side-local and swapped between directions. A device refusal can arrive either as `CLSE` to `OPEN` or as `OPEN` -> `OKAY` -> immediate `CLSE` with zero bytes. Neither is an error frame.
- A duplicate `CNXN` on a live connection gets a normal `CNXN` reply but silently kills all existing streams. New streams on the same socket still work. Never re-handshake an existing transport.
- `AUTH` is ADB key auth. TV clients do not use it and reject it from the device.
- `sync:` behaves like ADB sync. `STAT` returns a 16-byte record. `LIST` entries are 20-byte `DENT` headers plus a name and end with a 20-byte `DONE` dent. `RECV` streams `DATA` chunks and an 8-byte `DONE`. Push status replies are 8-byte `OKAY`/`FAIL` headers.
- On the S90C/Tizen 7, `STAT`, `LIST` and `SEND` work, but `RECV` returns `FAIL` with `You cannot pull files from this path.` for every tested path (`/tmp`, `/opt/var`, `/opt/usr/media`, `/home/owner/share`, `/etc/version`). `SEND` also creates the file with `S_IWOTH` set, whatever mode was requested (`0600` → `0602`, `0644` → `0646`).
- `tizenforge-sdb` implements push, pull, list and stat over `sync:`. `open_stream` exposes a named service stream for interactive protocols such as `shell:0 hyperuart_vddebugmenu`.

## Restricted `shell:` service

Retail TVs enforce a command whitelist in the sdbd plugin (`/usr/lib/libsdbd_plugin.so`). On the measured S90C/Tizen 7 build, allowed commands cover device and status queries (`getduid`, `getdate`, `uname`, `applist`, `vs_sdkversion`, ...), app management (`appinstall`, `vd_appinstall`, `appuninstall`, ...), and a few debug commands (`hyperuart_vddebugmenu`, `enableboost`, ...).

Observed rejection behavior:

- Unknown commands (`echo`, `id`, `ls`, `cat`, `ps`, `pwd`, `vconftool`, `pkgcmd`) return `OKAY` on `OPEN`, then an immediate zero-byte `CLSE`.
- Invalid syntax or shell metacharacters (`&&`, pipes, backticks, `$()`, extra arguments) are refused at `OPEN` with `CLSE`.
- `getduid; echo INJECTED` only produced `getduid` output. The added command did not run.
- `dlog:`, `log:` and `showlog:` are refused on this firmware. `appcmd:` is accepted. `tcp:<port>` is used for TV-side port forwarding.

Because of this, command execution does not go through `shell:`. It uses the appinstall route in [appinstall.md](appinstall.md).
