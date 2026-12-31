/ A durable cursor and its rows advance together. Replayed pages are idempotent.
.rt.trade:([]day:`date$();sym:`symbol$();px:`long$();qty:`long$())
.rt.cursor:0
.rt.sealed:0Nd
.rt.days:`date$()
.rt.apply:{[pos;event] if[pos<.rt.cursor;:.rt.cursor];if[not pos=.rt.cursor;'`gap];kind:first event;day:event 1;batch:event 2;if[kind~`trade;.rt.trade,:select day:day,sym,px,qty from batch];if[kind~`seal;.rt.sealed:day;.rt.days,:day];.rt.cursor+:1;.rt.cursor}
.rt.sync:{[tp;n] start:.rt.cursor;page:tp (`.tp.read;start;n);i:0;do[count page;.rt.apply[start+i;page i];i+:1];.rt.cursor}
.rt.day:{[d] if[not d in .rt.days;'`unsealed];select sym,px,qty from .rt.trade where day=d}
.rt.total:{[boundary;s]exec sum px*qty from .rt.trade where day>boundary,sym=s}
.rt.release:{[gw;d] if[d>gw ".gw.boundary";'`unrouted];if[not d in .rt.days;'`unsealed];.rt.trade:delete from .rt.trade where day<=d;d}
