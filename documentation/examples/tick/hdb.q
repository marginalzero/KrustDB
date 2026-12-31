/ Start in a private data directory. Each sealed date is published before its ready marker.
.hdb.ready:0Nd
.hdb.publish:{[d;rows] if[d<.hdb.ready;'`sealed];if[d=.hdb.ready;:d];`trade set rows;.Q.dpft[`:history;d;`sym;`trade];.hdb.ready:d;d}
.hdb.total:{[boundary;s] if[boundary>.hdb.ready;'`stale];if[null boundary;:0];sum {.hdb.daytotal[x;y]}[;s] each .hdb.days where .hdb.days<=boundary}
.hdb.days:`date$()
.hdb.daytotal:{[d;s] path:hsym `$"history/",string[d],"/trade/";t:get path;exec sum px*qty from t where sym=s}
.hdb.accept:{[rt;d] days:rt ".rt.days";eligible:days where days<=d;if[not d in eligible;'`unsealed];if[not all (eligible except enlist d) in .hdb.days;'`gap];if[d in .hdb.days;:d];rows:rt (`.rt.day;d);.hdb.publish[d;rows];.hdb.days,:d;d}
