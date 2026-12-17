//! Bounded startup environment and readiness report.
//!
//! The session supervisor owns the login and supplies exactly these inputs:
//! the Seatloom producer endpoint, this login's Wayland socket path, the login
//! generation, the readiness file path, and optionally the X11 display and
//! authority paths. The one-time producer credential arrives on the protected
//! stdin channel, never through the environment or a path readable by other
//! processes. Missing or malformed inputs are refused; nothing is defaulted or
//! borrowed from another login.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process;

use compositor_x11::X11Ready;
use serde::Serialize;

pub const ENV_SEATLOOM_ENDPOINT: &str = "LUWE_COMPOSITOR_SEATLOOM_ENDPOINT";
pub const ENV_SOCKET: &str = "LUWE_COMPOSITOR_SOCKET";
pub const ENV_LOGIN_GENERATION: &str = "LUWE_COMPOSITOR_LOGIN_GENERATION";
pub const ENV_READY_FILE: &str = "LUWE_COMPOSITOR_READY_FILE";
pub const ENV_LOGIN_SESSION: &str = "LUWE_COMPOSITOR_LOGIN_SESSION";
pub const ENV_X11_DISPLAY: &str = "LUWE_COMPOSITOR_X11_DISPLAY";
pub const ENV_X11_AUTHORITY: &str = "LUWE_COMPOSITOR_XAUTHORITY";

/// Maximum credential size accepted from the protected launch channel.
pub const MAX_CREDENTIAL_BYTES: usize = 4096;

/// Startup inputs read from the bounded environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupEnv {
    pub seatloom_endpoint: PathBuf,
    pub socket_path: PathBuf,
    pub login_generation: u64,
    pub login_session: String,
    pub ready_file: PathBuf,
    pub x11: Option<X11Startup>,
}

/// Optional X11 display/authority pair supplied by the trusted supervisor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct X11Startup {
    pub display: u32,
    pub authority_path: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    #[error("required startup variable {0} is missing")]
    Missing(&'static str),
    #[error("startup variable {name} is invalid: {reason}")]
    Invalid { name: &'static str, reason: String },
    #[error("producer credential is empty")]
    EmptyCredential,
    #[error("producer credential exceeds {MAX_CREDENTIAL_BYTES} bytes")]
    OversizedCredential,
    #[error("read producer credential: {0}")]
    CredentialIo(#[from] io::Error),
}

impl StartupEnv {
    /// Read the bounded startup environment. Unrelated variables are ignored;
    /// none of the required variables has a default.
    pub fn from_env() -> Result<Self, StartupError> {
        Self::from_pairs(std::env::vars())
    }

    pub fn from_pairs<I>(pairs: I) -> Result<Self, StartupError>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let mut seatloom_endpoint = None;
        let mut socket_path = None;
        let mut login_generation = None;
        let mut login_session = None;
        let mut ready_file = None;
        let mut x11_display = None;
        let mut x11_authority = None;
        for (key, value) in pairs {
            match key.as_str() {
                ENV_SEATLOOM_ENDPOINT => seatloom_endpoint = Some(value),
                ENV_SOCKET => socket_path = Some(value),
                ENV_LOGIN_GENERATION => login_generation = Some(value),
                ENV_LOGIN_SESSION => login_session = Some(value),
                ENV_READY_FILE => ready_file = Some(value),
                ENV_X11_DISPLAY => x11_display = Some(value),
                ENV_X11_AUTHORITY => x11_authority = Some(value),
                _ => {}
            }
        }

        let seatloom_endpoint = absolute_path(
            ENV_SEATLOOM_ENDPOINT,
            seatloom_endpoint.ok_or(StartupError::Missing(ENV_SEATLOOM_ENDPOINT))?,
        )?;
        let socket_path = absolute_path(
            ENV_SOCKET,
            socket_path.ok_or(StartupError::Missing(ENV_SOCKET))?,
        )?;
        let ready_file = absolute_path(
            ENV_READY_FILE,
            ready_file.ok_or(StartupError::Missing(ENV_READY_FILE))?,
        )?;
        let raw_generation = login_generation.ok_or(StartupError::Missing(ENV_LOGIN_GENERATION))?;
        let login_generation =
            raw_generation
                .parse::<u64>()
                .map_err(|error| StartupError::Invalid {
                    name: ENV_LOGIN_GENERATION,
                    reason: error.to_string(),
                })?;

        let login_session =
            session_name(login_session.ok_or(StartupError::Missing(ENV_LOGIN_SESSION))?)?;

        let x11 = match (x11_display, x11_authority) {
            (None, None) => None,
            (Some(display), Some(authority)) => {
                let display = display
                    .parse::<u32>()
                    .map_err(|error| StartupError::Invalid {
                        name: ENV_X11_DISPLAY,
                        reason: error.to_string(),
                    })?;
                if display > 65535 {
                    return Err(StartupError::Invalid {
                        name: ENV_X11_DISPLAY,
                        reason: "display number must be 0..=65535".to_string(),
                    });
                }
                Some(X11Startup {
                    display,
                    authority_path: absolute_path(ENV_X11_AUTHORITY, authority)?,
                })
            }
            _ => {
                return Err(StartupError::Invalid {
                    name: ENV_X11_DISPLAY,
                    reason: "the X11 display and XAUTHORITY variables must be set together"
                        .to_string(),
                })
            }
        };

        Ok(StartupEnv {
            seatloom_endpoint,
            socket_path,
            login_generation,
            login_session,
            ready_file,
            x11,
        })
    }
}

fn session_name(raw: String) -> Result<String, StartupError> {
    if !compositor_core::peer::is_login_session_scope(&raw) {
        return Err(StartupError::Invalid {
            name: ENV_LOGIN_SESSION,
            reason: "expected a logind session scope name such as session-7.scope".to_string(),
        });
    }
    Ok(raw)
}

fn absolute_path(name: &'static str, raw: String) -> Result<PathBuf, StartupError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(StartupError::Invalid {
            name,
            reason: "path is empty or contains NUL".to_string(),
        });
    }
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(StartupError::Invalid {
            name,
            reason: "path must be absolute".to_string(),
        });
    }
    Ok(path)
}

/// Read the one-time producer credential from the protected launch channel.
/// The read stops one byte past the limit so an oversized credential cannot
/// exhaust memory.
pub fn read_credential(mut reader: impl Read) -> Result<Vec<u8>, StartupError> {
    let mut credential = Vec::new();
    reader
        .by_ref()
        .take((MAX_CREDENTIAL_BYTES + 1) as u64)
        .read_to_end(&mut credential)?;
    if credential.is_empty() {
        return Err(StartupError::EmptyCredential);
    }
    if credential.len() > MAX_CREDENTIAL_BYTES {
        return Err(StartupError::OversizedCredential);
    }
    Ok(credential)
}

/// Readiness facts written after the Wayland endpoint listens and the Seatloom
/// producer connection is active.
#[derive(Debug, Serialize)]
pub struct ReadyReport {
    pub pid: u32,
    pub socket: String,
    pub login_generation: u64,
    pub endpoint_generation: u64,
    pub seatloom_version_major: u16,
    pub seatloom_version_minor: u16,
    pub producer_id: u64,
    pub domain_id: u64,
    pub seat_id: u64,
    pub connection_generation: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub x11: Option<X11Ready>,
}

/// Atomically publish the readiness file with owner-only permissions.
pub fn write_ready(path: &PathBuf, report: &ReadyReport) -> io::Result<()> {
    let mut body = serde_json::to_vec(report)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    body.push(b'\n');
    let temp_path = path.with_extension(format!("tmp.{}", process::id()));
    let _ = fs::remove_file(&temp_path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp_path)?;
    file.write_all(&body)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temp_path, path)
}

#[cfg(test)]
#[path = "startup_tests.rs"]
mod tests;
