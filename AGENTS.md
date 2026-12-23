sdb is a workspace with the crate `tizenforge-sdb`. [README.md](README.md) describes the repository, and [the README of the crate](crates/tizenforge-sdb/README.md) describes the API.

The crate must build for a computer and for the TV. It must not depend on another TizenForge repository, because loader, root, system and the CLI use it.

Each `unsafe` block has a `// SAFETY:` comment. Run `nix flake check` before a commit.
