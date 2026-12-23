# Appinstall commands and capture

The sdbd plugin accepts a `shell:0 appinstall tpk ...` package name containing a command substitution:

```text
shell:0 appinstall tpk new2.tpk`printf${IFS}%s${IFS}<base64>|base64${IFS}-d|bash`.tpk
```

The decoded script runs as the `sdk` user and can execute twice if not guarded. All tools use a one-shot `mkdir` gate. The command has a TV-specific length limit (`samsung-tv-root` treats 510 bytes as safe), so longer commands are staged as a script in `/home/owner/share/tmp/sdk_tools` and sourced with a short command.

On the S90C/Tizen 7, sdbd answers `OPEN` for the `appinstall` service with an immediate `CLSE` and no `OKAY`, yet the command still runs. A file write verified this. `tizenforge` and Vetro treat `CLSE` as the end of a submitted appinstall. The generic `open_stream` treats a pre-`OKAY` close as a refusal, so `execute_sdk_with_output` uses a tolerant open that accepts a device `CLSE`. The output channel is the callback below, not the stream.

The appinstall stream is not a reliable stdout or exit-code channel. Output is captured through a loopback TCP callback with a random token, a marker, and a `/dev/tcp` redirection. On the TV the callback is `127.0.0.1`; from a workstation it is the local IP routed to the TV. Marker strings differ per tool (`__TIZENFORGE_EXIT:<code>`, `VETRO_EXIT:<code>`, `[exit:<code>]`).

Some models refuse `.NET development` through appinstall with `.NET Development is not supp...` or `this model is not supported for .net dev`. Tools detect it to fail fast instead of waiting for the callback.
