//! q -U credentials. Replace the whole parsed file on a successful reload.
use super::{Database, ErrorKind, QError, Value, files, fs};
use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

enum Credential {
    PlainDigest([u8; 32]),
    Md5([u8; 16]),
    Sha1([u8; 20]),
}

fn decode_hex<const N: usize>(text: &[u8]) -> Option<[u8; N]> {
    if text.len() != 2 * N {
        return None;
    }
    let mut result = [0; N];
    for (out, pair) in result.iter_mut().zip(text.as_chunks::<2>().0) {
        let digit = |b| char::from(b).to_digit(16).map(|d| d as u8);
        *out = digit(pair[0])? * 16 + digit(pair[1])?;
    }
    Some(result)
}

impl Credential {
    fn parse(text: &[u8]) -> Self {
        if let Some(md5) = decode_hex(text) {
            return Self::Md5(md5);
        }
        if let Some(sha1) = decode_hex(text) {
            return Self::Sha1(sha1);
        }
        Self::PlainDigest(Sha256::digest(text).into())
    }

    fn accepts(&self, password: &[u8]) -> bool {
        match self {
            Self::PlainDigest(hash) => hash.ct_eq(&Sha256::digest(password)[..]).into(),
            Self::Md5(hash) => hash.ct_eq(&Md5::digest(password)[..]).into(),
            Self::Sha1(hash) => hash.ct_eq(&Sha1::digest(password)[..]).into(),
        }
    }
}

pub(super) struct PasswordFile {
    path: PathBuf,
    users: HashMap<Vec<u8>, Credential>,
}

impl PasswordFile {
    fn load(files: &mut dyn fs::FileSystem, path: PathBuf) -> Result<Self, QError> {
        let bytes = Zeroizing::new(
            fs::read_file(files, &path).map_err(|e| files::os_error_path(&path, &e))?,
        );
        let mut users = HashMap::new();
        for (i, line) in bytes.split_inclusive(|&b| b == b'\n').enumerate() {
            let line = line.strip_suffix(b"\n").unwrap_or(line);
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let invalid = || {
                files::os_error_path(
                    &path,
                    &io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid credential on line {}", i + 1),
                    ),
                )
            };
            let colon = line.iter().position(|&b| b == b':').ok_or_else(invalid)?;
            let (user, rest) = line.split_at(colon);
            if user.is_empty()
                || line.contains(&0)
                || users
                    .insert(user.to_vec(), Credential::parse(&rest[1..]))
                    .is_some()
            {
                return Err(invalid());
            }
        }
        Ok(Self { path, users })
    }

    pub(super) fn accepts(&self, user: &[u8], password: &[u8]) -> bool {
        self.users
            .get(user)
            .is_some_and(|entry| entry.accepts(password))
    }
}

impl Database {
    /// Configure the q-compatible password file for new incoming connections.
    pub fn set_password_file(&mut self, path: &Path) -> Result<(), QError> {
        let path = if path.is_absolute() {
            path.to_owned()
        } else {
            self.host
                .current_dir()
                .map_err(|e| files::os_error_path(path, &e))?
                .join(path)
        };
        self.password_file = Some(PasswordFile::load(self.host.files(), path)?);
        Ok(())
    }

    pub(super) fn reload_password_file(&mut self) -> Result<Value, QError> {
        let file = self
            .password_file
            .as_ref()
            .ok_or_else(|| QError::with_text(ErrorKind::Other, "u"))?;
        let path = file.path.clone();
        self.set_password_file(&path)?;
        Ok(Value::Unit)
    }
}
