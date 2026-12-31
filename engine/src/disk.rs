//! Tables stored as one file per column: splayed in one directory, or
//! partitioned across directories named by date, month, year or integer,
//! possibly spread over the segments `par.txt` lists.
use crate::{Column, Value};
use std::{fmt, path::{Path, PathBuf}};

#[derive(Debug, PartialEq, Eq)]
pub struct DiskTable {
    pub name: String,
    /// The database root, where enumeration domains such as `sym` live.
    pub root: PathBuf,
    /// Stored column names in `.d` order. A partitioned table also has its
    /// partition column, which is not stored.
    pub columns: Vec<String>,
    pub layout: Layout,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Layout {
    /// One directory holding every column.
    Splayed { dir: PathBuf, source: crate::Sym },
    /// Partitions in ascending order of their values (ties in segment
    /// order), each with the directory for this table's columns there. A
    /// partition may lack the table; reading it then fails.
    Partitioned { field: String, parts: Vec<(Value, PathBuf)> },
}

/// The kind of value a partition directory's name gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionKind {
    Date,
    Month,
    Year,
    Int,
}

impl PartitionKind {
    /// The virtual column's name.
    pub fn field(self) -> &'static str {
        match self {
            Self::Date => "date",
            Self::Month => "month",
            Self::Year => "year",
            Self::Int => "int",
        }
    }

    /// The kind and value of a partition directory name: `2026.12.01`,
    /// `2026.12`, `2026` or `0`.
    pub fn parse(name: &str) -> Option<(Self, Value)> {
        if let Some(days) = crate::parse::parse_date(name) {
            return Some((Self::Date, Value::Date(days)));
        }
        if name.len() == 7 && name.as_bytes()[4] == b'.' {
            let (year, month) = (name[..4].parse::<i32>().ok()?, name[5..].parse::<i32>().ok()?);
            if (1..=12).contains(&month) && name[..4].bytes().all(|b| b.is_ascii_digit()) {
                return Some((Self::Month, Value::Month((year - 2000) * 12 + month - 1)));
            }
            return None;
        }
        if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
            let n: i64 = name.parse().ok()?;
            let kind = if name.len() == 4 && n >= 1000 { Self::Year } else { Self::Int };
            return Some((kind, Value::Long(n)));
        }
        None
    }

    /// The directory name for a partition value.
    pub fn directory(value: &Value) -> Option<String> {
        match value {
            Value::Date(_) | Value::Month(_) => Some(value.to_string().trim_end_matches('m').to_owned()),
            Value::Long(n) if *n >= 0 => Some(n.to_string()),
            Value::Int(n) if *n >= 0 => Some(n.to_string()),
            _ => None,
        }
    }
}

impl DiskTable {
    /// Column names as queries see them: the partition column first.
    pub fn schema(&self) -> Vec<String> {
        let mut names = Vec::with_capacity(self.columns.len() + 1);
        if let Layout::Partitioned { field, .. } = &self.layout {
            names.push(field.clone());
        }
        names.extend(self.columns.iter().cloned());
        names
    }

    /// The partition column's name, if the table is partitioned.
    pub fn field(&self) -> Option<&str> {
        match &self.layout {
            Layout::Partitioned { field, .. } => Some(field),
            Layout::Splayed { .. } => None,
        }
    }

    /// Each stored part: its partition value, if any, and its directory.
    pub fn parts(&self) -> Vec<(Option<&Value>, &Path)> {
        match &self.layout {
            Layout::Splayed { dir, .. } => vec![(None, dir.as_path())],
            Layout::Partitioned { parts, .. } => parts.iter().map(|(value, dir)| (Some(value), dir.as_path())).collect(),
        }
    }

    /// A partition column of `rows` copies of a partition value.
    pub fn partition_column(value: &Value, rows: usize) -> Column {
        Column::repeat(value, rows).expect("a partition value is an atom")
    }
}

impl fmt::Display for DiskTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.layout {
            Layout::Splayed { source, .. } => write!(f, "`{source}"),
            Layout::Partitioned { .. } => write!(f, "`:{}/{}", self.root.display(), self.name),
        }
    }
}
