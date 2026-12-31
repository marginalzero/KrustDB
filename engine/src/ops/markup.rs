//! Markup and HTTP helpers operate on q character bytes.
use super::{dict, symbols, type_err};
use crate::{Column, QError, Sym, Value, parse, value::Lambda};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

const STYLE_A: &str =
    "a{text-decoration:none}a:link{color:024C7E}a:visited{color:024C7E}a:active{color:958600}";
const STYLE_B: &str = "body{font:10pt verdana;text-align:justify}";
const MIME: &[(&str, &str)] = &[
    ("htm", "text/html"),
    ("html", "text/html"),
    ("csv", "text/comma-separated-values"),
    ("txt", "text/plain"),
    ("xml", "text/plain"),
    ("xls", "application/msexcel"),
    ("gif", "image/gif"),
    ("jpg", "image/jpeg"),
    ("png", "image/png"),
    ("bmp", "image/bmp"),
    ("ico", "image/x-icon"),
    ("svg", "image/svg+xml"),
    ("pdf", "application/pdf"),
    ("css", "text/css"),
    ("zip", "application/x-compressed"),
    ("js", "application/x-javascript"),
    ("doc", "application/msword"),
    ("swf", "application/x-shockwave-flash"),
    ("json", "application/json"),
];
fn chars(data: impl AsRef<[u8]>) -> Value {
    Value::Vector(Column::Chars(data.as_ref().to_vec().into()))
}
fn bytes(v: &Value) -> Result<&[u8], QError> {
    match v {
        Value::Char(c) => Ok(std::slice::from_ref(c)),
        Value::Vector(Column::Chars(s)) => Ok(s),
        _ => Err(type_err()),
    }
}
fn lambda(src: &str) -> Value {
    Value::Lambda(Arc::new(Lambda {
        syntax: parse::parse_lambda(src, parse::Mode::Q).expect("standard library lambda"),
        namespace: ".".into(),
    }))
}
static BINDINGS: LazyLock<HashMap<&'static str, Value>> = LazyLock::new(|| {
    let mut m = HashMap::from([
        (".h.br", chars("<br>")),
        (".h.HOME", chars("html")),
        (".h.c0", Value::Symbol("024C7E".into())),
        (".h.c1", Value::Symbol("958600".into())),
        (".h.sa", chars(STYLE_A)),
        (".h.sb", chars(STYLE_B)),
        (
            ".h.sc",
            chars("$-.+!*'(),abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789"),
        ),
        (
            ".h.logo",
            chars("<font color=024C7E><b>KX</b></font><font color=958600><b>.com</b></font>"),
        ),
    ]);
    for (name, src) in [
        (
            ".h.ha",
            r#"{[url;text] "<a href=\"",url,"\">",text,"</a>"}"#,
        ),
        (
            ".h.hb",
            r#"{[url;text] "<a target=v href=",url,">",text,"</a>"}"#,
        ),
        (
            ".h.htc",
            r#"{[tag;text] "<",string[tag],">",text,"</",string[tag],">"}"#,
        ),
        (
            ".h.htac",
            r#"{[tag;attrs;text] .h.hta[tag;attrs],text,"</",string[tag],">"}"#,
        ),
        (
            ".h.hta",
            r#"{[tag;attrs] "<",string[tag],raze {" ",string[x],"=",y}'[key attrs;value attrs],">"}"#,
        ),
        (".h.nbr", r#"{.h.htc[`nobr;x]}"#),
        (".h.val", "{reval parse x}"),
        (".z.ph", r#"{.[{[m]q:.h.uh first m;ext:6#q;if[(ext~"q.csv?")|ext~"q.xls?";v:.h.val 6_q;if[98h<>type v;'`type];fmt:$[ext~"q.csv?";`csv;`xls];:.h.hy[fmt;"\r\n" sv (.h.tx fmt)v]];q:$["?"~first q;1_q;q];v:$[count q;.h.val q;tables `.];.h.hp enlist .h.hc .Q.s v};enlist x;.h.he]}"#),
        (".h.hp", r#"{.h.hy[`htm;.h.html .h.pre x]}"#),
        (".h.xt", r#"{if[not x~`json;'`nyi];.j.k each y}"#),
        (".h.cd", r#"{csv 0:x}"#),
        (
            ".h.html",
            r#"{"<html><head><style>",.h.sa,.h.sb,"</style></head><body>",x,"</body></html>"}"#,
        ),
        (
            ".h.fram",
            r#"{[title;left;right] "<html><head><title>",title,"</title><frameset cols=\"116,*\"><frame src=",right,"><frame name=v src=",right,"></frameset></head></html>"}"#,
        ),
        (".h.hy", r#"{.h.hn["200 OK";x;y]}"#),
        (".h.he", r#"{.h.hn["400 Bad Request";`txt;"'",x]}"#),
        (".h.hr", r#"{count[x]#"-"}"#),
        (".h.td", r#"{"\t" 0:x}"#),
        (".h.code", "{.h.hc x}"),
        (
            ".h.iso8601",
            r#"{s:string `timestamp$x;(ssr[10#s;".";"-"]),"T",11_s}"#,
        ),
    ] {
        m.insert(name, lambda(src));
    }
    m.insert(
        ".h.ty",
        dict(
            symbols(MIME.iter().map(|(k, _)| Sym::new(k))),
            Value::List(MIME.iter().map(|(_, v)| chars(v)).collect()),
        )
        .unwrap(),
    );
    m.insert(
        ".h.tx",
        dict(
            symbols(
                ["raw", "json", "csv", "txt", "xml", "xls"]
                    .into_iter()
                    .map(Sym::new),
            ),
            Value::List(
                [
                    "{x}",
                    "{.j.j each x}",
                    "{csv 0:x}",
                    "{.h.td x}",
                    "{.h.xd x}",
                    "{.h.ed x}",
                ]
                .into_iter()
                .map(lambda)
                .collect(),
            ),
        )
        .unwrap(),
    );
    m
});
pub(crate) fn binding(name: &str) -> Option<Value> {
    BINDINGS.get(name).cloned()
}

pub(crate) fn escape(value: &Value, xml: bool) -> Result<Value, QError> {
    let mut out = Vec::new();
    for &c in bytes(value)? {
        match c {
            b'&' => out.extend(b"&amp;"),
            b'<' => out.extend(b"&lt;"),
            b'>' if xml => out.extend(b"&gt;"),
            c => out.push(c),
        }
    }
    Ok(chars(out))
}
fn nibble(c: u8) -> u8 {
    (c as char).to_digit(16).unwrap_or(0) as u8
}
fn percent_escape(c: u8) -> [u8; 3] {
    const HEX: &[u8] = b"0123456789abcdef";
    [b'%', HEX[(c >> 4) as usize], HEX[(c & 15) as usize]]
}

/// Build q's serializable composition of raze and a projected 256-entry lookup.
pub(crate) fn url_map(allowed: &Value) -> Result<Value, QError> {
    use crate::{Adverb, Builtin, Projection};
    let mut safe = [false; 256];
    for &c in bytes(allowed)? { safe[usize::from(c)] = true; }
    let entries = (u8::MIN..=u8::MAX).map(|c| if safe[usize::from(c)] {
        Value::Char(c)
    } else { chars(percent_escape(c)) }).collect();
    let lookup = Value::Projection(Arc::new(Projection {
        function: Value::Function(Builtin::At), args: vec![Some(Value::List(entries))],
    }));
    let raze = Value::Derived(Adverb::Over, Arc::new(Value::Function(Builtin::Join)));
    Ok(Value::Composition(Arc::new(vec![raze, lookup])))
}

pub(crate) fn url(value: &Value, decode: bool) -> Result<Value, QError> {
    let mut input = bytes(value)?.iter().copied();
    let mut out = Vec::new();
    while let Some(c) = input.next() {
        if decode && c == b'%' {
            let high = input.next().map(nibble).unwrap_or(0);
            let low = input.next().map(nibble).unwrap_or(high);
            out.push(high << 4 | low);
        } else if decode || c.is_ascii_alphanumeric() || b"$-.+!*'(),_".contains(&c) {
            out.push(c);
        } else {
            out.extend(percent_escape(c));
        }
    }
    Ok(chars(out))
}
pub(crate) fn response(status: &Value, extension: &Value, body: &Value) -> Result<Value, QError> {
    let number;
    let status = match status {
        Value::Long(n) => {
            number = n.to_string();
            number.as_bytes()
        }
        Value::Int(n) => {
            number = n.to_string();
            number.as_bytes()
        }
        _ => bytes(status)?,
    };
    if status.iter().any(|b| !(32..127).contains(b)) {
        return Err(super::domain());
    }
    let mime = match extension {
        Value::Symbol(ext) => MIME
            .iter()
            .find(|(k, _)| k.as_bytes() == ext.as_bytes())
            .map_or("application/octet-stream", |p| p.1),
        _ => std::str::from_utf8(bytes(extension)?).map_err(|_| type_err())?,
    };
    if mime.bytes().any(|b| !(32..127).contains(&b)) {
        return Err(super::domain());
    }
    let body = bytes(body)?;
    let mut out = b"HTTP/1.1 ".to_vec();
    out.extend(status);
    out.extend(
        format!(
            "\r\nContent-Type: {mime}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    );
    out.extend(body);
    Ok(chars(out))
}
fn xml_text(out: &mut Vec<u8>, text: &[u8]) {
    for &c in text {
        match c {
            b'&' => out.extend(b"&amp;"),
            b'<' => out.extend(b"&lt;"),
            b'>' => out.extend(b"&gt;"),
            c => out.push(c),
        }
    }
}

fn cell_text(cell: &Value) -> Result<Vec<u8>, QError> {
    if super::atom_is_null(cell) {
        return Ok(Vec::new());
    }
    match cell {
        Value::Symbol(s) => Ok(s.as_bytes().to_vec()),
        Value::Vector(Column::Chars(s)) => Ok(s.to_vec()),
        Value::Char(c) => Ok(vec![*c]),
        x if x.is_atom() => Ok(crate::value::atom_body(x).into_bytes()),
        _ => Err(type_err()),
    }
}
const WORKBOOK: &[u8] = br#"<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet" xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet" xmlns:o="urn:schemas-microsoft-com:office:office" xmlns:x="urn:schemas-microsoft-com:office:excel" xmlns:html="http://www.w3.org/TR/REC-html40">"#;
const EXCEL_HEADER: &[u8] = br#"<?xml version="1.0"?><?mso-application progid="Excel.Sheet"?>"#;

fn workbook<'a>(sheets: impl Iterator<Item = (Sym, &'a Value)>) -> Result<Value, QError> {
    let mut out = WORKBOOK.to_vec();
    let mut lines = vec![chars(EXCEL_HEADER)];
    for (name, table) in sheets {
        out.extend(br#"<Worksheet ss:Name=""#);
        for &c in name.as_bytes() {
            if c == b'"' { out.extend(b"&quot;"); } else { xml_text(&mut out, &[c]); }
        }
        out.extend(br#""><Table>"#);
        table_rows(table, true, &mut out, &mut lines)?;
        out.extend(b"</Table></Worksheet>");
    }
    out.extend(b"</Workbook>");
    lines.push(Value::Vector(Column::Chars(out.into())));
    Ok(Value::List(lines.into()))
}

pub(crate) fn excel_sheets(value: &Value) -> Result<Value, QError> {
    let Value::Dict(sheets) = value else { return Err(type_err()); };
    let (Value::Vector(Column::Symbols(names)), Value::List(tables)) = (sheets.keys(), sheets.values())
        else { return Err(type_err()); };
    workbook(names.iter().copied().zip(tables.iter()))
}

pub(crate) fn table_xml(table: &Value, excel: bool) -> Result<Value, QError> {
    if excel { return workbook(std::iter::once((Sym::new("Sheet1"), table))); }
    let mut lines = vec![chars("<R>")];
    table_rows(table, false, &mut Vec::new(), &mut lines)?;
    lines.push(chars("</R>"));
    Ok(Value::List(lines.into()))
}

fn table_rows(table: &Value, excel: bool, out: &mut Vec<u8>, lines: &mut Vec<Value>) -> Result<(), QError> {
    let (columns, _) = super::tables::columns_of(table)?;
    let names: Vec<_> = columns.iter().map(|(n, _)| Sym::from_name_key(n)).collect();
    let row_count = columns.first().map_or(0, |(_, c)| c.len());
    for r in 0..=row_count {
        if r == 0 && !excel {
            continue;
        }
        out.extend(if excel { &b"<Row>"[..] } else { b"<r>" });
        for (i, (_, column)) in columns.iter().enumerate() {
            let name = names[i].as_bytes();
            let cell = if r == 0 {
                Value::Symbol(names[i])
            } else {
                column.item(r - 1)
            };
            if excel {
                let kind = match cell.type_code().unsigned_abs() {
                    1 => "Boolean",
                    4..=9 => "Number",
                    _ => "String",
                };
                out.extend(format!("<Cell><Data ss:Type=\"{kind}\">").as_bytes());
                xml_text(out, &cell_text(&cell)?);
                out.extend(b"</Data></Cell>");
            } else {
                if name.is_empty()
                    || name
                        .iter()
                        .any(|b| b.is_ascii_whitespace() || b"<>&/\"'=".contains(b))
                {
                    return Err(super::domain());
                }
                out.push(b'<');
                out.extend(name);
                out.push(b'>');
                xml_text(out, &cell_text(&cell)?);
                out.extend(b"</");
                out.extend(name);
                out.push(b'>');
            }
        }
        if excel {
            out.extend(b"</Row>");
        } else {
            out.extend(b"</r>");
            lines.push(chars(&*out));
            out.clear();
        }
    }
    Ok(())
}
/// Render the document, navigation and frameset from a q Marqdown source.
pub(crate) fn marqdown(name: &[u8], source: &[u8]) -> [Vec<u8>; 3] {
    fn element(out: &mut Vec<u8>, tag: &str, body: &[u8]) {
        out.extend(format!("<{tag}>").bytes());
        xml_text(out, body);
        out.extend(format!("</{tag}>").bytes());
    }
    let mut filename = Vec::new();
    for &b in name {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { filename.push(b); }
        else { filename.extend(percent_escape(b)); }
    }
    let filename = String::from_utf8(filename).expect("ASCII URI");
    let mut frames = b"<html><head><title>".to_vec();
    xml_text(&mut frames, name);
    frames.extend(format!(r#"</title></head><frameset cols="116,*"><frame src="a/_{filename}.htm"><frame name="v" src="a/{filename}.htm"></frameset></html>"#).bytes());
    let mut nav = b"<html><body>".to_vec();
    let mut content = b"<html><body>".to_vec();
    let mut section = 0;
    let mut literal = Vec::new();
    let flush = |content: &mut Vec<u8>, literal: &mut Vec<u8>| {
        if !literal.is_empty() {
            content.extend(b"<xmp>");
            // xmp is raw text in HTML. Escape its closing delimiter by splitting the block.
            for line in literal.split(|&b| b == b'\n') {
                if line.windows(5).any(|s| s.eq_ignore_ascii_case(b"</xmp")) {
                    content.extend(b"</xmp><pre>");
                    xml_text(content, line);
                    content.extend(b"</pre><xmp>");
                } else { content.extend(line); }
                content.push(b'\n');
            }
            content.extend(b"</xmp>\n");
            literal.clear();
        }
    };
    for (i, raw) in source.split(|&b| b == b'\n').enumerate() {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        if let Some(text) = line.strip_prefix(b" ") {
            if !literal.is_empty() { literal.push(b'\n'); }
            literal.extend(text);
            continue;
        }
        flush(&mut content, &mut literal);
        if let Some(title) = line.strip_prefix(b".") {
            section += 1;
            content.extend(format!(r#"<h2 id="s{section}">"#).bytes());
            xml_text(&mut content, title.trim_ascii());
            content.extend(b"</h2>\n");
            nav.extend(format!(r#"<a target="v" href="{filename}.htm#s{section}">"#).bytes());
            xml_text(&mut nav, title.trim_ascii());
            nav.extend(b"</a><br>\n");
        } else if i == 1 && line.starts_with(b"-") {
            content.extend(b"<hr>\n");
        } else if let Some(code) = line.strip_prefix(b"\t") {
            element(&mut content, "code", code);
            content.push(b'\n');
        } else if let Some(split) = line.windows(2).position(|w| w == b"\t ") {
            content.extend(b"<table><tr>");
            element(&mut content, "td", &line[..split]);
            element(&mut content, "td", &line[split + 2..]);
            content.extend(b"</tr></table>\n");
        } else if !line.is_empty() {
            element(&mut content, "p", line);
            content.push(b'\n');
        }
    }
    flush(&mut content, &mut literal);
    content.extend(b"</body></html>");
    nav.extend(b"</body></html>");
    [frames, nav, content]
}

pub(crate) fn block(input: &Value, op: crate::Builtin) -> Result<Value, QError> {
    let Value::List(lines) = input else {
        return Err(type_err());
    };
    let tag = match op {
        crate::Builtin::HtmlPre => "pre",
        crate::Builtin::HtmlXmp => "xmp",
        _ => "p",
    };
    let start = format!("<{tag}>");
    let end = format!("</{tag}>");
    let mut out = Vec::new();
    if tag != "p" {
        out.extend(start.as_bytes());
    }
    for line in lines {
        let Value::Vector(Column::Chars(text)) = line else {
            return Err(type_err());
        };
        if tag == "p" {
            out.extend(start.as_bytes());
        }
        out.extend(text.iter());
        if tag == "p" {
            out.extend(end.as_bytes());
        }
        out.push(b'\n');
    }
    if tag != "p" {
        out.extend(end.as_bytes());
    }
    Ok(chars(out))
}
pub(crate) fn links(input: &Value) -> Result<Value, QError> {
    let mut s = bytes(input)?;
    let mut out = Vec::new();
    while !s.is_empty() {
        let end = s
            .iter()
            .position(|b| b.is_ascii_whitespace())
            .unwrap_or(s.len());
        let word = &s[..end];
        if word.starts_with(b"http://") || word.starts_with(b"https://") {
            out.extend(b"<a href=\"");
            for &b in word {
                match b {
                    b'"' => out.extend(b"&quot;"),
                    b'&' => out.extend(b"&amp;"),
                    b'<' => out.extend(b"&lt;"),
                    c => out.push(c),
                }
            }
            out.extend(b"\">");
            xml_text(&mut out, word);
            out.extend(b"</a>");
        } else {
            out.extend(word);
        }
        s = &s[end..];
        if let Some((&c, rest)) = s.split_first() {
            out.push(c);
            s = rest;
        }
    }
    Ok(chars(out))
}
/// HTTP(S) transport for q's .Q.hg and .Q.hp. libcurl handles TLS, HTTP
/// framing, content coding, authentication and the platform proxy environment.
pub(crate) fn http_request(target: &Value, post: Option<(&Value, &Value)>) -> Result<Value, QError> {
    use curl::easy::{Easy, List};
    use std::{env, time::Duration};

    const MAX_BODY: usize = 64 * 1024 * 1024;
    let url = match target {
        Value::Symbol(s) => s.as_bytes(),
        _ => bytes(target)?,
    };
    let url = std::str::from_utf8(url.strip_prefix(b":").unwrap_or(url)).map_err(|_| type_err())?;
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(super::domain());
    }
    let error = |e: curl::Error| QError::from_text(&e.to_string());
    let mut client = Easy::new();
    client.url(url).map_err(error)?;
    client.accept_encoding("").map_err(error)?;
    client.timeout(Duration::from_secs(30)).map_err(error)?;
    client.fail_on_error(true).map_err(error)?;
    if url.starts_with("https://") {
        if let Some(path) = env::var_os("KX_SSL_CA_CERT_FILE") { client.cainfo(path).map_err(error)?; }
        if let Some(path) = env::var_os("KX_SSL_CERT_FILE") { client.ssl_cert(path).map_err(error)?; }
        if let Some(path) = env::var_os("KX_SSL_KEY_FILE") { client.ssl_key(path).map_err(error)?; }
    }
    if let Some((mime, body)) = post {
        let mime = std::str::from_utf8(bytes(mime)?).map_err(|_| type_err())?;
        if mime.is_empty() || mime.bytes().any(|c| c.is_ascii_control()) { return Err(super::domain()); }
        let mut headers = List::new();
        headers.append(&format!("Content-Type: {mime}")).map_err(error)?;
        client.http_headers(headers).map_err(error)?;
        client.post_fields_copy(bytes(body)?).map_err(error)?;
    }
    let mut output = Vec::new();
    let mut oversized = false;
    let result = {
        let mut transfer = client.transfer();
        transfer.write_function(|chunk| {
            if chunk.len() > MAX_BODY - output.len() || output.try_reserve(chunk.len()).is_err() {
                oversized = true;
                return Ok(0);
            }
            output.extend_from_slice(chunk);
            Ok(chunk.len())
        }).map_err(error)?;
        transfer.perform()
    };
    if oversized { return Err(super::limit()); }
    result.map_err(error)?;
    Ok(Value::Vector(Column::Chars(output.into())))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn response_counts_bytes_and_validates_header_fields() {
        let body = chars([0xff, 0]);
        let res = response(&Value::Int(200), &chars("text/plain"), &body).unwrap();
        assert!(
            bytes(&res)
                .unwrap()
                .ends_with(b"Content-Length: 2\r\n\r\n\xff\0")
        );
        assert!(response(&chars("200\r\n"), &chars("text/plain"), &body).is_err());
        assert!(response(&Value::Int(200), &chars("txt\n"), &body).is_err());
    }
}
