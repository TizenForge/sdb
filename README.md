# sdb

`sdb` has the SDB (Samsung Debug Bridge) client of TizenForge. The CLI uses it on a computer, and apps use it on the TV. The repository is not a Samsung product.

The crate [tizenforge-sdb](crates/tizenforge-sdb/README.md) connects to the `sdbd` daemon of the TV, opens services, copies files and runs commands. To use it, add this dependency:

```toml
tizenforge-sdb = { git = "https://github.com/TizenForge/sdb.git" }
```

## License

Copyright (C) 2026 TizenForge contributors.

The crate is under the GNU General Public License v3.0 (GPL-3.0-only), see [LICENSE](LICENSE). A part of it adapts code of `vetro` under the MIT License, see [LICENSE-vetro](crates/tizenforge-sdb/LICENSE-vetro).
