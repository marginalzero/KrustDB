# Two-day tick deployment

The [feed](feed.q) sends batches to the [tickerplant](tickerplant.q). The [real-time database (RDB)](rdb.q) and the [subscriber](subscriber.q) each read the ordered events from their own saved position. Once the [historical database (HDB)](hdb.q) has published a sealed day, the [gateway](gateway.q) can advance its routing boundary. The HDB covers dates through the boundary and the RDB covers later dates.

## Run the example

Build the krustdb binary and start each role in a separate data directory. For example, from a private tickerplant data directory, run `krustdb /absolute/path/to/documentation/examples/tick/tickerplant.q -L wal -p 5010`. Use a separate port for each role. The HDB needs `--remote-files` for publication by an IPC caller. Restrict access to trusted clients.

1. Open a tickerplant handle in the feed, RDB and subscriber sessions. Submit a batch with a stable producer identifier via `.feed.submit[tp;id;date;batch]`. The columns are sym (symbol), px (long) and qty (long). Repeating an identifier with identical data returns the original position. A conflicting repeat fails.
2. Call `.rt.sync[tp;1024]` and `.sub.sync[tp;1024]` until each cursor reaches the boundary from `.tp.subscribe[]`. Each successful request commits its cursor with the changes for that page. Seal each trading date before submitting the next.
3. In the HDB session, open a handle to the RDB. Call `.hdb.accept[rt;date]`. The HDB reads the sealed batch and publishes it under history. In the gateway session call `.gw.switch[hd;date]` after publication. Only then call `.rt.release[gw;date]` in the RDB. Queries use `.gw.total[rt;hd;sym]`.
4. For a cold backup, stop writers and all role processes, copy every role directory including the HDB history tree, and restart from the copies with the same scripts. Open fresh IPC handles. A coordinated live snapshot requires an additional barrier.

## Verify the handoff

Run this [six-process test](../../../engine/tests/ipc.rs) from the repository root.

```sh
cargo test --locked -p krustdb-engine --test ipc tick_handoff
```

The test trades two units of A at 10 on day one and four at 30 on day two. The gateway must return `10 × 2 + 30 × 4 = 140` before and after publication, the routing change, release of the live rows and a cold restore. The test also checks duplicate delivery, independent cursors and rejection of a skipped date.
