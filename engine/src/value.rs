//! Typed values shared by the evaluator, storage and IPC, and how the
//! console shows them.
use crate::{Column, Table, disk::DiskTable, items::{Attr, Items}, parse::{LambdaSyntax, Mode}, sym::Sym};
use std::{fmt, sync::Arc};

/// Declares the primitives: variant, the text q shows for the function,
/// the keyword that names it ("" for none), its rank, and its wire form
/// (type 101 unary or 102 binary, and opcode) when q has one.
macro_rules! builtins {
    ($($variant:ident $display:literal $keyword:literal $rank:literal $opcode:expr;)*) => {
        /// Primitive functions.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Builtin { $($variant,)* }

        impl Builtin {
            pub const ALL: &'static [Builtin] = &[$(Builtin::$variant,)*];

            /// The function as q shows it: `+`, `-:`, `sum`.
            pub fn name(self) -> &'static str {
                match self { $(Self::$variant => $display,)* }
            }

            /// The q keyword that names this primitive, or "".
            pub fn keyword(self) -> &'static str {
                match self { $(Self::$variant => $keyword,)* }
            }

            /// The number of arguments; fewer make a projection.
            pub fn rank(self) -> usize {
                match self { $(Self::$variant => $rank,)* }
            }

            /// The q wire form: type 101 (unary) or 102 (binary) and an
            /// opcode. Keywords q defines as lambdas have none.
            pub fn opcode(self) -> Option<(u8, u8)> {
                match self { $(Self::$variant => $opcode,)* }
            }
        }
    };
}

const fn u(op: u8) -> Option<(u8, u8)> { Some((101, op)) }
const fn b(op: u8) -> Option<(u8, u8)> { Some((102, op)) }
const NONE: Option<(u8, u8)> = None;

builtins! {
    // Dyadic verbs.
    Assign ":" "" 2 b(0);
    Add "+" "" 2 b(1);
    Subtract "-" "" 2 b(2);
    Multiply "*" "" 2 b(3);
    Divide "%" "" 2 b(4);
    And "&" "and" 2 b(5);
    Or "|" "or" 2 b(6);
    Fill "^" "" 2 b(7);
    Equal "=" "" 2 b(8);
    Less "<" "" 2 b(9);
    Greater ">" "" 2 b(10);
    Cast "$" "" 2 b(11);
    Join "," "" 2 b(12);
    Take "#" "" 2 b(13);
    Drop "_" "" 2 b(14);
    Match "~" "" 2 b(15);
    Dict "!" "" 2 b(16);
    Find "?" "" 2 b(17);
    At "@" "" 2 b(18);
    Dot "." "" 2 b(19);
    LessEqual "<=" "" 2 NONE;
    GreaterEqual ">=" "" 2 NONE;
    NotEqual "<>" "" 2 NONE;
    // Dyadic keywords with a primitive form.
    In "in" "in" 2 b(23);
    Within "within" "within" 2 b(24);
    Like "like" "like" 2 b(25);
    Bin "bin" "bin" 2 b(26);
    Ss "ss" "ss" 2 b(27);
    Insert "insert" "insert" 2 b(28);
    Wsum "wsum" "wsum" 2 b(29);
    Wavg "wavg" "wavg" 2 b(30);
    Div "div" "div" 2 b(31);
    Xexp "xexp" "xexp" 2 b(32);
    Setenv "setenv" "setenv" 2 b(33);
    Binr "binr" "binr" 2 b(34);
    Cov "cov" "cov" 2 b(35);
    Cor "cor" "cor" 2 b(36);
    // Unary primitives.
    Flip "+:" "flip" 1 u(1);
    Neg "-:" "neg" 1 u(2);
    First "*:" "first" 1 u(3);
    Reciprocal "%:" "reciprocal" 1 u(4);
    Where "&:" "where" 1 u(5);
    Reverse "|:" "reverse" 1 u(6);
    Null "^:" "null" 1 u(7);
    Group "=:" "group" 1 u(8);
    Iasc "<:" "iasc" 1 u(9);
    Idesc ">:" "idesc" 1 u(10);
    String "$:" "string" 1 u(11);
    EnlistMono ",:" "" 1 u(12);
    Count "#:" "count" 1 u(13);
    Floor "_:" "floor" 1 u(14);
    Not "~:" "not" 1 u(15);
    Key "!:" "key" 1 u(16);
    Distinct "?:" "distinct" 1 u(17);
    Type "@:" "type" 1 u(18);
    Value ".:" "value" 1 u(19);
    Get "get" "get" 1 u(19);
    Avg "avg" "avg" 1 u(23);
    Last "last" "last" 1 u(24);
    Sum "sum" "sum" 1 u(25);
    Prd "prd" "prd" 1 u(26);
    Min "min" "min" 1 u(27);
    Max "max" "max" 1 u(28);
    Exit "exit" "exit" 1 u(29);
    Getenv "getenv" "getenv" 1 u(30);
    Abs "abs" "abs" 1 u(31);
    Sqrt "sqrt" "sqrt" 1 u(32);
    Log "log" "log" 1 u(33);
    Exp "exp" "exp" 1 u(34);
    Sin "sin" "sin" 1 u(35);
    Asin "asin" "asin" 1 u(36);
    Cos "cos" "cos" 1 u(37);
    Acos "acos" "acos" 1 u(38);
    Tan "tan" "tan" 1 u(39);
    Atan "atan" "atan" 1 u(40);
    Enlist "enlist" "enlist" 1 u(41);
    Var "var" "var" 1 u(42);
    Dev "dev" "dev" 1 u(43);
    Hopen "hopen" "hopen" 1 u(44);
    Hclose "hclose" "hclose" 1 u(10);
    // Keywords q defines as lambdas.
    Set "set" "set" 2 NONE;
    Attr "attr" "attr" 1 NONE;
    Til "til" "til" 1 NONE;
    Ceiling "ceiling" "ceiling" 1 NONE;
    Signum "signum" "signum" 1 NONE;
    Mod "mod" "mod" 2 NONE;
    Xbar "xbar" "xbar" 2 NONE;
    Xlog "xlog" "xlog" 2 NONE;
    Asc "asc" "asc" 1 NONE;
    Desc "desc" "desc" 1 NONE;
    Rank "rank" "rank" 1 NONE;
    Xrank "xrank" "xrank" 2 NONE;
    Xasc "xasc" "xasc" 2 NONE;
    Xdesc "xdesc" "xdesc" 2 NONE;
    Union "union" "union" 2 NONE;
    Inter "inter" "inter" 2 NONE;
    Except "except" "except" 2 NONE;
    Cross "cross" "cross" 2 NONE;
    Sublist "sublist" "sublist" 2 NONE;
    Cut "cut" "cut" 2 NONE;
    Rotate "rotate" "rotate" 2 NONE;
    Raze "raze" "raze" 1 NONE;
    Fills "fills" "fills" 1 NONE;
    Prev "prev" "prev" 1 NONE;
    Next "next" "next" 1 NONE;
    Xprev "xprev" "xprev" 2 NONE;
    Sums "sums" "sums" 1 NONE;
    Prds "prds" "prds" 1 NONE;
    Maxs "maxs" "maxs" 1 NONE;
    Mins "mins" "mins" 1 NONE;
    Avgs "avgs" "avgs" 1 NONE;
    Deltas "deltas" "deltas" 1 NONE;
    Ratios "ratios" "ratios" 1 NONE;
    Differ "differ" "differ" 1 NONE;
    Msum "msum" "msum" 2 NONE;
    Mavg "mavg" "mavg" 2 NONE;
    Mmax "mmax" "mmax" 2 NONE;
    Mmin "mmin" "mmin" 2 NONE;
    Mcount "mcount" "mcount" 2 NONE;
    Mdev "mdev" "mdev" 2 NONE;
    Ema "ema" "ema" 2 NONE;
    Med "med" "med" 1 NONE;
    Svar "svar" "svar" 1 NONE;
    Sdev "sdev" "sdev" 1 NONE;
    Scov "scov" "scov" 2 NONE;
    Any "any" "any" 1 NONE;
    All "all" "all" 1 NONE;
    Mmu "mmu" "mmu" 2 NONE;
    Inv "inv" "inv" 1 NONE;
    Lsq "lsq" "lsq" 2 NONE;
    Cols "cols" "cols" 1 NONE;
    Meta "meta" "meta" 1 NONE;
    Keys "keys" "keys" 1 NONE;
    Fkeys "fkeys" "fkeys" 1 NONE;
    Xkey "xkey" "xkey" 2 NONE;
    Xcol "xcol" "xcol" 2 NONE;
    Xcols "xcols" "xcols" 2 NONE;
    Fby "fby" "fby" 2 NONE;
    Xgroup "xgroup" "xgroup" 2 NONE;
    Ungroup "ungroup" "ungroup" 1 NONE;
    Lj "lj" "lj" 2 NONE;
    Ljf "ljf" "ljf" 2 NONE;
    Ij "ij" "ij" 2 NONE;
    Ijf "ijf" "ijf" 2 NONE;
    Pj "pj" "pj" 2 NONE;
    Uj "uj" "uj" 2 NONE;
    Ujf "ujf" "ujf" 2 NONE;
    Ej "ej" "ej" 3 NONE;
    Aj "aj" "aj" 3 NONE;
    Aj0 "aj0" "aj0" 3 NONE;
    Ajf "ajf" "ajf" 3 NONE;
    Ajf0 "ajf0" "ajf0" 3 NONE;
    QAjf0 ".Q.ajf0" "" 5 NONE;
    Asof "asof" "asof" 2 NONE;
    Wj "wj" "wj" 4 NONE;
    Wj1 "wj1" "wj1" 4 NONE;
    Ww "ww" "ww" 5 NONE;
    QW ".Q.w" ".Q.w" 1 NONE;
    QGc ".Q.gc" ".Q.gc" 1 NONE;
    QTs ".Q.ts" ".Q.ts" 2 NONE;
    QOpt ".Q.opt" ".Q.opt" 1 NONE;
    QDef ".Q.def" ".Q.def" 2 NONE;
    QFu ".Q.fu" ".Q.fu" 2 NONE;
    QFc ".Q.fc" ".Q.fc" 2 NONE;
    QFf ".Q.ff" ".Q.ff" 2 NONE;
    QFt ".Q.ft" ".Q.ft" 2 NONE;
    QView ".Q.view" ".Q.view" 1 NONE;
    QDd ".Q.dd" ".Q.dd" 2 NONE;
    QPar ".Q.par" ".Q.par" 3 NONE;
    QBtoa ".Q.btoa" ".Q.btoa" 1 NONE;
    QAtob ".Q.atob" ".Q.atob" 1 NONE;
    QX10 ".Q.x10" ".Q.x10" 1 NONE;
    QJ10 ".Q.j10" ".Q.j10" 1 NONE;
    QX12 ".Q.x12" ".Q.x12" 1 NONE;
    QJ12 ".Q.j12" ".Q.j12" 1 NONE;
    QTy ".Q.ty" ".Q.ty" 1 NONE;
    QId ".Q.id" ".Q.id" 1 NONE;
    QF ".Q.f" ".Q.f" 2 NONE;
    QFmt ".Q.fmt" ".Q.fmt" 3 NONE;
    QS ".Q.s" ".Q.s" 1 NONE;
    HtmlPre ".h.pre" ".h.pre" 1 NONE;
    HtmlXmp ".h.xmp" ".h.xmp" 1 NONE;
    HtmlText ".h.text" ".h.text" 1 NONE;
    HtmlLinks ".h.http" ".h.http" 1 NONE;
    XmlTable ".h.xd" ".h.xd" 1 NONE;
    HtmlDocument ".h.ht" ".h.ht" 1 NONE;
    HtmlTablePage ".h.jx" ".h.jx" 2 NONE;
    ExcelSheets ".h.edsn" ".h.edsn" 1 NONE;
    ExcelTable ".h.ed" ".h.ed" 1 NONE;
    HtmlEscape ".h.hc" ".h.hc" 1 NONE;
    XmlEscape ".h.xs" ".h.xs" 1 NONE;
    UrlMap ".h.hug" ".h.hug" 1 NONE;
    UrlEncode ".h.hu" ".h.hu" 1 NONE;
    UrlDecode ".h.uh" ".h.uh" 1 NONE;
    HttpGet ".Q.hg" ".Q.hg" 1 NONE;
    HttpPost ".Q.hp" ".Q.hp" 3 NONE;
    HttpResponse ".h.hn" ".h.hn" 3 NONE;
    JsonEncode ".j.j" ".j.j" 1 NONE;
    JsonOptions ".j.jd" ".j.jd" 1 NONE;
    JsonDecode ".j.k" ".j.k" 1 NONE;
    QTrp ".Q.trp" ".Q.trp" 3 NONE;
    QBt ".Q.bt" ".Q.bt" 1 NONE;
    QSbt ".Q.sbt" ".Q.sbt" 1 NONE;
    QFs ".Q.fs" ".Q.fs" 2 NONE;
    QLo ".Q.lo" ".Q.lo" 3 NONE;
    QFk ".Q.fk" ".Q.fk" 1 NONE;
    QFpn ".Q.fpn" ".Q.fpn" 3 NONE;
    QFsn ".Q.fsn" ".Q.fsn" 3 NONE;
    QS1 ".Q.s1" ".Q.s1" 1 NONE;
    Show "show" "show" 1 NONE;
    Vs "vs" "vs" 2 NONE;
    Sv "sv" "sv" 2 NONE;
    Upper "upper" "upper" 1 NONE;
    Lower "lower" "lower" 1 NONE;
    Trim "trim" "trim" 1 NONE;
    Ltrim "ltrim" "ltrim" 1 NONE;
    Rtrim "rtrim" "rtrim" 1 NONE;
    Md5 "md5" "md5" 1 NONE;
    QSha1 ".Q.sha1" ".Q.sha1" 1 NONE;
    QAddmonths ".Q.addmonths" ".Q.addmonths" 2 NONE;
    Ltime "ltime" "ltime" 1 NONE;
    Gtime "gtime" "gtime" 1 NONE;
    Upsert "upsert" "upsert" 2 NONE;
    System "system" "system" 1 NONE;
    Ssr "ssr" "ssr" 3 NONE;
    Read0 "read0" "read0" 1 u(20);
    Read1 "read1" "read1" 1 u(21);
    ZeroColon "0:" "" 2 b(20);
    TwoColon "2:" "" 2 b(22);
    OneColon "1:" "" 2 b(21);
    Hcount "hcount" "hcount" 1 NONE;
    Hdel "hdel" "hdel" 1 NONE;
    QMap ".Q.MAP" ".Q.MAP" 1 NONE;
    QDsftg ".Q.dsftg" ".Q.dsftg" 5 NONE;
    QBv ".Q.bv" ".Q.bv" 1 NONE;
    QBvi ".Q.bvi" ".Q.bvi" 1 NONE;
    QCn ".Q.cn" ".Q.cn" 1 NONE;
    QInd ".Q.ind" ".Q.ind" 2 NONE;
    QAddr ".Q.addr" ".Q.addr" 1 NONE;
    QHost ".Q.host" ".Q.host" 1 NONE;
    Hsym "hsym" "hsym" 1 NONE;
    Rsave "rsave" "rsave" 1 NONE;
    Rload "rload" "rload" 1 NONE;
    Dsave "dsave" "dsave" 2 NONE;
    Save "save" "save" 1 NONE;
    Load "load" "load" 1 NONE;
    Tables "tables" "tables" 1 NONE;
    View "view" "view" 1 NONE;
    Views "views" "views" 1 NONE;
    QEn ".Q.en" ".Q.en" 2 NONE;
    QEns ".Q.ens" ".Q.ens" 3 NONE;
    QHdpf ".Q.hdpf" ".Q.hdpf" 4 NONE;
    QDpft ".Q.dpft" ".Q.dpft" 4 NONE;
    QDpfts ".Q.dpfts" ".Q.dpfts" 5 NONE;
    QDpt ".Q.dpt" ".Q.dpt" 3 NONE;
    QDpts ".Q.dpts" ".Q.dpts" 4 NONE;
    QChk ".Q.chk" ".Q.chk" 1 NONE;
    QTableDict ".Q.V" ".Q.V" 1 NONE;
    QTableValue ".Q.v" ".Q.v" 1 NONE;
    QQt ".Q.qt" ".Q.qt" 1 NONE;
    QQp ".Q.qp" ".Q.qp" 1 NONE;
    Parse "parse" "parse" 1 NONE;
    Eval "eval" "eval" 1 NONE;
    Reval "reval" "reval" 1 NONE;
    UrlHost ".krustdb.urlhost" ".krustdb.urlhost" 1 NONE;
}

impl Builtin {
    /// Named primitives a program can refer to.
    pub fn from_name(name: &str) -> Option<Self> {
        static NAMES: std::sync::OnceLock<std::collections::HashMap<&'static str, Builtin>> = std::sync::OnceLock::new();
        NAMES
            .get_or_init(|| Self::ALL.iter().filter(|b| !b.keyword().is_empty()).map(|&b| (b.keyword(), b)).collect())
            .get(name)
            .copied()
    }

    /// The dyadic verb written `text`, such as `+` or `<=`.
    pub fn from_verb_text(text: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|b| b.name() == text && b.opcode().is_none_or(|(tag, _)| tag == 102))
    }

    pub fn from_verb(verb: char) -> Option<Self> {
        let mut buffer = [0; 4];
        Self::from_verb_text(verb.encode_utf8(&mut buffer))
    }

    /// The unary meaning of a verb, as k applies it with no left argument.
    pub fn monadic(self) -> Option<Self> {
        Some(match self {
            Self::Add => Self::Flip,
            Self::Subtract => Self::Neg,
            Self::Multiply => Self::First,
            Self::Divide => Self::Reciprocal,
            Self::And => Self::Where,
            Self::Or => Self::Reverse,
            Self::Fill => Self::Null,
            Self::Equal => Self::Group,
            Self::Less => Self::Iasc,
            Self::Greater => Self::Idesc,
            Self::Cast => Self::String,
            Self::Join => Self::EnlistMono,
            Self::Take => Self::Count,
            Self::Drop => Self::Floor,
            Self::Match => Self::Not,
            Self::Dict => Self::Key,
            Self::Find => Self::Distinct,
            Self::At => Self::Type,
            Self::Dot => Self::Value,
            _ => return None,
        })
    }

    /// The verb whose unary form this is: `Flip` for `+`. A parse tree
    /// writes modified assignment `a+:1` with the unary form.
    pub fn dyadic(self) -> Option<Self> {
        Self::ALL.iter().copied().find(|verb| verb.monadic() == Some(self))
    }

    /// Keywords that take two arguments and so may sit between them:
    /// `x in y`.
    pub fn is_infix_keyword(name: &str) -> bool {
        !name.starts_with('.') && Self::from_name(name).is_some_and(|b| b.rank() == 2)
    }

    /// The most arguments a call may supply.
    pub fn max_args(self) -> usize {
        match self {
            Self::At | Self::Dot => 4,
            // `?[t;c;b;a]`, `?[t;c;b;a;n]`, `?[t;c;b;a;n;g]` are functional select/exec.
            Self::Find => 6,
            Self::Count => 2,
            // `![t;c;b;a]` is functional update/delete.
            Self::Dict => 4,
            Self::Enlist => usize::MAX,
            builtin => builtin.rank(),
        }
    }

    pub fn from_opcode(tag: u8, opcode: u8) -> Option<Self> {
        // `.:` decodes as value, `>:` as idesc.
        Self::ALL.iter().copied().find(|b| b.opcode() == Some((tag, opcode)))
    }
}

/// An iterator: applied to a function it makes a derived function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Adverb {
    /// `'`: apply to each item.
    Each,
    /// `/`: fold, repeat or converge.
    Over,
    /// `\`: as over, keeping each step.
    Scan,
    /// `':`: apply to each item and its predecessor.
    Prior,
    /// `/:`: apply with the left argument to each right item.
    EachRight,
    /// `\:`: apply with each left item to the right argument.
    EachLeft,
}

impl Adverb {
    pub fn text(self) -> &'static str {
        match self {
            Self::Each => "'",
            Self::Over => "/",
            Self::Scan => "\\",
            Self::Prior => "':",
            Self::EachRight => "/:",
            Self::EachLeft => "\\:",
        }
    }

    /// Position in q's iterator table: the opcode of type 103, and the
    /// offset from 106 of the derived type.
    pub fn code(self) -> u8 {
        match self {
            Self::Each => 0,
            Self::Over => 1,
            Self::Scan => 2,
            Self::Prior => 3,
            Self::EachRight => 4,
            Self::EachLeft => 5,
        }
    }

    pub fn from_code(code: u8) -> Option<Self> {
        [Self::Each, Self::Over, Self::Scan, Self::Prior, Self::EachRight, Self::EachLeft].into_iter().find(|a| a.code() == code)
    }
}

/// A function with some arguments fixed: `f[1;]`, or `f[1]` for a
/// two-argument `f`. `None` marks an elided argument.
#[derive(Debug, PartialEq)]
pub struct Projection {
    pub function: Value,
    pub args: Vec<Option<Value>>,
}

impl Eq for Projection {}

/// A q function defined in source: `{x+y}` or `{[a;b] a+b}`.
#[derive(Debug, PartialEq)]
pub struct Lambda {
    pub syntax: Arc<LambdaSyntax>,
    /// The namespace current when the lambda was defined. Its globals
    /// resolve there.
    pub namespace: String,
}

/// Lambdas compare by source, parameters and namespace.
impl Eq for Lambda {}

impl Lambda {
    pub fn rank(&self) -> usize {
        self.syntax.params.len()
    }

    /// The source text, from `{` to `}`.
    pub fn source(&self) -> &str {
        &self.syntax.source
    }
}

/// A named list of symbols that enumerated values index into, such as the
/// `sym` file of a database.
#[derive(Debug, PartialEq, Eq)]
pub struct Domain {
    pub name: Sym,
    pub symbols: Vec<Sym>,
    ordinal_backed: bool,
}

pub(crate) enum EmptySymbol {
    Lookup,
    Null,
}

impl Domain {
    pub fn symbols(name: Sym, symbols: Vec<Sym>) -> Self {
        Self { name, symbols, ordinal_backed: false }
    }

    pub(crate) fn from_items(name: Sym, items: Items<Sym>) -> Self {
        let mut symbols = items.into_vec();
        /*
         * Keep a decoded buffer without retaining spare batch capacity
         * for the lifetime of every column that refers to this domain.
         */
        symbols.shrink_to_fit();
        Self::symbols(name, symbols)
    }

    pub(crate) fn ordinals(name: Sym) -> Self {
        Self { name, symbols: Vec::new(), ordinal_backed: true }
    }

    pub(crate) fn uses_ordinals(&self) -> bool { self.ordinal_backed }

    pub fn resolve_value(&self, index: i32) -> Value {
        if self.ordinal_backed {
            Value::Long(if index == i32::MIN { i64::MIN } else { i64::from(index) })
        } else {
            Value::Symbol(self.resolve(index))
        }
    }

    pub(crate) fn ordinal(&self, symbol: Sym) -> Result<i32, crate::QError> {
        let i = self.symbols.iter().position(|&s| s == symbol).ok_or_else(|| crate::QError::from_text("cast"))?;
        i32::try_from(i).map_err(|_| crate::ops::limit())
    }

    /// Closed domains use the first matching spelling. Casts look up the
    /// empty symbol, while table writes reserve the null ordinal for it.
    pub(crate) fn symbol_indices(
        &self,
        symbols: &[Sym],
        empty: EmptySymbol,
    ) -> Result<Vec<i32>, crate::QError> {
        let null_empty = matches!(empty, EmptySymbol::Null);
        /*
         * A vector cast or batch write validates even unused ordinals.
         * A single table assignment only checks the matching position.
         */
        if (!null_empty || symbols.len() > 1) && self.symbols.len() > i32::MAX as usize + 1 {
            return Err(crate::ops::limit());
        }
        let positions = (symbols.len() > 8).then(|| self.positions_for(symbols, null_empty));
        symbols
            .iter()
            .map(|&symbol| {
                if null_empty && symbol.is_empty() {
                    return Ok(i32::MIN);
                }
                match &positions {
                    None => self.ordinal(symbol),
                    Some(map) => map
                        .get(&symbol)
                        .copied()
                        .filter(|&i| i >= 0)
                        .ok_or_else(|| crate::QError::from_text("cast")),
                }
            })
            .collect()
    }

    fn positions_for(
        &self,
        symbols: &[Sym],
        null_empty: bool,
    ) -> std::collections::HashMap<Sym, i32> {
        use std::collections::HashMap;
        if symbols.len() > self.symbols.len() / 4 {
            let mut map = HashMap::with_capacity(self.symbols.len());
            for (i, &symbol) in self.symbols.iter().enumerate() {
                map.entry(symbol).or_insert(i as i32);
            }
            return map;
        }

        /*
         * Index only the requested spellings for a sparse batch. A negative
         * position means the first matching ordinal has yet to be found.
         */
        let mut map = HashMap::with_capacity(symbols.len());
        for &symbol in symbols {
            if !null_empty || !symbol.is_empty() {
                map.insert(symbol, -1);
            }
        }
        let mut remaining = map.len();
        for (i, symbol) in self.symbols.iter().enumerate() {
            if remaining == 0 {
                break;
            }
            if let Some(position) = map.get_mut(symbol)
                && *position < 0
            {
                *position = i as i32;
                remaining -= 1;
            }
        }
        map
    }

    /// The symbol at `index`, or the null symbol for a null or missing index.
    pub fn resolve(&self, index: i32) -> Sym {
        usize::try_from(index).ok().and_then(|i| self.symbols.get(i).copied()).unwrap_or_else(|| Sym::new(""))
    }
}

/// Keys and values of the same count. Keys may repeat; lookup finds the
/// first. A keyed table is a dictionary from a table to a table.
#[derive(Debug, PartialEq)]
pub struct Dict {
    keys: Value,
    values: Value,
    /// `s#` on a dictionary makes a step function of its sorted keys.
    attr: Attr,
}

impl Eq for Dict {}

impl Dict {
    /// Fails with q's error text when the keys or values are not lists, or
    /// their counts differ.
    pub fn new(keys: Value, values: Value) -> Result<Self, &'static str> {
        match (keys.list_count(), values.list_count()) {
            (Some(k), Some(v)) if k == v => Ok(Self { keys, values, attr: Attr::None }),
            (Some(_), Some(_)) => Err("length"),
            (Some(k), None) if k != values.count() => Err("length"),
            _ => Err("type"),
        }
    }

    pub fn keys(&self) -> &Value {
        &self.keys
    }

    pub fn attr(&self) -> Attr {
        self.attr
    }

    /// The same dictionary with an attribute. Callers check that it holds.
    pub fn with_attr(mut self, attr: Attr) -> Self {
        self.attr = attr;
        self
    }

    pub fn values(&self) -> &Value {
        &self.values
    }

    pub fn count(&self) -> usize {
        self.keys.list_count().unwrap_or(0)
    }

    pub fn is_keyed_table(&self) -> bool {
        matches!((&self.keys, &self.values), (Value::Table(_), Value::Table(_)))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// The generic null `::`, returned by commands with no result.
    Unit,
    Bool(bool),
    Guid([u8; 16]),
    Byte(u8),
    Short(i16),
    Int(i32),
    Long(i64),
    Real(f32),
    Float(f64),
    Char(u8),
    Symbol(Sym),
    /// Nanoseconds since 2000-01-01T00:00:00.
    Timestamp(i64),
    /// Months since January 2000.
    Month(i32),
    /// Days since 2000-01-01.
    Date(i32),
    /// Fractional days since 2000-01-01.
    Datetime(f64),
    /// Nanoseconds.
    Timespan(i64),
    Minute(i32),
    Second(i32),
    /// Milliseconds.
    Time(i32),
    /// An index into a symbol domain.
    Enum(Arc<Domain>, i32),
    Vector(Column),
    /// A general (mixed) list.
    List(Items<Value>),
    Dict(Arc<Dict>),
    /// Tables are shared: a reader holding one keeps its contents after the
    /// binding is replaced.
    Table(Arc<Table>),
    /// A splayed or partitioned table whose columns stay on disk until a
    /// query needs them.
    Disk(Arc<DiskTable>),
    Function(Builtin),
    Lambda(Arc<Lambda>),
    Native(Arc<crate::extension::NativeFunction>),
    Protected(Arc<crate::protected::ProtectedFunction>),
    /// An elided argument of a projection, as `value` shows it.
    Hole,
    /// An iterator on its own, such as `(/)`.
    Iterator(Adverb),
    Projection(Arc<Projection>),
    /// Functions applied right to left: `'[f;g]` is f of g.
    Composition(Arc<Vec<Value>>),
    /// A function modified by an iterator, such as `+/`.
    Derived(Adverb, Arc<Value>),
}

/// Float atoms compare as IEEE values; float columns compare by bit pattern.
impl Eq for Value {}

impl Value {
    pub(crate) fn ref_count(&self) -> i32 {
        let owners = match self {
            Self::List(items) => items.owners(),
            Self::Vector(c) => c.owners(),
            Self::Dict(d) => Arc::strong_count(d),
            Self::Table(t) => Arc::strong_count(t),
            Self::Disk(t) => Arc::strong_count(t),
            Self::Lambda(f) => Arc::strong_count(f),
            Self::Native(f) => Arc::strong_count(f),
            Self::Protected(f) => Arc::strong_count(f),
            Self::Composition(f) => Arc::strong_count(f),
            Self::Derived(_, f) => Arc::strong_count(f),
            Self::Projection(f) => Arc::strong_count(f),
            _ => 1, // Inline atoms have no shared heap header.
        };
        i32::try_from(owners.saturating_sub(1)).unwrap_or(i32::MAX)
    }

    pub(crate) fn touch_mapped(&self) {
        match self {
            Self::Vector(c) => c.touch_mapped(),
            Self::List(items) => items.iter().for_each(Self::touch_mapped),
            Self::Dict(d) => { d.keys().touch_mapped(); d.values().touch_mapped(); }
            Self::Table(t) => t.columns().iter().for_each(|(_, c)| c.touch_mapped()),
            _ => {}
        }
    }

    /// The same value, floats compared by bit pattern at every depth, so a
    /// null float or `-0.0` matches only itself. Enumerations need the
    /// whole domain equal, not only the entries they use: `insert` and
    /// joins compare whole domains. `==` compares float atoms as IEEE
    /// numbers, under which a null never equals itself.
    pub fn identical(&self, other: &Value) -> bool {
        use Value as V;
        let all = |a: &[Value], b: &[Value]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.identical(y));
        match (self, other) {
            (V::Real(a), V::Real(b)) => a.to_bits() == b.to_bits(),
            (V::Float(a), V::Float(b)) | (V::Datetime(a), V::Datetime(b)) => a.to_bits() == b.to_bits(),
            (V::Enum(d, i), V::Enum(e, j)) => d == e && i == j,
            /*
             * Float columns already compare by bit pattern, enumerations by
             * their whole domain.
             */
            (V::Vector(a), V::Vector(b)) => a == b,
            (V::List(a), V::List(b)) => a.attr() == b.attr() && all(a, b),
            (V::Composition(a), V::Composition(b)) => all(a, b),
            (V::Dict(a), V::Dict(b)) => a.attr() == b.attr() && a.keys().identical(b.keys()) && a.values().identical(b.values()),
            (V::Table(a), V::Table(b)) => {
                a.attr() == b.attr() && a.columns().len() == b.columns().len()
                    && a.columns().iter().zip(b.columns()).all(|((m, x), (n, y))| m == n && x == y)
            }
            (V::Projection(a), V::Projection(b)) => {
                a.function.identical(&b.function) && a.args.len() == b.args.len()
                    && a.args.iter().zip(&b.args).all(|(x, y)| match (x, y) {
                        (Some(x), Some(y)) => x.identical(y),
                        (x, y) => x.is_none() && y.is_none(),
                    })
            }
            (V::Derived(m, f), V::Derived(n, g)) => m == n && f.identical(g),
            _ => self == other,
        }
    }
}

impl Value {
    /// A table column as a value: a general column is a general list over
    /// the same items, so no `Vector(Mixed)` escapes a table.
    pub fn column(column: Column) -> Value {
        match column {
            Column::Mixed(items) => Value::List(items),
            Column::NestedTable(t) => Value::Table(t),
            column => Value::Vector(column),
        }
    }

    /// Build a list from items, collapsing atoms of one type into a vector.
    pub fn index_at(&self, index:i64) -> Result<Value,crate::QError> {
        crate::ops::index::index(self,&Value::Long(index))
    }

    pub fn key_columns(&self, count:i64) -> Result<Value,crate::QError> {
        crate::ops::list::make_dict(&Value::Long(count),self)
    }

    pub fn from_items(items: Vec<Value>) -> Value {
        if let Some(column) = Column::from_atoms(&items) {
            return Value::Vector(column);
        }
        if let Some(table) = Self::rows_table(&items) {
            return table;
        }
        Value::List(items.into())
    }

    /// Dictionaries with the same symbol keys and atom values are the rows
    /// of a table.
    fn rows_table(items: &[Value]) -> Option<Value> {
        let Some(Value::Dict(first)) = items.first() else { return None };
        let Value::Vector(Column::Symbols(names)) = first.keys() else { return None };
        let mut columns: Vec<Vec<Value>> = vec![Vec::with_capacity(items.len()); names.len()];
        for item in items {
            let Value::Dict(d) = item else { return None };
            if d.keys() != first.keys() {
                return None;
            }
            match d.values() {
                Value::Vector(c) => {
                    for (i, column) in columns.iter_mut().enumerate() { column.push(c.item(i)); }
                }
                Value::List(values) => {
                    for (column, v) in columns.iter_mut().zip(values) { column.push(v.clone()); }
                }
                _ => return None,
            }
        }
        let columns = names.iter().zip(columns).map(|(n, c)| (n.name_key().into_owned(), Column::from_values(c))).collect();
        Table::new(columns).ok().map(|t| Value::Table(Arc::new(t)))
    }

    pub fn is_atom(&self) -> bool {
        self.type_code() < 0
    }

    /// The q type number: negative for atoms, 0 for a general list.
    pub fn type_code(&self) -> i16 {
        match self {
            Value::Vector(column) => column.type_code(),
            Value::List(_) => 0,
            Value::Table(_) | Value::Disk(_) => 98,
            Value::Dict(_) => 99,
            Value::Lambda(_) | Value::Protected(_) => 100,
            Value::Native(_) => 112,
            Value::Unit | Value::Hole => 101,
            Value::Iterator(_) => 103,
            Value::Projection(_) => 104,
            Value::Composition(_) => 105,
            Value::Derived(adverb, _) => 106 + i16::from(adverb.code()),
            Value::Function(builtin) => builtin.opcode().map_or(100, |(tag, _)| i16::from(tag)),
            Value::Bool(_) => -1,
            Value::Guid(_) => -2,
            Value::Byte(_) => -4,
            Value::Short(_) => -5,
            Value::Int(_) => -6,
            Value::Long(_) => -7,
            Value::Real(_) => -8,
            Value::Float(_) => -9,
            Value::Char(_) => -10,
            Value::Symbol(_) => -11,
            Value::Timestamp(_) => -12,
            Value::Month(_) => -13,
            Value::Date(_) => -14,
            Value::Datetime(_) => -15,
            Value::Timespan(_) => -16,
            Value::Minute(_) => -17,
            Value::Second(_) => -18,
            Value::Time(_) => -19,
            Value::Enum(..) => -20,
        }
    }

    /// Item count as q's `count` reports it.
    pub fn count(&self) -> usize {
        self.list_count().unwrap_or(1)
    }

    /// The count of a list, vector, table or dictionary; `None` for an atom.
    pub fn list_count(&self) -> Option<usize> {
        match self {
            Value::Vector(c) => Some(c.len()),
            Value::List(items) => Some(items.len()),
            Value::Table(t) => Some(t.row_count()),
            Value::Dict(d) => Some(d.count()),
            _ => None,
        }
    }

    /// Item `index` of a list-like value: an atom of a vector, an item of a
    /// list, or a row of a table as a dictionary. `None` when out of range.
    pub fn item(&self, index: usize) -> Option<Value> {
        match self {
            Value::Vector(c) => (index < c.len()).then(|| c.item(index)),
            Value::List(items) => items.get(index).cloned(),
            Value::Table(t) => (index < t.row_count()).then(|| Value::row(t, Some(index))),
            _ => None,
        }
    }

    /// A table row as a dictionary of column names to values; nulls when
    /// the row is missing.
    pub fn row(table: &Table, index: Option<usize>) -> Value {
        let names = Value::Vector(Column::Symbols(table.columns().iter().map(|(n, _)| Sym::from_name_key(n)).collect()));
        let values = Value::from_items(table.row(index));
        Value::Dict(Arc::new(Dict::new(names, values).expect("one value per column")))
    }
}

/// Days since 1970-01-01 to a proleptic Gregorian (year, month, day).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// A proleptic Gregorian date as days since 2000-01-01.
pub(crate) const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468 - Q_EPOCH_DAYS
}

pub(crate) const NANOS_PER_DAY: i64 = 86_400_000_000_000;
/// Days from 1970-01-01 to 2000-01-01.
const Q_EPOCH_DAYS: i64 = 10_957;

/// Convert between q's date epoch and its C API calendar representation.
pub fn date_days(year:i32,month:i32,day:i32)->Option<i32> {
    if year==i32::MIN || !(1..=12).contains(&month) || day==0 {return None;}
    let y=i64::from(year);let m=i64::from(month);
    let start=days_from_civil(y,m,1);
    let next=if m==12 {days_from_civil(y+1,1,1)}else{days_from_civil(y,m+1,1)};
    let days=start+i64::from(day)-1;
    (days<next).then(||i32::try_from(days).ok()).flatten()
}

pub fn calendar_date(days:i32)->Option<i32> {
    let (year,month,day)=civil_from_days(i64::from(days)+Q_EPOCH_DAYS);
    i32::try_from(year*10000+month*100+day).ok()
}

fn date_text(days: i64) -> String {
    if !(days_from_civil(1, 1, 1)..=days_from_civil(9999, 12, 31)).contains(&days) {
        return "0000.00.00".into();
    }
    let (year, month, day) = civil_from_days(days + Q_EPOCH_DAYS);
    format!("{year:04}.{month:02}.{day:02}")
}

fn clock(seconds: i64) -> String {
    format!("{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)
}

/// `%.*g`: `digits` significant digits, exponent form for very large or
/// small magnitudes, trailing zeros removed.
pub(crate) fn format_g(value: f64, digits: usize) -> String {
    if value == 0.0 {
        return if value.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let digits = digits.max(1);
    let scientific = format!("{:.*e}", digits - 1, value);
    let (mantissa, exponent) = scientific.split_once('e').expect("exponent form");
    let exponent: i32 = exponent.parse().expect("exponent");
    let trim = |text: &str| -> String {
        if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_owned() } else { text.to_owned() }
    };
    if exponent < -4 || exponent >= digits as i32 {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa), exponent.abs())
    } else {
        let decimals = (digits as i32 - 1 - exponent).max(0) as usize;
        trim(&format!("{value:.decimals$}"))
    }
}

/// Null, infinity and negative infinity of an integral type, as `0N`, `0W`
/// and `-0W`, or the value itself.
fn special<T: PartialEq + Copy>(n: T, null: T, inf: T, neg_inf: T) -> Option<&'static str> {
    if n == null { Some("0N") } else if n == inf { Some("0W") } else if n == neg_inf { Some("-0W") } else { None }
}

/// One item without a type suffix, as it appears inside a vector or a
/// table. `digits` is the float precision.
fn body(value: &Value, digits: usize) -> String {
    let float = |f: f64, digits| {
        if f.is_nan() { "0n".into() } else if f == f64::INFINITY { "0w".into() } else if f == f64::NEG_INFINITY { "-0w".into() } else { format_g(f, digits) }
    };
    let int = |n: i32, text: &dyn Fn(i64) -> String| {
        special(n, i32::MIN, i32::MAX, i32::MIN + 1).map_or_else(|| text(i64::from(n)), str::to_owned)
    };
    let long = |n: i64, text: &dyn Fn(i64) -> String| {
        special(n, i64::MIN, i64::MAX, i64::MIN + 1).map_or_else(|| text(n), str::to_owned)
    };
    let signed = |n: i64, text: &dyn Fn(i64) -> String| if n < 0 { format!("-{}", text(-n)) } else { text(n) };
    match value {
        Value::Bool(b) => if *b { "1".into() } else { "0".into() },
        Value::Guid(g) => {
            let mut out = String::with_capacity(36);
            for (i, byte) in g.iter().enumerate() {
                if matches!(i, 4 | 6 | 8 | 10) { out.push('-'); }
                out.push_str(&format!("{byte:02x}"));
            }
            out
        }
        Value::Byte(b) => format!("{b:02x}"),
        Value::Short(n) => special(*n, i16::MIN, i16::MAX, i16::MIN + 1).map_or_else(|| n.to_string(), str::to_owned),
        Value::Int(n) => int(*n, &|n| n.to_string()),
        Value::Long(n) => long(*n, &|n| n.to_string()),
        Value::Real(f) => {
            if f.is_nan() { "0N".into() } else if f.is_infinite() { if *f > 0.0 { "0W".into() } else { "-0W".into() } } else { format_g(f64::from(*f), digits) }
        }
        Value::Float(f) => float(*f, digits),
        Value::Char(c) => (*c as char).to_string(),
        Value::Symbol(s) => s.to_string(),
        Value::Timestamp(n) => long(*n, &|n| {
            let (days, nanos) = (n.div_euclid(NANOS_PER_DAY), n.rem_euclid(NANOS_PER_DAY));
            format!("{}D{}.{:09}", date_text(days), clock(nanos / 1_000_000_000), nanos % 1_000_000_000)
        }),
        Value::Month(n) => int(*n, &|n| format!("{:04}.{:02}", 2000 + n.div_euclid(12), n.rem_euclid(12) + 1)),
        Value::Date(n) => int(*n, &date_text),
        Value::Datetime(f) => {
            if f.is_nan() { return "0N".into(); }
            if f.is_infinite() { return if *f > 0.0 { "0W".into() } else { "-0W".into() }; }
            let millis = (f * 86_400_000.0).round() as i64;
            let (days, ms) = (millis.div_euclid(86_400_000), millis.rem_euclid(86_400_000));
            format!("{}T{}.{:03}", date_text(days), clock(ms / 1000), ms % 1000)
        }
        Value::Timespan(n) => long(*n, &|n| signed(n, &|n| {
            let days = n / NANOS_PER_DAY;
            let rest = n % NANOS_PER_DAY;
            format!("{days}D{}.{:09}", clock(rest / 1_000_000_000), rest % 1_000_000_000)
        })),
        Value::Minute(n) => int(*n, &|n| signed(n, &|n| format!("{:02}:{:02}", n / 60, n % 60))),
        Value::Second(n) => int(*n, &|n| signed(n, &clock)),
        Value::Time(n) => int(*n, &|n| signed(n, &|n| format!("{}.{:03}", clock(n / 1000), n % 1000))),
        Value::Enum(domain, i) => atom_body_digits(&domain.resolve_value(*i), digits),
        other => other.to_string(),
    }
}

/// An atom's text without its type marker, as `string` gives it.
pub(crate) fn atom_body(value: &Value) -> String {
    body(value, DisplayOptions::default().digits())
}

/// [`atom_body`] with floats to `digits` significant digits.
pub(crate) fn atom_body_digits(value: &Value, digits: usize) -> String {
    body(value, digits)
}

/// The letter that marks a type in null literals such as `0Nh`.
fn type_letter(value: &Value) -> &'static str {
    match value {
        Value::Short(_) => "h",
        Value::Int(_) => "i",
        Value::Real(_) => "e",
        Value::Timestamp(_) => "p",
        Value::Month(_) => "m",
        Value::Date(_) => "d",
        Value::Datetime(_) => "z",
        Value::Timespan(_) => "n",
        Value::Minute(_) => "u",
        Value::Second(_) => "v",
        Value::Time(_) => "t",
        _ => "",
    }
}

/// The name used in empty-vector literals such as `` `long$() ``.
pub(crate) fn type_name(column: &Column) -> &'static str {
    match column {
        Column::Bools(_) => "boolean",
        Column::Guids(_) => "guid",
        Column::Bytes(_) => "byte",
        Column::Shorts(_) => "short",
        Column::Ints(_) => "int",
        Column::Longs(_) => "long",
        Column::Reals(_) => "real",
        Column::Floats(_) => "float",
        Column::Chars(_) => "char",
        Column::Symbols(_) | Column::Enums(..) => "symbol",
        Column::Timestamps(_) => "timestamp",
        Column::Months(_) => "month",
        Column::Dates(_) => "date",
        Column::Datetimes(_) => "datetime",
        Column::Timespans(_) => "timespan",
        Column::Minutes(_) => "minute",
        Column::Seconds(_) => "second",
        Column::Times(_) => "time",
        Column::Mixed(_) | Column::NestedTable(_) => "",
    }
}

fn quoted(chars: &[u8]) -> String {
    let mut out = String::from("\"");
    for &c in chars {
        match c {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\t' => out.push_str("\\t"),
            b'\r' => out.push_str("\\r"),
            b' '..=b'~' => out.push(char::from(c)),
            _ => {
                out.push('\\');
                for shift in [6, 3, 0] {
                    out.push(char::from(b'0' + ((c >> shift) & 7)));
                }
            }
        }
    }
    out.push('"');
    out
}

/// An atom as the console shows it.
fn atom_text(value: &Value, digits: usize) -> String {
    if let Value::Enum(domain, index) = value {
        return enum_text(domain, std::slice::from_ref(index), false, Attr::None, EnumDisplay::Stored);
    }
    let text = body(value, digits);
    match value {
        Value::Bool(_) => format!("{text}b"),
        Value::Byte(_) => format!("0x{text}"),
        Value::Char(c) => quoted(&[*c]),
        Value::Symbol(_) => format!("`{text}"),
        Value::Short(_) | Value::Int(_) | Value::Real(_) | Value::Month(_) => format!("{text}{}", type_letter(value)),
        Value::Float(_) => if text.contains(['.', 'e', 'n', 'w']) { text } else { format!("{text}f") },
        _ if text.ends_with("0N") || text.ends_with("0W") => format!("{text}{}", type_letter(value)),
        _ => text,
    }
}

fn vector_text(column: &Column, digits: usize) -> String {
    if let Column::Enums(domain, indices) = column {
        return enum_text(domain, indices, true, indices.attr(), EnumDisplay::Stored);
    }
    let attr = column.attr().letter();
    let prefix = if attr.is_empty() { String::new() } else { format!("`{attr}#") };
    prefix + &plain_vector_text(column, digits)
}

fn plain_vector_text(column: &Column, digits: usize) -> String {
    let n = column.len();
    if n == 0 {
        return match column {
            Column::Chars(_) => "\"\"".into(),
            _ => format!("`{}$()", type_name(column)),
        };
    }
    if n == 1 {
        return format!(",{}", atom_text(&column.item(0), digits));
    }
    if let Column::Chars(v) = column { return quoted(v); }
    let items: Vec<String> = (0..n).map(|i| body(&column.item(i), digits)).collect();
    match column {
        Column::Bools(_) => format!("{}b", items.concat()),
        Column::Bytes(_) => format!("0x{}", items.concat()),
        Column::Chars(_) => unreachable!("quoted above"),
        Column::Symbols(_) => items.iter().map(|s| format!("`{s}")).collect(),
        Column::Enums(..) => unreachable!("enumerations formatted above"),
        Column::Shorts(_) => format!("{}h", items.join(" ")),
        Column::Ints(_) => format!("{}i", items.join(" ")),
        Column::Reals(_) => format!("{}e", items.join(" ")),
        Column::Months(_) => format!("{}m", items.join(" ")),
        Column::Floats(_) if !items.iter().any(|t| t.contains(['.', 'e', 'n', 'w'])) => format!("{}f", items.join(" ")),
        _ => items.join(" "),
    }
}

/// An item of a general list or a dictionary's value on one console line:
/// a list of vectors shows them side by side; dictionaries, tables, `::`
/// and other general lists show their source form.
fn item_text(item: &Value, digits: usize) -> String {
    match item {
        Value::List(items) if !items.is_empty() && items.iter().all(|i| matches!(i, Value::Vector(_))) => {
            items.iter().map(|i| text(i, digits)).collect::<Vec<_>>().join(" ")
        }
        Value::List(_) | Value::Dict(_) | Value::Table(_) | Value::Unit => source_text(item, digits),
        item => text(item, digits),
    }
}

/// A value as text that reads back as the value: q's `-3!`. Items of
/// general lists, dictionaries and tables nest in the same form.
pub(crate) fn source_text(value: &Value, digits: usize) -> String {
    source_with_domains(value, digits, &mut |_| EnumDisplay::Stored)
}

pub(crate) enum EnumDisplay {
    Stored,
    Symbols(crate::items::Items<Sym>),
    Ordinals,
}

fn enum_text(domain: &Domain, indices: &[i32], vector: bool, attr: Attr, display: EnumDisplay) -> String {
    let symbols: Option<&[Sym]> = match &display {
        EnumDisplay::Symbols(symbols) => Some(symbols),
        EnumDisplay::Stored if !domain.uses_ordinals() && (!domain.symbols.is_empty() || indices.is_empty()) => Some(&domain.symbols),
        _ => None,
    };
    let mut text = String::new();
    if attr != Attr::None { text.push_str(&format!("`{}#", attr.letter())); }
    text.push('`');
    text.push_str(&domain.name.to_string());
    text.push(if symbols.is_some() { '$' } else { '!' });
    if vector && indices.is_empty() { text.push_str("()"); return text; }
    if attr != Attr::None && symbols.is_some() { text.push_str(&format!("`{}#", attr.letter())); }
    if vector && indices.len() == 1 { text.push(','); }
    for (pos, &ordinal) in indices.iter().enumerate() {
        if let Some(symbols) = symbols {
            text.push('`');
            if let Some(symbol) = usize::try_from(ordinal).ok().and_then(|i| symbols.get(i)) {
                text.push_str(&symbol.to_string());
            }
        } else {
            if pos > 0 { text.push(' '); }
            if ordinal == i32::MIN { text.push_str("0N"); } else { text.push_str(&ordinal.to_string()); }
        }
    }
    text
}

fn source_with_domains(value: &Value, digits: usize, domains: &mut impl FnMut(&Domain) -> EnumDisplay) -> String {
    match value {
        Value::Enum(d, i) => enum_text(d, std::slice::from_ref(i), false, Attr::None, domains(d)),
        Value::Vector(Column::Enums(d, indices)) => enum_text(d, indices, true, indices.attr(), domains(d)),
        Value::List(items) => {
            let attr = items.attr().letter();
            let prefix = if attr.is_empty() { String::new() } else { format!("`{attr}#") };
            prefix + &match items.len() {
                0 => "()".into(),
                1 => format!(",{}", source_with_domains(&items[0], digits, domains)),
                _ => format!("({})", items.iter().map(|i| source_with_domains(i, digits, domains)).collect::<Vec<_>>().join(";")),
            }
        }
        Value::Dict(dict) => {
            if let (Value::Table(keys), Value::Table(values)) = (dict.keys(), dict.values()) {
                return format!("({})!{}", table_source(keys, digits, domains), table_source(values, digits, domains));
            }
            let keys = source_with_domains(dict.keys(), digits, domains);
            /*
             * Keys that are a cast, an enlisted item or a dictionary would
             * otherwise bind differently: `` (`symbol$())!() ``.
             */
            let keys = if keys.starts_with(',') || keys.contains('!') || keys.contains('$') { format!("({keys})") } else { keys };
            let attr = if dict.attr() == Attr::Sorted { "`s#" } else { "" };
            format!("{attr}{keys}!{}", source_with_domains(dict.values(), digits, domains))
        }
        Value::Table(table) => table_source(table, digits, domains),
        Value::Unit => "::".into(),
        value => text(value, digits),
    }
}

fn table_source(table: &Table, digits: usize, domains: &mut impl FnMut(&Domain) -> EnumDisplay) -> String {
    let names = Value::Vector(Column::Symbols(table.columns().iter().map(|(n, _)| Sym::from_name_key(n)).collect()));
    let columns = Value::List(table.columns().iter().map(|(_, c)| Value::column(c.clone())).collect());
    let keys = source_with_domains(&names, digits, domains);
    let keys = if keys.starts_with(',') { format!("({keys})") } else { keys };
    let attr = if table.attr() == Attr::Sorted { "`s#" } else { "" };
    format!("{attr}+{keys}!{}", source_with_domains(&columns, digits, domains))
}

/// A table cell: the item without decoration, and blank for a null.
fn cell(column: &Column, row: usize, digits: usize) -> String {
    let item = column.item(row);
    if matches!(column, Column::Mixed(_) | Column::NestedTable(_)) {
        return source_text(&item, digits);
    }
    let text = body(&item, digits);
    match column {
        Column::Floats(_) | Column::Reals(_) | Column::Datetimes(_) if text == "0n" || text == "0N" => String::new(),
        Column::Chars(_) | Column::Symbols(_) | Column::Enums(..) | Column::Bools(_) | Column::Bytes(_) | Column::Guids(_) => text,
        _ if text == "0N" => String::new(),
        _ => text,
    }
}

/// Lay out rows of cells in padded columns.
fn grid(headers: &[String], cells: &[Vec<String>], rows: usize) -> (Vec<usize>, Vec<String>) {
    let widths: Vec<usize> = headers.iter().zip(cells)
        .map(|(name, cells)| cells.iter().map(String::len).chain([name.len()]).max().unwrap_or(0))
        .collect();
    let line = |items: &mut dyn Iterator<Item = &str>| -> String {
        items.enumerate().map(|(i, item)| format!("{item:<w$}", w = widths[i])).collect::<Vec<_>>().join(" ")
    };
    let mut lines = vec![line(&mut headers.iter().map(String::as_str))];
    for r in 0..rows {
        lines.push(line(&mut cells.iter().map(|c| c[r].as_str())));
    }
    (widths, lines)
}

fn table_grid(table: &Table, digits: usize) -> (Vec<usize>, Vec<String>) {
    let headers: Vec<String> = table.columns().iter().map(|(n, _)| Sym::from_name_key(n).to_str_lossy().into_owned()).collect();
    let rows = table.row_count();
    let cells: Vec<Vec<String>> = table.columns().iter().map(|(_, c)| (0..rows).map(|r| cell(c, r, digits)).collect()).collect();
    grid(&headers, &cells, rows)
}

fn dashes(widths: &[usize]) -> String {
    "-".repeat(widths.iter().sum::<usize>() + widths.len().saturating_sub(1))
}

/// Every cell pads to its column's width, the last column too.
fn table_text(table: &Table, digits: usize) -> String {
    let (widths, lines) = table_grid(table, digits);
    let mut out = vec![lines[0].clone(), dashes(&widths)];
    out.extend(lines[1..].iter().cloned());
    out.join("\n")
}

fn keyed_table_text(keys: &Table, values: &Table, digits: usize) -> String {
    let (key_widths, key_lines) = table_grid(keys, digits);
    let (value_widths, value_lines) = table_grid(values, digits);
    let joined = |k: &str, v: &str| format!("{k}| {v}");
    let mut out = vec![joined(&key_lines[0], &value_lines[0]), joined(&dashes(&key_widths), &dashes(&value_widths))];
    out.extend(key_lines[1..].iter().zip(&value_lines[1..]).map(|(k, v)| joined(k, v)));
    out.join("\n")
}

fn dict_text(dict: &Dict, digits: usize) -> String {
    if let (Value::Table(keys), Value::Table(values)) = (dict.keys(), dict.values()) {
        return keyed_table_text(keys, values, digits);
    }
    let count = dict.count();
    if count == 0 {
        return String::new();
    }
    let entry = |value: &Value, i: usize, keys: bool| -> String {
        match value {
            Value::Vector(column) if keys || !matches!(column, Column::Chars(_)) => cell(column, i, digits),
            value => value.item(i).map_or_else(String::new, |item| item_text(&item, digits)),
        }
    };
    let keys: Vec<String> = (0..count).map(|i| entry(dict.keys(), i, true)).collect();
    let width = keys.iter().map(String::len).max().unwrap_or(0);
    (0..count)
        .map(|i| format!("{:<width$}| {}", keys[i], entry(dict.values(), i, false)).trim_end().to_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A value as the console shows it, with `digits` significant digits for
/// floats.
fn text(value: &Value, digits: usize) -> String {
    match value {
        Value::Unit => String::new(),
        Value::Vector(column) => vector_text(column, digits),
        Value::List(items) => items.iter().map(|item| item_text(item, digits)).collect::<Vec<_>>().join("\n"),
        Value::Dict(dict) => dict_text(dict, digits),
        Value::Table(table) => table_text(table, digits),
        Value::Protected(_) => "locked".to_owned(),
        Value::Native(f) => format!("code[{}]",f.name),
        Value::Disk(table) => table.to_string(),
        Value::Function(builtin) => builtin.name().into(),
        Value::Lambda(lambda) => {
            let prefix = if lambda.syntax.mode == Mode::K { "k)" } else { "" };
            format!("{prefix}{}", lambda.source())
        }
        Value::Hole => "::".into(),
        Value::Iterator(adverb) => adverb.text().into(),
        Value::Projection(projection) => {
            let args: Vec<String> = projection.args.iter()
                .map(|arg| arg.as_ref().map_or_else(String::new, |a| text(a, digits)))
                .collect();
            format!("{}[{}]", text(&projection.function, digits), args.join(";"))
        }
        Value::Composition(functions) => {
            format!("'[{}]", functions.iter().map(|f| text(f, digits)).collect::<Vec<_>>().join(";"))
        }
        Value::Derived(adverb, function) => format!("{}{}", text(function, digits), adverb.text()),
        atom => atom_text(atom, digits),
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&text(self, DisplayOptions::default().digits()))
    }
}

/// Console display settings, set with `\c` and `\P`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayOptions {
    pub rows: i32,
    pub cols: i32,
    /// Significant digits for floats; 0 means full precision.
    pub precision: i32,
}

impl Default for DisplayOptions {
    fn default() -> Self {
        Self { rows: 25, cols: 80, precision: 7 }
    }
}

impl DisplayOptions {
    /// The console width; q keeps it at least 10.
    fn width(&self) -> usize {
        usize::try_from(self.cols).unwrap_or(0).max(10)
    }

    /// The most lines a value shows before `..`: the console height, at
    /// least 10, less three.
    fn lines(&self) -> usize {
        usize::try_from(self.rows).unwrap_or(0).max(10) - 3
    }

    /// Render an entire value at this precision, as the CLI does for -e.
    pub fn format_full(&self, value: &Value) -> String {
        text(value, self.digits())
    }

    pub(crate) fn digits(&self) -> usize {
        match self.precision {
            0 => 17,
            p => usize::try_from(p).unwrap_or(7),
        }
    }
}

/// A value as `-3!` and `.Q.s1` give it: text that reads back as the value,
/// cut to the console width.
pub(crate) fn render_domain_source(value: &Value, options: &DisplayOptions, mut domains: impl FnMut(&Domain) -> EnumDisplay) -> String {
    cut_line(&source_with_domains(value, options.digits(), &mut domains), options.width())
}

/// A line no wider than the console: its first `width-3` characters and
/// `..` when longer than `width-1`.
fn cut_line(line: &str, width: usize) -> String {
    if line.chars().count() < width { return line.to_owned(); }
    let mut cut: String = line.chars().take(width.saturating_sub(3)).collect();
    cut.push_str("..");
    cut
}

/// Render a value for the console. A line wider than the console ends in
/// `..`; output taller than the console keeps its first lines and ends with
/// a `..` line, leaving the last console row for the prompt.
pub fn render(value: &Value, options: &DisplayOptions) -> String {
    let limit = options.lines();
    // A table lays out only the rows that show, so they set its widths.
    let shown = |t: &Table, header: usize| -> Option<Table> {
        let rows = limit.saturating_sub(header);
        (t.row_count() > rows).then(|| t.select_rows(&(0..rows).collect::<Vec<_>>()))
    };
    let text = match value {
        /*
         * Every item here emits at least one ASCII character. A prefix of
         * width items must clip before any closing quote or type suffix.
         */
        Value::Vector(c @ (Column::Longs(_) | Column::Ints(_) | Column::Shorts(_) |
            Column::Bools(_) | Column::Bytes(_) | Column::Chars(_))) if c.len() > options.width() => {
            let width = options.width();
            let attr = c.attr().letter();
            let mut prefix = if attr.is_empty() { String::new() } else { format!("`{attr}#") };
            if let Column::Chars(bytes) = c {
                prefix.push_str(&quoted(&bytes[..width]));
            } else {
                if matches!(c, Column::Bytes(_)) { prefix.push_str("0x"); }
                let spaced = !matches!(c, Column::Bools(_) | Column::Bytes(_));
                for i in 0..width {
                    if i > 0 && spaced { prefix.push(' '); }
                    prefix.push_str(&body(&c.item(i), options.digits()));
                    if prefix.len() >= width { break; }
                }
            }
            prefix
        }
        Value::Composition(functions) => {
            let mut out = String::new();
            for function in functions.iter() {
                let part = match function {
                    Value::Function(b) if b.opcode().is_some_and(|(tag, _)| tag == 101) =>
                        b.name().strip_suffix(':').unwrap_or(b.name()).to_owned(),
                    f => text(f, options.digits()),
                };
                if out.ends_with(|c: char| c.is_ascii_alphanumeric()) &&
                    part.starts_with(|c: char| c.is_ascii_alphanumeric()) { out.push(' '); }
                out.push_str(&part);
            }
            out
        }
        Value::Table(t) => match shown(t, 2) {
            Some(head) => format!("{}\n..", text(&Value::Table(Arc::new(head)), options.digits())),
            None => text(value, options.digits()),
        },
        Value::Dict(d) if d.is_keyed_table() => {
            let (Value::Table(k), Value::Table(v)) = (d.keys(), d.values()) else { unreachable!() };
            match (shown(k, 2), shown(v, 2)) {
                (Some(k), Some(v)) => format!("{}\n..", keyed_table_text(&k, &v, options.digits())),
                _ => text(value, options.digits()),
            }
        }
        value => text(value, options.digits()),
    };
    let mut lines: Vec<String> = text.lines().map(|line| cut_line(line, options.width())).collect();
    if lines.len() > limit {
        lines.truncate(limit);
        lines.push("..".into());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_ordinals_use_the_first_spelling_for_any_batch_size() {
        let empty = Sym::new("");
        let raw = Sym::from_bytes(&[0xfe]);
        let other = Sym::new("other");
        let last = Sym::new("last");
        let mut names = vec![other; 1024];
        names[11] = raw;
        names[42] = empty;
        names[995] = raw;
        names[1023] = last;
        let domain = Domain::symbols(Sym::new("d"), names);
        for n in [8, 9, 32, 255, 256, 257, 1024, 1025] {
            let mut input: Vec<_> = [raw, empty, other, last]
                .into_iter()
                .cycle()
                .take(n)
                .collect();
            for mode in [EmptySymbol::Lookup, EmptySymbol::Null] {
                let null = if matches!(mode, EmptySymbol::Null) {
                    i32::MIN
                } else {
                    42
                };
                let expected: Vec<_> = [11, null, 0, 1023].into_iter().cycle().take(n).collect();
                assert_eq!(domain.symbol_indices(&input, mode).unwrap(), expected);
            }
            input[n - 1] = Sym::from_bytes(&[0xff]);
            assert!(domain.symbol_indices(&input, EmptySymbol::Null).is_err());
        }
    }

    #[test]
    fn domain_reuses_only_an_unshared_buffer_and_trims_spare_space() {
        let name = Sym::new("domain");
        let names = [Sym::from_bytes(&[0xff]), Sym::new(""), Sym::new("A")];
        let items = Items::from(names.to_vec());
        let start = items.as_ptr();
        let owned = Domain::from_items(name, items);
        assert_eq!(owned.symbols.as_ptr(), start);
        assert_eq!(owned.symbols, names);

        let shared = Items::from(names.to_vec()).with_attr(Attr::Grouped);
        let copied = Domain::from_items(name, shared.clone());
        assert_ne!(copied.symbols.as_ptr(), shared.as_ptr());
        assert_eq!(copied, owned);
        assert_eq!(shared.attr(), Attr::Grouped);
        let mut large = Vec::with_capacity(4096);
        large.extend(names);
        let trimmed = Domain::from_items(name, large.into());
        assert_eq!(trimmed, owned);
        assert_eq!(trimmed.symbols.capacity(), names.len());
    }

    #[test]
    fn floats_use_significant_digits() {
        for (value, digits, expected) in [
            (1.5, 7, "1.5"), (2.0, 7, "2"), (0.1 + 0.2, 7, "0.3"), (1.0 / 3.0, 7, "0.3333333"),
            (1e10, 7, "1e+10"), (123_456_789.0, 7, "1.234568e+08"), (0.0001, 7, "0.0001"), (0.00001, 7, "1e-05"),
            (1.0 / 3.0, 17, "0.33333333333333331"), (-2.5, 7, "-2.5"), (9_999_999.0, 7, "9999999"),
        ] {
            assert_eq!(format_g(value, digits), expected, "{value} at {digits}");
        }
    }
}

#[test]
fn clipped_vectors_match_complete_output_prefixes() {
    for column in [
        Column::Longs([i64::MIN, 1, i64::MAX, -2].repeat(50).into()),
        Column::Bytes((0..200).collect()), Column::Chars((0..200).collect()),
        Column::Bools(vec![true; 200].into()), Column::Ints(vec![9; 200].into()),
    ] {
        let v = Value::Vector(column.with_attr(crate::Attr::Grouped));
        for cols in [10, 11, 51, 199, 200, 201] {
            let opt = DisplayOptions { cols, ..Default::default() };
            assert_eq!(render(&v, &opt), cut_line(&opt.format_full(&v), opt.width()));
        }
    }
}
