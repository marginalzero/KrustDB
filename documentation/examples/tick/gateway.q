/ Keep connection handles in caller sessions. Only the routing boundary is durable.
.gw.boundary:0Nd
.gw.total:{[rt;hd;s] boundary:.gw.boundary;(hd (`.hdb.total;boundary;s))+rt (`.rt.total;boundary;s)}
.gw.switch:{[hd;d] if[d<.gw.boundary;'`stale];if[d>hd ".hdb.ready";'`unready];.gw.boundary:d;d}
