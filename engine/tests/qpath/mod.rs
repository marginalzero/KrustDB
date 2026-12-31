use krustdb_engine::{Column, Value};
use std::path::Path;

/// Keep ordinary file literals intact. Other temporary paths need a
/// quoted byte string so punctuation cannot change the surrounding q.
pub fn symbol(path: &Path, suffix: &str) -> String {
    let path = path.as_os_str().as_encoded_bytes();
    let bytes = [b":", path, suffix.as_bytes()].concat();
    if bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'/'))
    {
        return format!("`{}", std::str::from_utf8(&bytes).unwrap());
    }
    let quoted = Value::Vector(Column::Chars(bytes.into()));
    format!("(`${quoted})")
}
