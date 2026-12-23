use crate::error::{Result, io_error, lock_error};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

const LOCK_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const STATE_ENV: &str = "TIZENFORGE_STATE_DIR";
const LOCK_ENV: &str = "TIZENFORGE_SDB_LOCK";

type ProcessMap = Mutex<HashMap<PathBuf, ThreadId>>;

struct ProcessState {
    owners: ProcessMap,
    released: Condvar,
}

fn process_state() -> &'static ProcessState {
    static STATE: OnceLock<ProcessState> = OnceLock::new();
    STATE.get_or_init(|| ProcessState { owners: Mutex::new(HashMap::new()), released: Condvar::new() })
}

pub(crate) struct LockLocation {
    path: PathBuf,
    shared: bool,
}

fn is_tv() -> bool {
    Path::new("/etc/tizen-release").exists()
}

fn resolve_lock_location(env: impl Fn(&str) -> Option<OsString>, tv: bool) -> LockLocation {
    let env = |name: &str| env(name).filter(|value| !value.is_empty());
    if let Some(path) = env(LOCK_ENV) {
        return LockLocation { path: PathBuf::from(path), shared: false };
    }
    if let Some(directory) = env(STATE_ENV) {
        return LockLocation { path: PathBuf::from(directory).join("sdb.lock"), shared: true };
    }
    if tv {
        return LockLocation { path: PathBuf::from(crate::TV_SHARED_DIR).join("sdb.lock"), shared: true };
    }
    // The workstation path matches tizenforge, so both tools share one lock.
    if let Some(xdg) = env("XDG_CACHE_HOME") {
        return LockLocation { path: PathBuf::from(xdg).join("tv-sdb").join("lock"), shared: false };
    }
    if let Some(home) = env("HOME") {
        return LockLocation { path: PathBuf::from(home).join(".cache").join("tv-sdb").join("lock"), shared: false };
    }
    LockLocation { path: std::env::temp_dir().join("tv-sdb.lock"), shared: true }
}

fn lock_location() -> LockLocation {
    resolve_lock_location(|name| std::env::var_os(name), is_tv())
}

/// The path of the host lock that serializes access to the TV.
pub fn host_lock_path() -> PathBuf {
    lock_location().path
}

/// A host lock guard for a caller that holds one connection or serializes several connections itself.
pub struct HostLock {
    _lock: SdbLock,
}

/// Takes the host lock without a timeout. `on_wait` runs once when another process holds the lock.
pub fn lock_host(mut on_wait: impl FnMut(&Path)) -> Result<HostLock> {
    let location = lock_location();
    let lock = SdbLock::acquire_with(&location.path, location.shared, None, &mut on_wait)?;
    Ok(HostLock { _lock: lock })
}

/// The lock that serializes access to the single-host sdbd daemon of the TV.
pub(crate) struct SdbLock {
    _file: File,
    path: PathBuf,
}

impl SdbLock {
    pub(crate) fn acquire() -> Result<SdbLock> {
        let location = lock_location();
        SdbLock::acquire_at(&location.path, location.shared, LOCK_TIMEOUT)
    }

    pub(crate) fn acquire_at(path: &Path, shared: bool, timeout: Duration) -> Result<SdbLock> {
        let mut reported = false;
        SdbLock::acquire_with(path, shared, Some(timeout), &mut |path| {
            if !reported {
                eprintln!("sdb: waiting for the SDB lock at {}", path.display());
                reported = true;
            }
        })
    }

    fn acquire_with(path: &Path, shared: bool, timeout: Option<Duration>, on_wait: &mut dyn FnMut(&Path)) -> Result<SdbLock> {
        create_parent(path, shared)?;
        let mode = if shared { 0o666 } else { 0o600 };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        // A shared lock file must be writable by every TV user. Only widen a file that this call created or already owns.
        if shared {
            let metadata = file.metadata()?;
            // SAFETY: geteuid has no preconditions.
            if metadata.permissions().mode() & 0o777 != 0o666 && unsafe { libc::geteuid() } == metadata.uid() {
                let _ = file.set_permissions(fs::Permissions::from_mode(0o666));
            }
        }

        let state = process_state();
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let current = thread::current().id();
        let mut reported = false;
        let mut owners = state.owners.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            match owners.get(path).copied() {
                Some(owner) if owner == current => {
                    return Err(lock_error(format!("sdb: the lock at {} is already held by this thread", path.display())));
                }
                Some(_) => {
                    if let Some(deadline) = deadline {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            return Err(timeout_error(path));
                        }
                        let (guard, wait) = state
                            .released
                            .wait_timeout_while(owners, remaining, |owners| owners.contains_key(path))
                            .unwrap_or_else(|error| error.into_inner());
                        owners = guard;
                        if wait.timed_out() && owners.contains_key(path) {
                            return Err(timeout_error(path));
                        }
                    } else {
                        if !reported {
                            on_wait(path);
                            reported = true;
                        }
                        let (guard, _) = state.released.wait_timeout(owners, POLL_INTERVAL).unwrap_or_else(|error| error.into_inner());
                        owners = guard;
                    }
                }
                None => {
                    owners.insert(path.to_path_buf(), current);
                    break;
                }
            }
        }
        drop(owners);

        let result = loop {
            // SAFETY: flock takes no pointers, and the file is open during the call.
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                break Ok(());
            }
            let error = std::io::Error::last_os_error();
            match error.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock => {
                    if !reported {
                        on_wait(path);
                        reported = true;
                    }
                    match deadline {
                        Some(deadline) => {
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            if remaining.is_zero() {
                                break Err(timeout_error(path));
                            }
                            thread::sleep(remaining.min(POLL_INTERVAL));
                        }
                        None => thread::sleep(POLL_INTERVAL),
                    }
                }
                _ => break Err(io_error(error)),
            }
        };
        match result {
            Ok(()) => Ok(SdbLock { _file: file, path: path.to_path_buf() }),
            Err(error) => {
                release_process_entry(path);
                Err(error)
            }
        }
    }
}

fn timeout_error(path: &Path) -> crate::Error {
    lock_error(format!("sdb: timed out waiting for the lock at {}", path.display()))
}

impl Drop for SdbLock {
    fn drop(&mut self) {
        // SAFETY: flock takes no pointers, and the file is open during the call.
        let _ = unsafe { libc::flock(self._file.as_raw_fd(), libc::LOCK_UN) };
        release_process_entry(&self.path);
    }
}

fn release_process_entry(path: &Path) {
    let state = process_state();
    let mut owners = state.owners.lock().unwrap_or_else(|error| error.into_inner());
    owners.remove(path);
    state.released.notify_all();
}

fn create_parent(path: &Path, shared: bool) -> Result<()> {
    let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) else {
        return Ok(());
    };
    let mode = if shared { 0o777 } else { 0o700 };
    create_directory(parent, mode)
}

fn create_directory(path: &Path, mode: u32) -> Result<()> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => {
            return Err(io_error(std::io::Error::new(ErrorKind::AlreadyExists, format!("{} is not a directory", path.display()))));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error)),
    }
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        create_directory(parent, mode)?;
    }
    match fs::DirBuilder::new().mode(mode).create(path) {
        Ok(()) => {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let metadata = fs::metadata(path).map_err(io_error)?;
            if metadata.is_dir() {
                Ok(())
            } else {
                Err(io_error(std::io::Error::new(ErrorKind::AlreadyExists, format!("{} is not a directory", path.display()))))
            }
        }
        Err(error) => Err(io_error(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn test_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tizenforge-lock-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("lock")
    }

    #[test]
    fn the_lock_path_prefers_the_shared_tv_folder() {
        let tv = resolve_lock_location(|name| (name == "HOME").then(|| OsString::from("/home/owner")), true);
        assert_eq!(tv.path, PathBuf::from("/opt/usr/home/owner/share/tizenforge/sdb.lock"));
        let host = resolve_lock_location(|name| (name == "HOME").then(|| OsString::from("/home/user")), false);
        assert_eq!(host.path, PathBuf::from("/home/user/.cache/tv-sdb/lock"));
        let override_path = resolve_lock_location(|name| (name == LOCK_ENV).then(|| OsString::from("/tmp/lock")), true);
        assert_eq!(override_path.path, PathBuf::from("/tmp/lock"));
        let state = resolve_lock_location(|name| (name == STATE_ENV).then(|| OsString::from("/tmp/state")), true);
        assert_eq!(state.path, PathBuf::from("/tmp/state/sdb.lock"));
    }

    #[test]
    fn the_same_thread_cannot_hold_the_lock_twice() {
        let path = test_path("reentrant");
        let lock = SdbLock::acquire_at(&path, false, Duration::from_secs(1)).unwrap();
        let error = SdbLock::acquire_at(&path, false, Duration::from_secs(1)).err().unwrap();
        assert!(error.to_string().contains("already held by this thread"), "{error}");
        drop(lock);
        let again = SdbLock::acquire_at(&path, false, Duration::from_secs(1)).unwrap();
        drop(again);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn another_thread_waits_for_the_lock_and_can_release_it() {
        let path = test_path("thread");
        let held = SdbLock::acquire_at(&path, false, Duration::from_secs(1)).unwrap();
        let wait_path = path.clone();
        let waiter = thread::spawn(move || SdbLock::acquire_at(&wait_path, false, Duration::from_secs(60)));
        thread::sleep(Duration::from_millis(50));
        drop(held);
        let lock = waiter.join().unwrap().unwrap();
        drop(lock);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn the_host_lock_reports_a_foreign_holder_once() {
        let path = test_path("host");
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(b"x").unwrap();
        // SAFETY: flock takes no pointers, and the file is open during the call.
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        let wait_path = path.clone();
        let (reported, report) = std::sync::mpsc::channel();
        let waiter = thread::spawn(move || {
            let mut reports = 0;
            SdbLock::acquire_with(&wait_path, false, None, &mut |_| {
                reports += 1;
                let _ = reported.send(());
            })
            .map(|lock| (lock, reports))
        });
        report.recv_timeout(Duration::from_secs(60)).unwrap();
        // SAFETY: flock takes no pointers, and the file is open during the call.
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) }, 0);
        let (lock, reports) = waiter.join().unwrap().unwrap();
        assert_eq!(reports, 1);
        drop(lock);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn existing_parent_permissions_are_not_changed() {
        let root = std::env::temp_dir().join(format!("tizenforge-lock-parents-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let existing = root.join("existing");
        fs::create_dir_all(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o711)).unwrap();
        for shared in [false, true] {
            let path = existing.join("lock");
            let lock = SdbLock::acquire_at(&path, shared, Duration::from_secs(1)).unwrap();
            let mode = fs::metadata(&existing).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o711, "shared={shared}");
            drop(lock);
        }
        let nested = root.join("new").join("parent").join("child");
        let path = nested.join("lock");
        let lock = SdbLock::acquire_at(&path, false, Duration::from_secs(1)).unwrap();
        let mode = fs::metadata(&nested).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700);
        drop(lock);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_wait_times_out_when_another_process_holds_the_foreign_lock() {
        let path = test_path("foreign");
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(b"x").unwrap();
        // SAFETY: flock takes no pointers, and the file is open during the call.
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        let error = SdbLock::acquire_at(&path, false, Duration::from_millis(150)).err().unwrap();
        assert!(error.to_string().contains("timed out waiting for the lock"), "{error}");
        // SAFETY: flock takes no pointers, and the file is open during the call.
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) }, 0);
        let lock = SdbLock::acquire_at(&path, false, Duration::from_secs(1)).unwrap();
        drop(lock);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
