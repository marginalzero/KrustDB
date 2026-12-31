/ Independent durable reader.
.sub.cursor:0
.sub.rows:0
.sub.sync:{[tp;n] page:tp (`.tp.read;.sub.cursor;n);i:0;do[count page;e:page i;if[(first e)~`trade;.sub.rows+:count e 2];i+:1];.sub.cursor+:count page;.sub.cursor}
