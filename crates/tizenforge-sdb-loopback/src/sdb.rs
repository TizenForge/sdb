use crate::vconf::LoopbackOverride;
use crate::{Error, Result};
use std::time::Duration;
use tizenforge_sdb::Sdb;

/// The default time that [`LoopbackSdb::connect`] keeps the vconf override open.
pub const DEFAULT_WATCHDOG: Duration = Duration::from_secs(120);

/// An SDB loopback connection and its vconf override as one owned object.
///
/// Creation sets the override first and then connects to `127.0.0.1:26101`. Drop closes the connection first and
/// restores the vconf key afterwards. [`LoopbackSdb::close`] does the same steps and gives the errors to the caller.
pub struct LoopbackSdb {
    // Fields drop in declaration order, so the SDB connection closes before the vconf key is restored.
    sdb: Sdb,
    guard: LoopbackOverride,
}

impl LoopbackSdb {
    /// Opens the loopback override with [`DEFAULT_WATCHDOG`] and connects to the TV's `sdbd`.
    pub fn connect() -> Result<LoopbackSdb> {
        LoopbackSdb::connect_with_watchdog(DEFAULT_WATCHDOG)
    }

    /// Opens the loopback override with `watchdog` and connects to the TV's `sdbd`.
    pub fn connect_with_watchdog(watchdog: Duration) -> Result<LoopbackSdb> {
        let guard = LoopbackOverride::acquire(watchdog)?;
        let sdb = Sdb::connect()?;
        Ok(LoopbackSdb { sdb, guard })
    }

    /// Gives the SDB client for shell, sync and appinstall operations.
    pub fn sdb(&self) -> &Sdb {
        &self.sdb
    }

    /// Closes the SDB connection and then restores the vconf override.
    pub fn close(self) -> Result<()> {
        let LoopbackSdb { sdb, guard } = self;
        let close = sdb.close().map_err(Error::from);
        let restore = guard.restore();
        close.and(restore)
    }
}
