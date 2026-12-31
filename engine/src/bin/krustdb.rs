use krustdb_engine::{Database, FilePolicy, LogDamage, LogSync, Mode, QError, Session, SystemHost, Value, ipc, render};
use std::{
    env, error::Error,
    io::{self, IsTerminal, Write},
    net::{IpAddr, Ipv4Addr, TcpListener},
    path::Path,
    process::ExitCode,
};

#[path = "cli/debugger.rs"]
mod debugger;
#[cfg(feature = "sql")]
#[path = "cli/sql_adapter.rs"]
mod sql_adapter;

#[global_allocator]
static ALLOCATOR: krustdb_engine::memory::WorkspaceAllocator = krustdb_engine::memory::WorkspaceAllocator;

const USAGE: &str = "Usage: krustdb [SCRIPT] [--remote-files] [-l LOG | -L LOG] [-e EXPRESSION | -p PORT]
       krustdb --inspect-log LOG | --inspect-lineage LOG | --repair-log LOG
       krustdb -V | --version

  -V, --version   print the KrustDB version and exit
  -h, --help      print this help message and exit
  SCRIPT          run a .q or .k script first; its bindings stay available
  -- ARGS...      pass the remaining arguments to the script as .z.x
  -q              suppress the interactive prompt and set .z.q
  -o OFFSET       local UTC offset in hours or minutes (0N uses the host timezone)
  --listen IP     interface for -p (default 127.0.0.1, accepts IPv4 and IPv6)
  --extension FILE SYMBOL ARITY   register a trusted K function (KRUSTDB_CAPI_LIBRARY names its runtime)
  --debug         stop at lambda statements for local inspection and stepping
  -U FILE         require credentials from FILE for incoming IPC and web requests
  -P DIGITS       default floating-point display precision (0 selects full precision)
  -z ORDER        date fields use month/day/year at 0 and day/month/year at 1
  -g 0|1          release large freed buffers to the host allocator immediately in mode 1
  -C ROWS COLS    HTTP table display size (default 36 2000)
  --q41-partial-upsert  keep preceding splayed column appends after a column type error
  --q41-partition-errors  reproduce q 4.1 exec and median errors on partitioned tables
  --max-ipc-frame BYTES  maximum q IPC message size including the header (default 8388608)
  --remote-files  let IPC clients read and write files (default: local only)
  -l LOG          replay LOG, then append each request that changes state
  -L LOG          as -l, and sync each record before replying
  -e EXPRESSION   evaluate one expression and print the result in full
  -w MIB          cap the Rust heap across threads (0 means unlimited)
  -s COUNT        maximum secondary workers for parallel kernels (default 0)
  -E 1|2          allow TLS and plaintext (1), or require TLS (2) on the IPC listener
  -p PORT         serve q IPC on 127.0.0.1:PORT
  (none)          read one expression per line from standard input
  --backup-log LOG DIR  open a stopped database and back up its acknowledged history to DIR
  --inspect-log   report LOG's records and any damage, without replaying it
  --inspect-lineage  verify LOG.checkpoint and report ancestor proof space\n  --repair-log    cut a damaged LOG back to its last complete record

In a logged process, \\l with no argument checkpoints: LOG.checkpoint holds
the state, and LOG starts a new generation.";

/// `--inspect-log` and `--repair-log`: one line about the log.
fn log_tool(flag: &str, path: &str) -> Result<ExitCode, Box<dyn Error>> {
    let mut db = Database::with_host(Box::new(SystemHost::new(FilePolicy::LocalOnly)));
    let found = match if flag == "--repair-log" { db.repair_log(Path::new(path)) } else { db.inspect_log(Path::new(path)) } {
        Ok(found) => found,
        Err(e) => { eprintln!("{}", render_error(&e)); return Ok(ExitCode::FAILURE); }
    };
    let damage = match found.damage {
        None => "no damage".to_owned(),
        Some(LogDamage::Incomplete { offset }) => format!("an incomplete record at byte {offset}"),
        Some(LogDamage::Corrupt { offset }) => format!("a corrupt record at byte {offset}"),
    };
    print(&format!(
        "{path}: generation {}, {} records, valid through byte {} of {}; {damage}{}",
        found.generation, found.records, found.valid_end, found.len,
        if flag == "--repair-log" && found.damage.is_some() { format!("; cut to {} bytes", found.valid_end) } else { String::new() },
    ))?;
    Ok(if found.damage.is_some() && flag == "--inspect-log" { ExitCode::from(1) } else { ExitCode::SUCCESS })
}

/// q style: `'type`, followed by the frame when one is known.
fn render_error(error: &QError) -> String {
    match error.frame() {
        Some(frame) => format!("'{error}\n  [{frame}]"),
        None => format!("'{error}"),
    }
}

fn print(text: &str) -> io::Result<()> {
    writeln!(io::stdout().lock(), "{text}")
}

/// The console applies the session's `\c` limits to each result.
fn console(mut db: Database, mut session: Session, quiet: bool) -> Result<ExitCode, Box<dyn Error>> {
    let input = io::stdin();
    let interactive = input.is_terminal();
    loop {
        if interactive && !quiet {
            print!("{}", if session.mode() == Mode::K { "  " } else { "krustdb> " });
            io::stdout().flush()?;
        }
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 { return Ok(ExitCode::SUCCESS); }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() { continue; }
        match db.evaluate(&mut session, line) {
            Ok(Value::Unit) => {}
            Ok(value) => print(&render(&value, &session.display()))?,
            Err(e) => {
                eprintln!("{}", render_error(&e));
                if !interactive { return Ok(ExitCode::FAILURE); }
            }
        }
    }
}

fn run() -> Result<ExitCode, Box<dyn Error>> {
    use std::{ffi::OsString, path::PathBuf};
    let raw: Vec<_> = env::args_os().collect();
    let mut args = raw.iter().skip(1).peekable();
    if args.len() == 1 && args.peek().is_some_and(|s| *s == "-V" || *s == "--version") {
        println!("krustdb {}", krustdb_engine::VERSION);
        return Ok(ExitCode::SUCCESS);
    }
    if args.len() == 1 && args.peek().is_some_and(|s| *s == "-h" || *s == "--help") {
        println!("{USAGE}");
        #[cfg(feature = "sql")]
        println!("  krustdb --sql <query>   Run a read-only SQL query and print JSON\n  krustdb --column-store DIRECTORY   Read one archive SELECT per line\n  krustdb --index-archive DIRECTORY   Build scan indexes for an immutable archive");
        return Ok(ExitCode::SUCCESS);
    }
    if let [_, flag, path, dir] = raw.as_slice() && flag == "--backup-log" {
        let mut db = Database::with_host(Box::new(SystemHost::new(FilePolicy::LocalOnly)));
        db.open_existing_log(Path::new(path), LogSync::Durable)?;
        for saved in db.backup_log(Path::new(dir))? {
            println!("{}", saved.display());
        }
        return Ok(ExitCode::SUCCESS);
    }
    if let [_, flag, path] = raw.as_slice() && flag == "--inspect-lineage" {
        let mut db = Database::with_host(Box::new(SystemHost::new(FilePolicy::LocalOnly)));
        match db.inspect_lineage(Path::new(path))? {
            None => print("no checkpoint lineage")?,
            Some(u) => print(&format!(
                "generation {}, {} retained, {} lineage bytes, {} bytes remaining in v2, \
                 {} latest prefixes, {} bytes per generation at that count",
                u.generation, u.generations_retained, u.stored_bytes, u.remaining_bytes,
                u.latest_prefixes, u.next_bytes_at_latest_count,
            ))?,
        }
        return Ok(ExitCode::SUCCESS);
    }
    if let [_, flag, path] = raw.as_slice()
        && (flag == "--inspect-log" || flag == "--repair-log")
    {
        return log_tool(flag.to_str().unwrap(), path.to_str().ok_or("invalid log path")?);
    }
    #[cfg(feature = "sql")]
    if let [_, flag, path] = raw.as_slice() && flag == "--index-archive" {
        krustdb_engine::sql::archive::Archive::build_index(Path::new(path))?;
        return Ok(ExitCode::SUCCESS);
    }
    #[cfg(feature = "sql")]
    if let [_, flag, path] = raw.as_slice() && flag == "--column-store" {
        return sql_adapter::serve_archive(Path::new(path));
    }
    #[cfg(feature = "sql")]
    if let [_, flag] = raw.as_slice()
        && flag == "--sql-adapter"
    {
        return sql_adapter::serve_stdio();
    }
    #[cfg(feature = "sql")]
    if let [_, flag, query] = raw.as_slice()
        && flag == "--sql"
    {
        return sql_adapter::run_one_shot(query.to_str().ok_or("invalid UTF-8 SQL query")?);
    }
    let script = args.next_if(|s| !s.as_encoded_bytes().starts_with(b"-")).map(PathBuf::from);
    let mut script_args = Vec::<OsString>::new();
    let mut policy = FilePolicy::LocalOnly;
    let (mut expression, mut port, mut listen) = (None, None, None);
    let (mut log, mut extensions, mut workers) = (None, Vec::new(), 0);
    let mut debug = false;
    let mut workspace_mib = 0;
    let mut max_ipc_frame = None;
    let mut http_size = None;
    let mut utc_offset = None;
    let mut client_timeout = 0;
    let mut password_file = None;
    let mut week_start = 2;
    let mut q41_partition_errors = false;
    let mut q41_partial_upsert = false;
    let (mut precision, mut date_order) = (None, None);
    let (mut tls_mode, mut quiet) = (0, false);
    while let Some(arg) = args.next() {
        let mut next = || args.next().ok_or("missing option argument");
        match arg.to_str() {
            Some("--") => { script_args.extend(args.cloned()); break; }
            Some("--remote-files") => policy = FilePolicy::AllOrigins,
            Some("-C") => {
                let mut dim = || -> Result<i32, Box<dyn Error>> { Ok(next()?.to_str().ok_or("invalid HTTP size")?.parse()?) };
                http_size = Some((dim()?, dim()?));
            }
            Some("--max-ipc-frame") => max_ipc_frame = Some(next()?.to_str().ok_or("invalid frame limit")?.parse()?),
            Some("--q41-partial-upsert") => q41_partial_upsert = true,
            Some("--q41-partition-errors") => q41_partition_errors = true,
            Some("--debug") => debug = true,
            Some("-U") => password_file = Some(PathBuf::from(next()?)),
            Some("-P") => precision = Some(next()?.to_str().ok_or("invalid precision")?.parse()?),
            Some("-z") => date_order = Some(next()?.to_str().ok_or("invalid date order")?.parse()?),
            Some("-g") => {
                let mode = next()?.to_str().ok_or("invalid GC mode")?.parse::<i32>()?;
                krustdb_engine::memory::set_immediate_gc(mode != 0);
            }
            Some("-w") => workspace_mib = next()?.to_str().ok_or("invalid workspace limit")?.parse()?,
            Some("-W") => week_start = next()?.to_str().ok_or("invalid week offset")?.parse()?,
            Some("-T") => client_timeout = next()?.to_str().ok_or("invalid timeout")?.parse()?,
            Some("-o") => utc_offset = Some(next()?.to_str().ok_or("invalid UTC offset")?),
            Some("-q") => quiet = true,
            Some("-e") if expression.is_none() => expression = Some(next()?.to_str().ok_or("invalid expression")?),
            Some("-p") if port.is_none() => port = Some(next()?.to_str().ok_or("invalid port")?.parse::<u16>()?),
            Some("--listen") => listen = Some(next()?.to_str().ok_or("invalid address")?.parse::<IpAddr>()?),
            Some("-s") => workers = next()?.to_str().ok_or("invalid worker count")?.parse()?,
            Some("-E") => tls_mode = next()?.to_str().ok_or("invalid TLS mode")?.parse::<u8>()?,
            Some("-l" | "-L") if log.is_none() => {
                let mode = if arg == "-L" { LogSync::Durable } else { LogSync::Buffered };
                log = Some((PathBuf::from(next()?), mode));
            }
            Some("--extension") => {
                let file = PathBuf::from(next()?);
                let name = next()?.to_str().ok_or("invalid extension symbol")?;
                let arity = next()?.to_str().ok_or("invalid extension arity")?.parse()?;
                extensions.push((file, name, arity));
            }
            Some("-e" | "-p" | "-l" | "-L") => return Err("duplicate launch option".into()),
            _ if script.is_some() => script_args.push(arg.clone()),
            _ => { eprintln!("{USAGE}"); return Ok(ExitCode::from(2)); }
        }
    }
    krustdb_engine::memory::configure_workspace_limit(workspace_mib)?;
    if port.is_some() && expression.is_some() { return Err("choose -e or -p".into()); }
    if listen.is_some() && port.is_none() { return Err("--listen requires -p PORT".into()); }
    if tls_mode > 2 { return Err("TLS mode must be 0, 1 or 2".into()); }
    let mut db = Database::with_host(Box::new(SystemHost::new(policy)));
    #[cfg(unix)]
    if let Some(root) = std::env::var_os("KRUSTDB_PROFILE_DIR") { db.enable_profiler(Path::new(&root))?; }
    if let Some((r, c)) = http_size { db.set_http_size(r, c); }
    if let Some(size) = max_ipc_frame { db.set_ipc_frame_limit(size)?; }
    if let Some(path) = password_file { db.set_password_file(&path)?; }
    db.configure_workers(workers)?;
    db.set_client_timeout(client_timeout)?;
    db.set_week_start(week_start);
    db.set_q41_partition_errors(q41_partition_errors);
    db.set_q41_partial_upsert(q41_partial_upsert);
    if let Some(setting) = precision { db.set_initial_precision(setting); }
    if let Some(setting) = date_order { db.set_date_order(setting); }
    if let Some(setting) = utc_offset { db.set_utc_offset(setting)?; }
    db.set_launch_arguments(&raw, &script_args, script.as_deref(), quiet);
    for (file, name, arity) in extensions {
        let runtime = env::var_os("KRUSTDB_CAPI_LIBRARY").ok_or("set KRUSTDB_CAPI_LIBRARY to the trusted native runtime path")?;
        unsafe { db.register_extension(Path::new(&runtime), &file, name, arity)?; }
    }
    if debug { debugger::attach(&mut db); }
    let mut session = db.console_session();
    if let Some(script) = script
        && let Err(e) = db.load_script(&mut session, Path::new(&script))
    {
        eprintln!("{}", render_error(&e));
        return Ok(ExitCode::FAILURE);
    }
    if let Some((path, sync)) = log {
        match db.open_log(Path::new(&path), sync) {
            Ok(report) => {
                if report.truncated_bytes > 0 {
                    eprintln!("log: removed an incomplete final record ({} bytes)", report.truncated_bytes);
                }
                if report.rotated {
                    eprintln!("log: finished an interrupted checkpoint (generation {})", report.generation);
                }
            }
            Err(e) => { eprintln!("{}", render_error(&e)); return Ok(ExitCode::FAILURE); }
        }
    }
    match (expression, port) {
        (None, None) => console(db, session, quiet),
        (Some(expr), None) => match db.evaluate(&mut session, expr) {
            Ok(Value::Unit) => Ok(ExitCode::SUCCESS),
            Ok(value) => { print(&session.display().format_full(&value))?; Ok(ExitCode::SUCCESS) }
            Err(e) => { eprintln!("{}", render_error(&e)); Ok(ExitCode::FAILURE) }
        },
        (None, Some(port)) => {
            // Startup scripts can use the local console before the service starts.
            if debug { db.clear_debugger(); }
            let listener = TcpListener::bind((listen.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST)), port))?;
            eprintln!("KrustDB listening on {}", listener.local_addr()?);
            if tls_mode==0 { ipc::serve(listener, db)?; }
            else { krustdb_engine::tls::serve(listener,db,tls_mode)?; }
            Ok(ExitCode::SUCCESS)
        }
        _ => { eprintln!("{USAGE}"); Ok(ExitCode::from(2)) }
    }
}

/// Keep the large stack for deep recursion unless the operator opts in to
/// a smaller reservation. The OS may reject it before any pages are touched.
fn evaluator_stack_mib() -> Option<usize> {
    let Some(value) = env::var_os("KRUSTDB_EVAL_STACK_MIB") else { return Some(1024); };
    let size = value.to_str()?.parse().ok()?;
    (64..=1024).contains(&size).then_some(size)
}

fn main() -> ExitCode {
    let Some(mib) = evaluator_stack_mib() else {
        eprintln!("KRUSTDB_EVAL_STACK_MIB must be an integer from 64 to 1024");
        return ExitCode::from(2);
    };
    let stack = mib << 20;
    let evaluator = std::thread::Builder::new().name("krustdb".into()).stack_size(stack).spawn(move || {
        krustdb_engine::set_stack_budget(stack / 2);
        run().unwrap_or_else(|e| {
            eprintln!("'{e}");
            ExitCode::FAILURE
        })
    });
    match evaluator {
        Ok(thread) => thread.join().unwrap_or(ExitCode::FAILURE),
        Err(error) => {
            eprintln!("cannot start evaluator with a {mib} MiB stack ({error})");
            eprintln!("KRUSTDB_EVAL_STACK_MIB accepts values from 64 to 1024");
            ExitCode::FAILURE
        }
    }
}
