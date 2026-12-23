use crate::capture;
use crate::connection::{self, Shared, Stream, StreamEvent};
use crate::error::{Result, sdb_error};
use crate::util::{base64_encode, hex_encode, random_bytes};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The default SDB host, the TV's loopback on the TV itself.
pub const DEFAULT_HOST: &str = "127.0.0.1";
/// The default SDB port.
pub const DEFAULT_PORT: u16 = 26101;

const MAX_SYNC_CHUNK: usize = 16 * 1024 * 1024;
const MAX_SYNC_MESSAGE: usize = 64 * 1024;
const MAX_SYNC_FILE: usize = 256 * 1024 * 1024;
const MAX_SDK_OUTPUT: usize = 8 * 1024 * 1024;

/// An event from a public SDB service stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SdbStreamEvent {
    /// Payload bytes from the device.
    Data(Vec<u8>),
    /// The device closed the stream.
    Closed,
}

/// A stream of a named SDB service, such as `sync:` or `shell:0 <command>`.
pub struct SdbStream {
    inner: Stream,
}

impl SdbStream {
    /// Writes `data` to the stream, split into chunks that fit the negotiated payload size.
    pub fn write(&self, data: &[u8]) -> Result<()> {
        self.inner.write(data)
    }

    /// Waits for the next event until `timeout`. `Ok(None)` means the wait timed out.
    pub fn next_event(&self, timeout: Duration) -> Result<Option<SdbStreamEvent>> {
        match self.inner.next_event(timeout)? {
            None => Ok(None),
            Some(StreamEvent::Data(data)) => Ok(Some(SdbStreamEvent::Data(data))),
            Some(StreamEvent::Closed) => Ok(Some(SdbStreamEvent::Closed)),
            Some(StreamEvent::Lost(message)) | Some(StreamEvent::Failed(message)) => Err(sdb_error(message)),
        }
    }
}

/// Metadata of a remote file from the `sync:` STAT request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncStat {
    /// The file mode bits.
    pub mode: u32,
    /// The file size in bytes.
    pub size: u32,
    /// The modification time as Unix seconds.
    pub mtime: u32,
}

/// One directory entry from the `sync:` LIST request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncEntry {
    /// The file name.
    pub name: String,
    /// The file mode bits.
    pub mode: u32,
    /// The file size in bytes.
    pub size: u32,
    /// The modification time as Unix seconds.
    pub mtime: u32,
}

/// A client of the SDB (Samsung Debug Bridge) transport protocol. It speaks to the sdbd daemon of a TV over TCP.
///
/// One connection can carry many streams at the same time. Clones of a client share the same connection and stream
/// multiplexer; closing or dropping the last clone closes the socket and releases the host SDB lock.
#[derive(Clone)]
pub struct Sdb {
    pub(crate) shared: Arc<Shared>,
}

impl Sdb {
    /// Connects to the default host and port and does the CNXN handshake.
    pub fn connect() -> Result<Sdb> {
        Sdb::connect_to((DEFAULT_HOST, DEFAULT_PORT), Duration::from_secs(10))
    }

    /// Connects to `address` with a per-receive timeout and does the CNXN handshake.
    pub fn connect_to(address: impl ToSocketAddrs, timeout: Duration) -> Result<Sdb> {
        let addresses: Vec<SocketAddr> = address.to_socket_addrs()?.collect();
        let shared = connection::connect(&addresses, timeout)?;
        Ok(Sdb { shared })
    }

    /// Connects to `address` without taking the host lock.
    ///
    /// The caller must hold the host lock or have exclusive access to the TV by another means.
    pub fn connect_to_unlocked(address: impl ToSocketAddrs, timeout: Duration) -> Result<Sdb> {
        let addresses: Vec<SocketAddr> = address.to_socket_addrs()?.collect();
        let shared = connection::connect_unlocked(&addresses, timeout)?;
        Ok(Sdb { shared })
    }

    /// Opens a named SDB service stream.
    pub fn open_stream(&self, service: &str) -> Result<SdbStream> {
        Ok(SdbStream { inner: self.shared.open_stream(service)? })
    }

    /// Runs `command` as the SDK user through the appinstall injection and gives its output.
    pub fn shell(&self, command: &str) -> Result<String> {
        let output = self.shell_raw(command)?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    /// Runs `command` as the SDK user through the appinstall injection and gives its raw output bytes.
    pub fn shell_raw(&self, command: &str) -> Result<Vec<u8>> {
        let capture = capture::run(self, command, capture::CAPTURE_TIMEOUT)?;
        Ok(capture.output)
    }

    /// Runs `command` as the SDK user through the `appinstall` service and gives how long it took.
    pub fn execute_sdk(&self, command: &str) -> Result<Duration> {
        self.execute_sdk_with_output(command).map(|(duration, _)| duration)
    }

    /// Runs `command` as the SDK user through the `appinstall` service with `timeout`.
    pub fn execute_sdk_with_timeout(&self, command: &str, timeout: Duration) -> Result<Duration> {
        self.execute_sdk_with_output_timeout(command, timeout).map(|(duration, _)| duration)
    }

    /// Runs `command` as the SDK user through the `appinstall` service and gives how long it took and its output.
    pub fn execute_sdk_with_output(&self, command: &str) -> Result<(Duration, Vec<u8>)> {
        self.execute_sdk_with_output_timeout(command, self.shared.operation_timeout())
    }

    /// Runs `command` as the SDK user through the `appinstall` service with `timeout`, and gives how long it took and
    /// its output.
    pub fn execute_sdk_with_output_timeout(&self, command: &str, timeout: Duration) -> Result<(Duration, Vec<u8>)> {
        let gate = random_bytes::<8>()?;
        let service = appinstall_service(command, &gate)?;
        let start = Instant::now();
        let deadline = start + timeout;
        let stream = self.shared.open_stream_tolerant_with_deadline(&service, deadline)?;
        let mut output = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(sdb_error("sdb: timed out"));
            }
            let wait = remaining.min(self.shared.operation_timeout());
            match stream.next_event(wait)? {
                Some(StreamEvent::Data(data)) => {
                    if output.len().saturating_add(data.len()) > MAX_SDK_OUTPUT {
                        return Err(sdb_error("sdb: SDK command output over the limit"));
                    }
                    output.extend_from_slice(&data);
                }
                Some(StreamEvent::Closed) => return Ok((start.elapsed(), output)),
                Some(StreamEvent::Lost(message)) | Some(StreamEvent::Failed(message)) => return Err(sdb_error(message)),
                None => {}
            }
        }
    }

    /// Uploads `data` to `remote_path` with `mode` over the `sync:` service.
    pub fn sync_push(&self, data: &[u8], remote_path: &str, mode: u32) -> Result<()> {
        let stream = self.shared.open_stream("sync:")?;
        let target = format!("{remote_path},{}", mode | 0o100000);
        let mut header = Vec::with_capacity(8 + target.len());
        header.extend_from_slice(b"SEND");
        header.extend_from_slice(&(target.len() as u32).to_le_bytes());
        header.extend_from_slice(target.as_bytes());
        stream.write(&header)?;
        for chunk in data.chunks(64 * 1024) {
            let mut message = Vec::with_capacity(8 + chunk.len());
            message.extend_from_slice(b"DATA");
            message.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            message.extend_from_slice(chunk);
            stream.write(&message)?;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_secs()).unwrap_or(0) as u32;
        let mut done = Vec::with_capacity(8);
        done.extend_from_slice(b"DONE");
        done.extend_from_slice(&now.to_le_bytes());
        stream.write(&done)?;
        let mut reader = SyncReader::new(self, &stream);
        let status = reader.read_id()?;
        if status == *b"OKAY" {
            let size = reader.read_u32()? as usize;
            if size == 0 {
                Ok(())
            } else {
                let _ = reader.read_bytes(size)?;
                Err(sdb_error(format!("sdb: sync reply has size {size}")))
            }
        } else if status == *b"FAIL" {
            Err(sdb_error(reader.read_fail()?))
        } else {
            Err(sdb_error(format!("sdb: unexpected sync status {:?}", String::from_utf8_lossy(&status))))
        }
    }

    /// Reads the metadata of `remote_path` over the `sync:` service. `None` means it does not exist.
    pub fn sync_stat(&self, remote_path: &str) -> Result<Option<SyncStat>> {
        let stream = self.shared.open_stream("sync:")?;
        stream.write(&sync_request(b"STAT", remote_path)?)?;
        let mut reader = SyncReader::new(self, &stream);
        let status = reader.read_id()?;
        if status == *b"STAT" {
            let mode = reader.read_u32()?;
            let size = reader.read_u32()?;
            let mtime = reader.read_u32()?;
            Ok(if mode == 0 { None } else { Some(SyncStat { mode, size, mtime }) })
        } else if status == *b"FAIL" {
            Err(sdb_error(reader.read_fail()?))
        } else {
            Err(sdb_error(format!("sdb: unexpected sync status {:?}", String::from_utf8_lossy(&status))))
        }
    }

    /// Lists a remote directory over the `sync:` service.
    pub fn sync_list(&self, remote_path: &str) -> Result<Vec<SyncEntry>> {
        let stream = self.shared.open_stream("sync:")?;
        stream.write(&sync_request(b"LIST", remote_path)?)?;
        let mut reader = SyncReader::new(self, &stream);
        let mut entries = Vec::new();
        loop {
            let status = reader.read_id()?;
            if status == *b"DENT" {
                let mode = reader.read_u32()?;
                let size = reader.read_u32()?;
                let mtime = reader.read_u32()?;
                let name_length = reader.read_u32()? as usize;
                if name_length > MAX_SYNC_MESSAGE {
                    return Err(sdb_error(format!("sdb: sync name length {name_length} over the limit")));
                }
                let name = reader.read_bytes(name_length)?;
                entries.push(SyncEntry { name: String::from_utf8_lossy(&name).into_owned(), mode, size, mtime });
            } else if status == *b"DONE" {
                let _ = reader.read_bytes(16)?;
                return Ok(entries);
            } else if status == *b"FAIL" {
                return Err(sdb_error(reader.read_fail()?));
            } else {
                return Err(sdb_error(format!("sdb: unexpected sync status {:?}", String::from_utf8_lossy(&status))));
            }
        }
    }

    /// Downloads `remote_path` over the `sync:` service.
    pub fn sync_pull(&self, remote_path: &str) -> Result<Vec<u8>> {
        let stream = self.shared.open_stream("sync:")?;
        stream.write(&sync_request(b"RECV", remote_path)?)?;
        let mut reader = SyncReader::new(self, &stream);
        let mut data = Vec::new();
        loop {
            let status = reader.read_id()?;
            if status == *b"DATA" {
                let length = reader.read_u32()? as usize;
                if length > MAX_SYNC_CHUNK {
                    return Err(sdb_error(format!("sdb: sync chunk length {length} over the limit")));
                }
                if data.len().saturating_add(length) > MAX_SYNC_FILE {
                    return Err(sdb_error("sdb: sync file over the limit"));
                }
                let chunk = reader.read_bytes(length)?;
                data.extend_from_slice(&chunk);
            } else if status == *b"DONE" {
                let _ = reader.read_u32()?;
                return Ok(data);
            } else if status == *b"FAIL" {
                return Err(sdb_error(reader.read_fail()?));
            } else {
                return Err(sdb_error(format!("sdb: unexpected sync status {:?}", String::from_utf8_lossy(&status))));
            }
        }
    }

    /// The local address of the SDB connection, for example for a callback of the TV to this process.
    pub(crate) fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.shared.local_addr())
    }

    /// Closes the stream and the socket, and pauses for sdbd to dispose its transport.
    pub fn close(self) -> Result<()> {
        self.shared.shutdown();
        Ok(())
    }
}

fn sync_request(id: &[u8; 4], path: &str) -> Result<Vec<u8>> {
    let path = path.as_bytes();
    if path.len() > u32::MAX as usize {
        return Err(sdb_error("sdb: sync path is too long"));
    }
    let mut request = Vec::with_capacity(8 + path.len());
    request.extend_from_slice(id);
    request.extend_from_slice(&(path.len() as u32).to_le_bytes());
    request.extend_from_slice(path);
    Ok(request)
}

struct SyncReader<'a> {
    sdb: &'a Sdb,
    stream: &'a Stream,
    buffer: Vec<u8>,
}

impl<'a> SyncReader<'a> {
    fn new(sdb: &'a Sdb, stream: &'a Stream) -> SyncReader<'a> {
        SyncReader { sdb, stream, buffer: Vec::new() }
    }

    fn fill(&mut self, needed: usize) -> Result<()> {
        while self.buffer.len() < needed {
            match self.stream.next_event(self.sdb.shared.operation_timeout())? {
                Some(StreamEvent::Data(data)) => self.buffer.extend_from_slice(&data),
                Some(StreamEvent::Closed) => return Err(sdb_error("sdb: sync stream closed early")),
                Some(StreamEvent::Lost(message)) | Some(StreamEvent::Failed(message)) => return Err(sdb_error(message)),
                None => {}
            }
        }
        Ok(())
    }

    fn read_bytes(&mut self, count: usize) -> Result<Vec<u8>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        self.fill(count)?;
        let rest = self.buffer.split_off(count);
        Ok(std::mem::replace(&mut self.buffer, rest))
    }

    fn read_id(&mut self) -> Result<[u8; 4]> {
        let bytes = self.read_bytes(4)?;
        Ok(bytes.try_into().unwrap())
    }

    fn read_u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.read_id()?))
    }

    fn read_fail(&mut self) -> Result<String> {
        let length = self.read_u32()? as usize;
        if length > MAX_SYNC_MESSAGE {
            return Err(sdb_error(format!("sdb: sync failure message length {length} over the limit")));
        }
        Ok(String::from_utf8_lossy(&self.read_bytes(length)?).into_owned())
    }
}

fn appinstall_service(command: &str, gate: &[u8; 8]) -> Result<String> {
    if command.contains('\0') {
        return Err(sdb_error("appinstall command contains NUL"));
    }
    let gate = hex_encode(gate);
    let script = format!("/bin/mkdir /tmp/s-{gate} 2>/dev/null&&{{ {command};}}");
    let encoded = base64_encode(script.as_bytes());
    Ok(format!("shell:0 appinstall tpk new2.tpk`printf${{IFS}}%s${{IFS}}{encoded}|base64${{IFS}}-d|bash`.tpk"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{CMD_CLSE, CMD_OKAY, CMD_OPEN, CMD_WRTE, MAX_PAYLOAD, Message, read_message, write_message};
    use crate::lock::SdbLock;
    use std::fs;
    use std::net::TcpListener;
    use std::thread;

    fn test_sdb(stream: std::net::TcpStream, timeout: Duration) -> Sdb {
        let lock_dir = std::env::temp_dir().join(format!(
            "tizenforge-sdb-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&lock_dir).unwrap();
        let lock = SdbLock::acquire_at(&lock_dir.join("lock"), false, Duration::from_secs(1)).unwrap();
        let shared = connection::from_stream(stream, MAX_PAYLOAD, timeout, Some(lock)).unwrap();
        Sdb { shared }
    }

    #[test]
    fn the_injection_has_the_one_shot_gate_and_no_gap() {
        let service = appinstall_service("id", &[0xab; 8]).unwrap();
        let script = "/bin/mkdir /tmp/s-abababababababab 2>/dev/null&&{ id;}";
        let encoded = base64_encode(script.as_bytes());
        assert_eq!(service, format!("shell:0 appinstall tpk new2.tpk`printf${{IFS}}%s${{IFS}}{encoded}|base64${{IFS}}-d|bash`.tpk"));
        assert!(!service.contains("new2.tpk "));
        assert!(appinstall_service("a\0b", &[0; 8]).is_err());
    }

    #[test]
    fn appinstall_treats_a_closed_stream_as_the_end() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            let message = read_message(&mut stream, Some(deadline)).unwrap();
            assert_eq!(message.command, CMD_OPEN);
            let local = message.arg0;
            write_message(&mut stream, &Message::new(CMD_OKAY, 7, local, Vec::new())).unwrap();
            write_message(&mut stream, &Message::new(CMD_WRTE, 7, local, b"hello".to_vec())).unwrap();
            let ack = read_message(&mut stream, Some(deadline)).unwrap();
            assert_eq!(ack.command, CMD_OKAY);
            assert_eq!(ack.arg0, local);
            assert_eq!(ack.arg1, 7);
            write_message(&mut stream, &Message::new(CMD_CLSE, 7, local, Vec::new())).unwrap();
        });
        let stream = std::net::TcpStream::connect(address).unwrap();
        let sdb = test_sdb(stream, Duration::from_secs(60));
        let (_, output) = sdb.execute_sdk_with_output("id").unwrap();
        assert_eq!(output, b"hello");
        server.join().unwrap();
    }

    #[test]
    fn an_appinstall_open_may_close_without_okay() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            let message = read_message(&mut stream, Some(deadline)).unwrap();
            assert_eq!(message.command, CMD_OPEN);
            write_message(&mut stream, &Message::new(CMD_CLSE, 0, message.arg0, Vec::new())).unwrap();
            let reply = read_message(&mut stream, Some(deadline)).unwrap();
            assert_eq!(reply.command, CMD_CLSE);
        });
        let stream = std::net::TcpStream::connect(address).unwrap();
        let sdb = test_sdb(stream, Duration::from_secs(60));
        let (_, output) = sdb.execute_sdk_with_output("id").unwrap();
        assert!(output.is_empty());
        server.join().unwrap();
    }

    #[test]
    fn a_lost_transport_is_an_error() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            let message = read_message(&mut stream, Some(deadline)).unwrap();
            assert_eq!(message.command, CMD_OPEN);
            write_message(&mut stream, &Message::new(CMD_OKAY, 7, message.arg0, Vec::new())).unwrap();
            write_message(&mut stream, &Message::new(CMD_WRTE, 7, message.arg0, b"partial".to_vec())).unwrap();
            let ack = read_message(&mut stream, Some(deadline)).unwrap();
            assert_eq!(ack.command, CMD_OKAY);
        });
        let stream = std::net::TcpStream::connect(address).unwrap();
        let sdb = test_sdb(stream, Duration::from_secs(60));
        let error = sdb.execute_sdk_with_output("id").unwrap_err().to_string();
        assert!(error.contains("connection lost"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn a_strict_service_open_rejects_an_early_close() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            let message = read_message(&mut stream, Some(deadline)).unwrap();
            assert_eq!(message.command, CMD_OPEN);
            assert_eq!(message.payload, b"a:\0");
            write_message(&mut stream, &Message::new(CMD_CLSE, 0, message.arg0, Vec::new())).unwrap();
            let reply = read_message(&mut stream, Some(deadline)).unwrap();
            assert_eq!(reply.command, CMD_CLSE);
        });
        let stream = std::net::TcpStream::connect(address).unwrap();
        let sdb = test_sdb(stream, Duration::from_secs(60));
        let error = sdb.open_stream("a:").err().unwrap().to_string();
        assert!(error.contains("rejected"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn two_streams_share_one_connection_and_keep_their_own_data() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            let open_a = read_message(&mut stream, Some(deadline)).unwrap();
            assert_eq!(open_a.command, CMD_OPEN);
            assert_eq!(open_a.payload, b"a:\0");
            write_message(&mut stream, &Message::new(CMD_OKAY, 100, open_a.arg0, Vec::new())).unwrap();
            let open_b = read_message(&mut stream, Some(deadline)).unwrap();
            assert_eq!(open_b.command, CMD_OPEN);
            assert_eq!(open_b.payload, b"b:\0");
            write_message(&mut stream, &Message::new(CMD_OKAY, 200, open_b.arg0, Vec::new())).unwrap();
            write_message(&mut stream, &Message::new(CMD_WRTE, 100, open_a.arg0, b"one".to_vec())).unwrap();
            write_message(&mut stream, &Message::new(CMD_WRTE, 200, open_b.arg0, b"two".to_vec())).unwrap();
            let mut acks = Vec::new();
            for _ in 0..2 {
                let message = read_message(&mut stream, Some(deadline)).unwrap();
                assert_eq!(message.command, CMD_OKAY);
                acks.push((message.arg0, message.arg1));
            }
            assert!(acks.contains(&(open_a.arg0, 100)));
            assert!(acks.contains(&(open_b.arg0, 200)));
            write_message(&mut stream, &Message::new(CMD_CLSE, 100, open_a.arg0, Vec::new())).unwrap();
            write_message(&mut stream, &Message::new(CMD_CLSE, 200, open_b.arg0, Vec::new())).unwrap();
        });
        let stream = std::net::TcpStream::connect(address).unwrap();
        let sdb = test_sdb(stream, Duration::from_secs(60));
        let a = sdb.shared.open_stream("a:").unwrap();
        let b = sdb.shared.open_stream("b:").unwrap();
        let timeout = Duration::from_secs(60);
        assert!(matches!(a.next_event(timeout).unwrap(), Some(StreamEvent::Data(data)) if data == b"one"));
        assert!(matches!(b.next_event(timeout).unwrap(), Some(StreamEvent::Data(data)) if data == b"two"));
        assert!(matches!(a.next_event(timeout).unwrap(), Some(StreamEvent::Closed)));
        assert!(matches!(b.next_event(timeout).unwrap(), Some(StreamEvent::Closed)));
        drop(a);
        drop(b);
        server.join().unwrap();
    }

    #[test]
    fn concurrent_streams_multiplex_on_one_socket() {
        const COUNT: u32 = 8;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut deadline = Instant::now() + Duration::from_secs(60);
            let mut opens = Vec::new();
            for remote in 1..=COUNT {
                let message = read_message(&mut stream, Some(deadline)).unwrap();
                assert_eq!(message.command, CMD_OPEN);
                opens.push((message.arg0, remote));
                deadline = Instant::now() + Duration::from_secs(60);
            }
            for &(local, remote) in &opens {
                write_message(&mut stream, &Message::new(CMD_OKAY, remote, local, Vec::new())).unwrap();
            }
            for &(local, remote) in &opens {
                let body = format!("stream-{remote}");
                write_message(&mut stream, &Message::new(CMD_WRTE, remote, local, body.into_bytes())).unwrap();
            }
            let mut acks = 0;
            while acks < opens.len() {
                let message = read_message(&mut stream, Some(deadline)).unwrap();
                if message.command == CMD_OKAY {
                    acks += 1;
                }
            }
            for &(local, remote) in &opens {
                write_message(&mut stream, &Message::new(CMD_CLSE, remote, local, Vec::new())).unwrap();
            }
        });
        let stream = std::net::TcpStream::connect(address).unwrap();
        let sdb = test_sdb(stream, Duration::from_secs(60));
        let handles: Vec<_> = (0..COUNT)
            .map(|index| {
                let sdb = sdb.clone();
                thread::spawn(move || {
                    let stream = sdb.shared.open_stream("test:").unwrap();
                    let timeout = Duration::from_secs(60);
                    let body = match stream.next_event(timeout).unwrap() {
                        Some(StreamEvent::Data(data)) => String::from_utf8(data).unwrap(),
                        _ => panic!("expected data on stream {index}"),
                    };
                    assert!(body.starts_with("stream-"), "{body}");
                    assert!(matches!(stream.next_event(timeout).unwrap(), Some(StreamEvent::Closed | StreamEvent::Lost(_))));
                    body
                })
            })
            .collect();
        let mut bodies: Vec<String> = handles.into_iter().map(|handle| handle.join().unwrap()).collect();
        bodies.sort();
        let mut expected: Vec<String> = (1..=COUNT).map(|remote| format!("stream-{remote}")).collect();
        expected.sort();
        assert_eq!(bodies, expected);
        drop(sdb);
        server.join().unwrap();
    }

    #[test]
    fn a_rejected_service_reports_an_error() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            let open = read_message(&mut stream, Some(deadline)).unwrap();
            assert_eq!(open.command, CMD_OPEN);
            write_message(&mut stream, &Message::new(CMD_CLSE, 0, open.arg0, Vec::new())).unwrap();
            let reply = read_message(&mut stream, Some(deadline)).unwrap();
            assert_eq!(reply.command, CMD_CLSE);
        });
        let stream = std::net::TcpStream::connect(address).unwrap();
        let sdb = test_sdb(stream, Duration::from_secs(60));
        let error = sdb.shared.open_stream("nope:").err().unwrap();
        assert!(error.to_string().contains("rejected"), "{error}");
        drop(sdb);
        server.join().unwrap();
    }

    #[test]
    fn sync_requests_use_the_adb_sync_records() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            for (index, request) in [&b"STAT"[..], &b"LIST"[..], &b"RECV"[..], &b"SEND"[..]].into_iter().enumerate() {
                let remote = 10 + index as u32;
                let open = read_message(&mut stream, Some(deadline)).unwrap();
                assert_eq!(open.command, CMD_OPEN);
                assert_eq!(open.payload, b"sync:\0");
                let local = open.arg0;
                write_message(&mut stream, &Message::new(CMD_OKAY, remote, local, Vec::new())).unwrap();
                let write = read_message(&mut stream, Some(deadline)).unwrap();
                assert_eq!(write.command, CMD_WRTE);
                assert_eq!(&write.payload[..4], request);
                write_message(&mut stream, &Message::new(CMD_OKAY, remote, local, Vec::new())).unwrap();
                let mut received = write.payload.clone();
                if request == b"SEND" {
                    let target_len = u32::from_le_bytes(received[4..8].try_into().unwrap()) as usize;
                    let data_len = 4usize;
                    let expected = 8 + target_len + 8 + data_len + 8;
                    while received.len() < expected {
                        let part = read_message(&mut stream, Some(deadline)).unwrap();
                        assert_eq!(part.command, CMD_WRTE);
                        write_message(&mut stream, &Message::new(CMD_OKAY, remote, local, Vec::new())).unwrap();
                        received.extend_from_slice(&part.payload);
                    }
                    assert!(received.windows(4).any(|window| window == b"DONE"));
                }
                let response: Vec<u8> = if request == b"STAT" {
                    let mut body = b"STAT".to_vec();
                    body.extend_from_slice(&0o100644u32.to_le_bytes());
                    body.extend_from_slice(&12u32.to_le_bytes());
                    body.extend_from_slice(&34u32.to_le_bytes());
                    body
                } else if request == b"LIST" {
                    let mut body = b"DENT".to_vec();
                    body.extend_from_slice(&0o100644u32.to_le_bytes());
                    body.extend_from_slice(&5u32.to_le_bytes());
                    body.extend_from_slice(&7u32.to_le_bytes());
                    body.extend_from_slice(&4u32.to_le_bytes());
                    body.extend_from_slice(b"file");
                    body.extend_from_slice(b"DONE");
                    body.extend_from_slice(&[0u8; 16]);
                    body
                } else if request == b"RECV" {
                    let mut body = b"DATA".to_vec();
                    body.extend_from_slice(&5u32.to_le_bytes());
                    body.extend_from_slice(b"hello");
                    body.extend_from_slice(b"DONE");
                    body.extend_from_slice(&0u32.to_le_bytes());
                    body
                } else {
                    let mut body = b"OKAY".to_vec();
                    body.extend_from_slice(&0u32.to_le_bytes());
                    body
                };
                write_message(&mut stream, &Message::new(CMD_WRTE, remote, local, response)).unwrap();
                let ack = read_message(&mut stream, Some(deadline)).unwrap();
                assert_eq!(ack.command, CMD_OKAY);
                let close = read_message(&mut stream, Some(deadline)).unwrap();
                assert_eq!(close.command, CMD_CLSE);
            }
        });
        let stream = std::net::TcpStream::connect(address).unwrap();
        let sdb = test_sdb(stream, Duration::from_secs(60));
        assert_eq!(sdb.sync_stat("/x").unwrap(), Some(SyncStat { mode: 0o100644, size: 12, mtime: 34 }));
        let entries = sdb.sync_list("/d").unwrap();
        assert_eq!(entries, vec![SyncEntry { name: "file".into(), mode: 0o100644, size: 5, mtime: 7 }]);
        assert_eq!(sdb.sync_pull("/x").unwrap(), b"hello");
        sdb.sync_push(b"data", "/x", 0o644).unwrap();
        drop(sdb);
        server.join().unwrap();
    }
}
