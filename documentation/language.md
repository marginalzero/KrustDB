# Language, Values, and Array Operations

KrustDB evaluates a q and k subset including lambdas, table literals, qSQL, joins, and functional queries. The [qualification report](roadmap/QUALIFICATION.md) tracks remaining differences against kdb+ 4.1 by catalog entry.

## Expressions and lambdas

The expression subset covers literals of every simple type, vectors, general lists, assignment (including `x+:y` and `x[i],:y`), `;` sequences, `$[c;a;b]`, `'x` to signal an error, every q verb (`: + - * % & | ^ = < > <= >= <> $ , # _ ~ ! ? @ .`), and the array keywords described under [Array operations](#array-operations), plus `get`, `value`, `set`, `insert`, `delete`, `system`, `hopen`, `hclose` and `exit`. Dyadic keywords sit between their arguments (`7 mod 3`, `x in y`).

Lambdas take named (`{[a;b] a+b}`) or implicit (`{x+y}`) parameters. Names assigned with `:` in a lambda are local, `::` assigns a global (or the local of that name, when there is one), `:expr` returns early (from inside `if` and blocks too), and an undotted name resolves only in the namespace where the lambda was defined, never at the root. A lambda takes at most eight parameters (`'params`), a repeated parameter binds its first argument, `.z.s` is the running lambda, and recursion a thousand levels deep fits: the CLI evaluates on a thread with a 1 GB stack reservation, and embedders can raise the per-thread limit with `set_stack_budget`.

The evaluator also covers `if[c;…]`, `do[n;…]`, `while[c;…]`, `[a;b]` blocks, holes in lists (`(1;;3)` projects `enlist`), compositions (`'[f;g]`, `(neg abs::)`), the unary forms of verbs (`+:`, `#:`), table, keyed-table and dictionary literals (`([]a;b)`, `([]1 2)`, `([a:1;b:2])`), `select … from … where …`, grouped `select` and `exec`, updates, deletes, joins and functional queries.

```q
trade:([]sym:`A`B`A;px:10 20 30;qty:2 3 4)
exec sum px*qty from trade where sym=`A   / 140
`trade insert (`C;40;5)                    / ,3
```

## Values

| Type | Literals |
|---|---|
| boolean, byte, short, int, long | `1b` `101b` · `0x2a` `0x0102` · `5h` · `5i` · `42` |
| real, float | `1.5e` `2e` · `1.5` `2f` `1e10` |
| char, symbol, guid | `"a"` `"ab"` · `` `a`` `` `a`b`` · `0Ng` |
| timestamp, month, date, datetime | `2026.12.01D10:30:00.000000000` · `2026.12m` · `2026.12.01` · `2026.12.01T10:30:00.000` |
| timespan, minute, second, time | `0D01:00:00.000000000` · `10:30` · `10:30:15` · `10:30:15.250` |

A type letter on the last item types the whole vector (`1 2 3h`, `2026.11 2026.12m`), and each type has its null and infinities (`0Nh`, `0Wd`, `0n`, `-0w`). Integer families use the minimum for null, the maximum for infinity and the minimum plus one for negative infinity. The console shows values as q does: `1.5`, `2f`, `1 2.5`, blank nulls in tables, and floats to `\P` significant digits. `type` gives q's type numbers (`type 1` is `-7h`).

`.Q.s x` is the text the console prints for `x`, and `show` prints it; `-3!x` and `.Q.s1 x` give source text that reads back as `x` (`` `a`b!1 2 ``, `+(,`a)!,1 2`). Table cells pad to their column's width, items of general lists that are dictionaries or tables print in source form, and `()` and empty dictionaries print nothing. `\P n` sets the significant digits of floats on the console, in `-3!` and in `string` (`\P 0` is 17). `\c rows cols` cuts a wider line to its first `cols-3` characters and `..`, and shows at most `rows-3` lines (rows and columns are at least 10); a table's widths come from the rows that show.

`string` gives `""` for a null, `"::"` for `::`, and a table of strings for a table. `vs` and `sv` split and join strings at a delimiter, symbols at dots and file paths at their last slash, numbers in a base or a mixed radix (`24 60 60 vs 3725`), and atoms into their big-endian bytes (`0x00 vs`) or bits (`0b vs`). `upper`, `lower`, `trim`, `ltrim` and `rtrim` work on characters, strings, symbols and lists; `md5` and `.Q.sha1` hash a string.

Temporal parts come by cast (`` `year$d ``, `` `mm$ ``, `` `dd$ ``, `` `week$ ``, `` `hh$ ``, `` `uu$ ``, `` `ss$ ``) or by dot (`d.year`, `p.minute`, `p.date`, `p.timespan`, also on table columns in queries). `.Q.addmonths` moves a date by months, running past a month's end into the next. `"D"$` and the other temporal casts read `yyyy-mm-dd`, `yyyymmdd`, `yyyy/mm/dd`, `mm/dd/yyyy` (`dd/mm/yyyy` after `\z 1`), timestamps with `T` or a space and an ignored `Z` or offset, epoch seconds, and times as digits (`"T"$"123456789"`). `\o n` sets the local time offset in hours (minutes when 24 or more), which `.z.P`, `.z.T` and the other upper-case clocks, `ltime` and `gtime` use; it starts at 0 rather than the machine's zone.

Symbols are interned: each spelling has one identity for the life of the process. A column read from disk keeps its enumeration (`` `sym$`A`B ``) with the domain it came from, so two databases can map the same index to different symbols. Enumerations compare as their symbols and travel over IPC as symbols.

`` `s#x ``, `` `u#x ``, `` `p#x `` and `` `g#x `` set an attribute after checking that the data has it (`'s-fail`, `'u-fail`); `` `#x `` removes it and `attr` reports it. Attributes travel over IPC. `x,:y` keeps an attribute while the data still has it (never `p#`), while `x,y`, take, drop and arithmetic drop it; changing an item clears every attribute but `g#`. A table or dictionary can be sorted too: `` `s#t `` marks the table and its first column, and `` `s#d `` makes a step dictionary whose lookup finds the last key at or below the one given. Attributed vectors save to and load from flat files; `u#`, `p#` and `g#` files carry q's index image after their items, which loading skips. `n#x` takes items.

Functions are values of every q function type: lambdas (100), primitives (101/102), iterators such as `(/)` (103), projections such as `f[;3]` or `(1+)` (104), compositions `'[f;g]` (105), and derived functions `f'`, `f/`, `f\`, `f':`, `f/:` and `f\:` (106–111), each with its wire form. Applying a function to fewer arguments than it takes projects it. Each, over and scan with a seed, repeat count or predicate, each-prior, each-right and each-left follow q, as do folds of three or more arguments (`{x+y*z}/[0;1 2;3 4]`), the case iterator (`0 1 0'[a;b]`), each-parallel (`':` with a unary function) and folds over dictionaries; `each`, `over`, `scan`, `prior` and `peach` work as keywords, `(sum each)` projects, and a derived function given fewer arguments than its function takes projects instead of running (`{x+y}'[1 2]`). `value` of a projection shows its elided arguments as `::`.

`name[i]:v` replaces an item of a vector, list, dictionary, table or keyed table (adding a missing key), and `name[i]+:v` applies a verb to it. The whole change is checked before it is published, so a bad index (`'length`) or value type (`'type`) leaves the old value.

Columns are shared copy-on-write buffers: copying a value shares its items, and the first change copies them. A fixed-width vector loaded from a file is a view into a read-only memory mapping, which stays valid after the file is closed, replaced or removed, until the last value using it is gone.

`keys!values` makes a dictionary; keys may repeat, and lookup finds the first. `([k:…] v:…)` or `1!t` makes a keyed table. A vector, list, dictionary or table applied to an index looks it up: `v 1`, `v 0 2`, `` d`a ``, `t 0` (a row as a dictionary), `` t`px `` (a column), `` kt`A `` (a row by key). An index that is out of range or missing gives the null of the item type. `key`, `value` and `flip` take dictionaries and tables apart.

A table column can hold any list: strings, vectors of different lengths, mixed items, dictionaries or tables (`` ([]s:`a`b;str:("ab";"cdef");m:(`x;1)) ``). `flip` accepts any column names, including repeated ones and names with spaces. Taken out of a table such a column is a general list, and general lists carry attributes like vectors (`` `s#(1;`a) ``, and `asc` of a mixed list is sorted in q's order across types). `meta` shows each column's type letter (upper case for a column of vectors, a space for mixed or empty general columns), foreign key and attribute; `keys`, `xkey`, `xcol` and `xcols` key, rename and reorder columns.

`insert` and `upsert` follow q's rules. A row is a list with one item per column, an atom for a one-column table, or a dictionary by column name in any order; a batch is a table, or a list of equal-length lists. Columns a dictionary or table leaves out are filled with nulls (a keyed upsert keeps the existing values of an existing key), and a column it adds is `'mismatch`. An empty `()` column takes the type of the first rows inserted: an atom makes it typed, a string keeps it nested. Integers widen into a numeric column, symbols enumerate into an enumerated column (`'cast` for one outside the domain), and other mismatches are `'type`. A keyed table refuses an existing key (`'insert`); `upsert` replaces it. `delimiter 0: t` writes a table as text lines.

Enumerations are values: `value e` and `` `long$e `` give their symbols and indices, `key e` the domain name, `` `sym!0 1 `` enumerates by index, `` `sym?`d `` appends missing symbols to the domain and enumerates, and joining plain symbols gives symbols. An enumeration keeps the domain it was made with; reassigning the domain variable does not change it, which differs from q.

`insert` checks the whole batch before it publishes a new table. `value` evaluates a string, reads a global or file named by a symbol, or applies the first item of a list to the rest. A failed insert changes nothing, and a reader that still holds the previous table keeps its contents. `.z.w` and `.z.u` give the current request’s handle and user. `0 "expr"` evaluates a nested request on handle 0, keeps the caller’s file-access policy, and restores the outer context afterwards. Errors carry a category, the q diagnostic, and a source position or script line when known.

## Views and namespaces

`name::expr` defines a view; at the top level it takes the rest of the line, so `v::a+1; a:2` defines `v` as `a+1; a:2`. A view is computed when first read and cached until a variable it reads changes, directly or through other views. As in q a cycle is not an error: a view read while it is being computed reads `::` there. `views[]` lists the views, `.z.b` maps each name to the views that read it, and assigning to a view’s name turns it back into a variable.

A namespace reads as a dictionary: `` value `.ns `` is `` ``a`b!(::;1;2) ``, a nested namespace is a nested dictionary, `` key ` `` lists the namespaces (q's own, then the program's in the order it made them), `` key `. `` and `` get `. `` give the root names in definition order, and `` @[`.;`a;:;5] `` assigns into one. `.a.b.c:1` fails with `'.a.b.c` while `.a.b` holds a value. `.q` takes new names, which do not become keywords; `if`, `do` and `while` cannot be assigned. `.z.vs`, when assigned, is called with the name and index after each assignment to a root global (`` (`a;()) `` for `a:1`, `` (`a;1) `` for `a[1]:2`); assignments it makes do not call it again.

## System commands and k mode

| Command | Effect |
|---|---|
| `\l path` | Load a `.q` or `.k` script, or publish every object file in a directory as a new database generation |
| `\d [.ns]` | Show or change the session namespace |
| `\` | Switch the session between q and k. `q)` or `k)` at the start of a line selects the mode for that line |
| `\b`, `\B` | List the views in the namespace, or those waiting to be recomputed |
| `\c [rows cols]` | Show or set the console size (10–2000 each). Wider or taller console output ends in `..` |
| `\P [digits]` | Show or set float display precision (at most 17) |
| `\S [seed]` | Show or set the seed of `?`'s random generator |
| `\t[:n] expr` | Run `expr` (n times) and return the elapsed milliseconds |
| `\cd [dir]` | Show or change the working directory that relative file names resolve against |
| `\\` | Exit the process |

Every syntax node keeps the byte range it was read from. `parse` returns q's parse tree (`parse "1+2"` is `(+;1;2)`, a name is a symbol, a symbol constant is enlisted, a query is its functional form), `eval` runs one, and `-4!`, `-5!` and `-6!` are q's tokenizer, parse and eval; `krustdb_engine::parse::positioned` gives the tree with each node's source range. A parse failure names what q would show and its offset in the original source: `'(` for a parenthesis left open, `'32768` for `32768h`, `'1in` for `1in 1 2`.

In k mode, q keywords such as `select` and `sum` are ordinary names (standard library members such as `.q.count` remain accessible), a newline ends a statement, and a verb with nothing on its left is its unary form (`#x` count, `,x` enlist, `-x` neg, `<x` grade, and so on). `-1 "text"` and `-2 "text"` write a line to standard output or error, and `1`/`2` write without a newline. `0N!x` shows `x` and returns it; `-8!x` and `-9!x` serialize and deserialize IPC messages. `.z.p`, `.z.d`, `.z.t`, `.z.n` and `.z.z` give the current UTC time (the upper-case forms are the same for now). `-e` prints its result in full; only the console applies the `\c` limits.

## Array operations

The kernels behind q's primitives live in `engine/src/ops`, shared by the evaluator and queries.

- **Arithmetic and promotion.** `+ - * %` extend atoms over lists and pair lists item by item (`'length` otherwise), through general lists, dictionaries (keys are united: an item on one side is kept, or negated for `-`), tables (by column name) and keyed tables (by key row). Integers compute at int or wider (`1h+1h` is `2i`, `1b+1b` is `2i`), real and float are the float types, and `%` always gives a float. Temporal arithmetic follows q: a date plus a long is a date, two dates differ by an int, a date plus a time or timespan is a timestamp, a timespan times a long is a timespan, and the rest is `'type`. Nulls propagate and integer overflow wraps (`0Wd+1` is `0Nd`).
- **Math.** `neg abs signum reciprocal floor ceiling sqrt exp log sin cos tan asin acos atan`, `div` (floor division: `7 div 0` is `0W`), `mod` (`x-y*x div y`), `xbar`, `xexp`, `xlog`. `floor` of chars and symbols lowercases them.
- **Comparison and logic.** `= <> < > <= >=` across numeric, char and temporal types (temporals of different types compare in a common unit), symbols with symbols and guids with guids. Floats are equal within q's tolerance (a relative 2⁻⁴³), so `(0.1*3)=0.3`; nulls order first. `~` matches type and shape, ignoring attributes. `& |` (also `and`, `or`) take the lesser or greater, `^` fills nulls, `not`, `any` and `all`.
- **Aggregates.** `sum prd min max avg med var svar dev sdev` skip nulls (`sum 1 0N 3` is `4`, `avg 1 0N 3` is `2f`) and give q's identities on empty input; float sums use eight accumulators, as q's do. `cov scov cor wsum wavg`, the running `sums prds maxs mins avgs deltas ratios differ`, the windows `msum mavg mmax mmin mcount mdev` (`msum` and `mavg` follow q's definition, `y-(-x)_(0*x#y),y:sums y`, including its rounding; `mmax` and `mmin` take one pass and, like `max` and `min`, keep the first of equal items, so `0.0` and `-0.0` keep their order), and `ema`. A list of rows is aggregated column by column; a table gives a dictionary.
- **Lists.** `til enlist , # _ cut sublist reverse rotate raze flip first last where fills prev next xprev`, shape take (`2 3#x`, `0N 3#x`), take and drop by key or column name, and `?[c;a;b]`.
- **Order, search and sets.** `asc desc iasc idesc rank xrank xasc xdesc` are stable and sort nulls first; `asc` marks its result sorted. `?` (find), `in`, `within`, `bin`, `binr`, `distinct`, `union`, `inter`, `except`, `group`, `cross`. Find, `in`, `distinct` and `group` compare floats exactly (`1.0 in 1.0+1e-15` is `0b`), while `=`, `~` and `differ` use the tolerance. A sorted vector is searched by binary search over its own items; other vectors through an index of first positions that is kept with the column's items, so repeated lookups build it once, and that any change to the items discards. Both give the same answers.
- **Indexing and amend.** `x@i`, `x . i` and `x[i;j]` index at depth, with an elided index (`m[;1]`) selecting everything and missing items giving nulls. `@[x;i;f]`, `@[x;i;f;y]`, `.[x;i;f]` and `.[x;i;f;y]` amend data (in place for a name), applying repeated indices in order; with a function first and three arguments they trap its errors.
- **Matching text.** `like` (`*`, `?`, `[abc]`, `[^a]`, `[a-z]`), `ss` and `ssr`.
- **Casts.** `"j"$x`, `` `long$x `` and `7h$x` convert between numeric and temporal types (rounding floating-point midpoints away from zero and saturating to the target's infinities); `` `$"text" `` makes a symbol; an upper-case letter parses text (`"J"$"42"`); `n$"text"` pads. `string` gives an atom's text.
- **Matrices.** `mmu` and `$` on float vectors and matrices, `inv` (LU decomposition with partial pivoting; a singular matrix gives nulls), and `lsq`.
- **Random.** `n?x` rolls and `-n?x` deals from a number, list, symbol width or temporal. The generator is seeded with `\S` but is not kdb+'s, so the values differ from q's.

## Repeated integer scans

Large owned long columns can retain one byte per value for repeated analytical scans if every value fits in 0–255. The original q type and data stay intact. The first eligible scan reads the original column. A subsequent scan can pay a one-time packing cost. All queries still compute their results from the values. A write detaches the derived data from the changed column.

For a full-column sum of products, if one operand already fits in bytes, a reused partner may retain two bytes per row when all its values are in 0–65,535. Both representations share the same budget. For example, ten million qualifying prices add 20 MB of retained data. A one-off or frequently updated column may never recover the conversion cost.

The process-wide packed payload budget defaults to 64 MiB. Set `KRUSTDB_SCAN_BYTES` to a byte count before startup, or use `KRUSTDB_SCAN_BYTES=0` to disable packing. Mapped columns, columns shorter than 262,144 rows, and processes using a finite `-w` cap skip packing.
