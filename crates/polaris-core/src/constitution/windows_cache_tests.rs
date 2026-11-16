//! Native cache mechanics are separate from initialized-auth acceptance.
use super::*;
use polaris_auth::protection::WindowsPrivateRoot;
use std::fs;
fn fixture() -> tempfile::TempDir {
    tempfile::tempdir_in(
        std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT")
            .expect("Dedicated fixture root required"),
    )
    .unwrap()
}
fn home(fixture: &tempfile::TempDir) -> std::path::PathBuf {
    let home = fixture.path().join("home");
    fs::create_dir(&home).unwrap();
    WindowsPrivateRoot::create_new(&home.join(".polaris")).unwrap();
    home
}
#[test]
fn windows_agents_cache_global_and_project_publish_reopen_and_replace() {
    let fixture = fixture();
    let home = home(&fixture);
    let p = ProtectedPathsSnapshot::default();
    for path in [
        super::super::wrap::global_path(&home),
        super::super::wrap::project_path(&home, fixture.path()),
    ] {
        write_at(&home, &path, "before 日本語", &p).unwrap();
        assert_eq!(read_at(&home, &path, &p).unwrap(), "before 日本語");
        write_at(&home, &path, "after", &p).unwrap();
        assert_eq!(read_at(&home, &path, &p).unwrap(), "after");
        assert_eq!(fs::read(&path).unwrap(), b"after");
        assert!(
            fs::read_dir(path.parent().unwrap()).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp"))
        );
    }
}
#[test]
fn windows_agents_cache_preserves_format_and_rejects_stale_source_hash() {
    let fixture = fixture();
    let home = home(&fixture);
    let path = super::super::wrap::global_path(&home);
    let p = ProtectedPathsSnapshot::default();
    let section = "- Reply in Japanese for every user visible progress note.";
    let entries = vec![super::super::wrap::Entry {
        from: vec![1],
        text: "Reply Japanese: user progress".into(),
    }];
    super::super::wrap::check(section, &entries).unwrap();
    let text = super::super::wrap::render(section, "fixture", &entries);
    write_at(&home, &path, &text, &p).unwrap();
    let (digest, loaded) = super::super::wrap::parse(&read_at(&home, &path, &p).unwrap()).unwrap();
    assert_eq!(digest, super::super::wrap::digest(section));
    assert_ne!(digest, super::super::wrap::digest("Changed rule."));
    assert_eq!(loaded, entries);
}
#[test]
fn windows_agents_cache_invalid_path_oversize_and_loose_root_create_nothing() {
    let fixture = fixture();
    let home = home(&fixture);
    let p = ProtectedPathsSnapshot::default();
    let root = home.join(".polaris");
    for path in [
        root.join("auth.json"),
        root.join("state")
            .join("wraps")
            .join("../foreign")
            .join(FILE_NAME),
        fixture.path().join(FILE_NAME),
    ] {
        assert!(write_at(&home, &path, "fixture", &p).is_err());
    }
    assert!(
        write_at(
            &home,
            &super::super::wrap::global_path(&home),
            &"x".repeat(MAX_BYTES as usize + 1),
            &p
        )
        .is_err()
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    let loose = fixture.path().join("loose");
    fs::create_dir(&loose).unwrap();
    fs::create_dir(loose.join(".polaris")).unwrap();
    assert!(
        write_at(
            &loose,
            &super::super::wrap::global_path(&loose),
            "fixture",
            &p
        )
        .is_err()
    );
    assert_eq!(fs::read_dir(loose.join(".polaris")).unwrap().count(), 0);
}
#[test]
#[ignore = "requires normal non-AppContainer token; keep for native E2 acceptance"]
fn windows_agents_cache_linked_target_is_retained() {
    let fixture = fixture();
    let home = home(&fixture);
    let p = ProtectedPathsSnapshot::default();
    let path = super::super::wrap::global_path(&home);
    write_at(&home, &path, "retain", &p).unwrap();
    fs::hard_link(&path, home.join("alias")).unwrap();
    assert!(write_at(&home, &path, "changed", &p).is_err());
    assert!(read_at(&home, &path, &p).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"retain");
}

#[test]
fn windows_agents_cache_failed_marker_is_bounded_and_can_be_cleared() {
    let fixture = fixture();
    let home = home(&fixture);
    let p = ProtectedPathsSnapshot::default();
    let marker = home.join(".polaris").join("agentsmd-wrap.failed");
    write_at(&home, &marker, "known hash", &p).unwrap();
    assert_eq!(read_at(&home, &marker, &p).unwrap(), "known hash");
    write_at(&home, &marker, "", &p).unwrap();
    assert_eq!(read_at(&home, &marker, &p).unwrap(), "");
}
#[test]
fn windows_agents_cache_production_requires_initialized_fixed_home() {
    let fixture = fixture();
    let home = home(&fixture);
    let path = super::super::wrap::global_path(&home);
    assert!(write(&path, "must not publish").is_err());
    assert!(read(&path).is_err());
    assert!(!path.exists());
}

#[test]
fn windows_agents_cache_loose_leaf_is_neither_read_nor_replaced() {
    let fixture = fixture();
    let home = home(&fixture);
    let path = super::super::wrap::global_path(&home);
    fs::write(&path, "retain an externally created loose cache").unwrap();
    let protection = ProtectedPathsSnapshot::default();
    assert!(read_at(&home, &path, &protection).is_err());
    assert!(write_at(&home, &path, "must not overwrite", &protection).is_err());
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "retain an externally created loose cache"
    );
}
