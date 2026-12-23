use crate::codec::{self, CMD_CLSE, CMD_CNXN, CMD_OKAY, CMD_OPEN, CMD_WRTE, MAX_PAYLOAD, Message, PROTOCOL_VERSION, command_name};
use crate::error::{Error, Result, io_error, sdb_error};
use crate::lock::SdbLock;
use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

// sdbd disposes its single-client transport after the socket closes, so a short pause avoids a rejected reconnect.
const DISPOSE_PAUSE: Duration = Duration::from_millis(40);
// A Vetro tunnel releases its idle upstream connection after 3 s, so the retry window covers that wait.
const CONNECT_RETRY_WINDOW: Duration = Duration::from_secs(5);
const CONNECT_RETRY_INITIAL: Duration = Duration::from_millis(200);
const CONNECT_RETRY_MAX: Duration = Duration::from_millis(1000);
const MAX_INBOX_BYTES: usize = 64 * 1024 * 1024;
const MAX_INBOX_ENTRIES: usize = 65_536;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[derive(Clone)]
enum EndReason {
    Device,
    Lost(String),
    Failed(String),
}

struct StreamInner {
    opened: bool,
    closed: bool,
    rejected: bool,
    remote_id: u32,
    inbox: VecDeque<Vec<u8>>,
    inbox_bytes: usize,
    acks: u64,
    end_reason: Option<EndReason>,
}

struct StreamState {
    local_id: u32,
    inner: Mutex<StreamInner>,
    cond: Condvar,
    write_lock: Mutex<()>,
}

impl StreamState {
    fn new(local_id: u32) -> StreamState {
        StreamState {
            local_id,
            inner: Mutex::new(StreamInner {
                opened: false,
                closed: false,
                rejected: false,
                remote_id: 0,
                inbox: VecDeque::new(),
                inbox_bytes: 0,
                acks: 0,
                end_reason: None,
            }),
            cond: Condvar::new(),
            write_lock: Mutex::new(()),
        }
    }
}

enum WrteReply {
    Ack(Message),
    Overflow(Message),
    Closed,
}

fn prepare_wrte(inner: &mut StreamInner, local_id: u32, arg0: u32, payload_len: usize) -> WrteReply {
    if inner.closed {
        return WrteReply::Closed;
    }
    let remote = if arg0 != 0 { arg0 } else { inner.remote_id };
    if inner.inbox.len() >= MAX_INBOX_ENTRIES || inner.inbox_bytes.saturating_add(payload_len) > MAX_INBOX_BYTES {
        inner.closed = true;
        inner.end_reason = Some(EndReason::Failed("sdb: stream buffer exceeded".into()));
        return WrteReply::Overflow(Message::new(CMD_CLSE, local_id, remote, Vec::new()));
    }
    WrteReply::Ack(Message::new(CMD_OKAY, local_id, remote, Vec::new()))
}

fn commit_wrte(inner: &mut StreamInner, payload: Vec<u8>) -> bool {
    if inner.closed {
        return false;
    }
    inner.inbox_bytes += payload.len();
    inner.inbox.push_back(payload);
    true
}

pub(crate) enum StreamEvent {
    Data(Vec<u8>),
    Closed,
    Lost(String),
    Failed(String),
}

pub(crate) struct Shared {
    writer: Mutex<TcpStream>,
    streams: Mutex<HashMap<u32, Arc<StreamState>>>,
    next_id: AtomicU32,
    max_payload: u32,
    local_addr: SocketAddr,
    operation_timeout: Duration,
    closed: AtomicBool,
    disposed: AtomicBool,
    reader: Mutex<Option<JoinHandle<()>>>,
    lock: Mutex<Option<SdbLock>>,
}

pub(crate) fn connect(addresses: &[SocketAddr], timeout: Duration) -> Result<Arc<Shared>> {
    connect_with_lock(addresses, timeout, Some(SdbLock::acquire()?))
}

/// Connects without taking the host lock. The caller must serialize access to the TV.
pub(crate) fn connect_unlocked(addresses: &[SocketAddr], timeout: Duration) -> Result<Arc<Shared>> {
    connect_with_lock(addresses, timeout, None)
}

fn connect_with_lock(addresses: &[SocketAddr], timeout: Duration, sdb_lock: Option<SdbLock>) -> Result<Arc<Shared>> {
    if addresses.is_empty() {
        return Err(sdb_error("sdb: no address"));
    }
    let mut lock = sdb_lock;
    let deadline = Instant::now() + timeout.min(CONNECT_RETRY_WINDOW);
    let mut delay = CONNECT_RETRY_INITIAL;
    loop {
        match open_connection(addresses, timeout) {
            Ok((stream, max_payload)) => return from_stream(stream, max_payload, timeout, lock.take()),
            Err(error) if retryable(&error) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(error);
                }
                let wait = delay.min(deadline.saturating_duration_since(now));
                thread::sleep(wait);
                delay = (delay * 2).min(CONNECT_RETRY_MAX);
            }
            Err(error) => return Err(error),
        }
    }
}

fn retryable(error: &Error) -> bool {
    matches!(
        error,
        Error::Io(error)
            if matches!(
                error.kind(),
                ErrorKind::ConnectionReset | ErrorKind::BrokenPipe | ErrorKind::UnexpectedEof | ErrorKind::ConnectionAborted
            )
    )
}

fn open_connection(addresses: &[SocketAddr], timeout: Duration) -> Result<(TcpStream, u32)> {
    let mut last = None;
    for address in addresses {
        let mut stream = match TcpStream::connect_timeout(address, timeout) {
            Ok(stream) => stream,
            Err(error) => {
                last = Some(io_error(error));
                continue;
            }
        };
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        stream.set_nodelay(true)?;
        let deadline = Instant::now() + timeout;
        let mut payload = b"host::".to_vec();
        payload.push(0);
        codec::write_message(&mut stream, &Message::new(CMD_CNXN, PROTOCOL_VERSION, MAX_PAYLOAD, payload))?;
        let reply = codec::read_message(&mut stream, Some(deadline))?;
        if reply.command != CMD_CNXN {
            return Err(sdb_error(format!("sdb: expected CNXN, got {}", command_name(reply.command))));
        }
        let max_payload = if reply.arg1 == 0 { 4096 } else { reply.arg1.min(MAX_PAYLOAD) };
        return Ok((stream, max_payload));
    }
    Err(last.unwrap_or_else(|| sdb_error("sdb: no address")))
}

pub(crate) fn from_stream(stream: TcpStream, max_payload: u32, timeout: Duration, sdb_lock: Option<SdbLock>) -> Result<Arc<Shared>> {
    let reader = stream.try_clone()?;
    let local_addr = stream.local_addr()?;
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(timeout))?;
    stream.set_nodelay(true)?;
    let operation_timeout = timeout.saturating_add(Duration::from_secs(30)).max(Duration::from_secs(90));
    let max_payload = if max_payload == 0 { 4096 } else { max_payload.min(MAX_PAYLOAD) };
    let shared = Arc::new(Shared {
        writer: Mutex::new(stream),
        streams: Mutex::new(HashMap::new()),
        next_id: AtomicU32::new(1),
        max_payload,
        local_addr,
        operation_timeout,
        closed: AtomicBool::new(false),
        disposed: AtomicBool::new(false),
        reader: Mutex::new(None),
        lock: Mutex::new(sdb_lock),
    });
    let weak = Arc::downgrade(&shared);
    let handle = thread::Builder::new().name("sdb-reader".into()).spawn(move || reader_loop(reader, weak)).map_err(io_error)?;
    *lock(&shared.reader) = Some(handle);
    Ok(shared)
}

fn reader_loop(mut reader: TcpStream, weak: Weak<Shared>) {
    loop {
        match codec::read_message(&mut reader, None) {
            Ok(message) => {
                let Some(shared) = weak.upgrade() else {
                    break;
                };
                if !shared.dispatch(message) {
                    break;
                }
            }
            Err(error) => {
                if let Some(shared) = weak.upgrade() {
                    shared.transport_failed(format!("sdb: connection lost: {error}"));
                }
                break;
            }
        }
    }
}

impl Shared {
    pub(crate) fn max_payload(&self) -> u32 {
        self.max_payload
    }

    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub(crate) fn operation_timeout(&self) -> Duration {
        self.operation_timeout
    }

    fn write_packet(&self, message: &Message) -> Result<()> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(sdb_error("sdb: connection closed"));
        }
        let result = {
            let mut writer = lock(&self.writer);
            if self.closed.load(Ordering::SeqCst) {
                Err(sdb_error("sdb: connection closed"))
            } else {
                codec::write_message(&mut writer, message)
            }
        };
        if let Err(error) = result {
            if !self.closed.load(Ordering::SeqCst) {
                self.transport_failed(format!("sdb: connection lost: {error}"));
            }
            return Err(error);
        }
        Ok(())
    }

    fn transport_failed(&self, reason: String) {
        self.closed.store(true, Ordering::SeqCst);
        {
            let writer = lock(&self.writer);
            let _ = writer.shutdown(Shutdown::Both);
        }
        self.finish_all(EndReason::Lost(reason));
    }

    fn finish_all(&self, reason: EndReason) {
        let streams = lock(&self.streams);
        for state in streams.values() {
            let mut inner = lock(&state.inner);
            if !inner.closed {
                inner.closed = true;
                inner.end_reason = Some(reason.clone());
                state.cond.notify_all();
            }
        }
    }

    fn remove_stream(&self, local_id: u32) {
        lock(&self.streams).remove(&local_id);
    }

    fn dispatch(&self, message: Message) -> bool {
        match message.command {
            CMD_OKAY => {
                let state = lock(&self.streams).get(&message.arg1).cloned();
                if let Some(state) = state {
                    let mut inner = lock(&state.inner);
                    if !inner.closed {
                        if !inner.opened {
                            inner.opened = true;
                            inner.remote_id = message.arg0;
                        } else {
                            inner.acks = inner.acks.wrapping_add(1);
                        }
                        state.cond.notify_all();
                    }
                }
                true
            }
            CMD_WRTE => {
                let state = lock(&self.streams).get(&message.arg1).cloned();
                if let Some(state) = state {
                    let decided = {
                        let mut inner = lock(&state.inner);
                        prepare_wrte(&mut inner, message.arg1, message.arg0, message.payload.len())
                    };
                    match decided {
                        WrteReply::Closed => {}
                        WrteReply::Overflow(reply) => {
                            let _ = self.write_packet(&reply);
                            state.cond.notify_all();
                        }
                        WrteReply::Ack(reply) => {
                            // Ack before the consumer can see the data, so a stream drop cannot send CLSE first.
                            let _ = self.write_packet(&reply);
                            let mut inner = lock(&state.inner);
                            if commit_wrte(&mut inner, message.payload) {
                                state.cond.notify_all();
                            }
                        }
                    }
                } else {
                    let _ = self.write_packet(&Message::new(CMD_CLSE, message.arg1, message.arg0, Vec::new()));
                }
                true
            }
            CMD_CLSE => {
                let state = lock(&self.streams).get(&message.arg1).cloned();
                if let Some(state) = state {
                    let remote = {
                        let mut inner = lock(&state.inner);
                        if !inner.closed {
                            if !inner.opened {
                                inner.rejected = true;
                            }
                            inner.closed = true;
                            inner.end_reason = Some(EndReason::Device);
                            state.cond.notify_all();
                        }
                        if message.arg0 != 0 { message.arg0 } else { inner.remote_id }
                    };
                    let _ = self.write_packet(&Message::new(CMD_CLSE, message.arg1, remote, Vec::new()));
                }
                true
            }
            other => {
                let reason = format!("sdb: unexpected {} packet", command_name(other));
                self.closed.store(true, Ordering::SeqCst);
                self.finish_all(EndReason::Failed(reason));
                {
                    let writer = lock(&self.writer);
                    let _ = writer.shutdown(Shutdown::Both);
                }
                false
            }
        }
    }

    pub(crate) fn open_stream(self: &Arc<Self>, service: &str) -> Result<Stream> {
        let deadline = Instant::now() + self.operation_timeout;
        self.open_stream_inner(service, false, deadline)
    }

    /// Opens a service stream that may be closed by the device before it acknowledges the open. The TV's
    /// `appinstall` injection executes and closes its stream without an `OKAY`.
    pub(crate) fn open_stream_tolerant_with_deadline(self: &Arc<Self>, service: &str, deadline: Instant) -> Result<Stream> {
        self.open_stream_inner(service, true, deadline)
    }

    fn open_stream_inner(self: &Arc<Self>, service: &str, allow_early_close: bool, deadline: Instant) -> Result<Stream> {
        if service.contains('\0') {
            return Err(sdb_error("sdb: service name contains NUL"));
        }
        let local_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(StreamState::new(local_id));
        {
            let mut streams = lock(&self.streams);
            if self.closed.load(Ordering::SeqCst) {
                return Err(sdb_error("sdb: connection closed"));
            }
            streams.insert(local_id, state.clone());
        }
        let mut payload = service.as_bytes().to_vec();
        payload.push(0);
        if let Err(error) = self.write_packet(&Message::new(CMD_OPEN, local_id, 0, payload)) {
            self.remove_stream(local_id);
            return Err(error);
        }
        let mut inner = lock(&state.inner);
        loop {
            if inner.opened {
                drop(inner);
                return Ok(Stream { shared: self.clone(), state });
            }
            if inner.closed {
                if allow_early_close && matches!(inner.end_reason, Some(EndReason::Device)) {
                    drop(inner);
                    return Ok(Stream { shared: self.clone(), state });
                }
                let error = open_error(&inner, service);
                drop(inner);
                self.remove_stream(local_id);
                return Err(error);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                drop(inner);
                self.remove_stream(local_id);
                return Err(sdb_error("sdb: timed out"));
            }
            let (guard, _) = state.cond.wait_timeout(inner, remaining).unwrap_or_else(|error| error.into_inner());
            inner = guard;
        }
    }

    pub(crate) fn shutdown(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.closed.store(true, Ordering::SeqCst);
        {
            let writer = lock(&self.writer);
            let _ = writer.shutdown(Shutdown::Both);
        }
        self.finish_all(EndReason::Lost("sdb: connection closed".into()));
        let handle = lock(&self.reader).take();
        if let Some(handle) = handle
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
        thread::sleep(DISPOSE_PAUSE);
        lock(&self.lock).take();
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn open_error(inner: &StreamInner, service: &str) -> Error {
    match &inner.end_reason {
        Some(EndReason::Device) if inner.rejected => sdb_error(format!("sdb: service {service} rejected")),
        Some(EndReason::Lost(message)) | Some(EndReason::Failed(message)) => sdb_error(message.clone()),
        _ => sdb_error("sdb: stream closed early"),
    }
}

fn closed_error(inner: &StreamInner) -> Error {
    match &inner.end_reason {
        Some(EndReason::Lost(message)) | Some(EndReason::Failed(message)) => sdb_error(message.clone()),
        _ => sdb_error("sdb: stream closed early"),
    }
}

pub(crate) struct Stream {
    shared: Arc<Shared>,
    state: Arc<StreamState>,
}

impl Stream {
    pub(crate) fn send_chunk(&self, data: &[u8]) -> Result<()> {
        if data.len() > self.shared.max_payload as usize {
            return Err(sdb_error(format!("sdb: payload {} over the max {}", data.len(), self.shared.max_payload)));
        }
        let _write_guard = lock(&self.state.write_lock);
        let (remote_id, expected) = {
            let inner = lock(&self.state.inner);
            if inner.closed {
                return Err(closed_error(&inner));
            }
            if !inner.opened {
                return Err(sdb_error("sdb: stream is not open"));
            }
            (inner.remote_id, inner.acks.wrapping_add(1))
        };
        self.shared.write_packet(&Message::new(CMD_WRTE, self.state.local_id, remote_id, data.to_vec()))?;
        let deadline = Instant::now() + self.shared.operation_timeout;
        let mut inner = lock(&self.state.inner);
        loop {
            if inner.acks >= expected {
                return Ok(());
            }
            if inner.closed {
                return Err(closed_error(&inner));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(sdb_error("sdb: timed out"));
            }
            let (guard, _) = self.state.cond.wait_timeout(inner, remaining).unwrap_or_else(|error| error.into_inner());
            inner = guard;
        }
    }

    pub(crate) fn write(&self, data: &[u8]) -> Result<()> {
        let limit = self.shared.max_payload() as usize;
        for chunk in data.chunks(limit) {
            self.send_chunk(chunk)?;
        }
        Ok(())
    }

    pub(crate) fn next_event(&self, timeout: Duration) -> Result<Option<StreamEvent>> {
        let deadline = Instant::now() + timeout;
        let mut inner = lock(&self.state.inner);
        loop {
            if let Some(data) = inner.inbox.pop_front() {
                inner.inbox_bytes = inner.inbox_bytes.saturating_sub(data.len());
                return Ok(Some(StreamEvent::Data(data)));
            }
            if inner.closed {
                return Ok(Some(match &inner.end_reason {
                    Some(EndReason::Device) | None => StreamEvent::Closed,
                    Some(EndReason::Lost(message)) => StreamEvent::Lost(message.clone()),
                    Some(EndReason::Failed(message)) => StreamEvent::Failed(message.clone()),
                }));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            let (guard, _) = self.state.cond.wait_timeout(inner, remaining).unwrap_or_else(|error| error.into_inner());
            inner = guard;
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.shared.remove_stream(self.state.local_id);
        let (opened, closed, remote_id) = {
            let inner = lock(&self.state.inner);
            (inner.opened, inner.closed, inner.remote_id)
        };
        if opened && !closed {
            let _ = self.shared.write_packet(&Message::new(CMD_CLSE, self.state.local_id, remote_id, Vec::new()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_inbox_overflow_answers_with_clse() {
        let mut inner = StreamInner {
            opened: true,
            closed: false,
            rejected: false,
            remote_id: 7,
            inbox: VecDeque::new(),
            inbox_bytes: MAX_INBOX_BYTES,
            acks: 0,
            end_reason: None,
        };
        let reply = match prepare_wrte(&mut inner, 3, 0, 1) {
            WrteReply::Overflow(reply) => reply,
            _ => panic!("expected overflow"),
        };
        assert_eq!(command_name(reply.command), "CLSE");
        assert_eq!(reply.arg0, 3);
        assert_eq!(reply.arg1, 7);
        assert!(inner.closed);
        assert!(matches!(inner.end_reason, Some(EndReason::Failed(_))));
        assert!(matches!(prepare_wrte(&mut inner, 3, 0, 1), WrteReply::Closed));
    }

    #[test]
    fn zero_length_frames_cannot_grow_the_inbox_without_bound() {
        let mut inner = StreamInner {
            opened: true,
            closed: false,
            rejected: false,
            remote_id: 7,
            inbox: std::iter::repeat_n(Vec::new(), MAX_INBOX_ENTRIES).collect(),
            inbox_bytes: 0,
            acks: 0,
            end_reason: None,
        };
        let reply = match prepare_wrte(&mut inner, 3, 0, 0) {
            WrteReply::Overflow(reply) => reply,
            _ => panic!("expected overflow"),
        };
        assert_eq!(command_name(reply.command), "CLSE");
        assert!(inner.closed);
        assert!(matches!(inner.end_reason, Some(EndReason::Failed(_))));
    }

    #[test]
    fn a_handshake_retries_when_the_socket_closes_early() {
        for kind in [ErrorKind::ConnectionReset, ErrorKind::BrokenPipe, ErrorKind::UnexpectedEof, ErrorKind::ConnectionAborted] {
            assert!(retryable(&io_error(std::io::Error::new(kind, "closed"))), "{kind:?}");
        }
        assert!(!retryable(&io_error(std::io::Error::new(ErrorKind::ConnectionRefused, "refused"))));
        assert!(!retryable(&sdb_error("sdb: busy")));
    }

    #[test]
    fn a_handshake_retries_after_another_client_releases_sdbd() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (first, _) = listener.accept().unwrap();
            drop(first);
            let (mut second, _) = listener.accept().unwrap();
            let request = codec::read_message(&mut second, None).unwrap();
            assert_eq!(request.command, CMD_CNXN);
            codec::write_message(&mut second, &Message::new(CMD_CNXN, 0x0200_0000, MAX_PAYLOAD, b"device::test::0\0".to_vec())).unwrap();
            thread::sleep(Duration::from_millis(100));
            drop(second);
        });
        let shared = connect_unlocked(&[address], Duration::from_secs(60)).unwrap();
        shared.shutdown();
        server.join().unwrap();
    }
}
