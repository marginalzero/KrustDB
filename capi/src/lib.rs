//! The KrustDB C library: k.h-compatible objects and calls into one engine
//! embedded in the host process. See `include/krustdb.h` for the contract.
//!
//! # Safety
//! Callers must pass live K objects of the documented types, valid
//! NUL-terminated strings and correct lengths, and follow the reference
//! rules: `k` consumes its arguments, `dot` borrows them.
#![allow(clippy::missing_safety_doc)] // The contract above covers every export.

#[cfg(krustdb_variadic_tail)]
mod varargs;

#[cfg(unix)]
mod descriptors;
#[cfg(unix)]
mod vfs;
mod heap;
mod frames;
pub use frames::{deserialize_ipc, serialize_ipc, validate_ipc_frame};
use krustdb_engine::{Builtin, Column, Database, Dict, ErrorKind, Session, Sym, Table, Value, codec};
use std::{
    alloc::Layout,
    collections::HashMap,
    ffi::{CStr, CString, c_char},
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

/*
 * Preserve the original Rust API for rlib users. Each C symbol is exported
 * once, directly by the corresponding descriptive function below.
 */
#[doc(hidden)]
pub use self::{
    date_from_ymd as ymd,
    date_to_ymd as dj,
    index_value as vi,
    squeeze_list as vk,
    key_table as knt,
    unkey_table as ktd,
    append_atom as ja,
    append_object as jk,
    append_symbol as js,
    append_vector as jv,
    apply_function as dot,
    close_connection as kclose,
    connect as khp,
    connect_with_credentials as khpu,
    deserialize_ipc as d9,
    evaluate_with_args as krustdb_k,
    intern_symbol as ss,
    intern_symbol_n as sn,
    new_atom as ka,
    new_bool as kb,
    new_byte as kg,
    new_char as kc,
    new_date as kd,
    new_datetime as kz,
    new_dictionary as xD,
    new_float as kf,
    new_guid as ku,
    new_int as ki,
    new_long as kj,
    new_real as ke,
    new_short as kh,
    new_string as kp,
    new_string_n as kpn,
    new_symbol as ks,
    new_table as xT,
    new_time as kt,
    new_typed_long as ktj,
    new_vector as ktn,
    release as r0,
    result_or_error as ee,
    retain as r1,
    serialize_ipc as b9,
    validate_ipc_frame as okx,
    set_error as krr,
    set_os_error as orr,
};

/// The k.h object header. Atoms keep their value at offset 8; vectors keep
/// their count there and their items from offset 16.
#[repr(C)]
pub struct K0 {
    pub m: i8,
    pub a: i8,
    pub t: i8,
    pub u: u8,
    pub r: i32,
    pub n: i64,
}

pub type K = *mut K0;
type S = *const c_char;

const ERROR: i8 = -128;
const LAMBDA: i8 = 100;
const NATIVE_FUNCTION: i8 = 112;

const GUID: i8 = 2;

/// Bytes per item of a vector type, or per value of the matching atom:
/// pointers for symbols and general lists, sixteen bytes for a GUID.
fn width(t: i8) -> usize {
    match t.unsigned_abs() {
        1 | 4 | 10 => 1,
        2 => 16,
        5 => 2,
        6 | 8 | 13 | 14 | 17..=19 => 4,
        _ => 8,
    }
}

/// Where an atom's value starts. A GUID atom is laid out like a one-item
/// vector: its count is 1 and its sixteen bytes follow at offset 16, as
/// k.h's `kU` reads them. Every other atom uses the slot at offset 8.
fn atom_offset(t: i8) -> usize {
    if t == -GUID { 16 } else { 8 }
}

/// The allocation for an object of type `t` with `n` items: a 16-byte
/// header, then the items or (for a GUID atom) the value. `None` when the
/// size does not fit in memory.
fn layout(t: i8, n: i64) -> Option<Layout> {
    let body = match t {
        0..=97 => usize::try_from(n).ok()?.checked_mul(width(t))?,
        99 => 16,
        t if t == -GUID => 16,
        _ => 0,
    };
    let size = 16usize.checked_add(body)?;
    let size = if (0..=19).contains(&t) { size.checked_next_power_of_two()? } else { size };
    Layout::from_size_align(size, 16).ok().filter(|l| heap::fits(*l))
}

/// The count field an object of type `t` stores.
fn count_field(t: i8, n: i64) -> i64 {
    match t {
        t if t == -GUID => 1,
        0..=99 if t != 98 => n,
        _ => 0,
    }
}

unsafe fn alloc_k(t: i8, n: i64) -> K {
    let Some(layout) = layout(t, n) else { return error("wsfull") };
    let x = heap::allocate(layout) as K;
    unsafe {
        (*x).t = t;
        (*x).n = count_field(t, n);
    }
    x
}

unsafe fn atom<T>(t: i8, value: T) -> K {
    unsafe {
        let x = alloc_k(t, 0);
        ptr::write((x as *mut u8).add(atom_offset(t)) as *mut T, value);
        x
    }
}

unsafe fn payload<T: Copy>(x: K) -> T {
    unsafe { ptr::read((x as *const u8).add(atom_offset((*x).t)) as *const T) }
}

unsafe fn items<T>(x: K) -> *mut T {
    unsafe { (x as *mut u8).add(16) as *mut T }
}

#[derive(Default)]
struct Symbols {
    // The map key borrows the same leaked bytes as the C string.
    entries: HashMap<&'static [u8], &'static CStr>,
    bytes: i64,
}

fn interned() -> &'static Mutex<Symbols> {
    static TABLE: OnceLock<Mutex<Symbols>> = OnceLock::new();
    TABLE.get_or_init(Default::default)
}

/// Intern a symbol. The pointer stays valid for the life of the process.
fn intern(bytes: &[u8]) -> S {
    let bytes = bytes.split(|&b| b == 0).next().unwrap_or_default();
    let mut table = interned().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(text) = table.entries.get(bytes) {
        return text.as_ptr();
    }
    let text: &'static CStr = Box::leak(CString::new(bytes).expect("no NUL").into_boxed_c_str());
    table.entries.insert(text.to_bytes(), text);
    table.bytes += text.to_bytes_with_nul().len() as i64;
    text.as_ptr()
}

unsafe fn bytes_of<'a>(s: S) -> &'a [u8] {
    if s.is_null() { &[] } else { unsafe { CStr::from_ptr(s) }.to_bytes() }
}

unsafe fn text(s: S) -> String {
    String::from_utf8_lossy(unsafe { bytes_of(s) }).into_owned()
}

fn error(message: &str) -> K {
    unsafe { atom(ERROR, intern(message.as_bytes())) }
}

unsafe fn vector<T: Copy>(t: i8, values: &[T]) -> K {
    unsafe {
        let x = alloc_k(t, values.len() as i64);
        if (*x).t != t { return x; }
        debug_assert_eq!(size_of::<T>(), width(t));
        ptr::copy_nonoverlapping(values.as_ptr(), items(x), values.len());
        x
    }
}

/// Own one reference until the parent can take it. A conversion failing
/// partway through a dictionary, table or list drops all completed children.
struct Owned(K);

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { r0(self.0) }
    }
}

impl Owned {
    fn into_raw(self) -> K {
        let ptr = self.0;
        std::mem::forget(self);
        ptr
    }
}

fn list(values: Vec<Owned>) -> Result<Owned, &'static str> {
    /*
     * SAFETY: alloc_k zeroes all child pointers. If construction is interrupted,
     * r0 releases just the children installed so far and ignores null slots.
     */
    unsafe {
        let parent = Owned(alloc_k(0, values.len() as i64));
        if (*parent.0).t != 0 { return Err("wsfull"); }
        for (i, child) in values.into_iter().enumerate() {
            *items::<K>(parent.0).add(i) = child.into_raw();
        }
        Ok(parent)
    }
}

/*
 * A K never borrows the engine's backing memory. Copy from the original
 * fixed-width slice on little-endian hosts, where the K and codec payloads
 * agree. Keep the existing codec byte order on other hosts.
 */
fn column_k(column: &Column) -> Result<K, &'static str> {
    let t = column.type_code() as i8;
    unsafe {
        Ok(match column {
            Column::Enums(..) => return column_k(&column.resolved()),
            Column::Symbols(values) => {
                let x = Owned(alloc_k(t, values.len() as i64));
                if (*x.0).t == t {
                    for (i, sym) in values.iter().enumerate() {
                        *items::<S>(x.0).add(i) = intern(sym.as_bytes());
                    }
                }
                x.into_raw()
            }
            Column::Mixed(_) | Column::NestedTable(_) => return Err("type"),
            _ if cfg!(target_endian = "big") => {
                let x = Owned(alloc_k(t, column.len() as i64));
                if (*x.0).t == t {
                    let bytes = codec::payload(column).ok_or("type")?;
                    ptr::copy_nonoverlapping(bytes.as_ptr(), items(x.0), bytes.len());
                }
                x.into_raw()
            }
            Column::Bools(v) => vector::<bool>(t, v),
            Column::Guids(v) => vector::<[u8; 16]>(t, v),
            Column::Bytes(v) | Column::Chars(v) => vector::<u8>(t, v),
            Column::Shorts(v) => vector::<i16>(t, v),
            Column::Ints(v) | Column::Months(v) | Column::Dates(v) | Column::Minutes(v)
            | Column::Seconds(v) | Column::Times(v) => vector::<i32>(t, v),
            Column::Longs(v) | Column::Timestamps(v) | Column::Timespans(v) => vector::<i64>(t, v),
            Column::Reals(v) => vector::<f32>(t, v),
            Column::Floats(v) | Column::Datetimes(v) => vector::<f64>(t, v),
        })
    }
}

/// A new object holding `value`.
fn to_k(value: &Value) -> Result<K, &'static str> {
    unsafe {
        Ok(match value {
            Value::Unit => atom(101, 0u8),
            Value::Symbol(s) => atom(-11, intern(s.as_bytes())),
            Value::Enum(domain, i) => return to_k(&domain.resolve_value(*i)),
            Value::Vector(column) => return column_k(column),
            Value::Dict(dict) => {
                let keys = Owned(to_k(dict.keys())?);
                let values = Owned(to_k(dict.values())?);
                xD(keys.into_raw(), values.into_raw())
            }
            Value::List(values) => {
                let children = values.iter().map(|v| to_k(v).map(Owned)).collect::<Result<_, _>>()?;
                list(children)?.into_raw()
            }
            Value::Table(table) => {
                let names = Value::Vector(Column::Symbols(table.columns().iter().map(|(n, _)| Sym::from_name_key(n)).collect()));
                let columns = table.columns().iter().map(|(_, c)| to_k(&Value::column(c.clone())).map(Owned)).collect::<Result<_, _>>()?;
                let names = Owned(to_k(&names)?);
                let columns = list(columns)?;
                xT(xD(names.into_raw(), columns.into_raw()))
            }
            Value::Function(builtin) if builtin.opcode().is_some() => {
                let (t, opcode) = builtin.opcode().expect("checked");
                atom(t as i8, opcode)
            }
            Value::Native(_) => atom(NATIVE_FUNCTION, Box::into_raw(Box::new(value.clone()))),
            // Other functions are opaque: the object owns a boxed value.
            Value::Hole => atom(101, 0xffu8),
            Value::Function(_) | Value::Protected(_) | Value::Lambda(_) | Value::Projection(_) | Value::Composition(_) | Value::Derived(..)
            | Value::Iterator(_) => atom(LAMBDA, Box::into_raw(Box::new(value.clone()))),
            Value::Disk(_) => return Err("type"),
            /*
             * The scalar ABI uses the same fixed-width payload, with
             * GUID bytes at offset 16 and the other values at offset 8.
             */
            scalar => {
                let t = scalar.type_code() as i8;
                match scalar {
                    Value::Bool(v) => atom(t, u8::from(*v)),
                    Value::Guid(v) => atom(t, *v),
                    Value::Byte(v) | Value::Char(v) => atom(t, *v),
                    Value::Short(v) => atom(t, v.to_le_bytes()),
                    Value::Int(v) | Value::Month(v) | Value::Date(v) | Value::Minute(v)
                    | Value::Second(v) | Value::Time(v) => atom(t, v.to_le_bytes()),
                    Value::Long(v) | Value::Timestamp(v) | Value::Timespan(v) => atom(t, v.to_le_bytes()),
                    Value::Real(v) => atom(t, v.to_le_bytes()),
                    Value::Float(v) | Value::Datetime(v) => atom(t, v.to_le_bytes()),
                    _ => return Err("type"),
                }
            }
        })
    }
}

/// The value an object holds. The object stays owned by the caller.
unsafe fn from_k(x: K) -> Result<Value, &'static str> {
    unsafe {
        if x.is_null() {
            return Err("type");
        }
        let n = (*x).n.max(0) as usize;
        let slice = |w| std::slice::from_raw_parts(items::<u8>(x), n * w);
        Ok(match (*x).t {
            -11 => Value::Symbol(Sym::from_bytes(bytes_of(payload(x)))),
            11 => Value::Vector(Column::Symbols(std::slice::from_raw_parts(items::<S>(x), n).iter().map(|&s| Sym::from_bytes(bytes_of(s))).collect())),
            t @ -19..=-1 => {
                let size = codec::width(t.unsigned_abs()).ok_or("type")?;
                let bytes = std::slice::from_raw_parts((x as *const u8).add(atom_offset(t)), size);
                codec::atom_from(t.unsigned_abs(), bytes, true).ok_or("type")?
            }
            t @ 1..=19 => {
                let size = codec::width(t as u8).ok_or("type")?;
                Value::Vector(codec::column_from(t as u8, slice(size), true).ok_or("type")?)
            }
            99 => {
                let parts = std::slice::from_raw_parts(items::<K>(x), 2);
                Value::Dict(Arc::new(Dict::new(from_k(parts[0])?, from_k(parts[1])?)?))
            }
            0 => Value::from_items(std::slice::from_raw_parts(items::<K>(x), n).iter().map(|&item| from_k(item)).collect::<Result<_, _>>()?),
            98 => {
                let dict: K = payload(x);
                if dict.is_null() || (*dict).t != 99 { return Err("type"); }
                let parts = std::slice::from_raw_parts(items::<K>(dict), 2);
                let Value::Vector(Column::Symbols(names)) = from_k(parts[0])? else { return Err("type") };
                let columns = match from_k(parts[1])? {
                    Value::List(columns) => columns.into_vec(),
                    column @ Value::Vector(_) if names.len() == 1 => vec![column],
                    _ => return Err("type"),
                };
                if names.len() != columns.len() { return Err("length"); }
                let columns = names.into_iter().zip(columns).map(|(name, column)| match column {
                    Value::Vector(column) => Ok((name.name_key().into_owned(), column)),
                    Value::List(items) => Ok((name.name_key().into_owned(), Column::Mixed(items))),
                    Value::Table(t) => Ok((name.name_key().into_owned(), Column::NestedTable(t))),
                    _ => Err("type"),
                }).collect::<Result<Vec<_>, _>>()?;
                Value::Table(Arc::new(Table::new(columns).map_err(|_| "length")?))
            }
            LAMBDA | NATIVE_FUNCTION => (*payload::<*const Value>(x)).clone(),
            101 if payload::<u8>(x) == 0 => Value::Unit,
            101 if payload::<u8>(x) == 0xff => Value::Hole,
            t @ (101 | 102) => Value::Function(Builtin::from_opcode(t as u8, payload(x)).ok_or("type")?),
            _ => return Err("type"),
        })
    }
}

/// One engine per process, shared by every caller.
fn with_engine<R>(f: impl FnOnce(&mut Database, &mut Session) -> R) -> R {
    static ENGINE: OnceLock<Mutex<(Database, Session)>> = OnceLock::new();
    let engine = ENGINE.get_or_init(|| Mutex::new((Database::new(), Session::default())));
    let mut guard = engine.lock().unwrap_or_else(PoisonError::into_inner);
    let (db, session) = &mut *guard;
    #[cfg(unix)]
    unsafe { db.attach_process_vfs(vfs::krustdb_vfs_enumerate_v1); }
    f(db, session)
}

/// Run `f`, turning a panic into a q error object.
fn guarded(f: impl FnOnce() -> K) -> K {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| error("panic"))
}

fn result(answer: Result<Value, krustdb_engine::QError>) -> K {
    match answer {
        Ok(value) => to_k(&value).unwrap_or_else(error),
        Err(e) => error(e.text()),
    }
}

enum Export {
    Ready(K),
    Independent(Value),
}

impl Export {
    fn prepare(answer: Result<Value, krustdb_engine::QError>) -> Self {
        match answer {
            Ok(value) if matches!(value.type_code(), -19..=-12 | -10..=-4 | -2 | -1)
                || matches!(&value, Value::Vector(c) if c.independent_payload()) => Self::Independent(value),
            /*
             * Preserve session order for errors, shared or mapped results,
             * callbacks and any conversion that interns symbols.
             */
            other => Self::Ready(result(other)),
        }
    }

    fn finish(self) -> K {
        match self {
            Self::Ready(value) => value,
            Self::Independent(value) => result(Ok(value)),
        }
    }
}

/// Called by the `k` shim with the collected arguments, which it consumes.
#[unsafe(export_name = "krustdb_k")]
pub unsafe extern "C" fn evaluate_with_args(handle: i32, source: S, args: *const K, count: i32) -> K {
    guarded(|| unsafe {
        let source = text(source);
        let args = if count > 0 { std::slice::from_raw_parts(args, count as usize) } else { &[] };
        let values = args.iter().map(|&x| from_k(x)).collect::<Result<Vec<_>, _>>();
        for &x in args { release(x); }
        let values = match values {
            Ok(values) => values,
            Err(text) => return error(text),
        };
        with_engine(|db, session| {
            if handle == 0 {
                let answer = if values.is_empty() {
                    db.evaluate(session, &source)
                } else {
                    db.evaluate(session, &source).and_then(|f| db.apply(session, &f, values))
                };
                return Export::prepare(answer);
            }
            let text = Value::Vector(Column::Chars(source.into_bytes().into()));
            let message = if values.is_empty() {
                text
            } else {
                Value::List(std::iter::once(text).chain(values).collect())
            };
            match db.apply(session, &Value::Int(handle), vec![message]) {
                // A broken or unknown connection is not a q error.
                Err(e) if matches!(e.kind(), ErrorKind::Os | ErrorKind::Domain) => Export::Ready(ptr::null_mut()),
                Ok(_) if handle < 0 => Export::Ready(ptr::without_provenance_mut(1)),
                answer => Export::prepare(answer),
            }
        }).finish()
    })
}

/// Wrap a process-local C function for q evaluation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn dl(entry: Option<unsafe extern "C" fn()>, arity: i64) -> K {
    guarded(|| {
        let Some(entry) = entry else { return error("type"); };
        let Ok(arity) = usize::try_from(arity) else { return error("rank"); };
        let native = unsafe {
            krustdb_engine::extension::NativeFunction::from_entry(entry, krustdb_call_native_v1, arity)
        };
        result(native.map(Value::Native))
    })
}

/// Apply `function` to the items of `args`. Both stay owned by the caller.
#[unsafe(export_name = "dot")]
pub unsafe extern "C" fn apply_function(function: K, args: K) -> K {
    guarded(|| unsafe {
        let (function, args) = match (from_k(function), from_k(args)) {
            (Ok(f), Ok(a)) => (f, a),
            (Err(text), _) | (_, Err(text)) => return error(text),
        };
        let args = match args {
            Value::List(items) => items.into_vec(),
            Value::Vector(column) => (0..column.len()).map(|i| column.item(i)).collect(),
            atom => vec![atom],
        };
        with_engine(|db, session| Export::prepare(db.apply(session, &function, args))).finish()
    })
}

#[unsafe(export_name = "r1")]
pub unsafe extern "C" fn retain(x: K) -> K {
    if x.addr() > 1 {
        unsafe { std::sync::atomic::AtomicI32::from_ptr(&raw mut (*x).r) }
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    x
}

#[unsafe(export_name = "r0")]
pub unsafe extern "C" fn release(x: K) {
    unsafe {
        // k(-h, ...) returns the immediate success flag (K)1.
        if x.addr() <= 1 {
            return;
        }
        if std::sync::atomic::AtomicI32::from_ptr(&raw mut (*x).r)
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel) > 0 {
            return;
        }
        let t = (*x).t;
        match t {
            0 | 99 => {
                let n = if t == 99 { 2 } else { (*x).n.max(0) as usize };
                for i in 0..n { release(*items::<K>(x).add(i)); }
            }
            98 => release(payload(x)),
            LAMBDA | NATIVE_FUNCTION => drop(Box::from_raw(payload::<*mut Value>(x))),
            _ => {}
        }
        heap::release(x as *mut u8, layout(t, (*x).n).expect("an allocated object has a layout"));
    }
}

/// Extend a vector, borrowing every source item. Grow a unique allocation
/// within its size class. Shared vectors detach before their contents change.
unsafe fn append(slot: *mut K, source: *const u8, count: i64) -> K {
    unsafe {
        if slot.is_null() || (*slot).is_null() || count < 0 { return set_error(c"type".as_ptr()); }
        let old = *slot;
        let t = (*old).t;
        if !(0..=19).contains(&t) || t == 3 { return set_error(c"type".as_ptr()); }
        if count == 0 { return old; }
        if source.is_null() { return set_error(c"type".as_ptr()); }
        let n = (*old).n;
        let Some(total) = n.checked_add(count) else { return set_error(c"length".as_ptr()) };
        let Some(new_layout) = layout(t,total) else { return set_error(c"wsfull".as_ptr()) };
        let unique = std::sync::atomic::AtomicI32::from_ptr(&raw mut (*old).r).load(std::sync::atomic::Ordering::Acquire) == 0 && Some(new_layout) == layout(t,n);
        let out = if unique { old } else { alloc_k(t,total) };
        let width = width(t);
        if !unique {
            ptr::copy_nonoverlapping(items::<u8>(old),items::<u8>(out),n as usize * width);
        }
        // The source may be a slice of the old vector, including self-append.
        ptr::copy(source,items::<u8>(out).add(n as usize * width),count as usize * width);
        if t == 0 {
            for i in (if unique { n } else { 0 })..total { retain(*items::<K>(out).add(i as usize)); }
        }
        (*out).u = 0;
        (*out).n = total;
        *slot = out;
        if !unique { release(old); }
        out
    }
}

/// Append one value addressed by `item` using the destination element type.
#[unsafe(export_name = "ja")]
pub unsafe extern "C" fn append_atom(slot: *mut K, item: *const std::ffi::c_void) -> K {
    unsafe { append(slot,item.cast(),1) }
}

/// Append one interned symbol to a symbol vector.
#[unsafe(export_name = "js")]
pub unsafe extern "C" fn append_symbol(slot: *mut K, symbol: S) -> K {
    unsafe {
        if slot.is_null() || (*slot).is_null() || (**slot).t != 11 { return set_error(c"type".as_ptr()); }
        append(slot,(&raw const symbol).cast(),1)
    }
}

/// Append a single object to a mixed list, consuming one reference on success.
#[unsafe(export_name = "jk")]
pub unsafe extern "C" fn append_object(slot: *mut K, item: K) -> K {
    unsafe {
        if slot.is_null() || (*slot).is_null() || (**slot).t != 0 { return set_error(c"type".as_ptr()); }
        let out = append(slot,(&raw const item).cast(),1);
        if !out.is_null() { release(item); }
        out
    }
}

/// Append all items of a borrowed vector of the same type, including self-append.
#[unsafe(export_name = "jv")]
pub unsafe extern "C" fn append_vector(slot: *mut K, vector: K) -> K {
    unsafe {
        if slot.is_null() || (*slot).is_null() || vector.is_null() || (**slot).t != (*vector).t {
            return set_error(c"type".as_ptr());
        }
        append(slot,items::<u8>(vector),(*vector).n)
    }
}

#[unsafe(export_name = "ymd")]
pub extern "C" fn date_from_ymd(year: i32, month: i32, day: i32) -> i32 {
    krustdb_engine::date_days(year, month, day).unwrap_or(i32::MIN)
}
#[unsafe(export_name = "dj")]
pub extern "C" fn date_to_ymd(days: i32) -> i32 {
    krustdb_engine::calendar_date(days).unwrap_or(i32::MIN)
}

/*
 * Only fixed-width types whose every bit pattern is valid reach this
 * helper. Use the engine's null prototype without importing the payload.
 */
#[inline(never)]
fn missing_fixed_item(tag: i8) -> K {
    let Some(column) = codec::column_from(tag as u8, &[], true) else {
        return pending("type");
    };
    to_k(&column.null_item()).unwrap_or_else(pending)
}

/*
 * Keep whole-object conversion and its temporary values off the
 * fixed-width hit path. The caller has already checked the outer tag.
 */
#[inline(never)]
unsafe fn index_converted(x: K, i: i64) -> K {
    // SAFETY: vi borrows a live K and its children for the entire call.
    let value = match unsafe { from_k(x) } {
        Ok(value) => value,
        Err(e) => return pending(e),
    };
    match value.index_at(i) {
        Ok(v) => to_k(&v).unwrap_or_else(pending),
        Err(e) => pending(e.text()),
    }
}

#[unsafe(export_name = "vi")]
pub unsafe extern "C" fn index_value(x:K,i:i64)->K {
    guarded(||unsafe {
        if x.is_null() || !matches!((*x).t,0..=19|98) {return pending("type");}
        if (*x).t==0 && (0..(*x).n).contains(&i) {return r1(*items::<K>(x).add(i as usize));}
        /*
         * A fixed-width vector and its matching atom have the same K payload
         * bytes. Keep whole-vector validation for booleans and interning for
         * symbols. Missing indices still follow the engine's null rules.
         */
        let tag = (*x).t;
        if matches!(tag, GUID | 4..=10 | 12..=19) {
            if !(0..(*x).n).contains(&i) {
                return missing_fixed_item(tag);
            }
            let size = width(tag);
            let atom = alloc_k(-tag, 0);
            /*
             * SAFETY: x is a live K vector, so its checked layout includes
             * this in-range item. The fresh atom owns disjoint storage.
             * GUID atoms have a count and use offset 16, unlike other atoms.
             */
            ptr::copy_nonoverlapping(
                items::<u8>(x).add(i as usize * size),
                atom.cast::<u8>().add(atom_offset(-tag)),
                size,
            );
            return atom;
        }
        index_converted(x, i)
    })
}
#[unsafe(export_name = "vk")]
pub unsafe extern "C" fn squeeze_list(x: K) -> K {
    guarded(|| unsafe {
        if x.is_null() || (*x).t != 0 {
            return x;
        }
        match from_k(x) {
            Ok(v @ (Value::Vector(_) | Value::Table(_))) => {
                let out = to_k(&v).unwrap_or_else(pending);
                if !out.is_null() {
                    release(x);
                }
                out
            }
            _ => x,
        }
    })
}
#[unsafe(export_name = "knt")]
pub unsafe extern "C" fn key_table(n: i64, x: K) -> K {
    guarded(|| unsafe {
        let Ok(value) = from_k(x) else {
            return pending("type");
        };
        let Value::Table(t) = &value else {
            return pending("type");
        };
        if n < 0 || n as usize >= t.columns().len() {
            return pending("length");
        }
        match value.key_columns(n) {
            Ok(v) => to_k(&v).unwrap_or_else(pending),
            Err(e) => pending(e.text()),
        }
    })
}
#[unsafe(export_name = "ktd")]
pub unsafe extern "C" fn unkey_table(x: K) -> K {
    guarded(|| unsafe {
        if x.is_null() || (*x).t == 98 {
            return x;
        }
        let value = from_k(x);
        release(x);
        let Ok(v @ Value::Dict(_)) = value else {
            return pending("type");
        };
        match v.key_columns(0) {
            Ok(v) => to_k(&v).unwrap_or_else(pending),
            Err(e) => pending(e.text()),
        }
    })
}

#[unsafe(export_name = "ka")]
pub extern "C" fn new_atom(t: i32) -> K {
    unsafe { alloc_k(t as i8, 0) }
}

#[unsafe(export_name = "kb")]
pub extern "C" fn new_bool(x: i32) -> K {
    unsafe { atom(-1, u8::from(x != 0)) }
}

#[unsafe(export_name = "kc")]
pub extern "C" fn new_char(x: i32) -> K {
    unsafe { atom(-10, x as u8) }
}

#[unsafe(export_name = "ki")]
pub extern "C" fn new_int(x: i32) -> K {
    unsafe { atom(-6, x) }
}

#[unsafe(export_name = "kj")]
pub extern "C" fn new_long(x: i64) -> K {
    unsafe { atom(-7, x) }
}

macro_rules! scalar_constructor {
    ($name:ident, $symbol:literal, $arg:ty, $stored:ty, $tag:expr) => {
        #[unsafe(export_name = $symbol)]
        pub extern "C" fn $name(x: $arg) -> K { unsafe { atom($tag, x as $stored) } }
    }
}
scalar_constructor!(new_byte, "kg", i32, u8, -4);
scalar_constructor!(new_short, "kh", i32, i16, -5);
scalar_constructor!(new_real, "ke", f64, f32, -8);
scalar_constructor!(new_float, "kf", f64, f64, -9);
scalar_constructor!(new_datetime, "kz", f64, f64, -15);
scalar_constructor!(new_time, "kt", i32, i32, -19);

/// A GUID, as k.h's `U`: sixteen bytes passed by value.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct U {
    pub g: [u8; 16],
}

/// A GUID atom from its sixteen bytes.
#[unsafe(export_name = "ku")]
pub extern "C" fn new_guid(x: U) -> K {
    unsafe { atom(-GUID, x.g) }
}

#[unsafe(export_name = "kd")]
pub extern "C" fn new_date(x: i32) -> K {
    unsafe { atom(-14, x) }
}

#[unsafe(export_name = "ks")]
pub unsafe extern "C" fn new_symbol(x: S) -> K {
    unsafe { atom(-11, intern_symbol(x)) }
}

#[unsafe(export_name = "ktj")]
pub extern "C" fn new_typed_long(t: i32, x: i64) -> K {
    unsafe { atom(t as i8, x) }
}

#[unsafe(export_name = "kp")]
pub unsafe extern "C" fn new_string(x: S) -> K {
    unsafe { vector(10, if x.is_null() { &[] } else { CStr::from_ptr(x).to_bytes() }) }
}

#[unsafe(export_name = "kpn")]
pub unsafe extern "C" fn new_string_n(x: S, n: i64) -> K {
    unsafe {
        if x.is_null() || n <= 0 {
            return vector::<u8>(10, &[]);
        }
        vector(10, std::slice::from_raw_parts(x.cast::<u8>(), n as usize))
    }
}

/// A vector of `n` zeroed items; `t` 0 makes a general list of null items.
#[unsafe(export_name = "ktn")]
pub extern "C" fn new_vector(t: i32, n: i64) -> K {
    if !(0..=97).contains(&t) || !(0..=1 << 40).contains(&n) {
        return error("type");
    }
    unsafe { alloc_k(t as i8, n) }
}

/// A dictionary of `keys` to `values`, which it takes ownership of.
#[unsafe(export_name = "xD")]
pub unsafe extern "C" fn new_dictionary(keys: K, values: K) -> K {
    unsafe {
        let x = alloc_k(99, 2);
        *items::<K>(x) = keys;
        *items::<K>(x).add(1) = values;
        x
    }
}

/// A table from a dictionary of column names to columns, which it takes
/// ownership of.
#[unsafe(export_name = "xT")]
pub unsafe extern "C" fn new_table(dict: K) -> K {
    unsafe { atom(98, dict) }
}

#[unsafe(export_name = "krr")]
pub unsafe extern "C" fn set_error(message: S) -> K {
    PENDING_ERROR.set(unsafe { intern_symbol(message) });
    ptr::null_mut()
}

thread_local! { static PENDING_ERROR: std::cell::Cell<S> = const { std::cell::Cell::new(ptr::null()) }; }

#[unsafe(export_name = "ee")]
pub unsafe extern "C" fn result_or_error(x: K) -> K {
    if !x.is_null() { return x; }
    let s = PENDING_ERROR.replace(ptr::null());
    unsafe { atom(ERROR, if s.is_null() { intern(b"") } else { s }) }
}

fn pending(message: &str) -> K {
    PENDING_ERROR.set(intern(message.as_bytes()));
    ptr::null_mut()
}

#[unsafe(export_name = "orr")]
pub unsafe extern "C" fn set_os_error(message: S) -> K {
    let code = std::io::Error::last_os_error();
    pending(&format!("{}. OS reports: {code}", unsafe { text(message) }))
}

#[unsafe(export_name = "ss")]
pub unsafe extern "C" fn intern_symbol(x: S) -> S {
    if x.is_null() { return intern(b"") }
    intern(unsafe { CStr::from_ptr(x) }.to_bytes())
}

#[unsafe(export_name = "sn")]
pub unsafe extern "C" fn intern_symbol_n(x: S, n: i32) -> S {
    if x.is_null() || n <= 0 { return intern(b"") }
    intern(unsafe { std::slice::from_raw_parts(x.cast::<u8>(), n as usize) })
}

thread_local! {
    static TLS_INIT_ERROR: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Return the effective TLS settings or expose the most recent TLS
/// initialization error on the calling thread through ee().
#[unsafe(no_mangle)]
pub extern "C" fn sslInfo(_x: K) -> K {
    guarded(|| {
        if let Some(reason) = TLS_INIT_ERROR.with_borrow(Clone::clone) {
            return pending(&reason);
        }
        match krustdb_engine::tls::settings() {
            Ok(value) => to_k(&value).unwrap_or_else(pending),
            Err(e) => pending(&e.to_string()),
        }
    })
}

unsafe fn open(host: S, port: i32, credentials: S, timeout: i32, flags: i32) -> i32 {
    use std::{io::ErrorKind, time::Duration};
    // This engine negotiates the ordinary frame-size profile.
    if flags != 0 && flags != 2 || timeout < 0 || host.is_null() { return -1; }
    let Ok(port) = u16::try_from(port) else {return -1;};
    let hostname = unsafe { text(host) };
    let user = (!credentials.is_null()).then(|| unsafe { text(credentials) });
    let deadline = if timeout == 0 {Duration::from_secs(10)} else {Duration::from_millis(timeout as u64)};
    if flags == 2 { TLS_INIT_ERROR.set(None); }
    with_engine(|db, _| match db.open_connection(&hostname, port, user.as_deref(), flags == 2, deadline) {
        Ok(handle) => handle,
        Err(e) if e.get_ref().is_some_and(|inner| inner.is::<krustdb_engine::tls::ClientConfigError>()) => {
            TLS_INIT_ERROR.set(Some(e.to_string()));
            -3
        }
        Err(e) if e.kind() == ErrorKind::PermissionDenied => 0,
        Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => -2,
        Err(_) => -1,
    })
}

/// Connect to a q process. Returns a handle, 0 if the server refused the
/// credentials, or -1 if the connection failed.
#[unsafe(export_name = "khp")]
pub unsafe extern "C" fn connect(host: S, port: i32) -> i32 {
    unsafe {open(host, port, ptr::null(), 0, 0)}
}

#[unsafe(export_name = "khpu")]
pub unsafe extern "C" fn connect_with_credentials(host: S, port: i32, credentials: S) -> i32 {
    unsafe {open(host, port, credentials, 0, 0)}
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn khpun(host: S, port: i32, credentials: S, timeout: i32) -> i32 {
    unsafe {open(host, port, credentials, timeout, 0)}
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn khpunc(host: S, port: i32, credentials: S, timeout: i32, flags: i32) -> i32 {
    unsafe {open(host, port, credentials, timeout, flags)}
}

#[unsafe(export_name = "kclose")]
pub extern "C" fn close_connection(handle: i32) {
    with_engine(|db, session| {
        let _ = db.apply(session, &Value::Function(Builtin::Hclose), vec![Value::Int(handle)]);
    });
}

/// Synchronous bridge used by the engine's native loader. The callback
/// copies the result before the bridge releases its temporary buffer.
///
/// # Safety
/// The entry must implement the declared K ABI. The input, output context
/// and callback must remain valid for the duration of this synchronous call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn krustdb_call_native_v1(
    entry:unsafe extern "C" fn(), arity:usize, data:*const u8,n:usize,
    receive:unsafe extern "C" fn(*mut std::ffi::c_void,*const u8,usize),out:*mut std::ffi::c_void,
) {
    unsafe extern "C" {fn krustdb_dispatch_native(entry:unsafe extern "C" fn(),argc:usize,args:*mut K)->K;}
    let work=||unsafe {
        let bytes=std::slice::from_raw_parts(data,n);
        let (Value::List(args),used)=codec::decode(bytes,true).map_err(|_|"type".to_owned())? else {return Err("type".to_owned());};
        if used!=n || arity!=args.len() || arity>8 {return Err("rank".to_owned());}
        let owned=args.iter().map(|v|to_k(v).map(Owned).map_err(str::to_owned)).collect::<Result<Vec<_>,_>>()?;
        let mut args=owned.iter().map(|x|x.0).collect::<Vec<_>>();
        let saved=PENDING_ERROR.replace(ptr::null());
        let res=Owned(krustdb_dispatch_native(entry,arity,args.as_mut_ptr()));
        let signaled=PENDING_ERROR.replace(saved);
        let value=if res.0.is_null() {
            if !signaled.is_null(){return Err(text(signaled));}
            Value::Unit
        }else if (*res.0).t==ERROR {return Err(text(payload(res.0)));}
        else {from_k(res.0).map_err(str::to_owned)?};
        let mut b=Vec::new();codec::encode(&value,&mut b).map_err(str::to_owned)?;Ok(b)
    };
    let bytes=catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_|Err("panic".into())).unwrap_or_else(|e|codec::encode_error(&e));
    unsafe{receive(out,bytes.as_ptr(),bytes.len());}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_failures_drop_partial_lists_tables_and_dictionaries() {
        use krustdb_engine::disk::{DiskTable, Layout};
        let disk = Value::Disk(Arc::new(DiskTable {
            name: "t".into(),
            root: "root".into(),
            columns: vec!["a".into()],
            layout: Layout::Splayed { dir: "root/t".into(), source: ":root/t/".into() },
        }));
        let col = Column::Longs(vec![1, 2].into());
        let bad = vec![Value::Vector(col.clone()), disk];
        let list = Value::List(bad.clone().into());
        let table = Value::Table(Arc::new(Table::new(vec![
            ("a".into(), col.clone()),
            ("b".into(), Column::Mixed(bad.into())),
        ]).unwrap()));
        let dict = Value::Dict(Arc::new(Dict::new(Value::Vector(col), list.clone()).unwrap()));
        let live = heap::snapshot()[0];
        for value in [list, table, dict] {
            for _ in 0..10 {
                assert_eq!(to_k(&value), Err("type"));
                assert_eq!(heap::snapshot()[0], live);
            }
        }
        let good = Value::List(vec![Value::Long(7), Value::Symbol("a".into())].into());
        let owned = Owned(to_k(&good).unwrap());
        assert_eq!(unsafe { from_k(owned.0) }.unwrap(), good);
        drop(owned);
        assert_eq!(heap::snapshot()[0], live);
    }

    #[test]
    fn deferred_exports_avoid_aliases_and_preserve_concurrent_results() {
        let v = Value::Vector(Column::Longs(vec![7, 42].into()));
        let Export::Ready(k) = Export::prepare(Ok(v.clone())) else { panic!("shared result deferred") };
        drop(Owned(k));
        let pending = Export::prepare(Ok(v));
        assert!(matches!(pending, Export::Independent(_)));
        drop(Owned(pending.finish()));
        std::thread::scope(|scope| {
            for i in 0..8 {
                scope.spawn(move || unsafe {
                    for _ in 0..10 {
                        let query = if i % 2 == 0 { c"til 10000" } else { c"6*7" };
                        let out = Owned(krustdb_k(0, query.as_ptr(), ptr::null(), 0));
                        if i % 2 == 0 {
                            assert_eq!((*out.0).t, 7);
                            assert_eq!((*out.0).n, 10000);
                            assert_eq!(*items::<i64>(out.0).add(9999), 9999);
                        } else {
                            assert_eq!((*out.0).t, -7);
                            assert_eq!(payload::<i64>(out.0), 42);
                        }
                    }
                });
            }
        });
    }

    #[test]
    fn symbol_bytes_and_pointers_survive_concurrent_hits() {
        let expected = intern(&[255, 254]) as usize;
        assert_eq!(intern(&[255, 254, 0, 3]) as usize, expected);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..256 {
                        assert_eq!(intern(&[255, 254]) as usize, expected);
                    }
                });
            }
        });
        let table = interned().lock().unwrap();
        assert_eq!(table.bytes, table.entries.keys().map(|k| k.len() as i64 + 1).sum());
    }

    #[test]
    fn exported_payloads_match_the_codec_and_outlive_source_columns() {
        for tag in 1u8..=19 {
            let Some(size) = codec::width(tag) else { continue; };
            let bytes = (0..size * 37).map(|i| if tag == 1 { (i % 2) as u8 } else { i.wrapping_mul(151) as u8 }).collect::<Vec<_>>();
            let column = codec::column_from(tag, &bytes, true).unwrap();
            let atom = Owned(to_k(&column.item(7)).unwrap());
            let vector = Owned(to_k(&Value::Vector(column)).unwrap());
            unsafe {
                assert_eq!((*vector.0).t, tag as i8);
                assert_eq!((*vector.0).n, 37);
                assert_eq!(std::slice::from_raw_parts(items::<u8>(vector.0), bytes.len()), bytes);
                let ptr = atom.0.cast::<u8>().add(atom_offset((*atom.0).t));
                assert_eq!(std::slice::from_raw_parts(ptr, size), &bytes[7*size..8*size]);
            }
        }
    }

    #[test]
    fn vi_matches_the_engine_for_fixed_width_items_and_missing_indices() {
        let mut seed = 41_u64;
        unsafe {
            for t in 1_i8..=19 {
                if codec::width(t as u8).is_none() {
                    continue;
                }
                let n = 67;
                let x = ktn(t.into(), n);
                let bytes = std::slice::from_raw_parts_mut(items::<u8>(x), n as usize * width(t));
                for b in bytes.iter_mut() {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    *b = (seed >> 56) as u8;
                    if t == 1 { *b &= 1; }
                }
                bytes[..width(t)].fill(0);
                if t != 1 {
                    bytes[width(t)..2 * width(t)].fill(0xff);
                    bytes[2 * width(t)..3 * width(t)].fill(0);
                    bytes[3 * width(t) - 1] = 0x80;
                }
                let baseline = from_k(x).unwrap();
                for i in (-1..=n).chain([i64::MIN, i64::MAX]) {
                    let expected = to_k(&baseline.index_at(i).unwrap()).unwrap();
                    let actual = vi(x, i);
                    assert!(!actual.is_null());
                    assert_eq!((*actual).t, -t);
                    let size = layout(-t, 0).unwrap().size();
                    let raw = |k: K| std::slice::from_raw_parts(k.cast::<u8>(), size);
                    assert_eq!(raw(actual), raw(expected), "tag {t}, index {i}");
                    r0(actual);
                    r0(expected);
                }
                assert_eq!((*x).r, 0);
                r0(x);
            }
            for tag in [GUID, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15, 16, 17, 18, 19] {
                let x = ktn(tag.into(), 0);
                let alias = r1(x);
                let expected = Owned(to_k(&from_k(x).unwrap().index_at(-1).unwrap()).unwrap());
                let null = Owned(vi(alias, 0));
                assert!(!null.0.is_null());
                assert_eq!((*x).r, 1);
                r0(x);
                r0(alias);
                assert_eq!((*null.0).t, -tag);
                assert_eq!((*null.0).r, 0);
                let size = layout(-tag, 0).unwrap().size();
                let raw = |k: K| std::slice::from_raw_parts(k.cast::<u8>(), size);
                assert_eq!(raw(null.0), raw(expected.0), "empty tag {tag}");
                if tag == 10 { assert_eq!(payload::<u8>(null.0), b' '); }
            }
            let bad = ktn(1, 2);
            *items::<u8>(bad).add(1) = 2;
            assert!(vi(bad, 0).is_null());
            r0(ee(ptr::null_mut()));
            assert!(vi(bad, -1).is_null());
            r0(ee(ptr::null_mut()));
            r0(bad);
        }
    }

    #[test]
    fn object_widths_match_the_codec_and_sizes_are_checked() {
        for t in 1u8..=19 {
            if let Some(w) = codec::width(t) {
                assert_eq!(width(t as i8), w, "type {t}");
            }
        }
        assert_eq!(width(GUID), 16);
        assert_eq!((layout(-GUID, 0).unwrap().size(), count_field(-GUID, 0)), (32, 1));
        assert_eq!(layout(GUID, 3).unwrap().size(), 16 + 48);
        assert!(layout(7, i64::MAX).is_none(), "an impossible size is refused, not wrapped");
        assert!(layout(GUID, -1).is_none());
    }
}
