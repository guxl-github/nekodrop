// SPDX-License-Identifier: GPL-2.0-only
use crate::{atomic::*, disk::*, names::*, paths::*, store::*, time::*};
use sha2::{Digest, Sha256};
use std::{fs, io::Write, path::Path};

fn temp() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}
#[test]
fn incoming_names() {
    for (raw, expected) in [
        (r"folder\nested/photo.jpg. ", "photo.jpg"),
        ("aux.txt", "_aux.txt"),
        ("LPT².txt", "_LPT².txt"),
        ("COM¹", "_COM¹"),
        ("com³ .abc", "_com³ .abc"),
        ("CONIN$.txt", "_CONIN$.txt"),
        ("conout$", "_conout$"),
        ("COM0", "COM0"),
        ("com10", "com10"),
        ("photo\u{202e}gpj.exe", "photogpj.exe"),
        ("e\u{301}:\u{600}\u{0}?", "é__"),
        ("👨‍👩‍👧.jpg", "👨‍👩‍👧.jpg"),
        ("a\u{200c}b", "a\u{200c}b"),
    ] {
        assert_eq!(sanitize_incoming_name(raw), expected)
    }
    assert_eq!(
        sanitize_incoming_name_with_fallback(" . ", "xiaomi-file"),
        "xiaomi-file"
    );
    assert!(
        sanitize_incoming_name(&String::from_utf16_lossy(&[97, 0xd800, 46, 116, 120, 116]))
            .ends_with(".txt")
    );
    let prefix = "a".repeat(194);
    assert_eq!(
        sanitize_incoming_name(&format!("{prefix}🐱{}.txt", "b".repeat(30))),
        prefix + ".txt"
    );
    assert_eq!(
        sanitize_incoming_name(&format!("name.{}", "a".repeat(300))).len(),
        199
    );
    assert_eq!(
        sanitize_incoming_name(&("🐱".repeat(200) + ".txt"))
            .encode_utf16()
            .count(),
        198
    );
}
#[test]
fn missing_prefixes_and_escape() {
    let dir = temp();
    let root = dir.path().join("inner");
    fs::create_dir(&root).unwrap();
    assert!(is_inside_folder(&root.join("missing/../new/file"), &root));
    assert!(!is_inside_folder(&root.join("missing/../../out"), &root));
    assert!(!is_inside_folder(&root, &root));
    let link = root.join("link");
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_dir(dir.path(), &link);
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(dir.path(), &link);
    if made.is_ok() {
        assert!(!is_inside_folder(&link.join("missing"), &root));
        assert!(!is_inside_folder(&root.join("missing/../link/new"), &root));
        assert!(!is_inside_folder(&link.join("inner/file"), &link.join("other")));
        assert!(is_inside_folder(&link.join("inner/file"), &root));
    }
    let nowhere = root.join("nowhere");
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_dir(root.join("gone"), &nowhere);
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(root.join("gone"), &nowhere);
    if made.is_ok() {
        assert!(!is_inside_folder(&nowhere.join("file"), &root));
    }
}
#[test]
fn commit_collision_hash_limit_and_motw() {
    let d = temp();
    let root = d.path();
    fs::create_dir(root.join("file.txt")).unwrap();
    fs::write(root.join("file (1).txt"), "keep").unwrap();
    let mut w = AtomicTempFile::new(root, 3, true).unwrap();
    w.write_all(b"a").unwrap();
    w.write_all(b"bc").unwrap();
    assert!(w.write_all(b"x").is_err());
    assert_eq!(w.bytes_written(), 3);
    assert_eq!(w.sha256().unwrap(), hex::encode(Sha256::digest(b"abc")));
    let p = w.commit("../file.txt").unwrap();
    assert_eq!(p.file_name().unwrap(), "file (2).txt");
    assert_eq!(fs::read(p.clone()).unwrap(), b"abc");
    assert_eq!(fs::read(root.join("file (1).txt")).unwrap(), b"keep");
    #[cfg(windows)]
    assert_eq!(
        DownloadMarker::read_zone_identifier(p).unwrap(),
        DownloadMarker::ZONE_CONTENT
    );
    assert!(has_free_space(root, 0, 1).unwrap());
    assert!(!has_free_space(root, u64::MAX, 1).unwrap());
}
#[tokio::test]
async fn drop_uncommitted() {
    let d = temp();
    drop(AtomicTempFile::new(d.path(), 2, false).unwrap());
    let mut f = AsyncAtomicTempFile::new(d.path(), 1, false).await.unwrap();
    assert!(f.write_all(b"123").await.is_err());
    drop(f);
    assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0);
}
#[test]
fn long_shortcut_preserves_url_and_collision_suffix() {
    let d = temp();
    let path = "a".repeat(239);
    let first = format!("https://example.org/{path}?id=1");
    let second = format!("https://example.org/{path}?id=2");
    let a = store_link(&first, d.path()).unwrap();
    let b = store_link(&second, d.path()).unwrap();
    assert!(a.starts_with("example.org-") && a.ends_with(".url"));
    assert_eq!(b, numbered(&a, 1));
    assert!(numbered(&a, MAX_NAME_ATTEMPTS - 1).encode_utf16().count() <= MAX_NAME_UNITS);
    for (name, url) in [(a, first), (b, second)] {
        assert_eq!(
            fs::read_to_string(d.path().join(name)).unwrap(),
            format!("[InternetShortcut]\r\nURL={url}\r\n")
        );
    }
}

#[test]
fn long_shortcut_keeps_host_and_whole_unicode_characters() {
    let d = temp();
    let url = format!("https://example.org/x{}#part", "📷".repeat(160));
    let name = store_link(&url, d.path()).unwrap();
    let stem = name.strip_suffix(".url").unwrap().strip_prefix("example.org-x").unwrap();
    assert!(!stem.is_empty() && stem.chars().all(|c| c == '📷'));
    assert!(name.encode_utf16().count() <= MAX_NAME_UNITS);
    assert_eq!(
        fs::read_to_string(d.path().join(name)).unwrap(),
        format!("[InternetShortcut]\r\nURL={url}\r\n")
    );
}

#[test]
fn links_and_airdrop_numbering() {
    let d = temp();
    assert!(link_breaking("https://e/\r\nIconFile=foo"));
    let name = store_link("https://example.org/path?q=2", d.path()).unwrap();
    assert_eq!(name, "example.org-path.url");
    assert_eq!(free_number(d.path(), "example.org-path").unwrap(), 1);
    assert_eq!(
        open_new(d.path(), &name).unwrap().0,
        "example.org-path-1.url"
    );
    assert_eq!(free_number(d.path(), "example.org-path").unwrap(), 2);
}

#[test]
fn dotted_stem_numbering_only_checks_the_final_suffix() {
    let d = temp();
    fs::write(d.path().join("Trip.01.jpg"), b"still").unwrap();
    fs::write(d.path().join("trip-1.01.mov"), b"unrelated").unwrap();
    assert_eq!(free_number(d.path(), "trip.01").unwrap(), 1);
    fs::write(d.path().join("TRIP.01-1.MOV"), b"clip").unwrap();
    assert_eq!(free_number(d.path(), "trip.01").unwrap(), 2);
}
#[test]
fn timestamps_roundtrip() {
    let s = "2024-02-29T02:03:04.567Z";
    let time = FileTimestamps::parse_iso_utc(s).unwrap();
    assert_eq!(FileTimestamps::format_iso_utc(time).unwrap(), s);
    assert_eq!(
        FileTimestamps::from_filetime_ticks_utc(
            FileTimestamps::to_filetime_ticks_utc(time).unwrap()
        ),
        Some(time)
    );
    for invalid in [
        "2024-02-30T02:03:04Z",
        "猫猫猫猫猫猫猫猫猫",
        "2020-01-01T00:00:00+-9999999999999999:00",
    ] {
        assert!(FileTimestamps::parse_iso_utc(invalid).is_none())
    }
}
