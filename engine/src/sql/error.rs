//! SQL error codes (SQLSTATE) and source-located diagnostics.

use std::fmt;

/// Stable byte span inside the submitted SQL source (0-based, half-open).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub const fn empty(pos: usize) -> Self {
        Self { start: pos, end: pos }
    }
}

/// 1-based line and column corresponding to a byte offset in SQL source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Location {
    pub line: usize,
    pub column: usize,
}

impl Location {
    pub fn from_offset(source: &str, byte_offset: usize) -> Self {
        let clamped = byte_offset.min(source.len());
        let mut line = 1;
        let mut col = 1;
        let bytes = source.as_bytes();
        let mut i = 0;
        while i < clamped {
            match bytes[i] {
                b'\r' => {
                    line += 1;
                    col = 1;
                    if i + 1 < clamped && bytes[i + 1] == b'\n' {
                        i += 1;
                    }
                }
                b'\n' => {
                    line += 1;
                    col = 1;
                }
                b => {
                    // Advance column per UTF-8 scalar value.
                    if (b & 0xC0) != 0x80 {
                        col += 1;
                    }
                }
            }
            i += 1;
        }
        Self { line, column: col }
    }
}

/// SQLSTATE error codes used by the native SQL interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlErrorCode {
    FeatureNotSupported,
    CardinalityViolation,
    StringDataRightTruncation,
    NumericValueOutOfRange,
    DivisionByZero,
    InvalidDatetimeFormat,
    DatetimeFieldOverflow,
    InvalidCharacterValue,
    InvalidTextRepresentation,
    InvalidParameterValue,
    PermissionDenied,
    ReadOnlySqlTransaction,
    SyntaxError,
    UndefinedColumn,
    UndefinedFunction,
    UndefinedTable,
    UndefinedParameter,
    DuplicateAlias,
    AmbiguousColumn,
    AmbiguousAlias,
    DatatypeMismatch,
    GroupingError,
    IndeterminateDatatype,
    WindowingError,
    InsufficientResources,
    ProgramLimitExceeded,
    QueryCanceled,
    DuplicateTable,
    DuplicateColumn,
    NotNullViolation,
    UniqueViolation,
    CheckViolation,
    ForeignKeyViolation,
    InvalidTransaction,
    InvalidSavepoint,
    SerializationFailure,
    DependentObjects,
    InternalError,
}

impl SqlErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FeatureNotSupported => "0A000",
            Self::CardinalityViolation => "21000",
            Self::StringDataRightTruncation => "22001",
            Self::NumericValueOutOfRange => "22003",
            Self::DivisionByZero => "22012",
            Self::InvalidDatetimeFormat => "22007",
            Self::DatetimeFieldOverflow => "22008",
            Self::InvalidCharacterValue => "22021",
            Self::InvalidTextRepresentation => "22P02",
            Self::InvalidParameterValue => "22023",
            Self::PermissionDenied => "42501",
            Self::ReadOnlySqlTransaction => "25006",
            Self::SyntaxError => "42601",
            Self::UndefinedColumn => "42703",
            Self::UndefinedFunction => "42883",
            Self::UndefinedTable => "42P01",
            Self::UndefinedParameter => "42P02",
            Self::DuplicateAlias => "42712",
            Self::AmbiguousColumn => "42702",
            Self::AmbiguousAlias => "42P09",
            Self::DatatypeMismatch => "42804",
            Self::GroupingError => "42803",
            Self::IndeterminateDatatype => "42P18",
            Self::WindowingError => "42P20",
            Self::InsufficientResources => "53000",
            Self::ProgramLimitExceeded => "54000",
            Self::QueryCanceled => "57014",
            Self::DuplicateTable => "42P07",
            Self::DuplicateColumn => "42701",
            Self::NotNullViolation => "23502",
            Self::UniqueViolation => "23505",
            Self::CheckViolation => "23514",
            Self::ForeignKeyViolation => "23503",
            Self::InvalidTransaction => "25000",
            Self::InvalidSavepoint => "3B001",
            Self::SerializationFailure => "40001",
            Self::DependentObjects => "2BP01",
            Self::InternalError => "XX000",
        }
    }
}

/// Phase in which a SQL failure occurred.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlErrorPhase {
    Lex,
    Parse,
    Bind,
    Prepare,
    Execute,
    Catalog,
}

/// Structured SQL diagnostic with stable SQLSTATE, phase, and source span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlError {
    code: SqlErrorCode,
    phase: SqlErrorPhase,
    message: String,
    span: Option<Span>,
    location: Option<Location>,
}

impl SqlError {
    pub fn new(code: SqlErrorCode, phase: SqlErrorPhase, message: impl Into<String>) -> Self {
        Self {
            code,
            phase,
            message: message.into(),
            span: None,
            location: None,
        }
    }

    pub fn at(mut self, span: Span, source: &str) -> Self {
        self.span = Some(span);
        self.location = Some(Location::from_offset(source, span.start));
        self
    }

    pub fn with_span(mut self, span: Span) -> Self {
        self.span = Some(span);
        self
    }

    pub fn with_source(mut self, source: &str) -> Self {
        if let Some(span) = self.span
            && self.location.is_none()
        {
            self.location = Some(Location::from_offset(source, span.start));
        }
        self
    }

    pub fn code(&self) -> SqlErrorCode {
        self.code
    }

    pub fn sqlstate(&self) -> &'static str {
        self.code.as_str()
    }

    pub fn phase(&self) -> SqlErrorPhase {
        self.phase
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn span(&self) -> Option<Span> {
        self.span
    }

    pub fn location(&self) -> Option<Location> {
        self.location
    }
}

impl fmt::Display for SqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.sqlstate(), self.message)?;
        if let Some(loc) = self.location {
            write!(f, " at line {}, column {}", loc.line, loc.column)?;
        }
        Ok(())
    }
}

impl std::error::Error for SqlError {}
