//! HTTP and WebSocket requests enter the engine through fixed callback names.
use super::*;
use crate::{Column, Sym};
use std::io::{BufRead, Cursor};
use tungstenite::{Message, protocol::WebSocketConfig};

fn chars(b: &[u8]) -> Value {
    Value::Vector(Column::Chars(b.to_vec().into()))
}
pub(super) fn outgoing(v: &Value) -> io::Result<Vec<u8>> {
    use tungstenite::protocol::frame::{
        FrameHeader,
        coding::{Data, OpCode},
    };

    let (kind, bytes): (_, &[u8]) = match v {
        Value::Vector(Column::Chars(s)) => (Data::Text, s),
        Value::Char(c) => (Data::Text, std::slice::from_ref(c)),
        Value::Vector(Column::Bytes(b)) => (Data::Binary, b),
        _ => return Err(invalid("type")),
    };
    if kind == Data::Text {
        std::str::from_utf8(bytes).map_err(io::Error::other)?;
    }
    /*
     * Server data messages use a single final frame with no mask. The
     * output pool charges the allocated capacity, including the header.
     */
    let header = FrameHeader {
        opcode: OpCode::Data(kind),
        ..FrameHeader::default()
    };
    let len = bytes.len() as u64;
    let mut wire = Vec::new();
    wire.try_reserve_exact(header.len(len) + bytes.len())
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    header.format(len, &mut wire).map_err(io::Error::other)?;
    wire.extend_from_slice(bytes);
    Ok(wire)
}
struct Socket<R> {
    reader: R,
    writer: Stream,
    gate: Arc<std::sync::Mutex<()>>,
}
impl<R: Read> Read for Socket<R> {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.reader.read(b)
    }
}
impl<R> Write for Socket<R> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let _guard = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.writer.write_all(b)?;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}
fn callback(
    events: &Sender<Event>,
    handle: i32,
    hook: &'static str,
    input: Value,
) -> io::Result<Result<Value, String>> {
    let (result, rx) = mpsc::channel();
    events
        .send(Event::Web {
            handle,
            hook,
            input,
            result,
        })
        .map_err(io::Error::other)?;
    rx.recv().map_err(io::Error::other)
}
fn credentials(headers: &[httparse::Header<'_>]) -> io::Result<(Vec<u8>, Vec<u8>)> {
    use base64::Engine;
    let mut fields = headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("authorization"));
    let Some(header) = fields.next() else {
        return Ok((Vec::new(), Vec::new()));
    };
    if fields.next().is_some() {
        return Err(invalid("ambiguous authorization"));
    }
    let Some(at) = header.value.iter().position(|&b| b == b' ') else {
        return Err(invalid("authorization scheme"));
    };
    if !header.value[..at].eq_ignore_ascii_case(b"Basic") {
        return Err(invalid("authorization scheme"));
    }
    let data = base64::engine::general_purpose::STANDARD
        .decode(&header.value[at + 1..])
        .map_err(io::Error::other)?;
    let Some(at) = data.iter().position(|&b| b == b':') else {
        return Err(invalid("invalid credentials"));
    };
    Ok((data[..at].to_vec(), data[at + 1..].to_vec()))
}
fn websocket(
    socket: Stream,
    reader: BufReader<Stream>,
    header: Vec<u8>,
    user: String,
    handle: i32,
    peer: Peer,
    events: &Sender<Event>,
) -> io::Result<()> {
    let gate = Arc::new(std::sync::Mutex::new(()));
    let io = Socket {
        gate: gate.clone(),
        reader: Cursor::new(header).chain(reader),
        writer: socket.clone(),
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME));
    let mut ws = tungstenite::accept_with_config(io, Some(config)).map_err(io::Error::other)?;
    socket.set_read_timeout(None)?;
    let mut link = link_locked(socket, user, 0, MAX_FRAME, gate)?;
    link.peer = peer;
    link.websocket = true;
    events
        .send(Event::Opened { handle, link })
        .map_err(io::Error::other)?;
    let result = (|| loop {
        let v = match ws.read().map_err(io::Error::other)? {
            Message::Text(t) => chars(t.as_bytes()),
            Message::Binary(b) => Value::Vector(Column::Bytes(b.to_vec().into())),
            Message::Close(_) => {
                let _ = ws.flush();
                break Ok(());
            }
            Message::Ping(_) => {
                ws.flush().map_err(io::Error::other)?;
                continue;
            }
            _ => continue,
        };
        if callback(events, handle, ".z.ws", v)?.is_err() {
            let _ = ws.close(None);
            break Ok(());
        }
    })();
    let _ = events.send(Event::Closed { handle });
    result
}
const HEADER_LIMIT: usize = 32 * 1024;

fn read_piece(
    reader: &mut impl BufRead,
    size: usize,
    out: Option<&mut Vec<u8>>,
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    if size == 0 {
        return Ok(());
    }
    let mut input = reader.take(size as u64);
    let read = if let Some(bytes) = out {
        input.read_to_end(bytes)?
    } else if size > 8192 {
        // Amortize socket reads without keeping an unused request body.
        scratch.resize(32 * 1024, 0);
        let mut left = size;
        while left > 0 {
            let n = left.min(scratch.len());
            input.read_exact(&mut scratch[..n])?;
            left -= n;
        }
        size
    } else {
        io::copy(&mut input, &mut io::sink())? as usize
    };
    if read != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// Consume exactly one HTTP/1.1 chunked body, leaving any subsequent
/// pipelined request buffered in the same reader.
fn read_chunks(
    reader: &mut impl BufRead,
    limit: usize,
    mut out: Option<&mut Vec<u8>>,
) -> io::Result<()> {
    let mut received = 0usize;
    let mut scratch = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        reader.by_ref().take(8192).read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\r\n") || !line.first().is_some_and(u8::is_ascii_hexdigit) {
            return Err(invalid("invalid chunk header"));
        }
        let httparse::Status::Complete((used, size)) =
            httparse::parse_chunk_size(&line).map_err(|_| invalid("invalid chunk size"))?
        else {
            return Err(invalid("incomplete chunk size"));
        };
        if used != line.len() || size > (limit - received) as u64 {
            return Err(invalid("invalid chunk length"));
        }
        if size == 0 {
            break;
        }
        /*
         * Grow from the received body bytes, excluding the callback's
         * target prefix. A new chunk alone can request at most 64 KiB.
         */
        let mut left = size as usize;
        while left > 0 {
            let mut n = left;
            if let Some(bytes) = out.as_deref_mut() {
                if bytes.len() == bytes.capacity() {
                    let growth = if received < 65536 {
                        received.max(left).min(65536 - received)
                    } else {
                        received.saturating_mul(3)
                    };
                    let extra = growth.min(limit - received);
                    bytes
                        .try_reserve_exact(extra)
                        .map_err(|_| io::ErrorKind::OutOfMemory)?;
                }
                n = n.min(bytes.capacity() - bytes.len());
                // Copy directly when the full piece is already buffered.
                match reader.fill_buf() {
                    Ok([]) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(data) if data.len() >= n => {
                        bytes.extend_from_slice(&data[..n]);
                        reader.consume(n);
                    }
                    Ok(_) => read_piece(reader, n, Some(bytes), &mut scratch)?,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            } else {
                read_piece(reader, n, None, &mut scratch)?;
            }
            received += n;
            left -= n;
        }
        let mut end = [0; 2];
        reader.read_exact(&mut end)?;
        if end != *b"\r\n" {
            return Err(invalid("invalid chunk terminator"));
        }
    }
    // Trailers have no role in routing, authentication, or callback headers.
    let mut trailers = Vec::new();
    loop {
        let start = trailers.len();
        reader
            .by_ref()
            .take((HEADER_LIMIT - start) as u64)
            .read_until(b'\n', &mut trailers)?;
        let line = &trailers[start..];
        if line == b"\r\n" {
            break;
        }
        if !line.ends_with(b"\r\n") {
            return Err(invalid("invalid HTTP trailers"));
        }
    }
    let mut slots = [httparse::EMPTY_HEADER; 64];
    let httparse::Status::Complete((_, fields)) = httparse::parse_headers(&trailers, &mut slots)
        .map_err(|_| invalid("invalid HTTP trailers"))?
    else {
        return Err(invalid("incomplete HTTP trailers"));
    };
    for field in fields {
        if [
            "content-length",
            "transfer-encoding",
            "host",
            "authorization",
            "connection",
            "upgrade",
        ]
        .iter()
        .any(|name| field.name.eq_ignore_ascii_case(name))
        {
            return Err(invalid("invalid HTTP trailer field"));
        }
    }
    Ok(())
}

/// Only POST, PUT and PATCH append a space and body to the callback
/// target. Other methods must still consume the entire request.
fn http_text(
    reader: &mut impl BufRead,
    method: &str,
    target: &[u8],
    len: Option<usize>,
    chunked: bool,
) -> io::Result<Value> {
    let keep = matches!(method, "POST" | "PUT" | "PATCH");
    let size = len.unwrap_or(0);
    let mut bytes = Vec::new();
    if keep {
        bytes
            .try_reserve_exact(target.len() + 1 + size)
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
        bytes.extend_from_slice(target);
        bytes.push(b' ');
    }
    let out = keep.then_some(&mut bytes);
    if chunked {
        read_chunks(reader, MAX_FRAME, out)?;
        if bytes.capacity() != bytes.len() {
            /*
             * Return tight storage to the evaluator. Shrinking large buffers
             * in place can leave substantial resident memory after bursts.
             */
            bytes = bytes.to_vec();
        }
    } else {
        read_piece(reader, size, out, &mut Vec::new())?;
    }
    Ok(if keep {
        Value::Vector(Column::Chars(bytes.into()))
    } else {
        chars(target)
    })
}

pub(super) fn serve(
    mut socket: Stream,
    mut reader: BufReader<Stream>,
    mut header: Vec<u8>,
    handle: i32,
    peer: Peer,
    events: &Sender<Event>,
) -> io::Result<()> {
    socket.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    let mut admitted = false;
    let mut identity = String::new();
    let result = (|| loop {
        while !header.ends_with(b"\r\n\r\n") {
            if header.len() >= HEADER_LIMIT {
                return Err(invalid("headers too large"));
            }
            let n = (&mut reader)
                .take((HEADER_LIMIT - header.len()) as u64)
                .read_until(b'\n', &mut header)?;
            if n == 0 {
                return Ok(());
            }
        }
        let mut slots = [httparse::EMPTY_HEADER; 64];
        let mut r = httparse::Request::new(&mut slots);
        if !r.parse(&header).map_err(io::Error::other)?.is_complete() {
            return Err(invalid("incomplete request"));
        }
        let method = r.method.unwrap_or("");
        let hook = match method {
            "GET" => ".z.ph",
            "POST" => ".z.pp",
            "OPTIONS" | "DELETE" | "PATCH" | "PUT" => ".z.pm",
            _ => {
                socket.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
                return Ok(());
            }
        };
        let mut len = None;
        let mut chunked = false;
        let mut upgrade = false;
        let mut close = r.version != Some(1);
        let mut names = Vec::new();
        let mut values = Vec::new();
        for h in r.headers.iter() {
            if h.name.eq_ignore_ascii_case("transfer-encoding") {
                if chunked || !h.value.eq_ignore_ascii_case(b"chunked") || r.version != Some(1) {
                    return Err(invalid("unsupported transfer encoding"));
                }
                chunked = true;
            }
            if h.name.eq_ignore_ascii_case("content-length") {
                if len.is_some() {
                    return Err(invalid("duplicate length"));
                }
                len = Some(
                    std::str::from_utf8(h.value)
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok())
                        .filter(|n| *n <= MAX_FRAME)
                        .ok_or_else(|| invalid("invalid length"))?,
                );
            }
            if h.name.eq_ignore_ascii_case("upgrade") {
                upgrade = h.value.eq_ignore_ascii_case(b"websocket");
            }
            if h.name.eq_ignore_ascii_case("connection") && h.value.eq_ignore_ascii_case(b"close") {
                close = true;
            }
            names.push(Sym::new(h.name));
            values.push(chars(h.value));
        }
        if chunked && len.is_some() {
            return Err(invalid("ambiguous request length"));
        }
        /*
         * A browser may reach a local listener from another website. Require
         * a matching HTTP origin before dispatching any user-defined callback.
         */
        if let Some(origin) = r
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("origin"))
        {
            let authority = origin
                .value
                .strip_prefix(b"http://")
                .or_else(|| origin.value.strip_prefix(b"https://"));
            let host = r
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case("host"));
            if !matches!((authority,host),(Some(a),Some(h)) if a.eq_ignore_ascii_case(h.value)) {
                socket.write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )?;
                return Ok(());
            }
        }
        let target = r.path.unwrap_or("/").strip_prefix('/').unwrap_or("").as_bytes();
        let dict = crate::ops::dict(crate::ops::symbols(names), Value::List(values.into())).map_err(io::Error::other)?;
        let (answer, replies) = mpsc::channel();
        let input = Value::List(vec![chars(target), dict.clone()].into());
        events.send(Event::HttpAuthorize { handle, input, peer: peer.clone(), answer }).map_err(io::Error::other)?;
        let user = match replies.recv_timeout(CONNECT_TIMEOUT).unwrap_or(HttpAuth::Denied) {
            HttpAuth::Basic => credentials(r.headers)
                .and_then(|(user, password)| authorize(handle, user, password, peer.clone(), events)),
            HttpAuth::User(user) => Ok(user),
            HttpAuth::Response(response) => { socket.write_all(&response)?; return Ok(()); }
            HttpAuth::Denied => Err(io::ErrorKind::PermissionDenied.into()),
        };
        let Ok(user) = user else {
            socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"KrustDB\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
            return Ok(());
        };
        if admitted && user != identity {
            return Err(invalid("connection identity changed"));
        }
        if upgrade {
            if admitted || method != "GET" || chunked || len.unwrap_or(0) != 0 {
                return Err(invalid("unexpected upgrade"));
            }
            return websocket(
                socket.clone(),
                reader,
                header,
                user,
                handle,
                peer,
                events,
            );
        }
        if !admitted {
            events
                .send(Event::Opened {
                    handle,
                    link: {
                        let mut connection = link(socket.clone(), user.clone(), 0, MAX_FRAME)?;
                        connection.peer = peer.clone();
                        connection
                    },
                })
                .map_err(io::Error::other)?;
            identity = user;
            admitted = true;
        }
        let text = http_text(&mut reader, method, target, len, chunked)?;
        let input = if hook == ".z.pm" {
            vec![Value::Symbol(Sym::new(method)), text, dict]
        } else { vec![text, dict] };
        let reply = callback(events, handle, hook, Value::List(input.into()))?;
        if let Ok(Value::Vector(Column::Chars(bytes))) = reply
            && let Some(split) = bytes.windows(4).position(|s| s == b"\r\n\r\n")
            && bytes.starts_with(b"HTTP/1.")
        {
            close |= bytes[..split]
                .split(|b| *b == b'\n')
                .any(|l| l.trim_ascii().eq_ignore_ascii_case(b"Connection: close"));
            socket.write_all(&bytes)?;
        } else {
            socket.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
            break Ok(());
        }
        if close {
            break Ok(());
        }
        header.clear();
    })();
    if admitted {
        let _ = events.send(Event::Closed { handle });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use tungstenite::{WebSocket, protocol::Role};

    #[test]
    fn outgoing_data_matches_the_websocket_server_at_length_boundaries() {
        let compare = |value: Value, message: Message| {
            let mut socket =
                WebSocket::from_raw_socket(Cursor::new(Vec::new()), Role::Server, None);
            socket.send(message).unwrap();
            let expected = socket.into_inner().into_inner();
            let wire = outgoing(&value).unwrap();
            assert!(wire == expected);
            assert_eq!(wire.capacity(), expected.len());
        };
        compare(Value::Char(b'X'), Message::text("X"));
        let mut rng = fastrand::Rng::with_seed(45);
        for n in [0, 1, 5, 6, 125, 126, 127, 65535, 65536, 65537, 1_000_000] {
            let mut binary = vec![0; n];
            rng.fill(&mut binary);
            compare(
                Value::Vector(Column::Bytes(binary.clone().into())),
                Message::binary(binary),
            );
            let mut text = "é".repeat(n / 2);
            if n % 2 == 1 {
                text.push('A');
            }
            compare(chars(text.as_bytes()), Message::text(text));
        }
        for value in [Value::Char(255), chars(&[b'a', 0x80])] {
            let error = outgoing(&value).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Other);
            assert!(error.get_ref().unwrap().is::<std::str::Utf8Error>());
        }
        assert_eq!(outgoing(&Value::Byte(42)).unwrap_err().to_string(), "type");
    }

    #[test]
    fn callback_text_consumes_exactly_one_body_for_every_method() {
        for method in ["GET", "DELETE", "OPTIONS", "POST", "PUT", "PATCH"] {
            let include = matches!(method, "POST" | "PUT" | "PATCH");
            for content in [b"".as_slice(), b"a\0\xffb", &[42; 8193]] {
                for chunked in [false, true] {
                    let mut request = Vec::new();
                    if chunked {
                        for piece in content.chunks(256) {
                            write!(request, "{:x}\r\n", piece.len()).unwrap();
                            request.extend_from_slice(piece);
                            request.extend_from_slice(b"\r\n");
                        }
                        request.extend_from_slice(b"0\r\nMarker: x\r\n\r\n");
                    } else {
                        request.extend_from_slice(content);
                    }
                    request.extend_from_slice(b"GET /next");
                    let mut expected = b"prices".to_vec();
                    if include {
                        expected.push(b' ');
                        expected.extend_from_slice(content);
                    }
                    let length = (!chunked).then_some(content.len());
                    for capacity in [1, 1500, 16384] {
                        let mut reader = BufReader::with_capacity(capacity, request.as_slice());
                        let text =
                            http_text(&mut reader, method, b"prices", length, chunked).unwrap();
                        assert_eq!(text, chars(&expected));
                        let mut rest = Vec::new();
                        reader.read_to_end(&mut rest).unwrap();
                        assert_eq!(rest, b"GET /next");
                    }
                }
            }
            let error = http_text(&mut &b"short"[..], method, b"", Some(6), false).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
            assert!(http_text(&mut &b"3\r\nab"[..], method, b"", None, true).is_err());
            assert!(http_text(&mut &b"800001\r\n"[..], method, b"", None, true).is_err());
        }
    }

    #[test]
    fn buffered_callback_chunks_retry_interrupts_and_skip_extra_reads() {
        struct Input<'a> {
            data: &'a [u8],
            interrupt: bool,
            body_reads: usize,
        }
        impl Read for Input<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.data.starts_with(&[255]) {
                    self.body_reads += 1;
                }
                self.data.read(buf)
            }
        }
        impl BufRead for Input<'_> {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if self.interrupt && self.data.starts_with(&[255]) {
                    self.interrupt = false;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(self.data)
            }

            fn consume(&mut self, n: usize) {
                self.data = &self.data[n..];
            }
        }

        // Each body begins with 255. Header and terminator reads remain unrestricted.
        let mut reader = Input {
            data: b"3\r\n\xff\0X\r\n2\r\n\xffY\r\n0\r\n\r\nNEXT",
            interrupt: true,
            body_reads: 0,
        };
        let text = http_text(&mut reader, "POST", b"prices", None, true).unwrap();
        assert_eq!(text, chars(b"prices \xff\0X\xffY"));
        assert_eq!(reader.data, b"NEXT");
        assert_eq!(reader.body_reads, 0);
        assert!(!reader.interrupt);
    }

    #[test]
    fn chunk_growth_counts_only_body_bytes_and_returns_compact_data() {
        for n in [65536, 65537, MAX_FRAME] {
            let mut request = format!("1\r\nx\r\n{:x}\r\n", n - 1).into_bytes();
            request.resize(request.len() + n - 1, 255);
            request.extend_from_slice(b"\r\n0\r\n\r\nNEXT");
            let mut reader = request.as_slice();
            let text = http_text(&mut reader, "POST", b"prices", None, true).unwrap();
            let Value::Vector(Column::Chars(bytes)) = text else {
                panic!("expected callback text");
            };
            let bytes = bytes.into_vec();
            assert_eq!(bytes.len(), n + 7);
            assert_eq!(bytes.capacity(), bytes.len());
            assert_eq!(&bytes[..8], b"prices x");
            assert!(bytes[8..].iter().all(|b| *b == 255));
            assert_eq!(reader, b"NEXT");
        }
    }

    #[test]
    fn ignored_bodies_reuse_bounded_scratch_across_chunks() {
        let mut scratch = Vec::new();
        let input = vec![255; 384 * 1024 + 1];
        let mut reader = BufReader::with_capacity(257, input.as_slice());
        read_piece(&mut reader, 128 * 1024, None, &mut scratch).unwrap();
        let capacity = scratch.capacity();
        assert!(capacity <= 32 * 1024);
        for size in [1, 0, 256 * 1024 - 1] {
            read_piece(&mut reader, size, None, &mut scratch).unwrap();
            assert_eq!(scratch.capacity(), capacity);
        }
        let mut next = Vec::new();
        reader.read_to_end(&mut next).unwrap();
        assert_eq!(next, [255]);
    }

    #[test]
    fn chunks_preserve_binary_bytes_and_the_next_request() {
        let input = b"2;example=yes\r\na\0\r\n1\r\nb\r\n0\r\nX-Note: done\r\n\r\nGET /next";
        let mut reader = BufReader::with_capacity(1, &input[..]);
        let mut body = Vec::new();
        read_chunks(&mut reader, 3, Some(&mut body)).unwrap();
        assert_eq!(body, b"a\0b");
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"GET /next");
        for input in [
            &b"4\r\ndata\r\n0\r\n\r\n"[..],
            b"2\r\nab\r\n2\r\ncd\r\n0\r\n\r\n",
            b"1\r\n",
            b"2\r\nab!\n",
            b"0\r\n",
            b"0\r\nContent-Length: 1\r\n\r\n",
            b"\r\n",
        ] {
            assert!(read_chunks(&mut &input[..], 3, Some(&mut Vec::new())).is_err());
            assert!(read_chunks(&mut &input[..], 3, None).is_err());
        }
    }
}
