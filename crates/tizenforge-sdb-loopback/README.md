# tizenforge-sdb-loopback

TV-local SDB loopback override for TizenForge tools. The crate sets the vconf
key `db/sdk/develop/ip` to `127.0.0.1` while an SDB connection is open, and
restores it after the connection closes. It keeps a journal and a watchdog for
crash recovery.
