//! IANA time-zone lookup via system TZif v2/v3 files (`/usr/share/zoneinfo`)
//! with deterministic handling of DST gaps (nonexistent local times) and folds
//! (ambiguous local times) per CAL-01..CAL-07.

use std::path::Path;

use super::error::{SqlError, SqlErrorCode, SqlErrorPhase};

#[derive(Clone, Debug)]
struct TzRule {
    transitions: Vec<(i64, i32)>, // (unix_secs, utc_offset_secs)
    default_offset: i32,
}

impl TzRule {
    /// UTC offset (in seconds east of UTC) at a given UTC instant (Unix seconds).
    fn offset_at_utc(&self, utc_secs: i64) -> i32 {
        match self.transitions.binary_search_by_key(&utc_secs, |&(t, _)| t) {
            Ok(idx) => self.transitions[idx].1,
            Err(0) => self.default_offset,
            Err(idx) => self.transitions[idx - 1].1,
        }
    }

    /// Convert a local civil timestamp (seconds since 1970-01-01 00:00:00) to UTC seconds.
    /// Rejects nonexistent times (DST spring-forward gap) and ambiguous times
    /// (DST fall-back fold) with `22008`.
    fn local_to_utc(&self, local_secs: i64) -> Result<i64, SqlError> {
        let mut candidates = Vec::new();
        // Gather distinct offsets near local_secs (within +/- 48 hours).
        let mut offsets = Vec::new();
        let probe_utc = local_secs;
        let idx = self.transitions.partition_point(|&(t, _)| t <= probe_utc);
        let lo = idx.saturating_sub(4);
        let hi = (idx + 4).min(self.transitions.len());
        if lo == 0 {
            offsets.push(self.default_offset);
        } else {
            offsets.push(self.transitions[lo - 1].1);
        }
        for &(_, off) in &self.transitions[lo..hi] {
            if !offsets.contains(&off) {
                offsets.push(off);
            }
        }
        for off in offsets {
            let utc = local_secs - i64::from(off);
            if self.offset_at_utc(utc) == off && !candidates.contains(&utc) {
                candidates.push(utc);
            }
        }
        match candidates.as_slice() {
            [only] => Ok(*only),
            [] => Err(SqlError::new(
                SqlErrorCode::DatetimeFieldOverflow,
                SqlErrorPhase::Execute,
                "nonexistent local time during daylight-saving transition",
            )),
            _ => Err(SqlError::new(
                SqlErrorCode::DatetimeFieldOverflow,
                SqlErrorPhase::Execute,
                "ambiguous local time during daylight-saving transition",
            )),
        }
    }
}

fn load_tz(zone: &str) -> Result<TzRule, SqlError> {
    if zone.eq_ignore_ascii_case("UTC") || zone.eq_ignore_ascii_case("Etc/UTC") || zone == "Z" {
        return Ok(TzRule { transitions: Vec::new(), default_offset: 0 });
    }
    // Fixed numeric offset like "+05:45" or "-04:00".
    if let Some(off) = parse_fixed_offset(zone) {
        return Ok(TzRule { transitions: Vec::new(), default_offset: off });
    }
    // Reject path traversal or invalid zone characters.
    if zone.is_empty()
        || zone.starts_with('/')
        || zone.contains("..")
        || !zone.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
    {
        return Err(unknown_zone(zone));
    }
    for base in ["/usr/share/zoneinfo", "/var/db/timezone/zoneinfo"] {
        let path = Path::new(base).join(zone);
        if let Ok(bytes) = std::fs::read(&path)
            && let Some(rule) = parse_tzif(&bytes)
        {
            return Ok(rule);
        }
    }
    Err(unknown_zone(zone))
}

fn parse_fixed_offset(zone: &str) -> Option<i32> {
    let (sign, rest) = if let Some(r) = zone.strip_prefix('+') {
        (1i32, r)
    } else {
        (-1i32, zone.strip_prefix('-')?)
    };
    let (hh, mm) = rest.split_once(':')?;
    if hh.len() != 2 || mm.len() != 2 {
        return None;
    }
    let h: i32 = hh.parse().ok()?;
    let m: i32 = mm.parse().ok()?;
    if h > 14 || m >= 60 {
        return None;
    }
    Some(sign * (h * 3600 + m * 60))
}

/// Minimal RFC 8536 TZif v1/v2/v3 parser (prefers the 64-bit v2/v3 block).
fn parse_tzif(data: &[u8]) -> Option<TzRule> {
    if data.len() < 44 || &data[0..4] != b"TZif" {
        return None;
    }
    let version = data[4];
    let v1_hdr = parse_header(&data[20..44])?;
    if matches!(version, b'2' | b'3') {
        let v1_body_len = v1_hdr.timecnt * 4
            + v1_hdr.timecnt
            + v1_hdr.typecnt * 6
            + v1_hdr.charcnt
            + v1_hdr.leapcnt * 8
            + v1_hdr.isstdcnt
            + v1_hdr.isutcnt;
        let v2_start = 44 + v1_body_len;
        if v2_start + 44 <= data.len() && &data[v2_start..v2_start + 4] == b"TZif" {
            let v2_hdr = parse_header(&data[v2_start + 20..v2_start + 44])?;
            return parse_body(&data[v2_start + 44..], v2_hdr, true);
        }
    }
    parse_body(&data[44..], v1_hdr, false)
}

#[derive(Clone, Copy)]
struct TzHeader {
    isutcnt: usize,
    isstdcnt: usize,
    leapcnt: usize,
    timecnt: usize,
    typecnt: usize,
    charcnt: usize,
}

fn parse_header(b: &[u8]) -> Option<TzHeader> {
    if b.len() < 24 { return None; }
    let u = |o: usize| u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) as usize;
    Some(TzHeader {
        isutcnt: u(0),
        isstdcnt: u(4),
        leapcnt: u(8),
        timecnt: u(12),
        typecnt: u(16),
        charcnt: u(20),
    })
}

fn parse_body(b: &[u8], hdr: TzHeader, is_64: bool) -> Option<TzRule> {
    let tsize = if is_64 { 8 } else { 4 };
    let times_end = hdr.timecnt.checked_mul(tsize)?;
    let idx_end = times_end.checked_add(hdr.timecnt)?;
    let types_end = idx_end.checked_add(hdr.typecnt.checked_mul(6)?)?;
    if types_end > b.len() || hdr.typecnt == 0 {
        return None;
    }

    let mut offsets = Vec::with_capacity(hdr.typecnt);
    for i in 0..hdr.typecnt {
        let base = idx_end + i * 6;
        let utoff = i32::from_be_bytes([b[base], b[base + 1], b[base + 2], b[base + 3]]);
        offsets.push(utoff);
    }

    let mut transitions = Vec::with_capacity(hdr.timecnt);
    for i in 0..hdr.timecnt {
        let t = if is_64 {
            let o = i * 8;
            i64::from_be_bytes([
                b[o], b[o + 1], b[o + 2], b[o + 3], b[o + 4], b[o + 5], b[o + 6], b[o + 7],
            ])
        } else {
            let o = i * 4;
            i64::from(i32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]))
        };
        let tidx = b[times_end + i] as usize;
        let off = *offsets.get(tidx)?;
        transitions.push((t, off));
    }

    let default_offset = offsets[0];
    Some(TzRule { transitions, default_offset })
}

/// Convert a UTC instant (ns since Unix epoch) to a local civil timestamp in `zone`.
pub fn utc_to_local_ns(utc_ns: i64, zone: &str) -> Result<i64, SqlError> {
    let rule = load_tz(zone)?;
    let utc_secs = utc_ns.div_euclid(1_000_000_000);
    let sub_ns = utc_ns.rem_euclid(1_000_000_000);
    let off = rule.offset_at_utc(utc_secs);
    let local_secs = utc_secs.checked_add(i64::from(off)).ok_or_else(dt_overflow)?;
    local_secs
        .checked_mul(1_000_000_000)
        .and_then(|s| s.checked_add(sub_ns))
        .ok_or_else(dt_overflow)
}

/// Convert a local civil timestamp (ns since 1970-01-01 00:00:00) in `zone` to a UTC instant.
pub fn local_to_utc_ns(local_ns: i64, zone: &str) -> Result<i64, SqlError> {
    let rule = load_tz(zone)?;
    let local_secs = local_ns.div_euclid(1_000_000_000);
    let sub_ns = local_ns.rem_euclid(1_000_000_000);
    let utc_secs = rule.local_to_utc(local_secs)?;
    utc_secs
        .checked_mul(1_000_000_000)
        .and_then(|s| s.checked_add(sub_ns))
        .ok_or_else(dt_overflow)
}

fn unknown_zone(zone: &str) -> SqlError {
    SqlError::new(
        SqlErrorCode::InvalidParameterValue,
        SqlErrorPhase::Execute,
        format!("time zone '{zone}' not recognized"),
    )
}

fn dt_overflow() -> SqlError {
    SqlError::new(
        SqlErrorCode::DatetimeFieldOverflow,
        SqlErrorPhase::Execute,
        "timestamp out of range",
    )
}
