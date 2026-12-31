//! q IPC: framing, the connection hub, the listener and outbound connections.
//!
//! Each connection has a reader thread that decodes frames into events and
//! a writer thread that drains queued frames. Explicit flushes wait for the
//! writer on the evaluator thread. The engine takes events from the hub in
//! its event loop and while waiting for the response to its own sync call.
mod budget;
mod flush;
mod handles;
mod receive;
pub use flush::FlushMetrics;
use receive::read_frames;
mod web;
mod transport;
pub(crate) use transport::Stream;
use budget::{Budget, Reservation};
use crate::{Database, QError, Value, codec};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, BufReader, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::{
        Arc,
        atomic::{AtomicI32, AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::Duration,
};

const MAX_FRAME: usize = 8 * 1024 * 1024;
const CAPABILITY: u8 = 6;
const MAX_CLIENTS: usize = 64;
/// q numbers connection handles after the standard descriptors.
const FIRST_HANDLE: i32 = 4;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Default)]
pub(crate) struct Peer {
    pub(crate) address: Option<SocketAddr>,
    pub(crate) tls: Option<Value>,
}

pub(crate) enum HttpAuth {
    Basic,
    User(String),
    Response(Vec<u8>),
    Denied,
}

impl HttpAuth {
    pub(crate) fn from_value(value: Value) -> Self {
        let Value::List(items) = value else { return Self::Denied; };
        let [status, text] = &items[..] else { return Self::Denied; };
        let bytes: &[u8] = match text {
            Value::Vector(crate::Column::Chars(bytes)) => bytes,
            Value::Char(byte) => std::slice::from_ref(byte),
            _ => return Self::Denied,
        };
        match crate::ops::as_long(status) {
            Some(1) if !bytes.contains(&0) => std::str::from_utf8(bytes)
                .map_or(Self::Denied, |user| Self::User(user.to_owned())),
            Some(2) if bytes.len() <= MAX_FRAME => {
                let mut slots = [httparse::EMPTY_HEADER; 64];
                let mut response = httparse::Response::new(&mut slots);
                if matches!(response.parse(bytes), Ok(httparse::Status::Complete(_))) {
                    Self::Response(bytes.to_owned())
                } else { Self::Denied }
            }
            Some(4) if bytes.is_empty() => Self::Basic,
            _ => Self::Denied,
        }
    }
}

pub(crate) enum Event {
    HttpAuthorize { handle: i32, input: Value, peer: Peer, answer: Sender<HttpAuth> },
    Authorize { handle:i32, user:Vec<u8>, password:Vec<u8>, peer:Peer, answer:Sender<bool> },
    Connected { handle:i32, result:io::Result<(Stream,String,u8,Peer)> },
    /// An inbound connection completed its handshake.
    Opened { handle: i32, link: Link },
    /// A frame: kind 0 async, 1 sync, 2 response. The body is a value, or the
    /// text of an error (a q error response, or why the body was rejected).
    Message { handle: i32, kind: u8, body: Result<Value, String>, _capacity: Reservation, _resident: budget::Credit },
    Web { handle: i32, hook: &'static str, input: Value, result: Sender<Result<Value,String>> },
    Closed { handle: i32 },
}

impl Event {
    fn handle(&self) -> i32 {
        match self {
            Self::HttpAuthorize {handle,..} | Self::Web{handle,..} | Self::Authorize {handle,..} | Self::Connected {handle,..} | Self::Opened { handle, .. } | Self::Message { handle, .. } | Self::Closed { handle } => *handle,
        }
    }
}

/// Bound explicit flushes so a stalled peer cannot indefinitely block the evaluator.
pub(crate) fn flush_deadline() -> std::time::Instant {
    std::time::Instant::now() + Duration::from_secs(10)
}

struct Frame {
    bytes: Vec<u8>,
    _resident: budget::Credit,
}

impl Frame {
    fn reserve(mut bytes: Vec<u8>) -> io::Result<Arc<Self>> {
        if bytes.capacity() - bytes.len() > bytes.len().max(4096) {
            bytes.shrink_to_fit();
        }
        let credit = budget::OUTPUT.take(bytes.capacity())?;
        Ok(Arc::new(Self { bytes, _resident: credit }))
    }
}

enum Outgoing {
    Frame(Arc<Frame>, Reservation),
    Flush(Sender<()>),
}

/// One connection as the engine sees it.
pub(crate) struct Link {
    outbox: Sender<Outgoing>,
    budget: Arc<Budget>,
    gate: Arc<std::sync::Mutex<()>>,
    queued: Arc<AtomicUsize>,
    pub(crate) websocket: bool,
    stream: Stream,
    pub(crate) capability: u8,
    pub(crate) user: String,
    pub(crate) peer: Peer,
}

impl Link {
    fn compresses_ipc(&self) -> bool {
        !self.websocket && self.capability > 0 && self.peer.address.is_some_and(|peer| self.stream.remote(peer))
    }

    fn flush(&self, deadline: std::time::Instant) -> io::Result<()> {
        let (ack, done) = mpsc::channel();
        self.outbox.send(Outgoing::Flush(ack)).map_err(|_| io::ErrorKind::BrokenPipe)?;
        done.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).map_err(|reason| match reason {
            mpsc::RecvTimeoutError::Disconnected => io::ErrorKind::BrokenPipe.into(),
            mpsc::RecvTimeoutError::Timeout => {
                let _ = self.stream.shutdown(Shutdown::Both);
                io::ErrorKind::TimedOut.into()
            }
        })
    }

    fn enqueue(&self, frame: Vec<u8>) -> io::Result<()> {
        let result = self.budget.reserve(frame.len(), false).and_then(|permit| {
            let frame = Frame::reserve(frame)?;
            self.queued.fetch_add(1, Ordering::AcqRel);
            if self.outbox.send(Outgoing::Frame(frame, permit)).is_err() {
                self.queued.fetch_sub(1, Ordering::Release);
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            Ok(())
        });
        if result.is_err() {
            // A dropped reply would leave the peer waiting for a later request's response.
            let _ = self.stream.shutdown(Shutdown::Both);
        }
        result
    }

    /// Fast path for small synchronous replies on plain TCP connections: write
    /// directly without waking `krustdb-write` when no frames are queued behind it.
    fn send_reply(&self, frame: Vec<u8>) -> io::Result<()> {
        const DIRECT_LIMIT: usize = 16_384;
        if !self.websocket
            && frame.len() <= DIRECT_LIMIT
            && self.queued.load(Ordering::Acquire) == 0
            && let Ok(_guard) = self.gate.try_lock()
        {
            match self.stream.try_send_nowait(&frame) {
                Ok(n) if n == frame.len() => return Ok(()),
                Ok(0) => {
                    drop(_guard);
                    return self.enqueue(frame);
                }
                Ok(n) => {
                    // Hold `gate` while queuing the remainder so `krustdb-write`
                    // flushes the tail before any subsequent frame.
                    return self.enqueue(frame[n..].to_vec());
                }
                Err(err)
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.kind() == io::ErrorKind::Unsupported =>
                {
                    drop(_guard);
                    return self.enqueue(frame);
                }
                Err(err) => {
                    drop(_guard);
                    let _ = self.stream.shutdown(Shutdown::Both);
                    return Err(err);
                }
            }
        }
        self.enqueue(frame)
    }
}

/// Open connections and the events they produce.
pub struct Hub {
    pub(crate) flush_metrics: Option<Arc<FlushMetrics>>,
    pub(crate) max_frame: usize,
    events: Sender<Event>,
    incoming: Receiver<Event>,
    links: HashMap<i32, Link>,
    /// Events set aside while waiting for a response on another handle.
    deferred: VecDeque<Event>,
    next_handle: Arc<AtomicI32>,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn frame(kind: u8, body: &[u8], max: usize, capability: u8) -> io::Result<Vec<u8>> {
    let len = body
        .len()
        .checked_add(8)
        .filter(|&n| n <= codec::frame_limit(max, capability))
        .ok_or_else(|| invalid("frame exceeds limit"))?;
    let mut frame = Vec::new();
    frame.try_reserve_exact(len).map_err(io::Error::other)?;
    frame.extend([1, kind, 0, 0, 0, 0, 0, 0]);
    codec::write_length(&mut frame, len as u64).map_err(invalid)?;
    frame.extend(body);
    Ok(frame)
}

fn outbound_frame(message: Vec<u8>, compression: bool) -> Vec<u8> {
    if compression && message.len() > 2000 {
        return codec::compress(&message).unwrap_or(message);
    }
    message
}

/// Start the writer thread for a connection.
fn link(stream: Stream, user: String, capability:u8, max_frame:usize) -> io::Result<Link> {
    link_locked(stream,user,capability,max_frame,Arc::new(std::sync::Mutex::new(())))
}
fn link_locked(stream: Stream,user:String,capability:u8,max_frame:usize,gate: Arc<std::sync::Mutex<()>>) -> io::Result<Link> {
    let (outbox, frames) = mpsc::channel::<Outgoing>();
    let queued = Arc::new(AtomicUsize::new(0));
    let writer_gate = Arc::clone(&gate);
    let writer_queued = Arc::clone(&queued);
    let mut writer = stream.clone();
    thread::Builder::new().name("krustdb-write".into()).spawn(move || {
        for command in frames {
            match command {
                Outgoing::Frame(frame, _permit) => {
                    let guard = writer_gate.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let ok = writer.write_all(&frame.bytes).is_ok();
                    writer_queued.fetch_sub(1, Ordering::Release);
                    drop(guard);
                    if !ok {
                        let _ = writer.shutdown(Shutdown::Both);
                        break;
                    }
                }
                Outgoing::Flush(ack) => { let _ = ack.send(()); }
            }
        }
    })?;
    Ok(Link { outbox, budget: Arc::new(Budget::new(max_frame)), gate, queued, capability, websocket: false, peer: Peer { address: stream.peer_addr().ok(), tls: None }, stream, user })
}

/*
 * Keep the full positive domain. Zero marks an exhausted allocator,
 * never a previously issued descriptor. Network and file IDs share it.
 */
pub(crate) fn reserve_handle(next: &AtomicI32) -> io::Result<i32> {
    let mut n = next.load(Ordering::SeqCst);
    while n >= FIRST_HANDLE {
        let successor = n.checked_add(1).unwrap_or(0);
        match next.compare_exchange_weak(n, successor, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(id) => return Ok(id),
            Err(current) => n = current,
        }
    }
    Err(io::Error::other("limit"))
}

impl Hub {
    /// A fresh handle number, shared with connections so a file handle
    /// never collides with one.
    pub(crate) fn allocate(&self) -> io::Result<i32> {
        reserve_handle(&self.next_handle)
    }

    pub(crate) fn was_allocated(&self, handle: i32) -> bool {
        let next = self.next_handle.load(Ordering::SeqCst);
        handle >= FIRST_HANDLE && (next == 0 || handle < next)
    }

    pub(crate) fn new() -> Self {
        let (events, incoming) = mpsc::channel();
        Self {
            events,
            incoming,
            links: HashMap::new(),
            flush_metrics: None,
            max_frame: MAX_FRAME,
            deferred: VecDeque::new(),
            next_handle: Arc::new(AtomicI32::new(FIRST_HANDLE)),
        }
    }

    /// Resume pipelined sync requests whose predecessor has just been answered.
    pub(crate) fn resume_requests(&mut self, requests: VecDeque<Event>) {
        for event in requests.into_iter().rev() { self.deferred.push_front(event); }
    }

    /// The next event, oldest first.
    pub(crate) fn next_event(&mut self, timeout: Option<Duration>) -> Result<Option<Event>, ()> {
        if let Some(event) = self.deferred.pop_front() { return Ok(Some(event)); }
        match timeout {
            None => self.incoming.recv().map(Some).map_err(|_| ()),
            Some(wait) => match self.incoming.recv_timeout(wait) {
                Ok(event) => Ok(Some(event)),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(()),
            }
        }
    }

    /// The next event for `handle`. Events for other handles are kept, in
    /// order, for the event loop.
    pub(crate) fn wait_for(&mut self, handle: i32, deadline: Option<std::time::Instant>) -> Option<Event> {
        let matches = |e: &Event| e.handle() == handle || matches!(e, Event::Authorize { .. } | Event::HttpAuthorize { .. });
        if let Some(i) = self.deferred.iter().position(matches) { return self.deferred.remove(i); }
        loop {
            let event = match deadline {
                Some(at) => {
                    let wait = at.checked_duration_since(std::time::Instant::now())?;
                    self.incoming.recv_timeout(wait).ok()?
                }
                None => self.incoming.recv().expect("the hub keeps a sender"),
            };
            if matches(&event) { return Some(event); }
            self.deferred.push_back(event);
        }
    }

    pub(crate) fn register(&mut self, handle: i32, link: Link) {
        self.links.insert(handle, link);
    }

    pub(crate) fn link(&self, handle: i32) -> Option<&Link> {
        self.links.get(&handle)
    }

    /// Forget a connection and close its socket.
    pub(crate) fn remove(&mut self, handle: i32) -> Option<Link> {
        let link = self.links.remove(&handle)?;
        let _ = link.stream.shutdown(Shutdown::Both);
        Some(link)
    }

    pub(crate) fn send_value(&self, handle: i32, kind: u8, value: &Value) -> Result<(), QError> {
        let link = self.link(handle).ok_or_else(|| QError::os(&io::ErrorKind::NotConnected.into()))?;
        let message = codec::encode_limited(value, kind, link.capability, self.max_frame)
            .map_err(QError::from_text)?.ok_or_else(|| QError::os(&invalid("frame exceeds limit")))?;
        link.enqueue(outbound_frame(message, link.compresses_ipc())).map_err(|e| QError::os(&e))
    }

    pub(crate) fn send_websocket(&self, handle:i32, value:&Value)->io::Result<()> {
        let link=self.links.get(&handle).ok_or(io::ErrorKind::NotConnected)?;
        link.enqueue(web::outgoing(value)?)
    }

    /// Send the response to a sync request.
    pub(crate) fn respond(&self, handle: i32, answer: &Result<Value, QError>) -> io::Result<()> {
        let link = self.link(handle).ok_or(io::ErrorKind::NotConnected)?;
        let error = match answer {
            Ok(value) => match codec::encode_limited(value, 2, link.capability, self.max_frame) {
                Ok(Some(message)) => return link.send_reply(outbound_frame(message, link.compresses_ipc())),
                Ok(None) => "limit",
                Err(text) => text,
            },
            Err(error) if error.text().len() > self.max_frame - 10 => "limit",
            Err(error) => error.text(),
        };
        let message = frame(2, &codec::encode_error(error), self.max_frame, link.capability)?;
        link.send_reply(outbound_frame(message, link.compresses_ipc()))
    }

    /// Connect to another process. `credentials` is `user[:password]`.
    pub(crate) fn connect(&mut self, host: &str, port: u16, credentials: &str, secure: bool, deadline: Duration) -> io::Result<i32> {
        let handle=self.allocate()?;
        let host=host.to_owned();
        let credentials=credentials.to_owned();
        let events=self.events.clone();
        thread::Builder::new().name("krustdb-connect".into()).spawn(move||{
            let result=dial(&host,port,&credentials,secure,deadline);
            let _=events.send(Event::Connected{handle,result});
        })?;
        Ok(handle)
    }

    pub(crate) fn finish_connect(&mut self,handle:i32,socket:Stream,user:String,capability:u8,peer:Peer)->io::Result<()> {
        let max_frame = self.max_frame;
        let mut outbound = link(socket.clone(), user, capability, max_frame)?;
        outbound.peer = peer;
        self.links.insert(handle, outbound);
        let events = self.events.clone();
        thread::Builder::new().name("krustdb-read".into()).spawn(move || {
            let _ = read_frames(BufReader::new(socket), handle, &events, max_frame, capability);
            let _ = events.send(Event::Closed { handle });
        })?;
        Ok(())
    }
}

fn dial(host:&str,port:u16,credentials:&str,secure:bool,deadline:Duration)->io::Result<(Stream,String,u8,Peer)> {
        // Try each address the name resolves to, such as ::1 then 127.0.0.1.
        let mut last = io::Error::from(io::ErrorKind::NotFound);
        let mut connected = None;
        for address in (host, port).to_socket_addrs()? {
            match TcpStream::connect_timeout(&address, deadline) {
                Ok(socket) => { connected = Some(socket); break; }
                Err(error) => last = error,
            }
        }
        let socket = connected.ok_or(last)?;
        socket.set_nodelay(true)?;
        let peer = socket.peer_addr()?;
        let (mut socket, tls) = if secure {
            let (socket, status) = crate::tls::client(host,socket,deadline)?;
            (socket, Some(status))
        } else { (Stream::plain(socket, false), None) };
        let mut hello = credentials.as_bytes().to_vec();
        hello.extend([CAPABILITY, 0]);
        socket.write_all(&hello)?;
        socket.set_read_timeout(Some(deadline))?;
        let mut capability = [0];
        socket.read_exact(&mut capability).map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof => io::Error::new(io::ErrorKind::PermissionDenied, "access"),
            _ => e,
        })?;
        socket.set_read_timeout(None)?;
        Ok((socket, credentials.split(':').next().unwrap_or_default().to_owned(),capability[0].min(CAPABILITY),Peer { address: Some(peer), tls }))
}

/// Read `user[:password]` plus an optional capability byte, terminated by
/// NUL. The caller acknowledges the capability after authorization.
fn handshake(reader: &mut impl Read) -> io::Result<(Vec<u8>,Vec<u8>,u8)> {
    let mut credentials = Vec::new();
    for _ in 0..1024 {
        let mut byte = [0];
        reader.read_exact(&mut byte)?;
        if byte[0] == 0 {
            let last = credentials.last().copied().unwrap_or(0);
            let capability = if last < 32 { last.min(CAPABILITY) } else { 0 };
            if last < 32 { credentials.pop(); }
            let mut fields=credentials.splitn(2,|&b|b==b':');
            return Ok((fields.next().unwrap_or_default().to_vec(),fields.next().unwrap_or_default().to_vec(),capability));
        }
        credentials.push(byte[0]);
    }
    Err(invalid("handshake exceeds limit"))
}

fn authorize(handle:i32,user:Vec<u8>,password:Vec<u8>,peer:Peer,events:&Sender<Event>)->io::Result<String> {
    let identity=String::from_utf8_lossy(&user).into_owned();
    let (answer,rx)=mpsc::channel();
    events.send(Event::Authorize{handle,user,password,peer,answer}).map_err(io::Error::other)?;
    if rx.recv_timeout(CONNECT_TIMEOUT).unwrap_or(false) {Ok(identity)} else {Err(io::ErrorKind::PermissionDenied.into())}
}

/// Handshake, announce the connection, then read its frames.
pub(crate) fn admit(mut socket: Stream, peer: Peer, handle: i32, events: &Sender<Event>, max_frame: usize) -> io::Result<()> {
    socket.set_nodelay(true)?;
    let mut reader = BufReader::new(socket.clone());
    socket.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    let mut prefix=Vec::new();
    const METHODS: &[&[u8]] = &[b"GET ", b"POST ", b"PUT ", b"PATCH ", b"DELETE ", b"OPTIONS "];
    while METHODS.iter().any(|method| method.starts_with(&prefix)) {
        if METHODS.contains(&prefix.as_slice()) { return web::serve(socket,reader,prefix,handle,peer,events); }
        let mut b=[0]; reader.read_exact(&mut b)?;prefix.push(b[0]);
    }
    let (user,password,capability) = handshake(&mut prefix.as_slice().chain(&mut reader))?;
    let user=authorize(handle,user,password,peer.clone(),events)?;
    socket.write_all(&[capability])?;
    socket.set_read_timeout(None)?;
    let mut link = link(socket, user, capability, max_frame)?;
    link.peer = peer;
    events.send(Event::Opened { handle, link }).map_err(io::Error::other)?;
    let result = read_frames(reader, handle, events, max_frame, capability);
    let _ = events.send(Event::Closed { handle });
    result
}

/// Serve q IPC on `listener` with `db` until the process ends. Requests run
/// one at a time on this thread.
pub fn serve(listener: TcpListener, mut db: Database) -> io::Result<()> {
    db.set_listening_port(listener.local_addr()?.port());
    let (events, handles, max_frame) = db.hub().acceptor();
    let active = Arc::new(AtomicUsize::new(0));
    thread::Builder::new().name("krustdb-accept".into()).spawn(move || {
        for socket in listener.incoming() {
            let Ok(socket) = socket else { continue };
            if active.load(Ordering::SeqCst) >= MAX_CLIENTS {
                continue;
            }
            active.fetch_add(1, Ordering::SeqCst);
            let (events, handles, slot) = (events.clone(), Arc::clone(&handles), Arc::clone(&active));
            let spawned = thread::Builder::new().name("krustdb-ipc".into()).spawn(move || {
                if let Ok(handle) = reserve_handle(&handles) {
                    let peer = socket.peer_addr().ok();
                    let _ = admit(Stream::plain(socket, false), Peer { address: peer, tls: None }, handle, &events, max_frame);
                }
                slot.fetch_sub(1, Ordering::SeqCst);
            });
            if spawned.is_err() {
                active.fetch_sub(1, Ordering::SeqCst);
            }
        }
    })?;
    db.run();
    Ok(())
}

impl Hub {
    /// What the accept loop needs: a way to post events and allocate handles.
    pub(crate) fn acceptor(&self) -> (Sender<Event>, Arc<AtomicI32>, usize) {
        (self.events.clone(), Arc::clone(&self.next_handle), self.max_frame)
    }
}

#[cfg(test)]
mod compression_policy {
    use super::*;

    #[test]
    fn legacy_handshake_parses_the_user_and_defaults_to_zero_capability() {
        let (user, password, capability) = handshake(&mut &b"guest\0"[..]).unwrap();
        assert_eq!(user, b"guest");
        assert!(password.is_empty());
        assert_eq!(capability, 0);
    }

    #[test]
    fn bounded_frames_preserve_bytes_and_late_errors() {
        let data = Value::Vector(crate::Column::Longs(vec![1; 100].into()));
        let mut body = Vec::new();
        codec::encode_for(&data, &mut body, 6).unwrap();
        let size = body.len() + 8;
        for kind in 0..=2 {
            let expected = frame(kind, &body, size, 6).unwrap();
            assert_eq!(codec::encode_limited(&data, kind, 6, size), Ok(Some(expected)));
            assert_eq!(codec::encode_limited(&data, kind, 6, size - 1), Ok(None));
        }
        let mixed = Value::List(vec![data, Value::Guid([0; 16])].into());
        assert_eq!(codec::encode_limited(&mixed, 2, 2, 64), Err("type"));
        assert_eq!(codec::encode_limited(&mixed, 2, 3, 64), Ok(None));
    }

    #[test]
    fn compressed_storage_and_nested_slots_are_charged_separately_from_wire_size() {
        let original = frame(2,&vec![0x42;80000], MAX_FRAME, 3).unwrap();
        let wire = codec::compress(&original).unwrap();
        let retained = Frame::reserve(wire).unwrap();
        assert!(retained.bytes.capacity() < original.len() / 2);
        let pair = [0,0,2,0,0,0,101,0,101,0];
        let mut need = 0;
        let result = codec::decode_charged(&pair, true, Some(&mut |n| { need += n; false }));
        assert_eq!(result, Err(codec::DecodeError::Invalid("wsfull")));
        assert!(need >= 2 * size_of::<Value>());
        assert!(codec::decode_message(&pair, true).is_ok());
    }

    #[test]
    fn remote_negotiated_frames_round_trip_and_local_peers_keep_plain_frames() {
        let original = frame(2,&vec![0x42;8000], MAX_FRAME, 3).unwrap();
        for (capability,remote) in [(0,true),(3,false)] {
            assert_eq!(outbound_frame(original.clone(),capability > 0 && remote),original);
        }
        let wire = outbound_frame(original.clone(),true);
        assert_eq!(wire[2],1);
        assert_eq!(codec::decompress(&wire).unwrap(),original);
    }

    #[test]
    fn compression_requires_a_frame_larger_than_2000_bytes() {
        let boundary = frame(2, &[0x42; 1992], MAX_FRAME, 3).unwrap();
        assert_eq!(outbound_frame(boundary.clone(), true), boundary);
        let larger = frame(2, &[0x42; 1993], MAX_FRAME, 3).unwrap();
        assert_eq!(outbound_frame(larger, true)[2], 1);
    }
}

#[test]
fn shared_handle_exhaustion_never_wraps_or_reuses_ids() {
    let hub = Hub::new();
    hub.next_handle.store(i32::MAX - 1, Ordering::SeqCst);
    assert_eq!(hub.allocate().unwrap(), i32::MAX - 1);
    assert!(!hub.was_allocated(i32::MAX));
    let handles = hub.acceptor().1;
    let threads: Vec<_> = (0..8).map(|_| {
        let handles = handles.clone();
        thread::spawn(move || reserve_handle(&handles).ok())
    }).collect();
    let issued: Vec<_> = threads.into_iter().filter_map(|t| t.join().unwrap()).collect();
    assert_eq!(issued, [i32::MAX]);
    assert!(hub.allocate().is_err());
    assert!(hub.was_allocated(i32::MAX) && !hub.was_allocated(0));
}
