//! KrustDB column engine: values, tables, the evaluator, storage, IPC and
//! the host services they run on.

/// KrustDB Semantic Version (`MAJOR.MINOR.PATCH`) from Cargo metadata.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

mod table;
mod value;
mod bytecode;
mod fast_hash;
mod pool;
mod function_image;
pub mod codec;
pub mod crypto;
pub mod disk;
pub mod encoded;
pub mod error;
pub mod eval;
pub mod fs;
pub mod host;
pub mod items;
pub mod ipc;
pub mod parse;
pub mod protected;
pub mod storage;
pub mod sym;
mod index_image;
mod literal;
mod ops;

pub use error::{ErrorKind, QError};
pub use eval::{DebugFrame, FrameId, Callback, Catalog, Database, LineageUsage, LogDamage, LogInspection, LogReport, LogSync, Origin, RequestContext, Session, checkpoint_path, set_stack_budget};
pub use host::{FilePolicy, Host, Stream, SystemHost, TestHost};
pub use items::{Attr, Items};
pub use parse::Mode;
pub use table::{Column, Table, TableError};
pub use sym::Sym;
pub use value::{calendar_date, date_days, Adverb, Builtin, Dict, DisplayOptions, Domain, Lambda, Projection, Value, render};

pub mod memory;
pub mod tls;

pub mod extension;

#[cfg(feature = "sql")]
pub mod sql;
