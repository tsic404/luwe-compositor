use super::*;

fn pairs() -> Vec<(String, String)> {
    vec![
        (
            ENV_SEATLOOM_ENDPOINT.to_string(),
            "/run/seatloom/producer.sock".to_string(),
        ),
        (
            ENV_SOCKET.to_string(),
            "/run/user/1000/wayland-0".to_string(),
        ),
        (ENV_LOGIN_GENERATION.to_string(), "7".to_string()),
        (ENV_LOGIN_SESSION.to_string(), "session-7.scope".to_string()),
        (
            ENV_READY_FILE.to_string(),
            "/run/user/1000/luwe-compositor.ready".to_string(),
        ),
    ]
}

#[test]
fn valid_environment_is_parsed_and_unknown_variables_are_ignored() {
    let mut entries = pairs();
    entries.push(("SOME_OTHER_VARIABLE".to_string(), "ignored".to_string()));
    let env = StartupEnv::from_pairs(entries).expect("valid env");
    assert_eq!(env.login_generation, 7);
    assert_eq!(env.login_session, "session-7.scope");
    assert_eq!(env.socket_path, PathBuf::from("/run/user/1000/wayland-0"));
    assert_eq!(
        env.seatloom_endpoint,
        PathBuf::from("/run/seatloom/producer.sock")
    );
    assert_eq!(
        env.ready_file,
        PathBuf::from("/run/user/1000/luwe-compositor.ready")
    );
}

#[test]
fn missing_variable_is_refused_instead_of_defaulted() {
    for (missing, name) in [
        (ENV_SEATLOOM_ENDPOINT, ENV_SEATLOOM_ENDPOINT),
        (ENV_SOCKET, ENV_SOCKET),
        (ENV_LOGIN_GENERATION, ENV_LOGIN_GENERATION),
        (ENV_READY_FILE, ENV_READY_FILE),
        (ENV_LOGIN_SESSION, ENV_LOGIN_SESSION),
    ] {
        let entries: Vec<_> = pairs()
            .into_iter()
            .filter(|(key, _)| key != missing)
            .collect();
        match StartupEnv::from_pairs(entries) {
            Err(StartupError::Missing(flag)) => assert_eq!(flag, name),
            other => panic!("expected missing {name}, got {other:?}"),
        }
    }
}

#[test]
fn relative_or_empty_paths_are_refused() {
    let mut entries = pairs();
    entries[1].1 = "wayland-0".to_string();
    assert!(matches!(
        StartupEnv::from_pairs(entries),
        Err(StartupError::Invalid {
            name: ENV_SOCKET,
            ..
        })
    ));

    let mut entries = pairs();
    entries[1].1 = String::new();
    assert!(matches!(
        StartupEnv::from_pairs(entries),
        Err(StartupError::Invalid {
            name: ENV_SOCKET,
            ..
        })
    ));
}

#[test]
fn malformed_or_empty_session_name_is_refused() {
    for value in [
        "",
        "session/7",
        "session 7",
        "session\0x",
        "user.slice",
        "user-1000.slice",
        "app.slice",
        "session-0.scope",
        "session-07.scope",
        "session-.scope",
        "session-7",
        "session-7.scope/child",
        "user@1000.service",
    ] {
        let mut entries = pairs();
        let index = entries
            .iter()
            .position(|(key, _)| key == ENV_LOGIN_SESSION)
            .expect("session entry");
        entries[index].1 = value.to_string();
        assert!(matches!(
            StartupEnv::from_pairs(entries),
            Err(StartupError::Invalid {
                name: ENV_LOGIN_SESSION,
                ..
            })
        ));
    }
}

#[test]
fn malformed_generation_is_refused() {
    let mut entries = pairs();
    entries[2].1 = "not-a-number".to_string();
    assert!(matches!(
        StartupEnv::from_pairs(entries),
        Err(StartupError::Invalid {
            name: ENV_LOGIN_GENERATION,
            ..
        })
    ));
}

#[test]
fn credential_is_bounded_and_must_be_present() {
    assert!(matches!(
        read_credential(&b""[..]),
        Err(StartupError::EmptyCredential)
    ));
    let exact = vec![7u8; MAX_CREDENTIAL_BYTES];
    assert_eq!(
        read_credential(&exact[..]).unwrap().len(),
        MAX_CREDENTIAL_BYTES
    );
    let oversized = vec![7u8; MAX_CREDENTIAL_BYTES + 1];
    assert!(matches!(
        read_credential(&oversized[..]),
        Err(StartupError::OversizedCredential)
    ));
    let much_larger = vec![7u8; MAX_CREDENTIAL_BYTES * 4];
    assert!(matches!(
        read_credential(&much_larger[..]),
        Err(StartupError::OversizedCredential)
    ));
    assert_eq!(read_credential(&b"secret"[..]).unwrap(), b"secret");
}

#[test]
fn readiness_file_is_owner_only_json() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("ready.json");
    let report = ReadyReport {
        pid: 42,
        socket: "/run/user/1000/wayland-0".to_string(),
        login_generation: 3,
        endpoint_generation: 99,
        seatloom_version_major: 1,
        seatloom_version_minor: 2,
        producer_id: 5,
        domain_id: 6,
        seat_id: 7,
        connection_generation: 4,
        x11: None,
    };
    write_ready(&path, &report).expect("write ready");
    let text = fs::read_to_string(&path).expect("read ready");
    let reused: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(reused["login_generation"], 3);
    assert_eq!(reused["endpoint_generation"], 99);
    assert_eq!(reused["domain_id"], 6);
    assert_eq!(reused["socket"], "/run/user/1000/wayland-0");
    let mode = fs::metadata(&path).expect("metadata").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    // Writing again replaces the previous report atomically.
    let updated = ReadyReport {
        endpoint_generation: 100,
        ..report
    };
    write_ready(&path, &updated).expect("rewrite ready");
    let text = fs::read_to_string(&path).expect("read ready");
    let reused: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(reused["endpoint_generation"], 100);
}

#[test]
fn x11_display_and_authority_are_parsed_together() {
    let mut entries = pairs();
    entries.push((ENV_X11_DISPLAY.to_string(), "7".to_string()));
    entries.push((
        ENV_X11_AUTHORITY.to_string(),
        "/run/user/1000/Xauthority".to_string(),
    ));
    let env = StartupEnv::from_pairs(entries).expect("valid env");
    let x11 = env.x11.expect("x11");
    assert_eq!(x11.display, 7);
    assert_eq!(
        x11.authority_path,
        PathBuf::from("/run/user/1000/Xauthority")
    );
}

#[test]
fn half_an_x11_environment_is_refused() {
    let mut entries = pairs();
    entries.push((ENV_X11_DISPLAY.to_string(), "7".to_string()));
    assert!(matches!(
        StartupEnv::from_pairs(entries),
        Err(StartupError::Invalid {
            name: ENV_X11_DISPLAY,
            ..
        })
    ));

    let mut entries = pairs();
    entries.push((
        ENV_X11_AUTHORITY.to_string(),
        "/run/user/1000/Xauthority".to_string(),
    ));
    assert!(StartupEnv::from_pairs(entries).is_err());
}

#[test]
fn invalid_x11_display_and_authority_are_refused() {
    for display in ["not-a-number", "65536", "-1"] {
        let mut entries = pairs();
        entries.push((ENV_X11_DISPLAY.to_string(), display.to_string()));
        entries.push((
            ENV_X11_AUTHORITY.to_string(),
            "/run/user/1000/Xauthority".to_string(),
        ));
        assert!(matches!(
            StartupEnv::from_pairs(entries),
            Err(StartupError::Invalid {
                name: ENV_X11_DISPLAY,
                ..
            })
        ));
    }
    let mut entries = pairs();
    entries.push((ENV_X11_DISPLAY.to_string(), "7".to_string()));
    entries.push((ENV_X11_AUTHORITY.to_string(), "Xauthority".to_string()));
    assert!(matches!(
        StartupEnv::from_pairs(entries),
        Err(StartupError::Invalid {
            name: ENV_X11_AUTHORITY,
            ..
        })
    ));
}
