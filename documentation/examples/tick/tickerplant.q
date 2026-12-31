/ Run with -L. Every successful submit commits the envelope and its source ID.
.tp.schema:([]sym:`symbol$();px:`long$();qty:`long$())
.tp.ids:`symbol$()
.tp.events:()
.tp.sealed:0Nd
.tp.open:0Nd
.tp.append:{[id;day;kind;batch] if[not -11h=type id;'`type];if[not -14h=type day;'`type];if[null day;'`date];if[not (meta batch)~meta .tp.schema;'`schema];event:(kind;day;batch);pos:.tp.ids?id;if[pos<count .tp.ids;if[not event~.tp.events pos;'`conflict];:pos];if[day<=.tp.sealed;'`sealed];if[(not null .tp.open)&not day=.tp.open;'`openday];.tp.open:day;if[kind~`seal;.tp.sealed:day;.tp.open:0Nd];.tp.events,:enlist event;.tp.ids,:id;pos}
.tp.submit:{[id;day;batch].tp.append[id;day;`trade;batch]}
.tp.seal:{[id;day].tp.append[id;day;`seal;.tp.schema]}
.tp.subscribe:{(.tp.schema;count .tp.events)}
.tp.read:{[cursor;n] if[(cursor<0)|cursor>count .tp.events;'`cursor];if[(n<0)|n>1024;'`limit];(cursor;n&(count .tp.events)-cursor) sublist .tp.events}
