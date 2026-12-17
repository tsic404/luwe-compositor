use std::fs;
use std::path::Path;

use super::*;

fn fixture(login: &str, endpoint: &str, uid: u32) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    let process = dir.path().join("77");
    fs::create_dir_all(&process).expect("process dir");
    fs::write(
        process.join("status"),
        format!("Name:\ttest\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
    )
    .expect("status");
    fs::write(
        process.join("cgroup"),
        "0::/user.slice/user-1000.slice/session-1.scope\n",
    )
    .expect("cgroup");
    fs::write(
        process.join("environ"),
        format!(
            "PATH=/usr/bin\0{LOGIN_GENERATION_ENV}={login}\0{ENDPOINT_GENERATION_ENV}={endpoint}\0"
        ),
    )
    .expect("environ");
    dir
}

fn environ_path(root: &Path) -> std::path::PathBuf {
    root.join("77").join("environ")
}

#[test]
fn matching_login_and_endpoint_generation_are_accepted() {
    let root = fixture("5", "99", 1000);
    assert_eq!(
        verify_peer(77, 1000, 5, 99, "session-1.scope", root.path()),
        Ok(())
    );
}

#[test]
fn mismatched_login_generation_is_refused() {
    let root = fixture("4", "99", 1000);
    assert_eq!(
        verify_peer(77, 1000, 5, 99, "session-1.scope", root.path()),
        Err(PeerError::Mismatch(LOGIN_GENERATION_ENV))
    );
}

#[test]
fn mismatched_endpoint_generation_is_refused() {
    let root = fixture("5", "98", 1000);
    assert_eq!(
        verify_peer(77, 1000, 5, 99, "session-1.scope", root.path()),
        Err(PeerError::Mismatch(ENDPOINT_GENERATION_ENV))
    );
}

#[test]
fn absent_generations_are_refused() {
    let root = fixture("5", "99", 1000);
    fs::write(environ_path(root.path()), "PATH=/usr/bin\0").expect("environ");
    assert_eq!(
        verify_peer(77, 1000, 5, 99, "session-1.scope", root.path()),
        Err(PeerError::Missing(LOGIN_GENERATION_ENV))
    );

    fs::write(
        environ_path(root.path()),
        format!("{LOGIN_GENERATION_ENV}=5\0"),
    )
    .expect("environ");
    assert_eq!(
        verify_peer(77, 1000, 5, 99, "session-1.scope", root.path()),
        Err(PeerError::Missing(ENDPOINT_GENERATION_ENV))
    );
}

#[test]
fn duplicate_generation_names_are_refused() {
    let root = fixture("5", "99", 1000);
    fs::write(
        environ_path(root.path()),
        format!(
            "{LOGIN_GENERATION_ENV}=5\0{LOGIN_GENERATION_ENV}=5\0{ENDPOINT_GENERATION_ENV}=99\0"
        ),
    )
    .expect("environ");
    assert_eq!(
        verify_peer(77, 1000, 5, 99, "session-1.scope", root.path()),
        Err(PeerError::Duplicate(LOGIN_GENERATION_ENV))
    );
}

#[test]
fn other_login_session_is_refused_even_with_matching_generations() {
    let root = fixture("5", "99", 1000);
    fs::write(
        environ_path(root.path()).with_file_name("cgroup"),
        "0::/user.slice/user-1000.slice/session-2.scope\n",
    )
    .expect("cgroup");
    assert_eq!(
        verify_peer(77, 1000, 5, 99, "session-1.scope", root.path()),
        Err(PeerError::SessionMismatch)
    );
}

#[test]
fn missing_cgroup_information_is_refused() {
    let root = fixture("5", "99", 1000);
    fs::remove_file(environ_path(root.path()).with_file_name("cgroup")).expect("remove cgroup");
    assert!(matches!(
        verify_peer(77, 1000, 5, 99, "session-1.scope", root.path()),
        Err(PeerError::ProcessIo(_))
    ));
    let _ = fixture("5", "99", 1000);
    assert_eq!(
        verify_peer(77, 1000, 5, 99, "", root.path()),
        Err(PeerError::InvalidSession)
    );
}

#[test]
fn shared_ancestor_names_are_not_session_scopes() {
    let root = fixture("5", "99", 1000);
    for name in [
        "user.slice",
        "user-1000.slice",
        "user@1000.service",
        "app.slice",
    ] {
        assert_eq!(
            verify_peer(77, 1000, 5, 99, name, root.path()),
            Err(PeerError::InvalidSession)
        );
    }
}

#[test]
fn same_named_scope_in_a_non_authoritative_subtree_is_refused() {
    let root = fixture("5", "99", 1000);
    for cgroup in [
        "0::/user.slice/user-1000.slice/user@1000.service/app.slice/session-1.scope\n",
        "0::/user.slice/user-1000.slice/session-1.scope\n1:name=systemd:/session-1.scope\n",
        "0::/user.slice/user-1001.slice/session-1.scope\n",
        "0::/user.slice/session-1.scope\n",
    ] {
        fs::write(environ_path(root.path()).with_file_name("cgroup"), cgroup).expect("cgroup");
        assert_eq!(
            verify_peer(77, 1000, 5, 99, "session-1.scope", root.path()),
            Err(PeerError::SessionMismatch),
            "accepted non-authoritative cgroup {cgroup:?}"
        );
    }
}

#[test]
fn nested_cgroup_inside_the_authoritative_session_scope_is_accepted() {
    let root = fixture("5", "99", 1000);
    fs::write(
        environ_path(root.path()).with_file_name("cgroup"),
        "0::/user.slice/user-1000.slice/session-1.scope/app.scope\n",
    )
    .expect("cgroup");
    assert_eq!(
        verify_peer(77, 1000, 5, 99, "session-1.scope", root.path()),
        Ok(())
    );
}

#[test]
fn effective_uid_mismatch_is_refused() {
    let root = fixture("5", "99", 1000);
    assert_eq!(
        verify_peer(77, 1001, 5, 99, "session-1.scope", root.path()),
        Err(PeerError::UidMismatch)
    );
}

#[test]
fn missing_process_information_is_refused() {
    let root = tempfile::tempdir().expect("temp dir");
    assert!(matches!(
        verify_peer(77, 1000, 5, 99, "session-1.scope", root.path()),
        Err(PeerError::ProcessIo(_))
    ));
    assert_eq!(
        verify_peer(0, 1000, 5, 99, "session-1.scope", root.path()),
        Err(PeerError::InvalidPid)
    );
    assert_eq!(
        verify_peer(-1, 1000, 5, 99, "session-1.scope", root.path()),
        Err(PeerError::InvalidPid)
    );
}

#[test]
fn oversized_environment_is_refused_without_reading_it() {
    let root = fixture("5", "99", 1000);
    let path = environ_path(root.path());
    let file = fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open environ");
    file.set_len(MAX_ENVIRON_BYTES + 1).expect("extend environ");
    assert_eq!(
        verify_peer(77, 1000, 5, 99, "session-1.scope", root.path()),
        Err(PeerError::EnvironTooLarge)
    );
}
