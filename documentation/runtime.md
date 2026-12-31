# Runtime, Connections, and C Library

## Process and session model

The `-p` option starts the q IPC server on loopback (`127.0.0.1`). Use `--listen IP` to bind a specific interface. Without arguments the executable reads an expression per line from standard input. A script given before `-e`, `-p` or the console runs first, and its bindings remain available.

Each process has one `Database`, which holds the globals, views, opened database roots, the published database generation, open connections and the optional log. The console, each script and each IPC connection have their own `Session` with a current namespace, a q/k mode and display settings. All of them share the process’s globals.

## Host services

The engine reaches the operating system only through a `Host`: descriptor-based file access, the file policy, wall and monotonic clocks, standard output and error, process exit, the local user, the starting console size (`LINES` and `COLUMNS`), the shell and the working directory. The CLI starts a `SystemHost`. Tests use `TestHost`, which has a simulated disk, a manual clock, captured output, a recorded exit code and recorded shell commands. The simulated disk keeps synced file contents and directory entries separately from visible ones, so `SimFs::crash` shows what a publication actually made durable. `Faulty` wraps any filesystem, the real one included, to fail its next write, full disk, sync, rename or removal.

By default only local evaluation may read and write files, run shell commands or change directory. `--remote-files` extends that to IPC clients. `exit` and `\\` are always local-only. A `system` command that is not a q command (`system"ls"`) runs through `sh -c` and returns its output lines.

## Connections

`hopen 5010` or `` hopen `:host:port:user:password `` opens a connection. `h "expr"` is a synchronous call and `(neg h) "expr"` an asynchronous one. While a sync call waits, requests arriving on that same connection are served with that connection's `.z.w` and `.z.u`, then the outer request continues with its own. A message the peer sends before its response is handled before the response.

A server passes each request through `.z.pg` (sync) or `.z.ps` (async) when one is assigned, and otherwise evaluates a string or applies a list such as `` (`f;1;2) ``. `.z.po` and `.z.pc` run once when a connection opens and when its peer closes it. `\x .z.pg` restores the default. The IPC endpoint accepts text or functional list requests (compressed or uncompressed) and returns typed values or q errors. It can compress eligible remote messages larger than 2,000 bytes for peers that negotiated compression.

Use `-38!.z.H` to inspect active sockets and queued output. `-25!(handles;message)` sends one asynchronous message per handle. The server validates the handle list, checks the lowest negotiated IPC capability and reserves queue capacity before sending. `-25!(handles;::)` waits for the selected writers to drain. An explicit flush shares a ten-second deadline across its recipients.

The current IPC listener negotiates capabilities 0 through 6. Level 5 supports extended frame lengths and level 6 supports extended vector counts. Level 0 excludes timestamps and timespans. Levels below 3 exclude GUIDs. These rules also apply to nested values, table columns and projected arguments. An incompatible synchronous result returns a q type error. The client can issue another request on the same connection.

The default q IPC frame limit is 8 MiB including the header. Set `--max-ipc-frame BYTES` to change it for ordinary and decompressed q IPC messages. Each connection can queue up to 256 frames and twice the frame limit in bytes per queue. HTTP and WebSocket retain an 8 MiB limit. The `n` and `m` columns of `-38!.z.H` report outstanding output frames and bytes, including an active write. A successful flush acknowledges writes to the local transport. Use an application-level reply when a subscriber must confirm processing.

For TLS and authentication settings, see [Native TLS listener](DEPLOYMENT.md#native-tls-listener).

## C library

The `capi` crate builds `libkrustdb` with the header `capi/include/krustdb.h`, a subset of q's `k.h`. `K` objects have the `k.h` layout and reference counts (`r0`, `r1`). `k(0, "expr", (K)0)` evaluates in an engine embedded in the calling process; with arguments, the source names a function that is applied to them. A q error comes back as an object of type -128 whose `s` field holds the message. `khp`, `k(h, ...)`, `k(-h, ...)` and `kclose` call other processes through the same engine. `dot`, constructors (including `ku` for a GUID, read back with `kU`), `xD`/`xT`, `b9` and `d9` are also exported. A GUID atom is laid out as `k.h`'s is: a count of 1 and its sixteen bytes at `kG`. A small C file supplies `k`, because stable Rust cannot read C varargs.

Existing clients can keep using the `k.h` names. The header also provides descriptive aliases such as `krustdb_append_atom` (`ja`), `krustdb_append_symbol` (`js`), `krustdb_append_object` (`jk`) and `krustdb_append_vector` (`jv`). These names resolve to the original C symbols at compile time. Use the original names for dynamic symbol lookup. All four append calls can replace the destination pointer. On success, `jk` consumes one reference to the appended object and `jv` borrows the source vector.

Embedded evaluation (both `krustdb_engine::Database` and `libkrustdb`) defaults to a 1 MiB evaluator stack guard (`'stack`), so C callers need at least 2 MiB of thread stack for deep recursion (Rust embedders can adjust this with `krustdb_engine::set_stack_budget`). The standalone `krustdb` CLI defaults to a 1 GiB virtual stack with a 512 MiB guard. On hosts that reject this reservation, [set `KRUSTDB_EVAL_STACK_MIB`](DEPLOYMENT.md#evaluator-stack-on-small-hosts) to an integer from 64 to 1024. The recursion guard uses half the selected size.
