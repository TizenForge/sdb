//! TV-local SDB loopback support.
//!
//! On a Samsung Tizen TV, `sdbd` accepts only the host address in the vconf key `db/sdk/develop/ip`.
//! [`LoopbackOverride`] sets this key to `127.0.0.1` and restores it at the end of the guard. [`LoopbackSdb`] owns the
//! override and an SDB connection in the required order: override, connect, close, restore.
//!
//! The module targets the TV. The vconf journal and its across-app lock have the TizenForge format and paths. Call
//! [`restore_overrides`] at app startup to recover a key after a crash or power loss.

mod error;
mod paths;
mod sdb;
mod vconf;
mod vconf_ffi;

pub use error::*;
pub use sdb::LoopbackSdb;
pub use vconf::restore_overrides;

/// Restores a stale vconf override, reports a failure to `log`, and connects to the TV's `sdbd`.
pub fn connect_restoring(log: &dyn Fn(&str)) -> Result<LoopbackSdb, String> {
    if let Err(error) = restore_overrides() {
        log(&format!("warning: cannot restore the vconf key: {error}"));
    }
    LoopbackSdb::connect().map_err(|error| format!("sdb loopback: {error}"))
}
