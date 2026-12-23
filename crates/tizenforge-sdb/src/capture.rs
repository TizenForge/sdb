//! Capture of SDK-user command output through the appinstall service.

use crate::client::Sdb;
use crate::error::{Error, Result, capture_error, io_error};
use crate::util::{hex_encode, random_bytes};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const SCRIPT_DIR: &str = "/home/owner/share/tmp/sdk_tools";
const EXIT_MARKER: &[u8] = b"\n__TIZENFORGE_EXIT:";
const MAX_CAPTURE: usize = 128 * 1024;
const POLL: Duration = Duration::from_millis(10);
/// The default timeout of a captured SDK-user command.
pub const CAPTURE_TIMEOUT: Duration = Duration::from_secs(15);

/// The output and exit code of a captured SDK-user command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    /// The combined standard output and standard error bytes.
    pub output: Vec<u8>,
    /// The exit code of the command.
    pub code: i32,
}

/// True when an appinstall output is the sdbd refusal of .NET development on this model.
pub fn dotnet_gate_refused(output: &[u8]) -> bool {
    let text = String::from_utf8_lossy(output).to_ascii_lowercase();
    text.contains(".net development is not supp") || text.contains("this model is not supported for .net dev")
}

/// Runs `command` through the appinstall injection while it reports stdout, stderr and its exit code to a loopback
/// listener of this process, like vetro's preflight capture.
///
/// A TV's SDB refuses an arbitrary `shell:` service, but the appinstall route runs a shell as the SDK user and its
/// injected command can reach a TCP socket of this process on the loopback address. The captured bytes before the
/// exit marker are the output of the command.
pub fn run(sdb: &Sdb, command: &str, timeout: Duration) -> Result<Capture> {
    let token = hex_encode(&random_bytes::<16>()?);
    let host = callback_host(sdb)?;
    let listener = TcpListener::bind((host, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let script_path = format!("{SCRIPT_DIR}/.tizenforge-preflight-{token}.sh");
    let script = capture_script(host, port, &token, command);
    let local = stage_script(sdb, &script_path, script.as_bytes())?;
    let result = run_staged(sdb, &script_path, &token, listener, timeout);
    let cleanup = cleanup_script(sdb, &script_path, local);
    match cleanup {
        Ok(()) => result,
        Err(error) => result.and(Err(error)),
    }
}

fn callback_host(sdb: &Sdb) -> Result<IpAddr> {
    let ip = sdb.local_addr()?.ip();
    Ok(match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
    })
}

fn capture_script(host: IpAddr, port: u16, token: &str, command: &str) -> String {
    format!(
        "exec 3<>/dev/tcp/{host}/{port}\nprintf '%s\\n' '{token}' >&3\n{{ {command}; }} >&3 2>&3\n\
         printf '\\n__TIZENFORGE_EXIT:%s\\n' \"$?\" >&3\nexec 3>&-\n"
    )
}

fn stage_script(sdb: &Sdb, path: &str, body: &[u8]) -> Result<bool> {
    match write_local(path, body) {
        Ok(()) => Ok(true),
        Err(error) if fallback_to_sdb(&error) => {
            sdb.sync_push(body, path, 0o644)?;
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

fn write_local(path: &str, body: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o644).open(path)?;
    if let Err(error) = file.write_all(body) {
        let _ = fs::remove_file(path);
        return Err(io_error(error));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o644))?;
    Ok(())
}

fn fallback_to_sdb(error: &Error) -> bool {
    match error {
        Error::Io(error) => {
            matches!(error.kind(), ErrorKind::PermissionDenied | ErrorKind::NotFound)
                || matches!(error.raw_os_error(), Some(code) if code == libc::EACCES || code == libc::EPERM || code == libc::EROFS)
        }
        _ => false,
    }
}

fn cleanup_script(sdb: &Sdb, path: &str, local: bool) -> Result<()> {
    if local {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error(error)),
        }
    } else {
        let _ = sdb.execute_sdk_with_output(&format!("/bin/rm -f {path}"));
        Ok(())
    }
}

fn run_staged(sdb: &Sdb, script_path: &str, token: &str, listener: TcpListener, timeout: Duration) -> Result<Capture> {
    let deadline = Instant::now() + timeout;
    let cancel = Arc::new(AtomicBool::new(false));
    let thread_cancel = cancel.clone();
    let (sender, receiver) = mpsc::channel();
    let _ = thread::spawn(move || -> Result<()> {
        let result = (|| -> Result<Vec<u8>> {
            let stream = wait_accept(&listener, &thread_cancel, deadline)?;
            read_stream(stream, &thread_cancel, deadline)
        })();
        let _ = sender.send(result);
        Ok(())
    });
    let dispatch = sdb.execute_sdk_with_output_timeout(&format!(". {script_path}"), timeout);
    let refused = match &dispatch {
        Ok((_, output)) => dotnet_gate_refused(output),
        Err(_) => true,
    };
    if refused {
        cancel.store(true, Ordering::SeqCst);
        return match dispatch {
            Ok(_) => Err(capture_error("the TV refuses .NET appinstall")),
            Err(error) => Err(error),
        };
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    let callback = match receiver.recv_timeout(remaining) {
        Ok(result) => result,
        Err(_) => {
            cancel.store(true, Ordering::SeqCst);
            return Err(capture_error("capture timed out"));
        }
    };
    match dispatch {
        Ok(_) => callback.and_then(|data| parse_capture(&data, token)),
        Err(error) => Err(error),
    }
}

fn wait_accept(listener: &TcpListener, cancel: &AtomicBool, deadline: Instant) -> Result<TcpStream> {
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(capture_error("capture cancelled"));
        }
        if Instant::now() >= deadline {
            return Err(capture_error("capture timed out"));
        }
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => thread::sleep(POLL),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(io_error(error)),
        }
    }
}

fn read_stream(mut stream: TcpStream, cancel: &AtomicBool, deadline: Instant) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(capture_error("capture cancelled"));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(capture_error("capture timed out"));
        }
        let timeout = deadline.saturating_duration_since(now).min(Duration::from_millis(100));
        stream.set_read_timeout(Some(timeout))?;
        match stream.read(&mut buffer) {
            Ok(0) => return Ok(data),
            Ok(count) => {
                data.extend_from_slice(&buffer[..count]);
                if data.len() > MAX_CAPTURE {
                    return Err(capture_error("capture is too large"));
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock || error.kind() == ErrorKind::TimedOut => {}
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(io_error(error)),
        }
    }
}

fn parse_capture(data: &[u8], token: &str) -> Result<Capture> {
    let prefix = format!("{token}\n");
    let data = data.strip_prefix(prefix.as_bytes()).ok_or_else(|| capture_error("capture has a wrong token"))?;
    let data = data.strip_suffix(b"\n").unwrap_or(data);
    let index = data
        .windows(EXIT_MARKER.len())
        .rposition(|window| window == EXIT_MARKER)
        .ok_or_else(|| capture_error("capture has no exit code"))?;
    let code = std::str::from_utf8(&data[index + EXIT_MARKER.len()..])
        .ok()
        .and_then(|text| text.trim().parse::<i32>().ok())
        .ok_or_else(|| capture_error("capture has a bad exit code"))?;
    Ok(Capture { output: data[..index].to_vec(), code })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capture_has_the_token_its_output_and_its_code() {
        let capture = parse_capture(b"abc\nhello\n\n__TIZENFORGE_EXIT:0\n", "abc").unwrap();
        assert_eq!(capture.code, 0);
        assert_eq!(capture.output, b"hello\n");
        let capture = parse_capture(b"abc\n\n__TIZENFORGE_EXIT:127\n", "abc").unwrap();
        assert_eq!(capture.code, 127);
        assert_eq!(capture.output, b"");
        let capture = parse_capture(b"abc\n\xff\xfe\n__TIZENFORGE_EXIT:0\n", "abc").unwrap();
        assert_eq!(capture.code, 0);
        assert_eq!(capture.output, b"\xff\xfe");
        assert!(parse_capture(b"other\n__TIZENFORGE_EXIT:0\n", "abc").is_err());
        assert!(parse_capture(b"abc\nno marker\n", "abc").is_err());
    }

    #[test]
    fn the_script_sends_the_token_then_runs_the_command() {
        let script = capture_script(IpAddr::V4(Ipv4Addr::LOCALHOST), 4321, "tok", "'/usr/bin/tar' '--help'");
        assert_eq!(
            script,
            "exec 3<>/dev/tcp/127.0.0.1/4321\nprintf '%s\\n' 'tok' >&3\n{ '/usr/bin/tar' '--help'; } >&3 2>&3\n\
             printf '\\n__TIZENFORGE_EXIT:%s\\n' \"$?\" >&3\nexec 3>&-\n"
        );
        assert!(script.contains("printf '\\n__TIZENFORGE_EXIT:%s\\n'"));
    }
}
