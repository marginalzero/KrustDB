//! Encoded files: q's block containers, `kxzipped` when compressed and
//! `kxzippEd` when also encrypted. Callers see logical bytes: offsets and
//! lengths of the file as it was before encoding, whatever size its
//! physical blocks have.
//!
//! A container is the magic, the blocks in order, then a footer:
//!
//! | Bytes | Field |
//! |---|---|
//! | 4 | Version: 3, or 4 with a per-file data key |
//! | 1 | Algorithm: the codec, plus 16 when encrypted |
//! | 1 | Level |
//! | 2 | Zero |
//! | 8 | Logical length |
//! | 8 | Offset of the footer (the end of the last block) |
//! | 8 | Logical block size |
//! | 8 each | Per block: its physical length, and its codec (plus 16) at bit 32 |
//! | 8 | Block count |
//!
//! A block that would not shrink is stored raw (codec 0). In an encrypted
//! file each block is AES-256-CBC under a random per-file data key, its IV
//! after it, and the footer, followed by the data key, is AES-256-CBC
//! under the master key with an HMAC-SHA256 tag; its sealed length
//! replaces the block count as the last 8 bytes. The directory is checked
//! against the file before any block is read.
//!
//! Decoded blocks are shared through a [`BlockCache`] keyed by path, file
//! version (see [`FileSystem::version`]) and block, so a replaced file
//! never serves stale bytes and readers missing the same block together
//! decode it once.

use crate::{
    codec,
    fast_hash::{FastBuildHasher, FastHashMap},
    fs::{self, Fd, FileSystem, OpenMode},
    items::Region,
    pool::CachePadded,
};
use aes::Aes256;
use cbc::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::{
    collections::VecDeque,
    fmt,
    hash::BuildHasher,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, PoisonError, atomic::{AtomicU64, Ordering}},
};
use zeroize::Zeroizing;

pub const PLAIN_MAGIC: &[u8; 8] = b"kxzipped";
pub const ENCRYPTED_MAGIC: &[u8; 8] = b"kxzippEd";
/// Added to an algorithm or block codec when the data is encrypted.
const ENCRYPTED: u8 = 16;
/// The bytes of a plain footer besides its block entries.
const FOOTER: u64 = 32;

/// Why an encoded file or key file cannot be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Defect {
    /// Shorter than its magic and footer length.
    Truncated,
    /// The footer's stated size puts it outside the file.
    Footer,
    /// Footer fields contradict each other or the file.
    Directory,
    /// A block's stated extent lies outside the blocks' region.
    BlockExtent,
    /// A footer version this reader does not know.
    Version,
    /// A codec or algorithm number this reader does not know.
    Codec,
    /// A block that does not decode to its logical length.
    Block,
    /// The file is encrypted and no master key is loaded.
    KeyRequired,
    /// The footer's authentication tag does not match: the wrong master
    /// key, or a damaged footer.
    Authentication,
    /// A key file that is malformed, or whose password is wrong.
    KeyFile,
}

impl fmt::Display for Defect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Defect::Truncated => "encoded file is truncated",
            Defect::Footer => "encoded file footer lies outside the file",
            Defect::Directory => "encoded file directory is inconsistent",
            Defect::BlockExtent => "encoded file block lies outside the file",
            Defect::Version => "encoded file version is unknown",
            Defect::Codec => "encoded file codec is unknown",
            Defect::Block => "encoded file block does not decode",
            Defect::KeyRequired => "encrypted file needs a master key (-36!)",
            Defect::Authentication => "encrypted file footer does not authenticate: wrong key or damaged footer",
            Defect::KeyFile => "invalid key file or password",
        })
    }
}

impl std::error::Error for Defect {}

fn defect(d: Defect) -> io::Error {
    let kind = match d {
        Defect::KeyRequired | Defect::Authentication | Defect::KeyFile => io::ErrorKind::PermissionDenied,
        _ => io::ErrorKind::InvalidData,
    };
    io::Error::new(kind, d)
}

/// The defect behind an error from this module.
pub fn defect_of(error: &io::Error) -> Option<Defect> {
    error.get_ref()?.downcast_ref::<Defect>().copied()
}

/// A block codec: q's numbering in the footer and in `-21!`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Raw = 0,
    /// q's IPC compression.
    Q = 1,
    Zlib = 2,
    Snappy = 3,
    /// LZ4 blocks, compressed with LZ4HC.
    Lz4 = 4,
    Zstd = 5,
}

impl Codec {
    pub fn from_tag(tag: u8) -> Option<Codec> {
        Some(match tag {
            0 => Codec::Raw,
            1 => Codec::Q,
            2 => Codec::Zlib,
            3 => Codec::Snappy,
            4 => Codec::Lz4,
            5 => Codec::Zstd,
            _ => return None,
        })
    }

    /// Compress one block; a block that would not shrink is kept raw.
    fn encode(self, block: &[u8], level: i32) -> io::Result<(Codec, Vec<u8>)> {
        let packed = match self {
            Codec::Raw => None,
            Codec::Q => {
                let mut frame = Vec::with_capacity(block.len() + 8);
                frame.extend([1, 0, 0, 0]);
                frame.extend(u32::try_from(block.len() + 8).map_err(io::Error::other)?.to_le_bytes());
                frame.extend_from_slice(block);
                codec::compress(&frame)
            }
            Codec::Zlib => {
                let level = flate2::Compression::new(u32::try_from(level).unwrap_or(6));
                let mut encoder = flate2::write::ZlibEncoder::new(Vec::with_capacity(block.len() / 2 + 64), level);
                encoder.write_all(block)?;
                Some(encoder.finish()?)
            }
            Codec::Snappy => Some(snap::raw::Encoder::new().compress_vec(block).map_err(io::Error::other)?),
            Codec::Lz4 => Some(lz4::block::compress(block, Some(lz4::block::CompressionMode::HIGHCOMPRESSION(level)), false)?),
            Codec::Zstd => Some(zstd::bulk::compress(block, level)?),
        };
        Ok(match packed {
            Some(packed) if packed.len() < block.len() => (self, packed),
            _ => (Codec::Raw, block.to_vec()),
        })
    }

    /// Expand one block, which must give exactly `expected` bytes.
    fn decode(self, payload: &[u8], expected: usize) -> io::Result<Vec<u8>> {
        let bad = || defect(Defect::Block);
        let plain = match self {
            Codec::Raw => payload.to_vec(),
            Codec::Q => {
                let stated = payload.get(8..12).ok_or_else(bad)?.try_into().expect("four bytes");
                let stated = if payload[0] == 1 { u32::from_le_bytes(stated) } else { u32::from_be_bytes(stated) };
                if stated as usize != expected + 8 {
                    return Err(bad());
                }
                codec::decompress(payload).ok_or_else(bad)?.split_off(8)
            }
            Codec::Zlib => {
                let mut out = Vec::with_capacity(expected);
                let mut inflater = flate2::Decompress::new(true);
                let status = inflater.decompress_vec(payload, &mut out, flate2::FlushDecompress::Finish).map_err(|_| bad())?;
                if status != flate2::Status::StreamEnd {
                    return Err(bad());
                }
                out
            }
            Codec::Snappy => {
                if snap::raw::decompress_len(payload).map_err(|_| bad())? != expected {
                    return Err(bad());
                }
                snap::raw::Decoder::new().decompress_vec(payload).map_err(|_| bad())?
            }
            Codec::Lz4 => lz4::block::decompress(payload, Some(i32::try_from(expected).map_err(|_| bad())?)).map_err(|_| bad())?,
            Codec::Zstd => zstd::bulk::decompress(payload, expected).map_err(|_| bad())?,
        };
        if plain.len() != expected {
            return Err(bad());
        }
        Ok(plain)
    }
}

/// How to encode a file: q's `(logical block size; algorithm; level)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// The logical block size as a power of two, 12 to 20.
    pub block_log: u8,
    pub codec: Codec,
    pub level: i8,
    pub encrypt: bool,
}

impl Options {
    /// Check q's parameters: the block size exponent, the algorithm (0 to
    /// 5, plus 16 to encrypt) and the level. `Ok(None)` for algorithm 0,
    /// a plain file. Errors are q's text, without the file name.
    pub fn from_q(block_log: i64, algorithm: i64, level: i64) -> Result<Option<Options>, String> {
        if !(12..=20).contains(&block_log) {
            return Err(format!("bad blockSize {}", 1i64.checked_shl(u32::try_from(block_log.clamp(0, 62)).unwrap_or(0)).unwrap_or(0)));
        }
        let encrypt = algorithm >= 16;
        let codec = u8::try_from(algorithm - if encrypt { 16 } else { 0 }).ok().and_then(Codec::from_tag)
            .ok_or_else(|| format!("unsupported compression algo {algorithm}"))?;
        let allowed = match codec {
            Codec::Zlib => 0..=9,
            Codec::Lz4 => 0..=16,
            Codec::Zstd => -7..=22,
            Codec::Raw | Codec::Q | Codec::Snappy => i64::from(i8::MIN)..=i64::from(i8::MAX),
        };
        if !allowed.contains(&level) {
            return Err(format!("unsupported compression Level {level}"));
        }
        if codec == Codec::Raw && !encrypt {
            return Ok(None);
        }
        let level = i8::try_from(level).expect("checked range");
        Ok(Some(Options { block_log: block_log as u8, codec, level, encrypt }))
    }

    pub fn block_size(self) -> usize {
        1 << self.block_log
    }

    /// The algorithm number q reports: the codec, plus 16 when encrypted.
    pub fn algorithm(self) -> i32 {
        i32::from(self.codec as u8 + if self.encrypt { ENCRYPTED } else { 0 })
    }
}

/// A 256-bit key, cleared from memory when dropped.
#[derive(Clone)]
pub struct Key(Zeroizing<[u8; 32]>);

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key(..)")
    }
}

impl Key {
    pub fn from_bytes(bytes: [u8; 32]) -> Key {
        Key(Zeroizing::new(bytes))
    }

    fn random() -> io::Result<Key> {
        let mut key = Key::from_bytes([0; 32]);
        getrandom::fill(key.0.as_mut()).map_err(io::Error::other)?;
        Ok(key)
    }

    /// Unwrap a q key file: `Salted__`, an 8-byte salt and 32 random bytes
    /// encrypted with AES-256-CBC under a key and IV derived from the
    /// password with PBKDF2-HMAC-SHA256 (50000 rounds), as `openssl enc
    /// -aes-256-cbc -md SHA256 -pbkdf2 -iter 50000 -salt` writes it.
    pub fn from_key_file(file: &[u8], password: &[u8]) -> io::Result<Key> {
        if file.len() != 64 || &file[..8] != b"Salted__" {
            return Err(defect(Defect::KeyFile));
        }
        let mut derived = Zeroizing::new([0u8; 48]);
        pbkdf2::pbkdf2_hmac::<Sha256>(password, &file[8..16], 50_000, derived.as_mut());
        let cipher = cbc::Decryptor::<Aes256>::new_from_slices(&derived[..32], &derived[32..]).expect("key and IV lengths");
        let plain = Zeroizing::new(cipher.decrypt_padded_vec::<Pkcs7>(&file[16..]).map_err(|_| defect(Defect::KeyFile))?);
        Ok(Key::from_bytes(plain.as_slice().try_into().map_err(|_| defect(Defect::KeyFile))?))
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// AES-256-CBC with a random IV after the ciphertext, and when
    /// `authenticate`, an HMAC-SHA256 tag over both.
    fn seal(&self, message: &[u8], authenticate: bool) -> io::Result<Vec<u8>> {
        let mut iv = [0u8; 16];
        getrandom::fill(&mut iv).map_err(io::Error::other)?;
        let cipher = cbc::Encryptor::<Aes256>::new_from_slices(self.0.as_ref(), &iv).expect("key and IV lengths");
        let mut sealed = cipher.encrypt_padded_vec::<Pkcs7>(message);
        sealed.extend_from_slice(&iv);
        if authenticate {
            let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(self.0.as_ref()).expect("any key length");
            mac.update(&sealed);
            sealed.extend_from_slice(&mac.finalize().into_bytes());
        }
        Ok(sealed)
    }

    fn open(&self, sealed: &[u8], authenticate: bool, failure: Defect) -> io::Result<Vec<u8>> {
        let body = if authenticate {
            let split = sealed.len().checked_sub(32).ok_or_else(|| defect(failure))?;
            let (body, tag) = sealed.split_at(split);
            let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(self.0.as_ref()).expect("any key length");
            mac.update(body);
            mac.verify_slice(tag).map_err(|_| defect(failure))?;
            body
        } else {
            sealed
        };
        let split = body.len().checked_sub(16).ok_or_else(|| defect(failure))?;
        let (ciphertext, iv) = body.split_at(split);
        cbc::Decryptor::<Aes256>::new_from_slices(self.0.as_ref(), iv).expect("key and IV lengths")
            .decrypt_padded_vec::<Pkcs7>(ciphertext).map_err(|_| defect(failure))
    }
}

/// Encode `logical` as a container. Encryption needs the master key.
pub fn encode(logical: &[u8], options: &Options, master: Option<&Key>) -> io::Result<Vec<u8>> {
    let keys = match (options.encrypt, master) {
        (false, _) => None,
        (true, Some(master)) => Some((master, Key::random()?)),
        (true, None) => return Err(defect(Defect::KeyRequired)),
    };
    let flag = if keys.is_some() { ENCRYPTED } else { 0 };
    let mut out = if keys.is_some() { ENCRYPTED_MAGIC } else { PLAIN_MAGIC }.to_vec();
    let mut entries = Vec::new();
    for block in logical.chunks(options.block_size()) {
        let (codec, mut payload) = options.codec.encode(block, i32::from(options.level))?;
        if let Some((_, data)) = &keys {
            payload = data.seal(&payload, false)?;
        }
        entries.push(payload.len() as u64 | u64::from(codec as u8 | flag) << 32);
        out.extend(payload);
    }
    let mut footer = Zeroizing::new(Vec::with_capacity(FOOTER as usize + 8 * entries.len() + 40));
    footer.extend(if keys.is_some() { 4u32 } else { 3 }.to_le_bytes());
    footer.extend([options.codec as u8 | flag, options.level as u8, 0, 0]);
    for field in [logical.len() as u64, out.len() as u64, options.block_size() as u64] {
        footer.extend(field.to_le_bytes());
    }
    for entry in &entries {
        footer.extend(entry.to_le_bytes());
    }
    footer.extend((entries.len() as u64).to_le_bytes());
    match keys {
        Some((master, data)) => {
            footer.extend(data.bytes());
            let sealed = master.seal(&footer, true)?;
            out.extend(&sealed);
            out.extend((sealed.len() as u64).to_le_bytes());
        }
        None => out.extend(footer.iter()),
    }
    Ok(out)
}

/// Whether bytes begin like a container.
pub fn is_encoded(bytes: &[u8]) -> bool {
    bytes.starts_with(PLAIN_MAGIC) || bytes.starts_with(ENCRYPTED_MAGIC)
}

#[derive(Clone, Copy)]
struct Block {
    offset: u64,
    len: u32,
    codec: Codec,
    encrypted: bool,
}

/// A container's checked footer.
struct Directory {
    options: Options,
    logical: u64,
    blocks: Vec<Block>,
    data_key: Option<Key>,
}

impl Directory {
    /// Read and check the footer of a container of `len` bytes through
    /// `read(offset, n)`, which reads exactly `n` bytes.
    fn read(len: u64, read: &mut dyn FnMut(u64, usize) -> io::Result<Vec<u8>>, master: Option<&Key>) -> io::Result<Directory> {
        if len < 16 {
            return Err(defect(Defect::Truncated));
        }
        let encrypted = read(0, 8)? == ENCRYPTED_MAGIC;
        let tail = u64::from_le_bytes(read(len - 8, 8)?.try_into().expect("eight bytes"));
        let size = if encrypted { Some(tail) } else { tail.checked_mul(8).and_then(|n| n.checked_add(FOOTER)) };
        let at = size.and_then(|size| (len - 8).checked_sub(size)).filter(|&at| at >= 8).ok_or_else(|| defect(Defect::Footer))?;
        let size = usize::try_from(len - 8 - at).map_err(|_| defect(Defect::Footer))?;
        let mut footer = Zeroizing::new(read(at, size)?);
        let mut data_key = None;
        let count = if encrypted {
            let master = master.ok_or_else(|| defect(Defect::KeyRequired))?;
            footer = Zeroizing::new(master.open(&footer, true, Defect::Authentication)?);
            // Version 4 carries a per-file data key after the count.
            let version = footer.get(..4).map(|v| u32::from_le_bytes(v.try_into().expect("four bytes")));
            if version > Some(3) {
                let at = footer.len().checked_sub(32).filter(|&n| n >= FOOTER as usize + 8).ok_or_else(|| defect(Defect::Directory))?;
                data_key = Some(Key::from_bytes(footer[at..].try_into().expect("32 bytes")));
                zeroize::Zeroize::zeroize(&mut footer[at..]);
                footer.truncate(at);
            } else {
                data_key = Some(master.clone());
            }
            let at = footer.len().checked_sub(8).ok_or_else(|| defect(Defect::Directory))?;
            let count = u64::from_le_bytes(footer[at..].try_into().expect("eight bytes"));
            footer.truncate(at);
            count
        } else {
            tail
        };
        if count.checked_mul(8).and_then(|n| n.checked_add(FOOTER)) != Some(footer.len() as u64) {
            return Err(defect(Defect::Directory));
        }
        let word = |at: usize| u64::from_le_bytes(footer[at..at + 8].try_into().expect("eight bytes"));
        let version = u32::from_le_bytes(footer[..4].try_into().expect("four bytes"));
        if version > 4 {
            return Err(defect(Defect::Version));
        }
        let (flags, level) = if version <= 1 { (Codec::Zlib as u8, 6) } else { (footer[4], footer[5] as i8) };
        if (flags & ENCRYPTED != 0) != encrypted {
            return Err(defect(Defect::Directory));
        }
        let codec = Codec::from_tag(flags & !ENCRYPTED).ok_or_else(|| defect(Defect::Codec))?;
        let block_size = word(24);
        if !block_size.is_power_of_two() || !(1 << 12..=1 << 20).contains(&block_size) {
            return Err(defect(Defect::Directory));
        }
        let logical = word(8);
        if logical.div_ceil(block_size) != count || word(16) != at {
            return Err(defect(Defect::Directory));
        }
        let mut blocks = Vec::with_capacity(count as usize);
        let mut offset = 8u64;
        for &entry in footer[FOOTER as usize..].as_chunks::<8>().0 {
            let entry = u64::from_le_bytes(entry);
            let (len, tag) = (entry as u32, (entry >> 32) as u8);
            if (tag & ENCRYPTED != 0) != encrypted {
                return Err(defect(Defect::Directory));
            }
            let block_codec = Codec::from_tag(tag & !ENCRYPTED).ok_or_else(|| defect(Defect::Codec))?;
            let end = offset.checked_add(u64::from(len)).filter(|&end| len > 0 && end <= at).ok_or_else(|| defect(Defect::BlockExtent))?;
            blocks.push(Block { offset, len, codec: block_codec, encrypted });
            offset = end;
        }
        if offset != at {
            return Err(defect(Defect::BlockExtent));
        }
        let options = Options { block_log: block_size.trailing_zeros() as u8, codec, level, encrypt: encrypted };
        Ok(Directory { options, logical, blocks, data_key })
    }

    /// The logical length of block `index`.
    fn expected(&self, index: usize) -> usize {
        let size = self.options.block_size() as u64;
        (self.logical - index as u64 * size).min(size) as usize
    }

    fn decode(&self, index: usize, payload: &[u8]) -> io::Result<Vec<u8>> {
        let block = self.blocks[index];
        let plain;
        let payload = match (&self.data_key, block.encrypted) {
            (Some(key), true) => {
                plain = key.open(payload, false, Defect::Block)?;
                &plain[..]
            }
            _ => payload,
        };
        block.codec.decode(payload, self.expected(index))
    }

    // Decode consecutive plain blocks into their final positions. Both
    // callers check the frame codecs and the physical input range first.
    fn column_blocks(&self, first: usize, origin: u64, input: &[u8], target: &mut [u8]) -> io::Result<()> {
        let mut decoder = (self.options.codec == Codec::Zstd).then(zstd::bulk::Decompressor::new)
            .transpose().map_err(|_| defect(Defect::Block))?;
        for (i, dst) in target.chunks_mut(self.options.block_size()).enumerate() {
            let block = self.blocks[first + i];
            let at = (block.offset - origin) as usize;
            let src = &input[at..at + block.len as usize];
            if block.codec == Codec::Raw {
                if src.len() != dst.len() { return Err(defect(Defect::Block)); }
                dst.copy_from_slice(src);
            } else {
                let got = match &mut decoder {
                    Some(zstd) => zstd.decompress_to_buffer(src, dst),
                    None => lz4::block::decompress_to_buffer(src, Some(dst.len() as i32), dst),
                }.map_err(|_| defect(Defect::Block))?;
                if got != dst.len() { return Err(defect(Defect::Block)); }
            }
        }
        Ok(())
    }

    /// Decode plain Zstandard and LZ4 blocks into the final image. Each
    /// task owns whole blocks of one already pinned mapping. Keep allocation
    /// bounded even if a damaged file advertises a huge logical extent.
    fn column_image(&self, bytes: &[u8], output: &mut Vec<u8>, limit: u64) -> io::Result<bool> {
        if self.options.encrypt || !matches!(self.options.codec, Codec::Zstd | Codec::Lz4)
            || !(512 * 1024..=limit).contains(&self.logical)
            || !crate::memory::fits_scratch(self.logical as usize)
            || self.blocks.iter().any(|b| b.encrypted || (b.codec != Codec::Raw && b.codec != self.options.codec))
        {
            return Ok(false);
        }
        let n = self.logical as usize;
        if n > output.capacity() {
            output.clear();
            if output.try_reserve_exact(n).is_err() { return Ok(false); }
        }
        let size = self.options.block_size();
        let workers = crate::pool::query_threads(0).min(n.div_ceil(512 * 1024));
        // Column scans often run inside the pool already. A serial decode
        // needs one context and no task slots. The Zstandard writer only
        // exposes initialized bytes, so there is no need to zero the entire
        // column before overwriting it. Verify each block before advancing.
        if self.options.codec == Codec::Zstd && (workers == 1 || self.blocks.len() == 1 || !crate::pool::can_split()) {
            let mut decoder = zstd::bulk::Decompressor::new().map_err(|_| defect(Defect::Block))?;
            output.clear();
            for (i, block) in self.blocks.iter().enumerate() {
                let expected = self.expected(i);
                let at = block.offset as usize;
                let src = &bytes[at..at + block.len as usize];
                if block.codec == Codec::Raw {
                    if src.len() != expected { return Err(defect(Defect::Block)); }
                    output.extend_from_slice(src);
                } else {
                    let pos = output.len() as u64;
                    let mut dst = io::Cursor::new(&mut *output);
                    dst.set_position(pos);
                    let got = decoder.decompress_to_buffer(src, &mut dst).map_err(|_| defect(Defect::Block))?;
                    if got != expected { return Err(defect(Defect::Block)); }
                }
            }
            debug_assert_eq!(output.len(), n);
            return Ok(true);
        }
        output.resize(n, 0);
        let step = self.blocks.len().div_ceil(workers);
        // The pool accepts a shared closure. One uncontended lock per task
        // gives it an exclusive slice without raw pointers or a second copy.
        let pieces: Vec<_> = output.chunks_mut(step * size).map(Mutex::new).collect();
        let parts = crate::pool::collect_parallel(pieces.len(), |task| {
            let mut target = lock(&pieces[task]);
            self.column_blocks(task * step, 0, bytes, &mut target)
        });
        for part in parts {
            part?;
        }
        drop(pieces);
        Ok(true)
    }

    /// q's `compressedLength`: blocks, magic and the plain footer.
    fn compressed_length(&self) -> u64 {
        48 + 8 * self.blocks.len() as u64 + self.blocks.iter().map(|b| u64::from(b.len)).sum::<u64>()
    }
}

fn slice(bytes: &[u8], offset: u64, n: usize) -> io::Result<Vec<u8>> {
    usize::try_from(offset).ok().and_then(|at| bytes.get(at..at.checked_add(n)?))
        .map(<[u8]>::to_vec).ok_or_else(|| defect(Defect::Truncated))
}

fn read_exact_at(fs: &mut dyn FileSystem, fd: Fd, offset: u64, n: usize) -> io::Result<Vec<u8>> {
    let mut out = vec![0; n];
    let mut filled = 0;
    while filled < n {
        match fs.read_at(fd, offset + filled as u64, &mut out[filled..])? {
            0 => return Err(defect(Defect::Truncated)),
            got => filled += got,
        }
    }
    Ok(out)
}

/// A file's logical bytes: the mapped file itself when plain, every block
/// decoded when encoded.
pub fn map(fs: &mut dyn FileSystem, path: &Path, master: Option<&Key>) -> io::Result<Arc<dyn Region>> {
    map_selected(fs, path, master, None)
}

/// Decode an ordinary byte column into worker-owned space. A caller
/// must supply its expected byte count independently of the compressed
/// directory. Noncanonical columns go through the regular object reader.
#[cfg(feature = "sql")]
pub(crate) fn byte_buffer(
    fs: &mut dyn FileSystem, path: &Path, len: usize, buffer: &mut Arc<Vec<u8>>,
) -> io::Result<Option<crate::Items<u8>>> {
    vector_buffer(fs, path, len, 4, buffer)
}

#[cfg(feature = "sql")]
pub(crate) fn long_buffer(
    fs: &mut dyn FileSystem, path: &Path, len: usize, buffer: &mut Arc<Vec<u8>>,
) -> io::Result<Option<crate::Items<i64>>> {
    if cfg!(target_endian = "big") { return Ok(None); }
    vector_buffer(fs, path, len, 7, buffer)
}

#[cfg(feature = "sql")]
fn vector_buffer<T: crate::items::Plain>(
    fs: &mut dyn FileSystem, path: &Path, items: usize, tag: u8, buffer: &mut Arc<Vec<u8>>,
) -> io::Result<Option<crate::Items<T>>> {
    const LIMIT: u64 = 256 << 20;
    let Some(len) = items.checked_mul(size_of::<T>()) else { return Ok(None); };
    if !(512 * 1024..=LIMIT as usize - 16).contains(&len) { return Ok(None); }
    let mapped = fs.map(path)?;
    let bytes = mapped.bytes();
    if !is_encoded(bytes) { return Ok(None); }
    let directory = Directory::read(bytes.len() as u64, &mut |at, n| slice(bytes, at, n), None)?;
    if directory.logical != len as u64 + 16 { return Ok(None); }
    // A retained view must remain immutable. Only recycle the previous
    // allocation when this worker owns its last reference.
    if Arc::get_mut(buffer).is_none() { *buffer = Arc::default(); }
    let data = Arc::get_mut(buffer).unwrap();
    if !directory.column_image(bytes, data, LIMIT)? || data[..4] != [0xfe, 0x20, tag, 0] || data[4..16] != [0; 12] {
        return Ok(None);
    }
    Ok(Some(crate::Items::mapped(buffer.clone(), 16, items)))
}

/// When probing a canonical fixed column, retain just the header and the
/// requested item. Validate every block in order even for a missing row.
/// The caller uses the returned row index against this projected column.
pub(crate) fn map_selected(fs: &mut dyn FileSystem, path: &Path, master: Option<&Key>, row: Option<&mut i64>) -> io::Result<Arc<dyn Region>> {
    let region = fs.map(path)?;
    let bytes = region.bytes();
    if !is_encoded(bytes) {
        return Ok(region);
    }
    let directory = Directory::read(bytes.len() as u64, &mut |offset, n| slice(bytes, offset, n), master)?;
    let mut image = Vec::new();
    if row.is_none() && directory.column_image(bytes, &mut image, 64 << 20)? {
        return Ok(Arc::new(image));
    }
    let mut logical = Vec::new();
    let mut selected = None;
    for (index, block) in directory.blocks.iter().enumerate() {
        // Directory::read bounds every physical extent by the mapped footer.
        let at = block.offset as usize;
        let decoded = directory.decode(index, &bytes[at..at + block.len as usize])?;
        if index == 0 && let Some(&target) = row.as_deref()
            && let [0xfe, 0x20, tag @ 2..=19, 0, ..] = decoded[..]
            && let Some(width) = codec::width(tag)
            && let Ok(len) = usize::try_from(directory.logical)
            && len >= 16 && (len - 16).is_multiple_of(width)
        {
            logical.extend_from_slice(&decoded[..16]);
            let item = usize::try_from(target).ok().filter(|&i| i < (len - 16) / width)
                .map(|i| (16 + i * width, width));
            selected = Some(item);
        }
        match selected {
            None => logical.extend(decoded),
            Some(None) => {}
            Some(Some((start, width))) => {
                // All supported widths divide both 16 and the block size.
                let size = directory.options.block_size();
                if start / size == index {
                    logical.extend_from_slice(&decoded[start % size..start % size + width]);
                }
            }
        }
    }
    if selected.is_some() && let Some(row) = row { *row = 0; }
    Ok(Arc::new(logical))
}

/// Derive the logical extent and first page from the same descriptor.
pub(crate) fn header(fs: &mut dyn FileSystem, path: &Path, master: Option<&Key>) -> io::Result<(Vec<u8>, u64)> {
    let fd = fs.open(path, OpenMode::Read)?;
    let result: io::Result<_> = (|| {
        let len = match fs.file_len(fd) {
            Err(e) if e.kind() == io::ErrorKind::Unsupported => fs.stat(path)?.len,
            other => other?,
        };
        let mut stats = ReadStats::default();
        let data = LogicalContents::open(fs, fd, len, master, &mut stats)?;
        let mut bytes = Vec::new();
        data.visit(cache(), fs, fd, path, 0, Some(4096), &mut |part| {
            bytes.extend_from_slice(part);
            Ok(())
        }, &mut stats)?;
        Ok((bytes, data.len))
    })();
    let closed = fs.close(fd);
    let value = result?;
    closed?;
    Ok(value)
}

#[cfg(all(test, feature = "sql"))]
#[test]
fn dictionary_scratch_recycles_only_unshared_validated_buffers() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("payload");
    let n = 610_013;
    let mut scratch = Arc::default();
    let mut fs = fs::RealFs::new();
    for algorithm in [4, 5] {
        let options = Options::from_q(16, algorithm, 1).unwrap().unwrap();
        let save = |tag, byte| {
            let mut payload = vec![0xfe, 0x20, tag, 0];
            payload.resize(16, 0);
            payload.resize(n + 16, byte);
            std::fs::write(&path, encode(&payload, &options, None).unwrap()).unwrap();
        };
        save(4, 71);
        let first = byte_buffer(&mut fs, &path, n, &mut scratch).unwrap().unwrap();
        assert!(first.iter().all(|&b| b == 71));
        save(4, 12);
        let second = byte_buffer(&mut fs, &path, n, &mut scratch).unwrap().unwrap();
        assert!(first.iter().all(|&b| b == 71));
        assert!(second.iter().all(|&b| b == 12));
        let ptr = scratch.as_ptr();
        drop(second);
        save(4, 98);
        let third = byte_buffer(&mut fs, &path, n, &mut scratch).unwrap().unwrap();
        assert_eq!(ptr, scratch.as_ptr());
        assert!(third.iter().all(|&b| b == 98));
        assert!(byte_buffer(&mut fs, &path, n - 1, &mut scratch).unwrap().is_none());
        save(10, 65);
        assert!(byte_buffer(&mut fs, &path, n, &mut scratch).unwrap().is_none());
        assert!(third.iter().all(|&b| b == 98));
    }
}

#[test]
#[cfg(all(feature = "sql", target_endian = "little"))]
fn long_scratch_checks_header_count_and_shared_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ids");
    let mut fs = fs::RealFs::new();
    let mut scratch = Arc::default();
    let n = 65_539;
    let mut bytes = vec![0xfe, 0x20, 7, 0];
    bytes.resize(16, 0);
    for i in 0..n { bytes.extend((i64::MIN + i as i64).to_le_bytes()); }
    let options = Options::from_q(16, 5, 1).unwrap().unwrap();
    let save = |data: &[u8]| std::fs::write(&path, encode(data, &options, None).unwrap()).unwrap();
    save(&bytes);
    let first = long_buffer(&mut fs, &path, n, &mut scratch).unwrap().unwrap();
    assert_eq!(first[0], i64::MIN);
    assert_eq!(first[n - 1], i64::MIN + n as i64 - 1);
    bytes[16..24].copy_from_slice(&i64::MAX.to_le_bytes());
    save(&bytes);
    let second = long_buffer(&mut fs, &path, n, &mut scratch).unwrap().unwrap();
    assert_eq!(first[0], i64::MIN);
    assert_eq!(second[0], i64::MAX);
    assert!(long_buffer(&mut fs, &path, n - 1, &mut scratch).unwrap().is_none());
    assert!(long_buffer(&mut fs, &path, usize::MAX, &mut scratch).unwrap().is_none());
    bytes[2] = 4;
    save(&bytes);
    assert!(long_buffer(&mut fs, &path, n, &mut scratch).unwrap().is_none());
}

#[test]
fn encoded_probe_keeps_one_item_and_checks_later_blocks() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("longs");
    let mut plain = vec![0xfe, 0x20, 7, 0];
    plain.resize(16, 0);
    for i in 0i64..8000 { plain.extend(i.to_le_bytes()); }
    let options = Options::from_q(12, 4, 9).unwrap().unwrap();
    let mut file = encode(&plain, &options, None).unwrap();
    std::fs::write(&path, &file).unwrap();
    let fs = &mut fs::RealFs::new();
    assert_eq!(header(fs, &path, None).unwrap(), (plain[..4096].to_vec(), plain.len() as u64));
    for n in [-1, 0, 509, 510, 7999, 8000, i64::MAX] {
        let mut index = n;
        let region = map_selected(fs, &path, None, Some(&mut index)).unwrap();
        assert_eq!(index, 0);
        if (0..8000).contains(&n) {
            assert_eq!(&region.bytes()[16..], &n.to_le_bytes());
        } else {
            assert_eq!(region.bytes().len(), 16);
        }
    }
    let d = Directory::read(file.len() as u64, &mut |at,n| slice(&file, at, n), None).unwrap();
    file[d.blocks[3].offset as usize] ^= 0xff;
    std::fs::write(&path, file).unwrap();
    assert!(map_selected(fs, &path, None, Some(&mut 0)).is_err());
}

/// What a ranged read cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadStats {
    /// Blocks the range covered.
    pub blocks: usize,
    /// Of those, blocks decoded for this read rather than found cached.
    pub decoded: usize,
    /// File bytes read, footer included.
    pub physical: u64,
}

/// `length` logical bytes from `offset`, or to the end, through the shared
/// block cache. Only the blocks covering the range are read and decoded.
pub fn read(fs: &mut dyn FileSystem, path: &Path, master: Option<&Key>, offset: u64, length: Option<u64>) -> io::Result<(Vec<u8>, ReadStats)> {
    read_with(cache(), fs, path, master, offset, length)
}

/// [`read`] through a given cache.
pub fn read_with(
    cache: &BlockCache,
    fs: &mut dyn FileSystem,
    path: &Path,
    master: Option<&Key>,
    offset: u64,
    length: Option<u64>,
) -> io::Result<(Vec<u8>, ReadStats)> {
    let mut out = Vec::new();
    let stats = visit_with(cache, fs, path, master, offset, length, |bytes| {
        out.extend_from_slice(bytes);
        Ok(())
    })?;
    Ok((out, stats))
}

/// Visit a logical byte range in file order using one open descriptor.
pub fn visit_with(
    cache: &BlockCache, fs: &mut dyn FileSystem, path: &Path, master: Option<&Key>,
    offset: u64, length: Option<u64>, mut emit: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<ReadStats> {
    let fd = fs.open(path, OpenMode::Read)?;
    let result = (|| {
        let len = match fs.file_len(fd) {
            Err(e) if e.kind() == io::ErrorKind::Unsupported => fs.stat(path)?.len,
            other => other?,
        };
        visit_open(cache, fs, fd, path, len, master, offset, length, &mut emit)
    })();
    let closed = fs.close(fd);
    let result = result?;
    closed?;
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn visit_open(
    cache: &BlockCache,
    fs: &mut dyn FileSystem,
    fd: Fd,
    path: &Path,
    len: u64,
    master: Option<&Key>,
    offset: u64,
    length: Option<u64>,
    emit: &mut impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<ReadStats> {
    let mut stats=ReadStats::default();
    let contents=LogicalContents::open(fs,fd,len,master,&mut stats)?;
    contents.visit(cache,fs,fd,path,offset,length,emit,&mut stats)?;
    Ok(stats)
}

pub(crate) struct LogicalContents {
    pub len: u64,
    directory: Option<Directory>,
    archive_version: Option<u64>,
}
impl LogicalContents {
    /// A single read-only archive probe visits many disjoint spans of
    /// one immutable file. Stat that handle once for the whole probe.
    /// Ordinary file visits continue to check the version every time.
    #[cfg(feature = "sql")]
    pub(crate) fn open_archive(fs: &mut dyn FileSystem, fd: Fd, len: u64, stats: &mut ReadStats) -> io::Result<Self> {
        let mut view = Self::open(fs, fd, len, None, stats)?;
        if view.directory.is_some() { view.archive_version = Some(fs.version(fd)?); }
        Ok(view)
    }

    fn version(&self, fs: &mut dyn FileSystem, fd: Fd) -> io::Result<u64> {
        self.archive_version.map_or_else(|| fs.version(fd), Ok)
    }

    /// Read a contiguous numeric window with one physical request. Callers
    /// restrict access to the requested rows and charge the full allocation.
    #[cfg(feature = "sql")]
    pub(crate) fn read_window(
        &self, fs: &mut dyn FileSystem, fd: Fd, span: std::ops::Range<usize>,
    ) -> io::Result<Option<Vec<u8>>> {
        let Some(dir) = &self.directory else { return Ok(None); };
        if span.is_empty() || span.end as u64 > self.len { return Err(defect(Defect::Truncated)); }
        if dir.options.encrypt || !matches!(dir.options.codec, Codec::Zstd | Codec::Lz4)
            || self.len > 16 << 20
        {
            return Ok(None);
        }
        let size = dir.options.block_size();
        let first = span.start / size;
        let end = span.end.div_ceil(size);
        let chosen = &dir.blocks[first..end];
        if chosen.len() < 2 || chosen.iter().any(|b| b.encrypted || (b.codec != Codec::Raw && b.codec != dir.options.codec)) {
            return Ok(None);
        }
        let origin = chosen[0].offset;
        let last = chosen.last().unwrap();
        let length = last.offset + u64::from(last.len) - origin;
        if length > 16 << 20 || !crate::memory::fits_scratch((self.len + length) as usize) {
            return Ok(None);
        }
        let raw = read_exact_at(fs, fd, origin, length as usize)?;
        let mut image = vec![0; self.len as usize];
        let stop = (end * size).min(image.len());
        dir.column_blocks(first, origin, &raw, &mut image[first * size..stop])?;
        Ok(Some(image))
    }

    /// Read one immutable archive cache unit. When the physical and
    /// logical blocks coincide, decode directly into the cache payload.
    /// Other block sizes use the normal range visitor.
    #[cfg(feature = "sql")]
    pub(crate) fn read_unit(
        &self, fs: &mut dyn FileSystem, fd: Fd, path: &Path, index: usize, unit: usize,
        recent: &mut Option<(usize, Vec<u8>)>,
    ) -> io::Result<Vec<u8>> {
        let at = index.checked_mul(unit).ok_or_else(|| defect(Defect::Truncated))? as u64;
        if at >= self.len { return Ok(Vec::new()); }
        let len = (self.len - at).min(unit as u64) as usize;
        let Some(dir) = &self.directory else { return read_exact_at(fs, fd, at, len); };
        let size = dir.options.block_size();
        if size.is_multiple_of(unit) {
            let i = at as usize / size;
            if size == unit || recent.as_ref().is_none_or(|(previous, _)| *previous != i) {
                let block = dir.blocks[i];
                let bytes = read_exact_at(fs, fd, block.offset, block.len as usize)?;
                let plain = if block.codec == Codec::Raw && !block.encrypted && bytes.len() == dir.expected(i) {
                    bytes
                } else {
                    dir.decode(i, &bytes)?
                };
                if size == unit { return Ok(plain); }
                // A larger physical frame may cover both the header and
                // several points. Hold just the last frame for this reader.
                *recent = Some((i, plain));
            }
            let offset = at as usize % size;
            return Ok(recent.as_ref().unwrap().1[offset..offset + len].to_vec());
        }
        let mut bytes = Vec::with_capacity(len);
        self.visit(&BlockCache::new(0), fs, fd, path, at, Some(len as u64),
            &mut |chunk| { bytes.extend_from_slice(chunk); Ok(()) }, &mut ReadStats::default())?;
        Ok(bytes)
    }

    /// Queue the physical input for a sparse, ordered set of logical ranges.
    /// The regular read path still checks and decodes every requested block.
    #[cfg(all(feature = "sql", any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn prefetch(&self, cache: &BlockCache, fs: &mut crate::fs::RealFs, fd: Fd,
        path: &Path, spans: impl Iterator<Item = std::ops::Range<usize>>) -> io::Result<()> {
        let Some(dir) = &self.directory else { return Ok(()); };
        let size = dir.options.block_size();
        let version = self.version(fs, fd)?;
        let mut key = BlockKey { path: path.to_owned(), version, block: 0 };
        let mut next = 0;
        let mut consecutive_hits = 0;
        for span in spans {
            if span.is_empty() { continue; }
            let start = (span.start / size).max(next);
            let end = span.end.div_ceil(size).min(dir.blocks.len());
            if start >= end { continue; }
            for (offset, block) in dir.blocks[start..end].iter().enumerate() {
                key.block = start + offset;
                if lock(cache.shard(&key)).ready.contains_key(&key) {
                    // Avoid a second walk over a hot working set. Skipping
                    // an advisory read never skips the real read below.
                    consecutive_hits += 1;
                    if consecutive_hits == 4 { return Ok(()); }
                    continue;
                }
                consecutive_hits = 0;
                fs.advise_read(fd, block.offset, block.len as usize);
            }
            next = end;
        }
        Ok(())
    }

    pub(crate) fn open(fs:&mut dyn FileSystem,fd:Fd,len:u64,master:Option<&Key>,stats:&mut ReadStats)->io::Result<Self> {
        let magic=read_exact_at(fs,fd,0,len.min(8) as usize)?;
        if !is_encoded(&magic) {
            return Ok(Self { len, directory: None, archive_version: None });
        }
        stats.physical+=magic.len() as u64;
        let directory=Directory::read(len,&mut |at,n|{
            stats.physical+=n as u64;
            read_exact_at(fs,fd,at,n)
        },master)?;
        Ok(Self { len: directory.logical, directory: Some(directory), archive_version: None })
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn visit(&self,cache:&BlockCache,fs:&mut dyn FileSystem,fd:Fd,path:&Path,offset:u64,length:Option<u64>,emit:&mut impl FnMut(&[u8])->io::Result<()>,stats:&mut ReadStats)->io::Result<()> {
    let len=self.len;
    let physical = |fs: &mut dyn FileSystem, at: u64, n: usize, stats: &mut ReadStats| {
        stats.physical += n as u64;
        read_exact_at(fs, fd, at, n)
    };
    let Some(directory)=&self.directory else {
        let start = offset.min(len);
        let end = length.map_or(len, |n| start.saturating_add(n).min(len));
        let mut pos = start;
        while pos < end {
            let count = (end - pos).min(65536) as usize;
            emit(&physical(fs, pos, count, stats)?)?;
            pos += count as u64;
        }
        return Ok(());
    };
    let start = offset.min(directory.logical);
    let end = length.map_or(directory.logical, |n| start.saturating_add(n).min(directory.logical));
    if start == end {
        return Ok(());
    }
    let version = self.version(fs, fd)?;
    let size = directory.options.block_size() as u64;
    for index in (start / size) as usize..=((end - 1) / size) as usize {
        stats.blocks += 1;
        let block = directory.blocks[index];
        let mut decode = || -> io::Result<Vec<u8>> {
            let payload = physical(fs, block.offset, block.len as usize, stats)?;
            directory.decode(index, &payload)
        };
        let (bytes, decoded) = if version == 0 {
            (Arc::from(decode()?), true)
        } else {
            cache.get_or_decode(BlockKey { path: path.to_owned(), version, block: index }, decode)?
        };
        stats.decoded += usize::from(decoded);
        let base = index as u64 * size;
        let from = (start.max(base) - base) as usize;
        let to = (end.min(base + bytes.len() as u64) - base) as usize;
        emit(&bytes[from..to])?;
    }
    Ok(())
    }
}

/// A file's logical length.
pub fn logical_len(fs: &mut dyn FileSystem, path: &Path, master: Option<&Key>) -> io::Result<u64> {
    match stats(fs, path, master)? { Some(s) => Ok(s.uncompressed), None => Ok(fs.stat(path)?.len) }
}

/// What `-21!` reports about an encoded file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stats {
    pub compressed: u64,
    pub uncompressed: u64,
    pub algorithm: i32,
    pub block_log: i32,
    pub level: i32,
}

impl Stats {
    pub fn options(&self) -> Option<Options> {
        Options::from_q(i64::from(self.block_log), i64::from(self.algorithm), i64::from(self.level)).ok().flatten()
    }
}

/// An encoded file's statistics, or `None` for a plain file.
pub fn stats(fs: &mut dyn FileSystem, path: &Path, master: Option<&Key>) -> io::Result<Option<Stats>> {
    let len = fs.stat(path)?.len;
    let fd = fs.open(path, OpenMode::Read)?;
    let result = (|| -> io::Result<Option<Stats>> {
        if len < 8 || !is_encoded(&read_exact_at(fs, fd, 0, 8)?) {
            return Ok(None);
        }
        let directory = Directory::read(len, &mut |at, n| read_exact_at(fs, fd, at, n), master)?;
        Ok(Some(Stats {
            compressed: directory.compressed_length(),
            uncompressed: directory.logical,
            algorithm: directory.options.algorithm(),
            block_log: i32::from(directory.options.block_log),
            level: i32::from(directory.options.level),
        }))
    })();
    let closed = fs.close(fd);
    let result = result?;
    closed?;
    Ok(result)
}

/// Replace a file with `logical` encoded, atomically.
pub fn write(fs: &mut dyn FileSystem, path: &Path, logical: &[u8], options: &Options, master: Option<&Key>) -> io::Result<()> {
    fs::publish(fs, path, &encode(logical, options, master)?)
}

/// Identifies one decoded block of one version of a file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BlockKey {
    pub path: PathBuf,
    pub version: u64,
    pub block: usize,
}

type Slot = Arc<Mutex<Option<Arc<[u8]>>>>;

const CACHE_SHARDS: usize = 64;

#[derive(Default)]
struct CacheState {
    /// Decoded blocks ready to serve on a single shard lock.
    ready: FastHashMap<BlockKey, Arc<[u8]>>,
    /// In-flight decodes coalescing concurrent readers of the same missing block.
    slots: FastHashMap<BlockKey, Slot>,
    /// Filled ready entries, oldest first, with their sizes.
    order: VecDeque<(BlockKey, usize)>,
    bytes: usize,
}

impl CacheState {
    fn trim(&mut self, limit: usize) {
        while self.bytes > limit {
            let Some((old, size)) = self.order.pop_front() else { break };
            self.bytes -= size;
            self.ready.remove(&old);
        }
    }
}

/// Decoded blocks shared between readers. A reader keeps its block after
/// eviction for as long as it holds it.
pub struct BlockCache {
    shards: Box<[CachePadded<Mutex<CacheState>>]>,
    shard_capacity: usize,
    decodes: AtomicU64,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl BlockCache {
    /// A cache holding up to `capacity` decoded bytes.
    pub fn new(capacity: usize) -> BlockCache {
        let num_shards = if capacity >= CACHE_SHARDS * (64 << 10) { CACHE_SHARDS } else { 1 };
        let shards = (0..num_shards)
            .map(|_| CachePadded(Mutex::default()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        BlockCache {
            shards,
            shard_capacity: capacity / num_shards,
            decodes: AtomicU64::new(0),
        }
    }

    #[inline]
    fn shard(&self, key: &BlockKey) -> &Mutex<CacheState> {
        if self.shards.len() == 1 {
            return &self.shards[0].0;
        }
        let h = FastBuildHasher.hash_one(key) as usize;
        &self.shards[h & (self.shards.len() - 1)].0
    }

    /// The block's bytes, and whether this call decoded them. Readers that
    /// miss the same block together wait for one decode; a failed decode
    /// leaves nothing behind, so a later read tries again.
    pub fn get_or_decode(&self, key: BlockKey, decode: impl FnOnce() -> io::Result<Vec<u8>>) -> io::Result<(Arc<[u8]>, bool)> {
        let shard = self.shard(&key);
        let slot = {
            let mut state = lock(shard);
            if let Some(bytes) = state.ready.get(&key) {
                return Ok((Arc::clone(bytes), false));
            }
            Arc::clone(state.slots.entry(key.clone()).or_default())
        };
        let mut held = lock(&slot);
        if let Some(bytes) = held.as_ref() {
            return Ok((Arc::clone(bytes), false));
        }
        let bytes: Arc<[u8]> = match decode() {
            Ok(bytes) => bytes.into(),
            Err(error) => {
                let mut state = lock(shard);
                if Arc::strong_count(&slot) == 2 {
                    // Only the map and this reader hold the slot.
                    state.slots.remove(&key);
                } else {
                    /*
                     * Release our reference under the map lock so a failing
                     * retry cannot count this reader as another waiter.
                     */
                    drop(held);
                    drop(slot);
                }
                return Err(error);
            }
        };
        *held = Some(Arc::clone(&bytes));
        drop(held);
        self.decodes.fetch_add(1, Ordering::Relaxed);
        let mut state = lock(shard);
        state.slots.remove(&key);
        state.ready.insert(key.clone(), Arc::clone(&bytes));
        state.order.push_back((key, bytes.len()));
        state.bytes += bytes.len();
        state.trim(self.shard_capacity);
        Ok((bytes, true))
    }

    #[cfg(feature = "sql")]
    pub(crate) fn resize(&mut self, capacity: usize) {
        self.shard_capacity = capacity / self.shards.len();
        for shard in &self.shards {
            lock(&shard.0).trim(self.shard_capacity);
        }
    }

    #[cfg(feature = "sql")]
    pub(crate) fn cached_bytes(&self) -> usize {
        self.shards.iter().map(|s| lock(&s.0).bytes).sum()
    }

    /// Blocks decoded through this cache so far.
    pub fn decodes(&self) -> u64 {
        self.decodes.load(Ordering::Relaxed)
    }
}

/// The process's block cache.
pub fn cache() -> &'static BlockCache {
    static CACHE: LazyLock<BlockCache> = LazyLock::new(|| BlockCache::new(64 << 20));
    &CACHE
}

/// gzip a byte string at `level`, as `.Q.gz` does: zlib's deflate, with the
/// header zlib writes on the platform q's reference answers come from
/// (no name or time; operating system 19).
pub fn gzip(data: &[u8], level: u32) -> io::Result<Vec<u8>> {
    let mut encoder = flate2::GzBuilder::new().operating_system(19).write(Vec::new(), flate2::Compression::new(level));
    encoder.write_all(data)?;
    encoder.finish()
}

/// Expand a gzip stream.
pub fn gunzip(data: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(data).read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod column_images {
    use super::*;

    #[cfg(feature = "sql")]
    #[test]
    fn consecutive_reads_cover_only_intersecting_frames_and_validate_tails() {
        use crate::fs::{OpenMode, RealFs};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vectors");
        let unit = 1 << 16;
        let mut plain = vec![19; 7 * unit + 17];
        let mut rng = fastrand::Rng::with_seed(158);
        rng.fill(&mut plain[unit..2 * unit]);
        rng.fill(&mut plain[4 * unit..5 * unit]);
        for codec in [Codec::Zstd, Codec::Lz4] {
            let options = Options { block_log: 16, codec, level: 1, encrypt: false };
            let bytes = encode(&plain, &options, None).unwrap();
            std::fs::write(&path, &bytes).unwrap();
            let mut fs = RealFs::new();
            let fd = fs.open(&path, OpenMode::Read).unwrap();
            let view = LogicalContents::open(&mut fs, fd, bytes.len() as u64, None, &mut ReadStats::default()).unwrap();
            for span in [0..unit + 1, unit + 15..3 * unit, 4 * unit..plain.len(), 0..plain.len()] {
                let start = span.start / unit * unit;
                let end = (span.end.div_ceil(unit) * unit).min(plain.len());
                let window = view.read_window(&mut fs, fd, span).unwrap().unwrap();
                assert_eq!(&window[start..end], &plain[start..end]);
                assert!(window[..start].iter().chain(&window[end..]).all(|&b| b == 0));
            }
            assert!(view.read_window(&mut fs, fd, unit..unit + 8).unwrap().is_none());
            assert!(view.read_window(&mut fs, fd, 0..plain.len() + 1).is_err());
            assert!(view.read_window(&mut fs, fd, 0..0).is_err());
            fs.close(fd).unwrap();
        }
    }

    #[test]
    fn serial_zstd_checks_lengths_and_reuses_only_initialized_output() {
        let mut output = vec![0x55; 1 << 20];
        for (block_log, len) in [(16, 512 * 1024), (20, 512 * 1024 + 37)] {
            let mut plain = vec![11u8; len];
            let mut rng = fastrand::Rng::with_seed(89);
            rng.fill(&mut plain[1 << 16..2 << 16]);
            let options = Options { block_log, codec: Codec::Zstd, level: 1, encrypt: false };
            let bytes = encode(&plain, &options, None).unwrap();
            let mut dir = Directory::read(bytes.len() as u64, &mut |at, n| slice(&bytes, at, n), None).unwrap();
            if block_log == 16 {
                assert!(dir.blocks.iter().any(|b| b.codec == Codec::Raw));
                assert!(dir.blocks.iter().any(|b| b.codec == Codec::Zstd));
            }
            assert!(dir.column_image(&bytes, &mut output, 1 << 20).unwrap());
            assert_eq!(output, plain);
            if block_log == 20 {
                // Spare capacity must not let an overlong frame pass.
                dir.logical -= 1;
                let err = dir.column_image(&bytes, &mut output, 1 << 20).unwrap_err();
                assert_eq!(defect_of(&err), Some(Defect::Block));
            }
        }
    }
}

#[cfg(test)]
mod failed_cache_entries {
    use super::*;

    #[test]
    fn concurrent_failed_retries_release_the_last_slot() {
        let cache = BlockCache::new(1024);
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for block in 0..1024 {
                        let key = BlockKey { path: "broken".into(), version: 1, block };
                        start.wait();
                        let result = cache.get_or_decode(key, || {
                            std::thread::yield_now();
                            Err(io::ErrorKind::InvalidData.into())
                        });
                        assert!(result.is_err());
                    }
                });
            }
        });
        assert!(cache.shards.iter().all(|s| lock(&s.0).slots.is_empty()));
    }

    #[test]
    fn failed_decodes_of_distinct_keys_release_their_slots() {
        let cache = BlockCache::new(1024);
        for block in 0..1024 {
            let key = BlockKey { path: "broken".into(), version: 1, block };
            assert!(cache.get_or_decode(key, || Err(io::ErrorKind::InvalidData.into())).is_err());
        }
        for shard in &cache.shards {
            let state = lock(&shard.0);
            assert!(state.slots.is_empty());
            assert!(state.ready.is_empty());
            assert!(state.order.is_empty());
        }
    }

    #[test]
    fn sharded_cache_serves_concurrent_hits_and_evicts() {
        let cache = BlockCache::new(8 << 20);
        assert_eq!(cache.shards.len(), CACHE_SHARDS);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for block in 0..256 {
                        let key = BlockKey { path: "data".into(), version: 1, block };
                        let (bytes, _) = cache.get_or_decode(key, || Ok(vec![block as u8; 1024])).unwrap();
                        assert_eq!(bytes.len(), 1024);
                        assert_eq!(bytes[0], block as u8);
                    }
                });
            }
        });
        assert_eq!(cache.decodes(), 256);
        assert!(cache.shards.iter().all(|s| lock(&s.0).slots.is_empty()));
    }
}
