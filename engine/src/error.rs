//! q errors. Every frontend renders the same diagnostic: the CLI prints it,
//! IPC sends it as an error body.
use std::{fmt, io};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    Type,
    Rank,
    Length,
    Domain,
    /// A name that is not bound. The diagnostic is the name itself.
    Name,
    Parse,
    Assign,
    /// A view that depends on itself.
    Loop,
    Access,
    Os,
    Limit,
    Nyi,
    /// A position outside the value.
    Index,
    /// Recursion too deep.
    Stack,
    /// An error from a remote process or a signal whose text has no
    /// category here.
    Other,
    /// Internal: a `:x` return leaving a lambda. Never reported.
    Return,
}

impl ErrorKind {
    fn text(self) -> &'static str {
        match self {
            Self::Type => "type",
            Self::Rank => "rank",
            Self::Length => "length",
            Self::Domain => "domain",
            Self::Name => "name",
            Self::Parse => "parse",
            Self::Assign => "assign",
            Self::Loop => "loop",
            Self::Access => "access",
            Self::Os => "os",
            Self::Limit => "limit",
            Self::Nyi => "nyi",
            Self::Index => "index",
            Self::Stack => "stack",
            Self::Other => "error",
            Self::Return => "return",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QError {
    kind: ErrorKind,
    text: String,
    position: Option<usize>,
    frame: Option<String>,
    pub(crate) calls: Vec<(std::sync::Arc<crate::Lambda>, usize)>,
}

impl QError {
    pub fn new(kind: ErrorKind) -> Self {
        Self::with_text(kind, kind.text())
    }

    pub fn with_text(kind: ErrorKind, text: impl Into<String>) -> Self {
        Self { kind, text: text.into(), position: None, frame: None, calls: Vec::new() }
    }

    /// An error received as text, such as a remote error response. Known
    /// spellings keep their category.
    pub fn from_text(text: &str) -> Self {
        use ErrorKind::*;
        let kind = [Type, Rank, Length, Domain, Parse, Assign, Loop, Access, Limit, Nyi, Index, Stack]
            .into_iter()
            .find(|kind| kind.text() == text)
            .unwrap_or(Other);
        Self::with_text(kind, text)
    }

    pub fn name(name: &str) -> Self {
        Self::with_text(ErrorKind::Name, name)
    }

    pub fn os(err: &io::Error) -> Self {
        Self::with_text(ErrorKind::Os, err.to_string())
    }

    /// Attach a byte offset into the evaluated source.
    pub fn at(mut self, position: usize) -> Self {
        self.position.get_or_insert(position);
        self
    }

    /// Move the position by `offset` bytes, for source evaluated after a prefix.
    pub(crate) fn shifted(mut self, offset: usize) -> Self {
        if let Some(position) = &mut self.position { *position += offset; }
        self
    }

    /// Attach the innermost frame, such as `script.q:3`, if none is set yet.
    pub fn in_frame(mut self, frame: impl Into<String>) -> Self {
        self.frame.get_or_insert_with(|| frame.into());
        self
    }

    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The public diagnostic, without the leading quote.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn position(&self) -> Option<usize> {
        self.position
    }

    pub fn frame(&self) -> Option<&str> {
        self.frame.as_deref()
    }
}

impl fmt::Display for QError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for QError {}
