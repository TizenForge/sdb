# tizenforge-sdb

The crate `tizenforge-sdb` is a client of the SDB (Samsung Debug Bridge) transport of Samsung Tizen TVs. `Sdb` connects to the TV's `sdbd` daemon over TCP, does the CNXN handshake and carries many streams over one connection. A reader thread demultiplexes the packets for every stream. Clones of `Sdb` share the one connection, and the last clone closes it. The crate is not a Samsung product.

## Connections and streams

`Sdb::connect` connects to `127.0.0.1` port `26101`. On a host, use `Sdb::connect_to` with the address of the TV and a timeout. `connect_to_unlocked` skips the host lock for a caller that holds the lock or has exclusive access to the TV. The connect handshake retries a reset or closed socket for up to 5 s, which covers the idle release of a Vetro tunnel. `Sdb::close` closes the stream and the socket.

`Sdb::open_stream` opens a named service, such as `sync:` or `shell:0 <command>`, and gives an `SdbStream`. `SdbStream::write` splits the data into chunks that fit the negotiated payload size. `SdbStream::next_event` gives `Data`, `Closed` or a timeout.

`Sdb::shell` and `Sdb::shell_raw` run a command as the SDK user through the `appinstall` injection and capture its output over a loopback listener. `Sdb::execute_sdk` and `Sdb::execute_sdk_with_output` run a command through the `appinstall` service. `dotnet_gate_refused` tells if the TV refused .NET development.

`Sdb::sync_push`, `sync_stat`, `sync_list` and `sync_pull` use the `sync:` service of the TV. `SyncStat` and `SyncEntry` hold the metadata that `STAT` and `LIST` give. `sync_push` sends the payload in chunks, and `sync_pull` refuses a file over 256 MiB. An SDK command output is capped at 8 MiB, and one stream holds at most 64 MiB of unread data.

## Host lock

A TV accepts only one host connection at a time. `Sdb::connect` and `Sdb::connect_to` take a host lock for the life of the connection. The lock path is `TIZENFORGE_SDB_LOCK` if it is set, otherwise `TIZENFORGE_STATE_DIR/sdb.lock`. On the TV the path is `/opt/usr/home/owner/share/tizenforge/sdb.lock`. On a host it is `$XDG_CACHE_HOME/tv-sdb/lock`, `$HOME/.cache/tv-sdb/lock` or, when neither variable is set, `$TMPDIR/tv-sdb.lock`. `TIZENFORGE_STATE_DIR` selects `sdb.lock` in that folder. `host_lock_path` gives that path. `lock_host` takes the same lock without a timeout for a caller that serializes several connections itself, as `tizenforge` does. A shared lock file is widened to mode `0666` only when this process owns the file; existing parent directory permissions are not changed.

## License

Copyright (C) 2026 TizenForge contributors.

The crate is under the GNU General Public License v3.0 (GPL-3.0-only), see `LICENSE`.

The appinstall capture adapts the preflight capture of `vetro`, under the MIT License (see `LICENSE-vetro`).
