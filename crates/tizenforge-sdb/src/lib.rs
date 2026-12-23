//! Samsung SDB transport, multiplexed streams, host lock and appinstall capture.
//!
//! [`Sdb`] speaks to the TV's `sdbd` daemon over TCP. One connection carries many streams with host-local stream IDs;
//! the client keeps a reader thread that demultiplexes the packets for every stream. `Sdb` is cheap to clone, and
//! all clones share the one connection.
//!
//! On a Samsung TV, `sdbd` accepts only one host connection at a time. [`Sdb`] therefore takes a host lock for as
//! long as the connection is alive. The lock path is shared with `tizenforge` and the other TizenForge tools.

/// The shared state folder on the TV for TizenForge tools.
pub const TV_SHARED_DIR: &str = "/opt/usr/home/owner/share/tizenforge";

pub mod capture;
mod client;
mod codec;
mod connection;
mod error;
mod lock;
mod util;

pub use capture::dotnet_gate_refused;
pub use client::{DEFAULT_HOST, DEFAULT_PORT, Sdb, SdbStream, SdbStreamEvent, SyncEntry, SyncStat};
pub use error::*;
pub use lock::{HostLock, host_lock_path, lock_host};
