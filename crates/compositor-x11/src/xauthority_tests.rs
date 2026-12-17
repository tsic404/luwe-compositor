use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::*;

#[test]
fn local_authority_entry_records_display_and_cookie() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("Xauthority");
    let cookie = [0x11u8; COOKIE_BYTES];
    write_authority(&path, 7, &cookie).expect("write authority");
    let bytes = fs::read(&path).expect("read authority");
    let entry = AuthorityEntry::parse_first(&bytes).expect("entry");
    assert_eq!(entry.family, FAMILY_LOCAL);
    assert_eq!(entry.number, b"7");
    assert_eq!(entry.name, b"MIT-MAGIC-COOKIE-1");
    assert_eq!(entry.data, cookie);
    assert!(!entry.address.is_empty());
    assert_eq!(
        fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn relative_authority_path_is_refused() {
    assert!(matches!(
        write_authority(Path::new("Xauthority"), 0, &[0u8; COOKIE_BYTES]),
        Err(XAuthorityError::Relative(_))
    ));
}

#[test]
fn fresh_cookie_is_bounded_and_not_all_zero() {
    let cookie = fresh_cookie().expect("cookie");
    assert_eq!(cookie.len(), COOKIE_BYTES);
    assert!(cookie.iter().any(|byte| *byte != 0));
}

#[test]
fn authority_entry_encoding_round_trips() {
    let entry = AuthorityEntry {
        family: FAMILY_LOCAL,
        address: b"host".to_vec(),
        number: b"12".to_vec(),
        name: b"MIT-MAGIC-COOKIE-1".to_vec(),
        data: vec![1, 2, 3, 4],
    };
    assert_eq!(AuthorityEntry::parse_first(&entry.encode()), Some(entry));
}
