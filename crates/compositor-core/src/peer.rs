//! Peer attribution shared by the native Wayland and X11 endpoints.
//!
//! The listening path alone says nothing about which login launched a peer.
//! Admission first requires the peer to be in the login authority's session
//! scope, then binds the kernel's peer credentials to the launch environment
//! the session delivered for this login: the peer process must carry both
//! this login's generation and this endpoint generation. A peer outside the
//! authoritative scope, a stale environment, another login's generation or
//! another restarted endpoint is refused before the connection enters the
//! protocol state.

use std::fs;
use std::path::Path;

use thiserror::Error;

pub const LOGIN_GENERATION_ENV: &str = "LUWE_LOGIN_GENERATION";
pub const ENDPOINT_GENERATION_ENV: &str = "LUWE_COMPOSITOR_ENDPOINT_GENERATION";

const MAX_ENVIRON_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PeerError {
    #[error("peer pid is invalid")]
    InvalidPid,
    #[error("cannot read peer process information: {0}")]
    ProcessIo(String),
    #[error("peer environment is larger than the bound")]
    EnvironTooLarge,
    #[error("peer process uid does not match the socket credential")]
    UidMismatch,
    #[error("expected login session name is invalid")]
    InvalidSession,
    #[error("peer process is not in this login's kernel session scope")]
    SessionMismatch,
    #[error("peer environment does not name {0}")]
    Missing(&'static str),
    #[error("peer environment names {0} more than once")]
    Duplicate(&'static str),
    #[error("peer environment does not match this login endpoint for {0}")]
    Mismatch(&'static str),
}

/// Verify that `pid` really belongs to this login and endpoint generation.
///
/// `proc_root` is `/proc` in production; tests point it at a fixture tree.
pub fn verify_peer(
    pid: i32,
    uid: u32,
    expected_login_generation: u64,
    expected_endpoint_generation: u64,
    expected_login_session: &str,
    proc_root: &Path,
) -> Result<(), PeerError> {
    if pid <= 0 {
        return Err(PeerError::InvalidPid);
    }
    if !is_login_session_scope(expected_login_session) {
        return Err(PeerError::InvalidSession);
    }
    let process_dir = proc_root.join(pid.to_string());
    let status = fs::read_to_string(process_dir.join("status"))
        .map_err(|error| PeerError::ProcessIo(error.to_string()))?;
    if parse_effective_uid(&status) != Some(uid) {
        return Err(PeerError::UidMismatch);
    }
    let cgroup = fs::read_to_string(process_dir.join("cgroup"))
        .map_err(|error| PeerError::ProcessIo(error.to_string()))?;
    if !cgroup_is_login_session(&cgroup, uid, expected_login_session) {
        return Err(PeerError::SessionMismatch);
    }
    let environ_path = process_dir.join("environ");
    let metadata =
        fs::metadata(&environ_path).map_err(|error| PeerError::ProcessIo(error.to_string()))?;
    if metadata.len() > MAX_ENVIRON_BYTES {
        return Err(PeerError::EnvironTooLarge);
    }
    let environ =
        fs::read(&environ_path).map_err(|error| PeerError::ProcessIo(error.to_string()))?;
    verify_environ(
        &environ,
        expected_login_generation,
        expected_endpoint_generation,
    )
}

/// A logind session scope name: `session-<positive decimal>.scope`, canonical.
pub fn is_login_session_scope(name: &str) -> bool {
    let Some(number) = name
        .strip_prefix("session-")
        .and_then(|rest| rest.strip_suffix(".scope"))
    else {
        return false;
    };
    number
        .parse::<u32>()
        .is_ok_and(|value| value > 0 && value.to_string() == number)
}

/// Require the peer's unified-hierarchy cgroup to be the login authority's
/// session scope (or a cgroup nested inside it), directly under the peer
/// uid's user slice. Other placements, including a same-named component under
/// a shared slice or a non-authoritative subtree, do not prove attribution.
fn cgroup_is_login_session(cgroup: &str, uid: u32, session: &str) -> bool {
    let mut lines = cgroup.lines().filter(|line| !line.trim().is_empty());
    let Some(line) = lines.next() else {
        return false;
    };
    if lines.next().is_some() {
        return false;
    }
    let Some(path) = line.strip_prefix("0::/") else {
        return false;
    };
    let scope = format!("user.slice/user-{uid}.slice/{session}");
    path == scope
        || path.strip_prefix(&scope).is_some_and(|rest| {
            rest.strip_prefix('/').is_some_and(|tail| {
                !tail.is_empty()
                    && tail.split('/').all(|component| {
                        !component.is_empty() && component != "." && component != ".."
                    })
            })
        })
}

fn parse_effective_uid(status: &str) -> Option<u32> {
    let line = status.lines().find(|line| line.starts_with("Uid:"))?;
    let mut fields = line.split_whitespace();
    fields.next()?;
    let _real = fields.next()?;
    fields.next()?.parse().ok()
}

fn verify_environ(
    environ: &[u8],
    expected_login_generation: u64,
    expected_endpoint_generation: u64,
) -> Result<(), PeerError> {
    let login = find_value(environ, LOGIN_GENERATION_ENV)?;
    let endpoint = find_value(environ, ENDPOINT_GENERATION_ENV)?;
    match login {
        Some(value) if value == expected_login_generation.to_string().as_bytes() => {}
        Some(_) => return Err(PeerError::Mismatch(LOGIN_GENERATION_ENV)),
        None => return Err(PeerError::Missing(LOGIN_GENERATION_ENV)),
    }
    match endpoint {
        Some(value) if value == expected_endpoint_generation.to_string().as_bytes() => {}
        Some(_) => return Err(PeerError::Mismatch(ENDPOINT_GENERATION_ENV)),
        None => return Err(PeerError::Missing(ENDPOINT_GENERATION_ENV)),
    }
    Ok(())
}

fn find_value<'a>(environ: &'a [u8], key: &'static str) -> Result<Option<&'a [u8]>, PeerError> {
    let prefix = format!("{key}=");
    let mut found: Option<&[u8]> = None;
    for entry in environ.split(|byte| *byte == 0) {
        if entry.len() < prefix.len() || &entry[..prefix.len()] != prefix.as_bytes() {
            continue;
        }
        if found.is_some() {
            return Err(PeerError::Duplicate(key));
        }
        found = Some(&entry[prefix.len()..]);
    }
    Ok(found)
}

#[cfg(test)]
#[path = "peer_tests.rs"]
mod tests;
