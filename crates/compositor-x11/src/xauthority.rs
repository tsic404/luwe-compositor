//! Per-login X11 authority file and cookie.
//!
//! The compositor generates the cookie, gives it to the libxserver instance and
//! writes the matching `MIT-MAGIC-COOKIE-1` entry into a private `XAUTHORITY`
//! file. Only the trusted launch environment may learn that path and the
//! display name; the file is owner-only and replaced atomically.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Xauthority record family for a local socket.
const FAMILY_LOCAL: u16 = 256;
const AUTH_NAME: &[u8] = b"MIT-MAGIC-COOKIE-1";
/// X11 authentication cookies are conventionally 16 bytes.
pub const COOKIE_BYTES: usize = 16;

#[derive(Debug, Error)]
pub enum XAuthorityError {
    #[error("cannot obtain a cookie from the entropy source: {0}")]
    Entropy(io::Error),
    #[error("cannot write authority file: {0}")]
    Write(io::Error),
    #[error("authority path is not absolute: {0}")]
    Relative(PathBuf),
}

/// One Xauthority file entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorityEntry {
    pub family: u16,
    pub address: Vec<u8>,
    pub number: Vec<u8>,
    pub name: Vec<u8>,
    pub data: Vec<u8>,
}

impl AuthorityEntry {
    pub fn local(hostname: &str, display: u32, cookie: &[u8]) -> Self {
        AuthorityEntry {
            family: FAMILY_LOCAL,
            address: hostname.as_bytes().to_vec(),
            number: display.to_string().into_bytes(),
            name: AUTH_NAME.to_vec(),
            data: cookie.to_vec(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            2 + 4 * 2 + self.address.len() + self.number.len() + self.name.len() + self.data.len(),
        );
        out.extend_from_slice(&self.family.to_be_bytes());
        for field in [&self.address, &self.number, &self.name, &self.data] {
            out.extend_from_slice(&(field.len() as u16).to_be_bytes());
            out.extend_from_slice(field);
        }
        out
    }

    /// Parse the first entry of an authority file. Used by tests and by
    /// operators that need to verify what was published.
    pub fn parse_first(bytes: &[u8]) -> Option<Self> {
        let mut cursor = Cursor { bytes, offset: 0 };
        let family = cursor.u16()?;
        let address = cursor.field()?.to_vec();
        let number = cursor.field()?.to_vec();
        let name = cursor.field()?.to_vec();
        let data = cursor.field()?.to_vec();
        Some(AuthorityEntry {
            family,
            address,
            number,
            name,
            data,
        })
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    fn u16(&mut self) -> Option<u16> {
        let slice = self.bytes.get(self.offset..self.offset + 2)?;
        self.offset += 2;
        Some(u16::from_be_bytes([slice[0], slice[1]]))
    }

    fn field(&mut self) -> Option<&'a [u8]> {
        let length = usize::from(self.u16()?);
        let slice = self.bytes.get(self.offset..self.offset + length)?;
        self.offset += length;
        Some(slice)
    }
}

/// Fresh cookie bytes from the OS entropy source.
pub fn fresh_cookie() -> Result<Vec<u8>, XAuthorityError> {
    let mut cookie = vec![0u8; COOKIE_BYTES];
    fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut cookie))
        .map_err(XAuthorityError::Entropy)?;
    if cookie.iter().all(|byte| *byte == 0) {
        return Err(XAuthorityError::Entropy(io::Error::new(
            io::ErrorKind::InvalidData,
            "entropy source returned an all-zero cookie",
        )));
    }
    Ok(cookie)
}

/// Host name Xlib records in a local authority entry.
pub fn hostname() -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is writable and the length matches its allocation.
    let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if result != 0 {
        return "localhost".to_string();
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    String::from_utf8_lossy(&buffer[..end]).into_owned()
}

/// Atomically publish the authority file with owner-only permissions.
pub fn write_authority(path: &Path, display: u32, cookie: &[u8]) -> Result<(), XAuthorityError> {
    if !path.is_absolute() {
        return Err(XAuthorityError::Relative(path.to_path_buf()));
    }
    let entry = AuthorityEntry::local(&hostname(), display, cookie);
    let body = entry.encode();
    let temp_path = path.with_extension(format!("tmp.{}", std::process::id()));
    let _ = fs::remove_file(&temp_path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp_path)
        .map_err(XAuthorityError::Write)?;
    file.write_all(&body).map_err(XAuthorityError::Write)?;
    file.sync_all().map_err(XAuthorityError::Write)?;
    drop(file);
    fs::rename(&temp_path, path).map_err(XAuthorityError::Write)
}

#[cfg(test)]
#[path = "xauthority_tests.rs"]
mod tests;
