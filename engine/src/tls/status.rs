//! q metadata derived from this connection's completed, verified handshake.
use crate::{Column, Sym, Value, ops};
use std::io;
use tokio_rustls::rustls::{CommonState, ProtocolVersion};
use x509_parser::{
    objects::{oid_registry, oid2abbrev},
    prelude::*,
};

fn text(s: String) -> Value {
    Value::Vector(Column::Chars(s.into_bytes().into()))
}

fn fields(names: &[&str], values: Vec<Value>) -> Value {
    ops::dict(
        ops::symbols(names.iter().map(|name| Sym::new(name))),
        Value::List(values.into()),
    )
    .expect("one TLS field name per value")
}

fn distinguished_name(name: &X509Name<'_>) -> String {
    let mut result = String::new();
    for attr in name.iter_attributes() {
        let oid = attr.attr_type();
        let key = oid2abbrev(oid, oid_registry())
            .map(str::to_owned)
            .unwrap_or_else(|_| oid.to_id_string());
        result.push('/');
        result.push_str(&key);
        result.push('=');
        match attr.as_str() {
            Ok(value) => {
                for c in value.chars() {
                    if matches!(c, '/' | '\\') {
                        result.push('\\');
                    }
                    result.push(c);
                }
            }
            Err(_) => {
                for b in attr.as_slice() {
                    use std::fmt::Write;
                    write!(&mut result, "\\x{b:02X}").expect("write to string");
                }
            }
        }
    }
    result
}

fn certificate_time(input: ASN1Time) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let t = input.to_datetime();
    format!(
        "{} {:2} {:02}:{:02}:{:02} {} GMT",
        MONTHS[t.month() as usize - 1],
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        t.year()
    )
}

fn certificate(der: &[u8]) -> io::Result<Value> {
    let (_, cert) = X509Certificate::from_der(der).map_err(io::Error::other)?;
    let hex = cert
        .raw_serial()
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<String>();
    let serial = hex.trim_start_matches('0');
    Ok(fields(
        &[
            "SUBJECT",
            "ISSUER",
            "SERIALNUMBER",
            "NOTVALIDBEFORE",
            "NOTVALIDAFTER",
            "VERIFIED",
            "VERIFYERROR",
        ],
        vec![
            text(distinguished_name(cert.subject())),
            text(distinguished_name(cert.issuer())),
            text(if serial.is_empty() { "0" } else { serial }.to_owned()),
            text(certificate_time(cert.validity().not_before)),
            text(certificate_time(cert.validity().not_after)),
            Value::Bool(true),
            Value::Long(0),
        ],
    ))
}

pub(super) fn negotiated(connection: &CommonState) -> io::Result<Value> {
    let protocol = match connection.protocol_version() {
        Some(ProtocolVersion::TLSv1_3) => "TLSv1.3",
        Some(ProtocolVersion::TLSv1_2) => "TLSv1.2",
        _ => return Err(io::Error::other("missing negotiated TLS version")),
    };
    let suite = connection
        .negotiated_cipher_suite()
        .and_then(|s| s.suite().as_str())
        .ok_or_else(|| io::Error::other("missing negotiated TLS cipher"))?;
    let cipher = if let Some(name) = suite.strip_prefix("TLS13_") {
        format!("TLS_{name}")
    } else {
        // OpenSSL omits the SHA256 suffix for TLS 1.2 ChaCha20 suites.
        let name = suite
            .strip_suffix("_POLY1305_SHA256")
            .map(|s| format!("{s}_POLY1305"));
        name.as_deref()
            .unwrap_or(suite)
            .trim_start_matches("TLS_")
            .replace("_WITH_", "-")
            .replace("AES_", "AES")
            .replace('_', "-")
    };
    let mut names = vec!["CIPHER", "PROTOCOL"];
    let mut values = vec![
        Value::Symbol(Sym::new(&cipher)),
        Value::Symbol(Sym::new(protocol)),
    ];
    if let Some(peer) = connection
        .peer_certificates()
        .and_then(|chain| chain.first())
    {
        names.push("CERT");
        values.push(certificate(peer.as_ref())?);
    }
    Ok(fields(&names, values))
}
