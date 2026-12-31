mod qpath;

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start() -> (Server, SocketAddr) {
    start_with(&["-p", "0"], None)
}

fn start_with(args: &[&str], dir: Option<&std::path::Path>) -> (Server, SocketAddr) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_krustdb"));
    if let Some(dir) = dir { command.current_dir(dir); }
    start_command(command.args(args))
}

fn start_command(command: &mut Command) -> (Server, SocketAddr) {
    let child = command
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let mut server = Server(child);
    let stderr = server.0.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(stderr).read_line(&mut line).unwrap();
        let _ = tx.send(line);
    });
    let line = rx.recv_timeout(Duration::from_secs(5)).expect("server startup");
    let addr = line.trim().strip_prefix("KrustDB listening on ").unwrap().parse().unwrap();
    (server, addr)
}

fn client(addr: SocketAddr) -> TcpStream {
    client_as(addr, "conform")
}

fn client_as(addr: SocketAddr, credentials: &str) -> TcpStream {
    client_version(addr, credentials, 3)
}

fn client_version(addr: SocketAddr, credentials: &str, version: u8) -> TcpStream {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    let handshake = format!("{credentials}{}\x00", char::from(version));
    stream.write_all(handshake.as_bytes()).unwrap();
    let mut ack = [0];
    stream.read_exact(&mut ack).unwrap();
    assert_eq!(ack, [version]);
    stream
}

fn request(kind: u8, source: &str) -> Vec<u8> {
    let mut frame = vec![1, kind, 0, 0];
    frame.extend((14 + source.len() as u32).to_le_bytes());
    frame.extend([10, 0]);
    frame.extend((source.len() as u32).to_le_bytes());
    frame.extend(source.as_bytes());
    frame
}

fn reply(stream: &mut TcpStream) -> Vec<u8> {
    reply_with_limit(stream, 4095)
}

fn reply_with_limit(stream: &mut TcpStream, maximum: usize) -> Vec<u8> {
    let mut head = [0; 8];
    stream.read_exact(&mut head).unwrap();
    assert_eq!(head[..4], [1, 2, 0, 0]);
    let len = u32::from_le_bytes(head[4..].try_into().unwrap()) as usize;
    assert!((9..=maximum).contains(&len));
    let mut frame = head.to_vec();
    frame.resize(len, 0);
    stream.read_exact(&mut frame[8..]).unwrap();
    frame
}

#[test]
fn legacy_peers_receive_a_zero_capability_acknowledgement() {
    let (_server, addr) = start();
    let mut peer = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    peer.write_all(b"guest\0").unwrap();
    let mut reply = [0xff];
    peer.read_exact(&mut reply).unwrap();
    assert_eq!(reply, [0]);
}

#[test]
fn release_protocol_fixture_accepts_fragmented_and_coalesced_requests() {
    let (_server, addr) = start();
    let mut peer = client(addr);
    peer.write_all(&request(1, r#"system"p""#)).unwrap();
    let port = reply(&mut peer);
    assert_eq!(port[8], 250);
    assert_eq!(i32::from_le_bytes(port[9..].try_into().unwrap()), i32::from(addr.port()));
    // Reference probe P2.01. Using independent complete frames also checks type/width.
    let query = [1, 1, 0, 0, 17, 0, 0, 0, 10, 0, 3, 0, 0, 0, b'1', b'+', b'1'];
    let answer = [1, 2, 0, 0, 17, 0, 0, 0, 0xf9, 2, 0, 0, 0, 0, 0, 0, 0];
    for b in query { peer.write_all(&[b]).unwrap(); }
    assert_eq!(reply(&mut peer), answer);
    peer.write_all(&[query, query].concat()).unwrap();
    assert_eq!(reply(&mut peer), answer);
    assert_eq!(reply(&mut peer), answer);
}

#[test]
fn async_publication_is_ordered_and_survives_reconnect() {
    let (_server, addr) = start();
    let mut first = client(addr);
    let mut other = client(addr);
    let mut batch = request(0, "shared:40");
    batch.extend(request(1, "shared+2"));
    first.write_all(&batch).unwrap();
    let answer = [1, 2, 0, 0, 17, 0, 0, 0, 0xf9, 42, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(reply(&mut first), answer);
    drop(first);
    other.write_all(&request(1, "1+`bad")).unwrap();
    assert_eq!(&reply(&mut other)[8..], b"\x80type\0");
    other.write_all(&request(1, "get `:somefile")).unwrap();
    assert_eq!(&reply(&mut other)[8..], b"\x80access\0");
    let mut fresh = client(addr);
    fresh.write_all(&request(1, "shared+2")).unwrap();
    assert_eq!(reply(&mut fresh), answer);
}

const TRADE: &str = "trade:([]sym:`A`B`A;px:10 20 30;qty:2 3 4)";
const QUERY: &str = "exec sum px*qty from trade where sym=`A";
const ANSWER_140: [u8; 17] = [1, 2, 0, 0, 17, 0, 0, 0, 0xf9, 140, 0, 0, 0, 0, 0, 0, 0];

#[test]
fn sync_ipc_returns_the_trade_calculation_from_a_script_or_a_request() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("setup.q"), format!("{TRADE}\n")).unwrap();
    let (_scripted, addr) = start_with(&["setup.q", "-p", "0"], Some(dir.path()));
    let mut peer = client(addr);
    peer.write_all(&request(1, QUERY)).unwrap();
    assert_eq!(reply(&mut peer), ANSWER_140);

    let (_plain, addr) = start();
    let mut peer = client(addr);
    peer.write_all(&request(0, TRADE)).unwrap();
    peer.write_all(&request(1, QUERY)).unwrap();
    assert_eq!(reply(&mut peer), ANSWER_140);
    // A table is a flipped dictionary of a symbol vector and a column list.
    peer.write_all(&request(1, "select px from trade where sym=`B")).unwrap();
    let mut table = vec![98, 0, 99, 11, 0, 1, 0, 0, 0, b'p', b'x', 0, 0, 0, 1, 0, 0, 0, 7, 0, 1, 0, 0, 0];
    table.extend(20i64.to_le_bytes());
    assert_eq!(&reply(&mut peer)[8..], table);
}

#[test]
fn each_connection_sees_its_own_handle_and_user() {
    let (_server, addr) = start();
    let mut alice = client_as(addr, "alice:secret");
    let mut bob = client_as(addr, "bob");
    let handle = |peer: &mut TcpStream| {
        peer.write_all(&request(1, ".z.w")).unwrap();
        let frame = reply(peer);
        assert_eq!(frame[8], 0xfa);
        i32::from_le_bytes(frame[9..13].try_into().unwrap())
    };
    let (a, b) = (handle(&mut alice), handle(&mut bob));
    assert_ne!(a, b);
    alice.write_all(&request(1, ".z.u")).unwrap();
    assert_eq!(&reply(&mut alice)[8..], b"\xf5alice\0");
    /*
     * A nested request runs on handle 0; the outer handle is restored after
     * success and after an error.
     */
    alice.write_all(&request(1, "0 \".z.w\"")).unwrap();
    assert_eq!(&reply(&mut alice)[8..], [0xfa, 0, 0, 0, 0]);
    alice.write_all(&request(1, "0 \"1+`x\"")).unwrap();
    assert_eq!(&reply(&mut alice)[8..], b"\x80type\0");
    assert_eq!(handle(&mut alice), a);
    alice.write_all(&request(1, "0 \"get `:file\"")).unwrap();
    assert_eq!(&reply(&mut alice)[8..], b"\x80access\0");
}

#[test]
fn remote_file_access_is_opted_into_on_the_command_line() {
    let dir = tempfile::tempdir().unwrap();
    let (_default, addr) = start_with(&["-p", "0"], Some(dir.path()));
    let mut peer = client(addr);
    peer.write_all(&request(1, "`:shared set 7")).unwrap();
    assert_eq!(&reply(&mut peer)[8..], b"\x80access\0");

    let (_open, addr) = start_with(&["--remote-files", "-p", "0"], Some(dir.path()));
    let mut peer = client(addr);
    peer.write_all(&request(1, "`:shared set 7")).unwrap();
    assert_eq!(&reply(&mut peer)[8..], b"\xf5:shared\0");
    peer.write_all(&request(1, "get `:shared")).unwrap();
    assert_eq!(&reply(&mut peer)[8..], [0xf9, 7, 0, 0, 0, 0, 0, 0, 0]);
    assert!(dir.path().join("shared").is_file());
    // Ending the process stays local-only.
    peer.write_all(&request(1, "exit 0")).unwrap();
    assert_eq!(&reply(&mut peer)[8..], b"\x80access\0");
}

#[test]
fn ints_and_timestamps_have_their_own_wire_types() {
    let (_server, addr) = start();
    let mut peer = client(addr);
    peer.write_all(&request(1, "\\c")).unwrap();
    assert_eq!(&reply(&mut peer)[8..], [6, 0, 2, 0, 0, 0, 25, 0, 0, 0, 80, 0, 0, 0]);
    peer.write_all(&request(1, ".z.p")).unwrap();
    let frame = reply(&mut peer);
    assert_eq!((frame.len(), frame[8]), (17, 0xf4));
    // Nanoseconds since 2000-01-01: any current time is well past 2020.
    let stamp = i64::from_le_bytes(frame[9..17].try_into().unwrap());
    assert!(stamp > 20 * 365 * 86_400 * 1_000_000_000, "{stamp}");
}

fn value(frame: &[u8]) -> krustdb_engine::Value {
    krustdb_engine::codec::decode_message(&frame[8..], true).unwrap().unwrap()
}

fn sync(peer: &mut TcpStream, source: &str) -> Vec<u8> {
    peer.write_all(&request(1, source)).unwrap();
    reply(peer)
}

#[test]
fn connection_handlers_see_each_handle_once() {
    use krustdb_engine::{Column, Value};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("handlers.q"), concat!(
        "opened:`int$()\n",
        "closed:`int$()\n",
        ".z.po:{opened::opened,x}\n",
        ".z.pc:{closed::closed,x}\n",
        ".z.pg:{[m] (.z.w; value m)}\n",
        ".z.ps:{[m] lastasync::m}\n",
    )).unwrap();
    let (_server, addr) = start_with(&["handlers.q", "-p", "0"], Some(dir.path()));
    let mut first = client(addr);
    let Value::List(answer) = value(&sync(&mut first, "1+1")) else { panic!() };
    let Value::Int(h1) = answer[0] else { panic!() };
    assert_eq!(answer[1], Value::Long(2));
    first.write_all(&request(0, "x:42")).unwrap();
    let Value::List(answer) = value(&sync(&mut first, "lastasync")) else { panic!() };
    assert_eq!(answer[1], Value::Vector(Column::Chars(b"x:42".to_vec().into())), "the async handler got the message");
    drop(first);

    let mut second = client(addr);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let Value::List(answer) = value(&sync(&mut second, "(opened;closed)")) else { panic!() };
        let Value::Int(h2) = answer[0] else { panic!() };
        let Value::List(lists) = &answer[1] else { panic!() };
        if lists[1] == Value::Vector(Column::Ints(vec![h1].into())) {
            assert_eq!(lists[0], Value::Vector(Column::Ints(vec![h1, h2].into())));
            break;
        }
        assert!(std::time::Instant::now() < deadline, "close handler did not run: {lists:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_functional_request_applies_its_first_item() {
    let (_server, addr) = start();
    let mut peer = client(addr);
    let mut body = vec![0, 0, 2, 0, 0, 0, 0xf5, b's', b'u', b'm', 0, 7, 0, 3, 0, 0, 0];
    for n in [1i64, 2, 3] { body.extend(n.to_le_bytes()); }
    let mut frame = vec![1, 1, 0, 0];
    frame.extend(((body.len() + 8) as u32).to_le_bytes());
    frame.extend(body);
    peer.write_all(&frame).unwrap();
    assert_eq!(&reply(&mut peer)[8..], [0xf9, 6, 0, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn a_nested_call_runs_with_the_callers_handle_and_restores_the_outer_request() {
    use krustdb_engine::Value;
    let (_b, b_addr) = start();
    let (_p, p_addr) = start();
    let mut alice = client_as(p_addr, "alice");
    let a = match value(&sync(&mut alice, ".z.w")) { Value::Int(a) => a, other => panic!("{other:?}") };
    /*
     * P calls B, B calls back to P on the same connection, P answers with the
     * context of that connection, then the outer request continues.
     */
    let source = format!("h:hopen `::{}:peer; (h \".z.w \\\"(.z.w;.z.u)\\\"\"; h; .z.w; .z.u)", b_addr.port());
    let Value::List(answer) = value(&sync(&mut alice, &source)) else { panic!() };
    let Value::Int(h) = answer[1] else { panic!("{answer:?}") };
    assert_eq!(answer[0], Value::List((vec![Value::Int(h), Value::Symbol("peer".into())]).into()));
    assert_eq!((&answer[2], &answer[3]), (&Value::Int(a), &Value::Symbol("alice".into())));
    assert_ne!(h, a);

    // An error in the nested call reaches the outer caller, whose context is intact.
    assert_eq!(&sync(&mut alice, "h \".z.w \\\"1+`a\\\"\"")[8..], b"\x80type\0");
    assert_eq!(value(&sync(&mut alice, "(.z.w;.z.u)")), Value::List((vec![Value::Int(a), Value::Symbol("alice".into())]).into()));

    // A message B sends before its response is handled before that response.
    let ordered = value(&sync(&mut alice, "r:h \"(neg .z.w) \\\"seen:1\\\"; 42\"; (r;seen)"));
    assert_eq!(ordered, Value::Vector(krustdb_engine::Column::Longs(vec![42, 1].into())));
    assert_eq!(value(&sync(&mut alice, "hclose h")), Value::Unit);
    assert_eq!(&sync(&mut alice, "h \"1\"")[8..], b"\x80domain\0");
}

#[test]
fn an_insert_in_durable_mode_survives_a_server_restart() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("setup.q"), "trade:([]sym:`A`B;px:10 20;qty:2 3)\n").unwrap();
    let args = ["setup.q", "-L", "trade.log", "-p", "0"];
    {
        let (_server, addr) = start_with(&args, Some(dir.path()));
        let mut peer = client(addr);
        assert_eq!(&sync(&mut peer, "`trade insert (`A;30;4)")[8..], [7, 0, 1, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&sync(&mut peer, "`trade insert (`A;1;`bad)")[8..], b"\x80type\0");
    }
    let (_server, addr) = start_with(&args, Some(dir.path()));
    let mut peer = client(addr);
    assert_eq!(sync(&mut peer, "exec sum px*qty from trade where sym=`A"), ANSWER_140);
}

#[test]
fn a_handlers_changes_in_durable_mode_survive_a_restart_or_are_refused() {
    use krustdb_engine::{Column, Value};
    let dir = tempfile::tempdir().unwrap();
    let args = ["-L", "handled.log", "-p", "0"];
    let shorts = |v: Vec<i16>| Value::Vector(Column::Shorts(v.into()));
    let (stamp, e) = {
        let (_server, addr) = start_with(&args, Some(dir.path()));
        let mut peer = client(addr);
        sync(&mut peer, "sym:`a`b`c;tick:{e::`sym$`c`a; t::([]s:`sym$`b`c;v:1 2); at::.z.p; 42}");
        sync(&mut peer, "bad:{p::{x,y}[`sym$`a]; 7}");
        sync(&mut peer, ".z.pg:{[x] $[x~\"tick\";tick[];x~\"bad\";bad[];value x]}");
        // The handler's writes are acknowledged with its result.
        assert_eq!(value(&sync(&mut peer, "tick")), Value::Long(42));
        /*
         * A projection holding an enumeration has no exact record, and the
         * message alone would replay without the handler: it is refused
         * and undone.
         */
        let refused = sync(&mut peer, "bad");
        assert_eq!(&refused[8..], b"\x80log: changes made by .z.pg or .z.ps have no log form\0");
        assert_eq!(&sync(&mut peer, "p")[8..], b"\x80p\0");
        (value(&sync(&mut peer, "at")), value(&sync(&mut peer, "e")))
    };
    for _ in 0..2 {
        let (_server, addr) = start_with(&args, Some(dir.path()));
        let mut peer = client(addr);
        assert_eq!(value(&sync(&mut peer, "at")), stamp);
        assert_eq!(value(&sync(&mut peer, "e")), e);
        assert_eq!(value(&sync(&mut peer, "(type e;type t`s)")), shorts(vec![20, 20]));
        assert_eq!(&sync(&mut peer, "p")[8..], b"\x80p\0");
    }
}

#[test]
fn a_compressed_request_is_expanded_before_it_is_evaluated() {
    // q clients compress large messages to remote servers.
    let (_server, addr) = start();
    let mut peer = client(addr);
    let source = format!("count \"{}\"", "abc".repeat(1000));
    let compressed = krustdb_engine::codec::compress(&request(1, &source)).expect("compressible");
    assert_eq!(compressed[2], 1);
    peer.write_all(&compressed).unwrap();
    assert_eq!(value(&reply(&mut peer)), krustdb_engine::Value::Long(3000));
}

#[test]
fn tick_handoff_keeps_the_gateway_total_across_replay_and_release() {
    use krustdb_engine::Value;
    let dir = tempfile::tempdir().unwrap();
    let role = |root: &std::path::Path, name: &str| {
        let cwd = root.join(name);
        std::fs::create_dir_all(&cwd).unwrap();
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../documentation/examples/tick").join(format!("{name}.q"));
        let (server,addr) = start_with(&[script.to_str().unwrap(),"-L","wal","--remote-files","-p","0"],Some(&cwd));
        (server,addr.port(),client(addr))
    };
    let (tp_process,tp_port,mut tp) = role(dir.path(), "tickerplant");
    let (rt_process,rt_port,mut rt) = role(dir.path(), "rdb");
    let (hd_process,hd_port,mut hd) = role(dir.path(), "hdb");
    let (gw_process,gw_port,mut gw) = role(dir.path(), "gateway");
    let (feed_process,_,mut feed) = role(dir.path(), "feed");
    fn call(c: &mut TcpStream, s: &str) -> Value {
        let frame = sync(c,s);
        krustdb_engine::codec::decode_message(&frame[8..],true).unwrap().unwrap_or_else(|e| panic!("{s}: '{e}"))
    }
    call(&mut feed,&format!("tp:hopen {tp_port}"));
    call(&mut rt,&format!("tp:hopen {tp_port};gw:hopen {gw_port}"));
    call(&mut gw,&format!("rt:hopen {rt_port};hd:hopen {hd_port}"));
    call(&mut hd,&format!("rt:hopen {rt_port}"));
    let (sub_process,_,mut sub) = role(dir.path(), "subscriber");
    call(&mut sub,&format!("tp:hopen {tp_port}"));
    let batch = ".feed.submit[tp;`b1;2025.01.01;([]sym:`A`B;px:10 20;qty:2 3)]";
    assert_eq!(call(&mut feed,batch), Value::Long(0));
    assert_eq!(call(&mut feed,batch), Value::Long(0));
    call(&mut feed,".feed.seal[tp;`s1;2025.01.01]");
    call(&mut feed,".feed.submit[tp;`b2;2025.01.02;([]sym:enlist `A;px:enlist 30;qty:enlist 4)]");
    call(&mut feed,".feed.seal[tp;`s2;2025.01.02]");
    assert_eq!(call(&mut rt,".rt.sync[tp;2]"),Value::Long(2));
    assert_eq!(call(&mut rt,".rt.sync[tp;2]"),Value::Long(4));
    assert_eq!(call(&mut sub,".sub.sync[tp;1024]"),Value::Long(4));
    assert_eq!(call(&mut sub,".sub.rows"),Value::Long(3));
    assert_eq!(&sync(&mut hd,".hdb.accept[rt;2025.01.02]")[8..],b"\x80gap\0");
    let total=".gw.total[rt;hd;`A]";
    for day in ["2025.01.01","2025.01.02"] {
        assert_eq!(call(&mut gw,total),Value::Long(140));
        call(&mut hd,&format!(".hdb.accept[rt;{day}]"));
        assert_eq!(call(&mut gw,total),Value::Long(140));
        call(&mut gw,&format!(".gw.switch[hd;{day}]"));
        assert_eq!(call(&mut gw,total),Value::Long(140));
        call(&mut rt,&format!(".rt.release[gw;{day}]"));
        assert_eq!(call(&mut gw,total),Value::Long(140));
    }
    assert_eq!(call(&mut hd,"count .hdb.days"),Value::Long(2));
    assert_eq!(call(&mut tp,"count .tp.events"),Value::Long(4));
    drop((rt_process,gw_process,tp_process,hd_process,sub_process,feed_process));
    fn restore(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let dest = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() { restore(&entry.path(),&dest); }
            else { std::fs::copy(entry.path(),dest).unwrap(); }
        }
    }
    let restored = tempfile::tempdir().unwrap();
    restore(dir.path(),restored.path());
    dir.close().unwrap();
    let (_hd,hd_port,_) = role(restored.path(),"hdb");
    let (_feed,_,_) = role(restored.path(),"feed");
    let (_sub,_,mut subscriber) = role(restored.path(),"subscriber");
    assert_eq!(call(&mut subscriber,".sub.cursor"),Value::Long(4));
    let (_tp,_,mut recovered_tp)=role(restored.path(),"tickerplant");
    let (_rt,rt_port,mut recovered_rt)=role(restored.path(),"rdb");
    let (_gw,_,mut recovered_gw)=role(restored.path(),"gateway");
    assert_eq!(call(&mut recovered_tp,"count .tp.events"),Value::Long(4));
    assert_eq!(call(&mut recovered_rt,".rt.cursor"),Value::Long(4));
    call(&mut recovered_gw,&format!("rt:hopen {rt_port};hd:hopen {hd_port}"));
    assert_eq!(call(&mut recovered_gw,total),Value::Long(140));
}

#[test]
fn http_pipelining_and_post_share_the_ipc_listener() {
    let (_server,addr)=start();
    let mut ipc=client(addr);
    value(&sync(&mut ipc,r#".z.ph:{[m]"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n",first first m}"#));
    value(&sync(&mut ipc,r#".z.pp:{[m]"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n",last first m}"#));
    let mut web=TcpStream::connect(addr).unwrap();
    web.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    web.write_all(b"GET /a HTTP/1.1\r\nHost: localhost\r\n\r\nPOST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1\r\n\r\nb").unwrap();
    let mut raw=Vec::new();
    web.read_to_end(&mut raw).unwrap();
    assert_eq!(raw,b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\naHTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\nb");
}

#[test]
fn password_hook_precedes_ack_and_preserves_colons() {
    let dir=tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("auth.q"),"opened:0\n.z.po:{opened::opened+1}\n.z.pw:{[u;p](u~`test)&p~\"a:b\"}\n").unwrap();
    let (_server,addr)=start_with(&["auth.q","-p","0"],Some(dir.path()));
    let mut denied=TcpStream::connect(addr).unwrap();
    denied.write_all(b"test:wrong\x03\0").unwrap();
    let mut byte=[0];
    assert_eq!(denied.read(&mut byte).unwrap(),0);
    let mut admitted=client_as(addr,"test:a:b");
    assert_eq!(value(&sync(&mut admitted,"opened")),krustdb_engine::Value::Long(1));
}

#[test]
fn http_uses_the_password_hook_before_running_handlers() {
    let dir=tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("auth.q"),".z.pw:{[u;p](u~`test)&p~\"a:b\"}\n.z.ph:{\"HTTP/1.1 200 OK\\r\\nContent-Length: 4\\r\\nConnection: close\\r\\n\\r\\n\",string .z.u}\n").unwrap();
    let (_server,addr)=start_with(&["auth.q","-p","0"],Some(dir.path()));
    for (header,status) in [("","401"),("Authorization: Basic dGVzdDphOmI=\r\n","200")] {
        let mut web=TcpStream::connect(addr).unwrap();
        write!(web,"GET / HTTP/1.1\r\nHost: localhost\r\n{header}\r\n").unwrap();
        let mut response=String::new();web.read_to_string(&mut response).unwrap();
        assert!(response.starts_with(&format!("HTTP/1.1 {status}")),"{response}");
        if status=="200" {assert!(response.ends_with("test"));}
    }
}

#[test]
fn deferred_responses_preserve_pipeline_order_and_peer_errors() {
    let (_server,addr)=start();
    let mut peer=client(addr);
    let mut controller=client(addr);
    peer.write_all(&request(1,"h:.z.w;-30!(::);123")).unwrap();
    peer.write_all(&request(1,"6*7")).unwrap();
    // Wait for the first peer to register its handle without racing either reader thread.
    for _ in 0..100 {
        controller.write_all(&request(1,"h")).unwrap();
        if reply(&mut controller)[8] == 0xfa { break; }
        std::thread::sleep(Duration::from_millis(5));
    }
    controller.write_all(&request(1,"-30!(h;1b;`retry)")).unwrap();
    assert_eq!(&reply(&mut peer)[8..],b"\x80retry\0");
    assert_eq!(&reply(&mut peer)[8..],[0xf9,42,0,0,0,0,0,0,0]);
    reply(&mut controller);
    peer.write_all(&request(1,"-30!(h;0b;123)")).unwrap();
    assert_eq!(reply(&mut peer)[8],0x80);
    peer.write_all(&request(1,"-30!(::);0")).unwrap();
    peer.write_all(&request(0,"-30!(.z.w;0b;7)")).unwrap();
    assert_eq!(&reply(&mut peer)[8..],[0xf9,7,0,0,0,0,0,0,0]);
}

#[test]
fn socket_table_exposes_live_transport_queue_and_typed_empty_schema() {
    let (_server, addr) = start();
    let mut peer = client(addr);
    for expr in [
        r#"(`p`f`z`n`m!("q";"t";0b;0;0))~(-38!.z.w)"#,
        "2=count -38!(.z.w;.z.w)",
        "`p`f`z`n`m~cols -38!(`int$())",
    ] {
        peer.write_all(&request(1, expr)).unwrap();
        assert_eq!(&reply(&mut peer)[8..], &[0xff, 1], "{expr}");
    }
    peer.write_all(&request(1, "-38!0i")).unwrap();
    assert_eq!(&reply(&mut peer)[8..], b"\x800 is not an ipc handle\0");
}

#[test]
fn socket_controls_preserve_width_shape_and_invalid_handle_text() {
    use krustdb_engine::Value;
    let (_server, addr) = start();
    let mut peer = client(addr);
    for expr in [
        "(type -38!.z.w)=type -38!`long$.z.w",
        "2=count -38!2#`long$.z.w",
        "`p`f`z`n`m~cols -38!(`long$())",
        "-25!((`long$());42);1b",
    ] {
        assert_eq!(value(&sync(&mut peer, expr)), Value::Bool(true), "{expr}");
    }
    for expr in ["-38!0Ni", "-38!enlist 0Ni", "-25!(enlist 0Ni;42)"] {
        assert_eq!(
            &sync(&mut peer, expr)[8..],
            b"\x80-2147483648 is not an ipc handle\0",
            "{expr}"
        );
    }
    let Value::Int(id) = value(&sync(&mut peer, ".z.w")) else {
        panic!("expected a socket handle");
    };
    let wide = (1_i64 << 32) + i64::from(id);
    for expr in [
        "-38!((`long$.z.w),4294967296+.z.w)",
        "-25!((`long$.z.w),4294967296+.z.w;42)",
        "-25!((`long$.z.w),4294967296+.z.w;::)",
    ] {
        let expected = format!("{wide} is not an ipc handle\0");
        let answer = sync(&mut peer, expr);
        assert_eq!(answer[8], 0x80);
        assert_eq!(&answer[9..], expected.as_bytes(), "{expr}");
    }
    for expr in [
        "-25!(.z.w;42)",
        "-25!(`long$.z.w;::)",
        "-38!2h",
        "-38!2#2h",
        "-25!(2#2h;42)",
    ] {
        assert_eq!(&sync(&mut peer, expr)[8..], b"\x80type\0", "{expr}");
    }
}

#[test]
fn legacy_peers_receive_type_errors_for_incompatible_nested_values_and_stay_connected() {
    let (_server, addr) = start();
    for capability in [0u8, 1, 2, 3, 4, 5, 6, 7] {
        let mut peer = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut handshake = b"legacy".to_vec();
        if capability > 0 { handshake.push(capability); }
        handshake.push(0);
        peer.write_all(&handshake).unwrap();
        let mut ack = [99];
        peer.read_exact(&mut ack).unwrap();
        assert_eq!(ack, [capability.min(6)]);
        for (expr, min) in [("([]v:enlist 0Ng)", 3), ("(1;enlist 0Np)", 1), ("(1;enlist 0Nn)", 1)] {
            peer.write_all(&request(1, expr)).unwrap();
            let response = reply(&mut peer);
            if capability < min { assert_eq!(&response[8..], b"\x80type\0"); }
            else { assert_ne!(response[8], 0x80); }
        }
        peer.write_all(&request(1, "1+1")).unwrap();
        assert_eq!(&reply(&mut peer)[8..], &[0xf9, 2, 0, 0, 0, 0, 0, 0, 0]);
    }
}

fn async_long(peer: &mut TcpStream, n: i64) {
    let mut message = [0; 17];
    peer.read_exact(&mut message).unwrap();
    assert_eq!(&message[..9], &[1, 0, 0, 0, 17, 0, 0, 0, 0xf9]);
    assert_eq!(i64::from_le_bytes(message[9..].try_into().unwrap()), n);
}

#[test]
fn broadcast_names_the_first_recipient_at_the_lowest_capability() {
    use krustdb_engine::Value;
    let (_server, addr) = start();
    let mut admin = client(addr);
    let mut older = client_version(addr, "first", 1);
    let mut newer = client_version(addr, "second", 1);
    let handle = |peer: &mut TcpStream| {
        let Value::Int(id) = value(&sync(peer, ".z.w")) else {
            panic!("expected a handle");
        };
        id
    };
    let high = handle(&mut admin);
    let first = handle(&mut older);
    let second = handle(&mut newer);
    for (a, b) in [(first, second), (second, first)] {
        let query = format!("-25!({high} {a} {b};0Ng)");
        let answer = sync(&mut admin, &query);
        assert_eq!(answer[8], 0x80);
        assert_eq!(
            &answer[9..],
            format!("type error serializing for handle {a}\0").as_bytes()
        );
    }
    for peer in [&mut older, &mut newer] {
        assert_eq!(value(&sync(peer, "42")), Value::Long(42));
    }
}

#[test]
fn duplicate_broadcast_checks_all_handles_then_reserves_all_recipients() {
    use krustdb_engine::Value;
    let (_server, addr) = start();
    let mut peer = client(addr);
    for expr in [
        "-25!((257#`long$.z.w),0W;42)",
        "-25!((257#`long$.z.w),0W;::)",
    ] {
        assert_eq!(
            &sync(&mut peer, expr)[8..],
            b"\x809223372036854775807 is not an ipc handle\0",
            "{expr}"
        );
    }
    assert_eq!(
        &sync(&mut peer, "-25!(257#.z.w;42)")[8..],
        b"\x80operation would block\0"
    );
    let expr = "-25!(2#`long$.z.w;43);-25!(enlist .z.w;::);7";
    peer.write_all(&request(1, expr)).unwrap();
    async_long(&mut peer, 43);
    async_long(&mut peer, 43);
    assert_eq!(value(&reply(&mut peer)), Value::Long(7));
}

#[test]
fn broadcast_preflights_every_handle_and_flushes_in_order() {
    let (_server, addr) = start();
    let mut first = client(addr);
    let mut second = client(addr);
    second.write_all(&request(1, "1")).unwrap();
    reply(&mut second);
    first.write_all(&request(1, "-25!((.z.H,0i);99)")).unwrap();
    assert_eq!(&reply(&mut first)[8..], b"\x800 is not an ipc handle\0");
    first.write_all(&request(1, "-25!(.z.H;42);-25!(.z.H;43);-25!(.z.H;::);7")).unwrap();
    for peer in [&mut first, &mut second] {
        async_long(peer, 42);
        async_long(peer, 43);
    }
    assert_eq!(&reply(&mut first)[8..], &[0xf9,7,0,0,0,0,0,0,0]);
}

#[test]
fn splayed_wire_reference_keeps_the_requested_relative_path() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = start_with(&["-p", "0", "--remote-files"], Some(dir.path()));
    let mut peer = client(addr);
    peer.write_all(&request(1, "`:example/ set ([]v:enlist 42);get `:example/")).unwrap();
    assert_eq!(&reply(&mut peer)[8..], b"\x62\x00\x63\x0b\x00\x01\x00\x00\x00v\x00\xf5:example/\x00");
}

#[test]
fn websocket_output_pool_charges_the_complete_frame_only() {
    use tungstenite::Message;

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("echo.q"), ".z.ws:{(neg .z.w) x}\n").unwrap();
    for budget in [64, 3, 2] {
        let (_server, addr) = start_command(
            Command::new(env!("CARGO_BIN_EXE_krustdb"))
                .args(["echo.q", "-p", "0"])
                .current_dir(dir.path())
                .env("KRUSTDB_IPC_OUTPUT_BYTES", budget.to_string()),
        );
        for message in [Message::text("x"), Message::binary(vec![0xff])] {
            let peer = TcpStream::connect(addr).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let (mut client, _) = tungstenite::client("ws://localhost/", peer).unwrap();
            client.send(message.clone()).unwrap();
            if budget >= 3 {
                let reply = client
                    .read()
                    .unwrap_or_else(|e| panic!("budget {budget}: {e}"));
                assert_eq!(reply, message);
            } else {
                match client.read() {
                    Err(tungstenite::Error::Protocol(
                        tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
                    ))
                    | Ok(Message::Close(_)) => {}
                    Err(tungstenite::Error::Io(error))
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::UnexpectedEof
                        ) => {}
                    other => panic!("expected disconnect at budget {budget}, got {other:?}"),
                }
            }
        }
    }
}

#[test]
fn fixed_table_replies_fit_a_single_exact_output_reservation() {
    let rows = 32768;
    let mut body = Vec::from(b"\x62\0\x63\x0b\0\x03\0\0\0a\0b\0c\0\0\0\x03\0\0\0".as_slice());
    for _ in 0..3 {
        body.extend([7, 0]);
        body.extend((rows as u32).to_le_bytes());
        body.extend((0..rows).flat_map(i64::to_le_bytes));
    }
    let bytes = body.len() + 8;
    for budget in [bytes, bytes - 1] {
        let (_server, addr) = start_command(
            Command::new(env!("CARGO_BIN_EXE_krustdb"))
                .args(["-p", "0"])
                .env("KRUSTDB_IPC_OUTPUT_BYTES", budget.to_string()),
        );
        let mut peer = client(addr);
        peer.write_all(&request(1, "v:til 32768;([]a:v;b:v;c:v)"))
            .unwrap();
        if budget == bytes {
            assert!(reply_with_limit(&mut peer, bytes)[8..] == body);
        } else {
            let result = peer.read(&mut [0]);
            assert!(
                matches!(result, Ok(0))
                    || result.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset)
            );
        }
        let mut other = client(addr);
        other.write_all(&request(1, "42")).unwrap();
        assert_eq!(&reply(&mut other)[8..], &[0xf9, 42, 0, 0, 0, 0, 0, 0, 0]);
    }
}

#[test]
fn configured_frame_limit_applies_to_requests_and_uncompressed_results() {
    let (_server, addr) = start_with(&["-p", "0", "--max-ipc-frame", "10485760"], None);
    let mut peer = client(addr);
    peer.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    peer.write_all(&request(1, "9437184#0x2a")).unwrap();
    let result = reply_with_limit(&mut peer, 10485760);
    assert_eq!(result.len(), 9437184 + 14);
    assert!(result[14..].iter().all(|&b| b == 42));
    peer.write_all(&request(1, "10485760#0x2a")).unwrap();
    assert_eq!(&reply(&mut peer)[8..], b"\x80limit\0");
    let mut source = String::from("42 /");
    source.extend(std::iter::repeat_n(' ', 9 * 1024 * 1024));
    peer.write_all(&request(1, &source)).unwrap();
    assert_eq!(&reply(&mut peer)[8..], &[0xf9, 42, 0, 0, 0, 0, 0, 0, 0]);
    let (_default, addr) = start();
    let mut peer = client(addr);
    peer.write_all(&request(1, "9437184#0x2a")).unwrap();
    assert_eq!(&reply(&mut peer)[8..], b"\x80limit\0");
}

#[test]
fn rollover_publishes_all_tables_before_clearing_and_retains_rows_on_failed_reload() {
    fn run(peer: &mut TcpStream, source: &str) -> Vec<u8> {
        peer.write_all(&request(1, source)).unwrap();
        reply(peer)[8..].to_vec()
    }
    let dir = tempfile::tempdir().unwrap();
    let (_hdb, addr) = start_with(&["-p","0","--remote-files"], Some(dir.path()));
    let (_denied, blocked) = start();
    let (_rdb, raddr) = start_with(&["-p","0","--remote-files"], None);
    let mut r = client(raddr);
    let mut h = client(addr);
    assert_ne!(run(&mut r, TRADE)[0], 128);
    assert_ne!(run(&mut r, "quote:([]sym:`B`A;bid:30 20)")[0], 128);
    let root = qpath::symbol(dir.path(), "/");
    let save = |port| format!(".Q.hdpf[{port};{root};2026.12.09;`sym]");
    assert_eq!(run(&mut r, &save(blocked.port())), b"\x80access\0");
    assert_eq!(run(&mut r, QUERY), ANSWER_140[8..]);
    assert_eq!(run(&mut r, &save(addr.port())), [101,0]);
    assert_eq!(run(&mut h, QUERY), ANSWER_140[8..]);
    assert_eq!(run(&mut r, "(0=count trade)&0=count quote"), [255,1]);
    assert_eq!(run(&mut r, &save(addr.port())), [101,0]);
    assert_eq!(run(&mut h, QUERY), ANSWER_140[8..]);
    assert_eq!(run(&mut h, "2=count quote"), [255,1]);
}

#[test]
fn client_execution_deadline_stops_interpreted_and_compiled_loops_and_resets() {
    let dir = tempfile::tempdir().unwrap();
    let (_server, addr) = start_with(&["-L","db.log","-T","1","-p","0"],Some(dir.path()));
    let mut peer = client(addr);
    peer.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
    peer.write_all(&request(1, "marker:42")).unwrap();
    reply(&mut peer);
    for q in ["marker:43;while[1b;1+1]", "{[n]do[n;1+1];1}[10000000000]"] {
        peer.write_all(&request(1, q)).unwrap();
        assert_eq!(&reply(&mut peer)[8..],b"\x80stop\0","{q}");
    }
    let (_upstream, remote) = start();
    peer.write_all(&request(1, &format!("h:hopen {};h \"while[1b;1+1]\"", remote.port()))).unwrap();
    assert_eq!(&reply(&mut peer)[8..],b"\x80stop\0");
    peer.write_all(&request(1, "42=marker")).unwrap();
    assert_eq!(&reply(&mut peer)[8..], [255,1]);
    peer.write_all(&request(1, r#"system"T 0";system"T""#)).unwrap();
    assert_eq!(&reply(&mut peer)[8..], [250,0,0,0,0]);
}

#[test]
fn client_error_modes_print_the_stack_and_operator_can_resume_the_server() {
    let child = Command::new(env!("CARGO_BIN_EXE_krustdb")).args(["-p","0"])
        .stdin(Stdio::piped()).stderr(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
    let mut server = Server(child);
    let mut operator = server.0.stdin.take().unwrap();
    let mut errors = BufReader::new(server.0.stderr.take().unwrap());
    let mut startup = String::new();
    errors.read_line(&mut startup).unwrap();
    let addr = startup.trim().strip_prefix("KrustDB listening on ").unwrap().parse().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in errors.lines().map_while(Result::ok) { if tx.send(line).is_err() { break; } }
    });
    let mut peer = client(addr);
    let mut second = client(addr);
    for mode in [2,1] {
        peer.write_all(&request(1, &format!(r#"system"e {mode}";f:{{x+1}};0"#))).unwrap();
        reply(&mut peer);
        peer.write_all(&request(1, "f `bad")).unwrap();
        let mut stack = Vec::new();
        loop {
            let line = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            let reached_frame = line.contains("{x+1}");
            stack.push(line);
            if reached_frame { break; }
        }
        assert!(stack.iter().any(|line| line.contains("'type")));
        if mode == 1 {
            second.write_all(&request(1,"40+2")).unwrap();
            second.set_read_timeout(Some(Duration::from_millis(150))).unwrap();
            let mut byte = [0];
            assert!(second.peek(&mut byte).is_err());
            operator.write_all(b"continue\n").unwrap();
            second.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            assert_eq!(reply(&mut second)[9],42);
        }
        assert_eq!(&reply(&mut peer)[8..],b"\x80type\0");
    }
}

#[test]
fn password_file_authenticates_new_peers_and_reloads_atomically() {
    fn denied(addr: SocketAddr, credentials: &str) {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        stream.write_all(format!("{credentials}\x03\x00").as_bytes()).unwrap();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0, "unauthenticated connection was acknowledged");
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("users");
    std::fs::write(&file, b"admin:a:b\r\nm:900150983cd24fb0d6963f7d28e17f72\ns:a9993e364706816aba3e25717850c26c9cd0d89d\n").unwrap();
    let (_server, addr) = start_with(&["-U","users","-p","0"],Some(dir.path()));
    let mut admin = client_as(addr, "admin:a:b");
    for credentials in ["m:abc","s:abc"] {
        assert_eq!(value(&sync(&mut client_as(addr, credentials), "6*7")), krustdb_engine::Value::Long(42));
    }
    denied(addr, "m:900150983cd24fb0d6963f7d28e17f72");
    denied(addr, "missing:abc");
    assert_eq!(&sync(&mut admin, r#"system"x .z.pg""#)[8..], b"\x80access\0");
    let mut web = TcpStream::connect(addr).unwrap();
    web.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    let mut response = String::new();
    web.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 401"));
    std::fs::write(&file, b"new:changed\nmalformed\n").unwrap();
    assert_eq!(sync(&mut admin,r#"system"u""#)[8],128);
    denied(addr,"new:changed");
    drop(client_as(addr,"m:abc"));
    std::fs::write(&file, b"new:changed\n").unwrap();
    assert_eq!(value(&sync(&mut admin,r#"system"u""#)),krustdb_engine::Value::Unit);
    denied(addr,"admin:a:b");
    drop(client_as(addr,"new:changed"));
    assert_eq!(value(&sync(&mut admin,"6*7")),krustdb_engine::Value::Long(42));
}

#[test]
fn launch_formatting_applies_to_cli_and_new_peer_sessions() {
    let binary = env!("CARGO_BIN_EXE_krustdb");
    let out = Command::new(binary).args(["-P","3","-e","1%7"]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout,b"0.143\n");
    let (_server, addr) = start_with(&["-P","3","-z","1","-p","0"],None);
    let mut peer = client(addr);
    assert_eq!(value(&sync(&mut peer,r#"system"P""#)),krustdb_engine::Value::Int(3));
    assert_eq!(value(&sync(&mut peer,r#""D"$"29/02/2024""#)),krustdb_engine::Value::Date(8825));
    assert_eq!(value(&sync(&mut peer,r#"system"P -1""#)),krustdb_engine::Value::Unit);
    assert_eq!(value(&sync(&mut client(addr),r#"system"P""#)),krustdb_engine::Value::Int(3));
}

#[test]
fn ipc_text_assignments_return_null_and_commit_the_binding() {
    use krustdb_engine::Value;
    let (_server, addr) = start();
    let mut peer = client(addr);
    assert_eq!(value(&sync(&mut peer, ".test.x:40")), Value::Unit);
    assert_eq!(value(&sync(&mut peer, ".test.x+:2")), Value::Unit);
    assert_eq!(value(&sync(&mut peer, ".test.x")), Value::Long(42));
    assert_eq!(value(&sync(&mut peer, "{x:41;x+1}[]")), Value::Long(42));
}

#[test]
fn ipc_namespace_changes_last_one_message_including_errors() {
    use krustdb_engine::{Sym, Value};
    let (_server, addr) = start();
    let mut peer = client(addr);
    assert_eq!(value(&sync(&mut peer, r#"system"d .scoped";a:42;system"d""#)), Value::Symbol(Sym::new(".scoped")));
    assert_eq!(value(&sync(&mut peer, r#"system"d""#)), Value::Symbol(Sym::new(".")));
    assert_eq!(value(&sync(&mut peer, ".scoped.a")), Value::Long(42));
    assert_eq!(sync(&mut peer, r#"system"d .scoped";missing"#)[8], 128);
    assert_eq!(value(&sync(&mut peer, r#"system"d""#)), Value::Symbol(Sym::new(".")));
}

#[test]
fn remote_reval_allows_in_memory_queries_and_refuses_persistent_changes() {
    let (_server, addr) = start();
    let mut peer = client(addr);
    let mut ask = |source: &str| {
        peer.write_all(&request(1, source)).unwrap();
        reply(&mut peer)[8..].to_vec()
    };
    for (restricted, ordinary) in [
        ("reval (+;1;2)", "3"),
        ("-24!(+;1;2)", "3"),
        (r#"reval parse "select from ([]a:1 2)""#, "([]a:1 2)"),
        (r#"reval parse "update b:1 from ([]a:1 2)""#, "([]a:1 2;b:1 1)"),
    ] {
        assert_eq!(ask(restricted), ask(ordinary), "{restricted}");
    }
    ask("rv:7");
    for (source, error) in [
        ("reval (:;`rv;1)", "noupdate: `. `rv"),
        (r#"reval parse "`rv set 1""#, "noupdate: `. `rv"),
        (r#"reval parse "update a:1 from `nosuch""#, "noupdate: `. `nosuch"),
        (r#"reval parse "system\"pwd\"""#, "sys"),
    ] {
        let body = ask(source);
        assert_eq!(body[0],128, "{source}: {body:?}");
        assert_eq!(&body[1..body.len()-1],error.as_bytes(),"{source}");
    }
    assert_eq!(ask("rv"), ask("7"));
    ask("rv:8");
    assert_eq!(ask("rv"), ask("8"));
}

#[test]
fn http_default_get_renders_read_only_queries_and_honors_the_valuation_hook() {
    let (_server, addr) = start();
    let mut ipc = client(addr);
    let get = |path: &str| {
        let mut web = TcpStream::connect(addr).unwrap();
        web.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write!(web, "GET /{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
        let mut response = String::new();
        web.read_to_string(&mut response).unwrap();
        response
    };
    let answer = get("?6%2A7");
    assert!(answer.starts_with("HTTP/1.1 200 OK") && answer.contains("42"), "{answer}");
    let rendered = get("?%22%3Ctag%3E%22");
    assert!(rendered.contains("&lt;tag") && !rendered.contains("<tag>"), "{rendered}");
    value(&sync(&mut ipc, "record:11"));
    assert!(get("?record%3A99").starts_with("HTTP/1.1 400 Bad Request"));
    assert_eq!(value(&sync(&mut ipc, "record")), krustdb_engine::Value::Long(11));
    value(&sync(&mut ipc, "trades:([]sym:`aa`bb;qty:1 2)"));
    let csv = get("q.csv?select%20from%20trades");
    assert!(csv.contains("Content-Type: text/comma-separated-values"), "{csv}");
    assert_eq!(csv.split_once("\r\n\r\n").unwrap().1, "sym,qty\r\naa,1\r\nbb,2");
    let xls = get("q.xls?select%20from%20trades");
    assert!(xls.contains("application/msexcel") && xls.contains("<Workbook") && xls.contains(">bb</Data>"), "{xls}");
    assert!(get("q.csv?42").starts_with("HTTP/1.1 400 Bad Request"));
    value(&sync(&mut ipc, ".h.val:{[text]count text}"));
    assert!(get("?abcdef").contains("6"));
    assert_eq!(value(&sync(&mut ipc, "type .z.ph")), krustdb_engine::Value::Short(100));
}

#[test]
fn refused_connection_keeps_the_q_network_diagnostic() {
    // The connected client reserves a local port without listening on it.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let port = client.local_addr().unwrap().port();
    let mut db = krustdb_engine::Database::new();
    let mut session = krustdb_engine::Session::default();
    let err = db.evaluate(&mut session,&format!("hopen `:127.0.0.1:{port}")).unwrap_err();
    assert_eq!(err.text(),"hop. OS reports: Connection refused");
}

#[test]
fn http_auth_hook_controls_identity_denial_custom_responses_and_basic_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let script = r#".z.pw:{[u;p](u~`test)&p~"a:b"}
.z.ac:{[req]p:first req;h:last req;$[p~"custom";(2;"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 4\r\n\r\nstop");p~"basic";(4;"");p~"bad";(99;"");p~"trap";'`failed;(h`Cookie)~"session=fixture";(1;"alice");(0;"")]}
.z.ph:{u:string .z.u;"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: ",string[count u],"\r\n\r\n",u}
"#;
    std::fs::write(dir.path().join("auth.q"), script).unwrap();
    let (_server, addr) = start_with(&["auth.q", "-p", "0"], Some(dir.path()));
    for (path, header, status, body) in [
        ("ok", "Cookie: session=fixture\r\n", "200", "alice"),
        ("ok", "", "401", ""), ("bad", "", "401", ""), ("trap", "", "401", ""),
        ("basic", "Authorization: Basic dGVzdDphOmI=\r\n", "200", "test"),
        ("basic", "", "401", ""), ("custom", "", "403", "stop"),
    ] {
        let mut peer = TcpStream::connect(addr).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write!(peer, "GET /{path} HTTP/1.1\r\nHost: localhost\r\n{header}\r\n").unwrap();
        let mut response = String::new();
        peer.read_to_string(&mut response).unwrap();
        assert!(response.starts_with(&format!("HTTP/1.1 {status}")), "{path}: {response}");
        assert_eq!(response.split_once("\r\n\r\n").unwrap().1, body);
    }
    let upgrade = "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
    for (cookie, status) in [("", "401"), ("Cookie: session=fixture\r\n", "101")] {
        let mut peer = TcpStream::connect(addr).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write!(peer, "GET /ok HTTP/1.1\r\nHost: localhost\r\n{upgrade}{cookie}\r\n").unwrap();
        let mut first = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(peer), &mut first).unwrap();
        assert!(first.starts_with(&format!("HTTP/1.1 {status}")), "{first}");
    }

}

#[test]
fn http_method_callbacks_receive_method_target_body_and_headers() {
    let (_server, addr) = start();
    let mut ipc = client(addr);
    value(&sync(&mut ipc, r#".z.pm:{[m]b:string[m 0],":",m[1],":",m[2]`Marker;"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: ",string[count b],"\r\n\r\n",b}"#));
    for (method, text) in [("PUT","prices abc"), ("PATCH","prices abc"), ("DELETE","prices"), ("OPTIONS","prices")] {
        let mut peer = TcpStream::connect(addr).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write!(peer, "{method} /prices HTTP/1.1\r\nHost: localhost\r\nMarker: x\r\nContent-Length: 3\r\n\r\nabc").unwrap();
        let mut reply = String::new();
        peer.read_to_string(&mut reply).unwrap();
        assert_eq!(reply.split_once("\r\n\r\n").unwrap().1, format!("{method}:{text}:x"));
    }
}

#[test]
fn concurrent_clients_drain_async_writes_and_close_callbacks_before_recovery() {
    use krustdb_engine::Value;
    let evaluate = |client: &mut TcpStream, source: &str| value(&sync(client, source));

    const CLIENTS: usize = 8;
    const BATCHES: usize = 32;
    let dir = tempfile::tempdir().unwrap();
    let (server, address) = start_with(&["-L", "events", "-p", "0"], Some(dir.path()));
    // Sync replies follow all queued durable fsyncs, including on slow CI disks.
    let connect = || {
        let peer = client(address);
        peer.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        peer
    };
    let mut observer = connect();
    evaluate(&mut observer,
        "opened:0#0i;closed:0#0i;counter:0;.z.po:{opened,::x};.z.pc:{closed,::x};1");
    /*
     * Admit peers before spawning workers. A failed handshake can then fail the
     * test immediately without leaving siblings waiting at a barrier.
     */
    let peers: Vec<_> = (0..CLIENTS).map(|_| connect()).collect();
    thread::scope(|scope| {
        for mut peer in peers {
            scope.spawn(move || {
                for _ in 0..BATCHES {
                    peer.write_all(&request(0, "counter+:1")).unwrap();
                }
                // A sync request on this connection follows its async writes.
                assert_eq!(evaluate(&mut peer, ".z.w in opened"), Value::Bool(true));
            });
        }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while evaluate(&mut observer, "count closed") != Value::Long(CLIENTS as i64) {
        assert!(std::time::Instant::now() < deadline, "missing or duplicate close callback");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(evaluate(&mut observer, "(asc opened)~asc closed"), Value::Bool(true));
    assert_eq!(evaluate(&mut observer, "count distinct opened"), Value::Long(CLIENTS as i64));
    let expected = Value::Long((CLIENTS * BATCHES) as i64);
    assert_eq!(evaluate(&mut observer, "counter"), expected);
    drop(server);
    let (_recovered, address) = start_with(&["-L", "events", "-p", "0"], Some(dir.path()));
    assert_eq!(evaluate(&mut client(address), "counter"), expected);
}
