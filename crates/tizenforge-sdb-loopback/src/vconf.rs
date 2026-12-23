use crate::error::vconf_error;
use crate::paths;
use crate::vconf_ffi::{self, Returned, vconf};
use crate::{Error, Result};
use std::ffi::{CStr, CString, c_int};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// The vconf key that gates the single IP address that sdbd accepts.
pub const DEVELOP_IP: &str = "db/sdk/develop/ip";
/// The loopback address. sdbd accepts a connection from this app's own process when the key holds it.
const LOOPBACK: &str = "127.0.0.1";
const TEMPORARY: &str = ".tmp";
const LOCK_PREFIX: &str = ".lock-";
/// At the start of the TV, several packages open a root session at the same time. One session takes 1 to 4 s.
const LOCK_TIMEOUT: Duration = Duration::from_secs(20);
const LOCK_POLL: Duration = Duration::from_millis(50);
const KEY_NOT_FOUND: i64 = -(libc::ENOENT as i64);

#[derive(Debug, Clone, PartialEq)]
enum VconfValue {
    Bool(bool),
    Int(i32),
    Double(f64),
    String(String),
}

#[derive(Clone, Copy)]
enum VconfKind {
    Bool,
    Int,
    Double,
    String,
}

impl VconfValue {
    fn kind(&self) -> VconfKind {
        match self {
            VconfValue::Bool(_) => VconfKind::Bool,
            VconfValue::Int(_) => VconfKind::Int,
            VconfValue::Double(_) => VconfKind::Double,
            VconfValue::String(_) => VconfKind::String,
        }
    }
}

fn clear_errno() {
    // SAFETY: __errno_location returns a valid pointer to the thread errno.
    unsafe { *libc::__errno_location() = 0 };
}

fn check(function: &'static str, result: c_int) -> Result<()> {
    if result == 0 {
        return Ok(());
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(errno) if errno > 0 => Err(Error::Failed { call: function, code: -i64::from(errno) }),
        _ => Err(vconf_error(format!("{function} failed with {result} and gave no errno"))),
    }
}

fn run(call: impl FnOnce() -> std::result::Result<Returned<c_int>, vconf_ffi::Error>) -> Result<()> {
    clear_errno();
    let returned = call()?;
    check(returned.function, returned.value)
}

fn absent_as_none<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Error::Failed { code, .. }) if code == KEY_NOT_FOUND => Ok(None),
        Err(error) => Err(error),
    }
}

fn cstring(text: &str) -> Result<CString> {
    Ok(CString::new(text)?)
}

fn read_value(key: &str, kind: VconfKind) -> Result<Option<VconfValue>> {
    let key = cstring(key)?;
    let key = key.as_ptr();
    absent_as_none(match kind {
        VconfKind::Bool => {
            let mut value: c_int = 0;
            // SAFETY: key is a valid C string and value is a valid output pointer.
            run(|| unsafe { vconf::vconf_get_bool(key, &mut value) }).map(|()| VconfValue::Bool(value != 0))
        }
        VconfKind::Int => {
            let mut value: c_int = 0;
            // SAFETY: key is a valid C string and value is a valid output pointer.
            run(|| unsafe { vconf::vconf_get_int(key, &mut value) }).map(|()| VconfValue::Int(value))
        }
        VconfKind::Double => {
            let mut value = 0.0;
            // SAFETY: key is a valid C string and value is a valid output pointer.
            run(|| unsafe { vconf::vconf_get_dbl(key, &mut value) }).map(|()| VconfValue::Double(value))
        }
        VconfKind::String => {
            clear_errno();
            // SAFETY: key is a valid C string.
            let returned = unsafe { vconf::vconf_get_str(key) }?;
            let text = returned.value;
            if text.is_null() {
                check(returned.function, -1).map(|()| VconfValue::String(String::new()))
            } else {
                // SAFETY: the non-null pointer is a valid string that is freed below.
                let value = unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned();
                // SAFETY: the pointer comes from vconf_get_str and is not used after this call.
                unsafe { libc::free(text.cast()) };
                Ok(VconfValue::String(value))
            }
        }
    })
}

fn write_value(key: &str, value: &VconfValue) -> Result<()> {
    let key = cstring(key)?;
    let key = key.as_ptr();
    match value {
        // SAFETY: key is a valid C string.
        VconfValue::Bool(value) => run(|| unsafe { vconf::vconf_set_bool(key, (*value).into()) }),
        // SAFETY: key is a valid C string.
        VconfValue::Int(value) => run(|| unsafe { vconf::vconf_set_int(key, *value) }),
        // SAFETY: key is a valid C string.
        VconfValue::Double(value) => run(|| unsafe { vconf::vconf_set_dbl(key, *value) }),
        VconfValue::String(value) => {
            let value = cstring(value)?;
            // SAFETY: key and value are valid C strings for this call.
            run(|| unsafe { vconf::vconf_set_str(key, value.as_ptr()) })
        }
    }
}

fn sync_key(key: &str) -> Result<()> {
    let key = cstring(key)?;
    // SAFETY: key is a valid C string.
    run(|| unsafe { vconf::vconf_sync_key(key.as_ptr()) })
}

fn read_string(key: &str) -> Result<String> {
    match read_value(key, VconfKind::String)? {
        Some(VconfValue::String(value)) => Ok(value),
        _ => Err(vconf_error(format!("the vconf key {key} does not exist or is not a string"))),
    }
}

/// The `db/sdk/develop/ip` loopback override as an owned guard.
///
/// Acquisition sets `db/sdk/develop/ip` to `127.0.0.1`, so `sdbd` accepts a connection from the TV app process itself.
/// A drop or [`LoopbackOverride::restore`] gives the original value back. A watchdog thread restores the key when the
/// guard stays alive for longer than its window. A kill or power loss skips both, so the app must call
/// [`restore_overrides`] at startup.
///
/// Only one override of the key can exist at a time, so a second acquisition waits for the first one, and gives an error
/// after 20 seconds.
pub struct LoopbackOverride {
    inner: Option<Override>,
    watchdog: Option<Watchdog>,
}

impl LoopbackOverride {
    /// Acquires the loopback override with the watchdog window `watchdog`.
    pub fn acquire(watchdog: Duration) -> Result<LoopbackOverride> {
        let folder = paths::ensure_vconf_journal_dir()?;
        let lock = KeyLock::acquire(&folder, DEVELOP_IP, LOCK_TIMEOUT)?;
        recover_key(&folder, DEVELOP_IP)?;
        let original = read_string(DEVELOP_IP)?;
        let body = Override::acquire(DEVELOP_IP, VconfValue::String(LOOPBACK.into()), VconfValue::String(original.clone()), lock)?;
        let watchdog = Watchdog::spawn(original, watchdog);
        Ok(LoopbackOverride { inner: Some(body), watchdog: Some(watchdog) })
    }

    /// Restores the original value and gives the restore error to the caller.
    pub fn restore(mut self) -> Result<()> {
        self.stop_watchdog();
        match self.inner.take() {
            Some(inner) => inner.restore(),
            None => Ok(()),
        }
    }

    fn stop_watchdog(&mut self) {
        if let Some(watchdog) = self.watchdog.take() {
            watchdog.stop();
        }
    }
}

impl Drop for LoopbackOverride {
    fn drop(&mut self) {
        self.stop_watchdog();
        if let Some(inner) = self.inner.take()
            && let Err(error) = inner.restore()
        {
            eprintln!("vconf {DEVELOP_IP}: the restore failed, the next restore_overrides tries again: {error}");
        }
    }
}

struct Watchdog {
    done: mpsc::Sender<()>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Watchdog {
    fn spawn(original: String, watchdog: Duration) -> Watchdog {
        let (done, wait) = mpsc::channel::<()>();
        let handle = spawn_watchdog(original, watchdog, wait);
        Watchdog { done, handle: Some(handle) }
    }

    fn stop(mut self) {
        let _ = self.done.send(());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_watchdog(original: String, watchdog: Duration, wait: mpsc::Receiver<()>) -> thread::JoinHandle<()> {
    let value = VconfValue::String(LOOPBACK.into());
    let original = VconfValue::String(original);
    thread::spawn(move || match wait.recv_timeout(watchdog) {
        Ok(()) | Err(RecvTimeoutError::Disconnected) => {}
        Err(RecvTimeoutError::Timeout) => {
            if let Err(error) = restore_value(DEVELOP_IP, &value, &original) {
                eprintln!("vconf {DEVELOP_IP}: the watchdog restore failed: {error}");
            }
        }
    })
}

// Restores the key while it still holds our override value. The caller holds the key lock for the whole override, so
// no other TizenForge override runs at the same time. The real host address must come back even when another process
// holds a loopback connection to sdbd, because a left-over 127.0.0.1 locks the PC out after a restart of the TV.
fn restore_decision(current: Option<&VconfValue>, value: &VconfValue, original: &VconfValue) -> bool {
    current == Some(value) && value != original
}

fn restore_value(key: &str, value: &VconfValue, original: &VconfValue) -> Result<()> {
    let current = read_value(key, value.kind())?;
    if !restore_decision(current.as_ref(), value, original) {
        if current.as_ref() != Some(value)
            && let Some(current) = current
        {
            eprintln!("vconf {key}: it has {current:?} and not the override, so it keeps that value");
        }
        return Ok(());
    }
    write_value(key, original)?;
    sync_key(key)
}

fn managed_key(key: &str) -> bool {
    key == DEVELOP_IP
}

/// Restores the vconf overrides that a previous run did not restore, for example after a crash.
/// Call it at the start of the app, before the first loopback connection. Gives the restored keys.
pub fn restore_overrides() -> Result<Vec<String>> {
    let folder = paths::ensure_vconf_journal_dir()?;
    let entries = match fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(crate::io_error(error)),
    };
    let mut keys = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()).map(str::to_string) else {
            continue;
        };
        if name.starts_with(LOCK_PREFIX) {
            continue;
        }
        let file_type = entry.file_type()?;
        if let Some(base) = name.strip_suffix(TEMPORARY) {
            let Some(key) = key_of(base) else {
                continue;
            };
            if !managed_key(&key) {
                continue;
            }
            let Some(_lock) = KeyLock::try_acquire(&folder, &key)? else {
                continue;
            };
            if file_type.is_dir() {
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(crate::io_error(error)),
            }
            continue;
        }
        let Some(key) = key_of(&name) else {
            continue;
        };
        if !managed_key(&key) || !file_type.is_file() {
            continue;
        }
        let Some(_lock) = KeyLock::try_acquire(&folder, &key)? else {
            continue;
        };
        let entry = match read_entry(path, key.clone()) {
            Ok(entry) => entry,
            Err(Error::Io(error)) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                eprintln!("vconf {key}: the journal entry is not usable: {error}");
                continue;
            }
        };
        // One key that cannot restore must not stop the recovery of the others. The journal file stays, so the next run
        // tries again.
        if let Err(error) = entry.restore() {
            eprintln!("vconf {key}: the recovery failed, the next restore_overrides tries again: {error}");
            continue;
        }
        keys.push(key);
    }
    Ok(keys)
}

fn recover_key(folder: &Path, key: &str) -> Result<()> {
    let path = folder.join(file_name(key));
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(TEMPORARY);
    let temporary = PathBuf::from(temporary);
    match fs::remove_file(&temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(crate::io_error(error)),
    }
    if fs::symlink_metadata(&path).is_ok() {
        let entry = read_entry(path, key.to_string())?;
        entry.restore()?;
    }
    Ok(())
}

/// An exclusive lock on one vconf key, shared across threads and TV apps.
struct KeyLock {
    _file: File,
}

impl KeyLock {
    fn try_acquire(folder: &Path, key: &str) -> Result<Option<KeyLock>> {
        let path = folder.join(format!("{LOCK_PREFIX}{}", file_name(key)));
        let flags = libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let file = match OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o666).custom_flags(flags).open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::PermissionDenied => OpenOptions::new().read(true).custom_flags(flags).open(&path)?,
            Err(error) => return Err(error.into()),
        };
        // A key lock must be shared between TV apps and threads. Only widen a file that this process owns.
        if let Ok(metadata) = file.metadata()
            // SAFETY: geteuid has no preconditions.
            && unsafe { libc::geteuid() } == metadata.uid()
        {
            let _ = file.set_permissions(fs::Permissions::from_mode(0o666));
        }
        loop {
            // SAFETY: file is an open file descriptor.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Some(KeyLock { _file: file }));
            }
            let error = std::io::Error::last_os_error();
            match error.kind() {
                ErrorKind::Interrupted => continue,
                ErrorKind::WouldBlock => return Ok(None),
                _ => return Err(error.into()),
            }
        }
    }

    fn acquire(folder: &Path, key: &str, timeout: Duration) -> Result<KeyLock> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(lock) = KeyLock::try_acquire(folder, key)? {
                return Ok(lock);
            }
            if Instant::now() >= deadline {
                return Err(vconf_error(format!("the vconf key {key} already has an override")));
            }
            thread::sleep(LOCK_POLL);
        }
    }
}

fn read_entry(path: PathBuf, key: String) -> Result<Override> {
    let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(&path)?;
    let mut content = Vec::new();
    file.read_to_end(&mut content)?;
    let values = decode(&content).ok_or_else(|| vconf_error(format!("{} is damaged", path.display())))?;
    let [value, original] = <[VconfValue; 2]>::try_from(values).map_err(|_| vconf_error(format!("{} is damaged", path.display())))?;
    Ok(Override { path, key, value, original, restored: false, _lock: None })
}

struct Override {
    path: PathBuf,
    key: String,
    value: VconfValue,
    original: VconfValue,
    restored: bool,
    _lock: Option<KeyLock>,
}

impl Override {
    fn acquire(key: &str, value: VconfValue, original: VconfValue, lock: KeyLock) -> Result<Override> {
        let folder = paths::ensure_vconf_journal_dir()?;
        let path = folder.join(file_name(key));
        if fs::symlink_metadata(&path).is_ok() {
            return Err(vconf_error(format!("the vconf key {key} already has an override")));
        }
        write_durably(&path, &encode(&[&value, &original]))?;
        if let Err(error) = write_value(key, &value) {
            remove_durably(&path)?;
            return Err(error);
        }
        Ok(Override { path, key: key.into(), value, original, restored: false, _lock: Some(lock) })
    }

    fn restore_inner(&self) -> Result<()> {
        restore_value(&self.key, &self.value, &self.original)?;
        remove_durably(&self.path)
    }

    fn restore(mut self) -> Result<()> {
        self.restored = true;
        self.restore_inner()
    }
}

impl Drop for Override {
    fn drop(&mut self) {
        if self.restored {
            return;
        }
        if let Err(error) = self.restore_inner() {
            eprintln!("vconf {}: the restore failed, the next restore_overrides tries again: {error}", self.key);
        }
    }
}

fn file_name(key: &str) -> String {
    key.bytes().map(|byte| format!("{byte:02x}")).collect()
}

fn key_of(name: &str) -> Option<String> {
    if !name.len().is_multiple_of(2) {
        return None;
    }
    let bytes =
        (0..name.len()).step_by(2).map(|index| u8::from_str_radix(name.get(index..index + 2)?, 16).ok()).collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

fn sync_folder(path: &Path) -> Result<()> {
    File::open(path.parent().unwrap_or(Path::new(".")))?.sync_all()?;
    Ok(())
}

fn write_durably(path: &Path, content: &[u8]) -> Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(TEMPORARY);
    let temporary = PathBuf::from(temporary);
    let mut file =
        OpenOptions::new().write(true).create_new(true).mode(0o644).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(&temporary)?;
    let result = (|| -> Result<()> {
        file.write_all(content)?;
        file.sync_all()?;
        file.set_permissions(fs::Permissions::from_mode(0o644))?;
        drop(file);
        fs::rename(&temporary, path)?;
        sync_folder(path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn remove_durably(path: &Path) -> Result<()> {
    fs::remove_file(path)?;
    sync_folder(path)
}

// Each value is a line with its type and its value. A string has its length in bytes and its bytes on the next line.
// This is the journal format of tizenforge's Vconf::set_for_scope.
fn encode(values: &[&VconfValue]) -> Vec<u8> {
    let mut out = Vec::new();
    for value in values {
        match value {
            VconfValue::Bool(value) => out.extend(format!("b {}\n", u8::from(*value)).bytes()),
            VconfValue::Int(value) => out.extend(format!("i {value}\n").bytes()),
            VconfValue::Double(value) => out.extend(format!("d {:016x}\n", value.to_bits()).bytes()),
            VconfValue::String(value) => {
                out.extend(format!("s {}\n", value.len()).bytes());
                out.extend(value.bytes());
                out.push(b'\n');
            }
        }
    }
    out
}

fn decode(mut input: &[u8]) -> Option<Vec<VconfValue>> {
    let mut values = Vec::new();
    while !input.is_empty() {
        let end = input.iter().position(|&byte| byte == b'\n')?;
        let line = std::str::from_utf8(&input[..end]).ok()?;
        input = &input[end + 1..];
        let (kind, text) = line.split_once(' ')?;
        let value = match kind {
            "b" => VconfValue::Bool(text.parse::<u8>().ok()? != 0),
            "i" => VconfValue::Int(text.parse().ok()?),
            "d" => VconfValue::Double(f64::from_bits(u64::from_str_radix(text, 16).ok()?)),
            "s" => {
                let length: usize = text.parse().ok()?;
                let bytes = input.get(..length)?;
                if input.get(length) != Some(&b'\n') {
                    return None;
                }
                input = &input[length + 1..];
                VconfValue::String(String::from_utf8(bytes.to_vec()).ok()?)
            }
            _ => return None,
        };
        values.push(value);
    }
    Some(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_round_trip() {
        let values = [
            VconfValue::Bool(true),
            VconfValue::Int(-7),
            VconfValue::Double(0.1),
            VconfValue::String("two\nlines ü".into()),
            VconfValue::String(String::new()),
        ];
        let refs = values.iter().collect::<Vec<_>>();
        let encoded = encode(&refs);
        assert_eq!(decode(&encoded).unwrap(), values);
        assert_eq!(decode(&encoded[..encoded.len() - 1]), None);
        assert_eq!(decode(b"x 1\n"), None);
    }

    #[test]
    fn the_sdk_journal_format_is_understood() {
        let input = b"s 9\n127.0.0.1\ns 9\n192.168.1\n";
        let values = decode(input).unwrap();
        assert_eq!(values, [VconfValue::String("127.0.0.1".into()), VconfValue::String("192.168.1".into())]);
        assert_eq!(encode(&[&values[0], &values[1]]), input);
    }

    #[test]
    fn a_file_name_gives_back_the_key() {
        let name = file_name(DEVELOP_IP);
        assert!(name.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(key_of(&name).as_deref(), Some(DEVELOP_IP));
        assert_eq!(key_of("abc"), None);
        assert_eq!(key_of(&format!("{name}{TEMPORARY}")), None);
    }

    #[test]
    fn a_key_lock_keeps_one_override_at_a_time() {
        let folder = std::env::temp_dir().join(format!(
            "tizenforge-vconf-lock-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&folder).unwrap();
        let first = KeyLock::acquire(&folder, DEVELOP_IP, Duration::ZERO).unwrap();
        assert!(KeyLock::try_acquire(&folder, DEVELOP_IP).unwrap().is_none());
        assert!(KeyLock::acquire(&folder, DEVELOP_IP, Duration::ZERO).is_err());
        let (started, wait) = mpsc::channel();
        let second = thread::spawn({
            let folder = folder.clone();
            move || {
                started.send(()).unwrap();
                KeyLock::acquire(&folder, DEVELOP_IP, Duration::from_secs(60)).map(drop)
            }
        });
        wait.recv().unwrap();
        assert!(!second.is_finished());
        drop(first);
        second.join().unwrap().unwrap();
        let _ = fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_symlinked_journal_temp_file_is_not_followed() {
        let folder = std::env::temp_dir().join(format!(
            "tizenforge-vconf-temp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&folder).unwrap();
        let target = folder.join("target");
        fs::write(&target, b"keep").unwrap();
        let path = folder.join(file_name(DEVELOP_IP));
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(TEMPORARY);
        let temporary = PathBuf::from(temporary);
        std::os::unix::fs::symlink(&target, &temporary).unwrap();
        assert!(write_durably(&path, b"journal").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        assert!(!path.exists());
        let link = folder.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(read_entry(link, DEVELOP_IP.to_string()).is_err());
        let _ = fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_restore_returns_the_host_address() {
        let loopback = VconfValue::String("127.0.0.1".into());
        let lan = VconfValue::String("192.0.2.5".into());
        let other = VconfValue::String("10.0.0.2".into());
        // The key still holds our override, so restore gives the saved host address back.
        assert!(restore_decision(Some(&loopback), &loopback, &lan));
        // The user set the loopback, so there is nothing to give back.
        assert!(!restore_decision(Some(&loopback), &loopback, &loopback));
        // Another value means the key moved on, so keep it.
        assert!(!restore_decision(Some(&other), &loopback, &lan));
        assert!(!restore_decision(None, &loopback, &lan));
    }

    #[test]
    fn a_symlinked_key_lock_is_refused() {
        let folder = std::env::temp_dir().join(format!(
            "tizenforge-vconf-symlink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&folder).unwrap();
        let target = folder.join("target");
        fs::write(&target, b"keep").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        let lock = folder.join(format!("{LOCK_PREFIX}{}", file_name(DEVELOP_IP)));
        std::os::unix::fs::symlink(&target, &lock).unwrap();
        assert!(KeyLock::try_acquire(&folder, DEVELOP_IP).is_err());
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&folder);
    }
}
