//! Mechanical native reads use a private fixture snapshot, never production auth.
use super::*;
use std::{fs, io::Write};

fn fixture() -> tempfile::TempDir {
    let root = std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT")
        .expect("Dedicated fixture root required");
    tempfile::tempdir_in(root).unwrap()
}
fn rules(path: &Path, body: &str) {
    fs::write(
        path,
        format!("## Always on\n{body}\n## Other\nnot included"),
    )
    .unwrap();
}

#[test]
fn windows_agents_refresh_create_replace_delete_preserves_scope_and_bounds() {
    let fixture = fixture();
    let root = fixture.path();
    let global = root.join("global").join("AGENTS.md");
    let refresh = AgentsRefresh::new(Some(&global), root).unwrap();
    let p = ProtectedPathsSnapshot::default();
    assert_eq!(
        refresh.read_with(&p, true, true, || {}).unwrap(),
        (String::new(), String::new())
    );
    fs::create_dir(root.join("global")).unwrap();
    rules(&global, "Global 日本語 rule.");
    rules(&root.join("AGENTS.md"), "Project rule.");
    assert_eq!(
        refresh.read_with(&p, true, true, || {}).unwrap(),
        ("Global 日本語 rule.".into(), "Project rule.".into())
    );
    rules(&root.join("replacement"), "Changed rule.");
    fs::rename(root.join("replacement"), root.join("AGENTS.md")).unwrap();
    assert_eq!(
        refresh.read_with(&p, false, true, || {}).unwrap().1,
        "Changed rule."
    );
    fs::remove_file(root.join("AGENTS.md")).unwrap();
    assert_eq!(refresh.read_with(&p, false, true, || {}).unwrap().1, "");
    rules(&global, "Changed global.");
    assert_eq!(
        refresh.read_with(&p, true, false, || {}).unwrap().0,
        "Changed global."
    );
}

#[test]
fn windows_agents_refresh_missing_source_appearing_during_read_is_stale() {
    let fixture = fixture();
    let path = fixture.path().join("AGENTS.md");
    let refresh = AgentsRefresh::new(None, fixture.path()).unwrap();
    let result = refresh.read_with(&ProtectedPathsSnapshot::default(), false, true, || {
        rules(&path, "New after observation.")
    });
    assert!(result.is_err());
    assert_eq!(
        refresh
            .read_with(&ProtectedPathsSnapshot::default(), false, true, || {})
            .unwrap()
            .1,
        "New after observation."
    );
}

#[test]
fn windows_agents_refresh_invalid_utf8_and_oversize_are_refused() {
    let fixture = fixture();
    let path = fixture.path().join("AGENTS.md");
    let refresh = AgentsRefresh::new(None, fixture.path()).unwrap();
    let p = ProtectedPathsSnapshot::default();
    fs::write(&path, [0xff, 0xfe]).unwrap();
    assert!(refresh.read_with(&p, false, true, || {}).is_err());
    let mut file = fs::File::create(&path).unwrap();
    file.write_all(b"## Always on\n").unwrap();
    file.set_len(256 * 1024 + 1).unwrap();
    drop(file);
    assert!(refresh.read_with(&p, false, true, || {}).is_err());
}

#[test]
#[ignore = "requires normal non-AppContainer token; keep for native E2 acceptance"]
fn windows_agents_refresh_hardlinked_source_is_refused() {
    let fixture = fixture();
    let path = fixture.path().join("AGENTS.md");
    let refresh = AgentsRefresh::new(None, fixture.path()).unwrap();
    let p = ProtectedPathsSnapshot::default();
    rules(&path, "Must not be read through a linked source.");
    fs::hard_link(&path, fixture.path().join("alias")).unwrap();
    assert!(refresh.read_with(&p, false, true, || {}).is_err());
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains("Must not be read")
    );
}

#[test]
fn windows_agents_refresh_forbidden_scope_is_rejected_without_reading_it() {
    let fixture = fixture();
    let root = fixture.path().join(".ssh");
    assert!(AgentsRefresh::new(None, &root).is_err());
    assert!(!root.exists());
    assert!(AgentsRefresh::new(Some(&fixture.path().join("other.md")), fixture.path()).is_err());
}

#[test]
fn windows_agents_refresh_retained_ancestors_block_replacement() {
    let fixture = fixture();
    let root = fixture.path().join("project");
    fs::create_dir(&root).unwrap();
    let refresh = AgentsRefresh::new(None, &root).unwrap();
    let target = fixture.path().join("moved");
    // Both resolved parents must stay in this dedicated fixture before a move.
    let resolved_fixture = fixture.path().canonicalize().unwrap();
    assert_eq!(
        root.parent().unwrap().canonicalize().unwrap(),
        resolved_fixture
    );
    assert_eq!(
        target.parent().unwrap().canonicalize().unwrap(),
        resolved_fixture
    );
    assert!(fs::rename(&root, &target).is_err());
    rules(&root.join("AGENTS.md"), "Original scope.");
    assert_eq!(
        refresh
            .read_with(&ProtectedPathsSnapshot::default(), false, true, || {})
            .unwrap()
            .1,
        "Original scope."
    );
}

#[test]
fn windows_agents_refresh_global_only_does_not_open_hostile_project_file() {
    let fixture = fixture();
    fs::create_dir(fixture.path().join("global")).unwrap();
    let global = fixture.path().join("global").join("AGENTS.md");
    rules(&global, "Owner rule.");
    fs::write(fixture.path().join("AGENTS.md"), [0xff]).unwrap();
    let refresh = AgentsRefresh::new(Some(&global), fixture.path()).unwrap();
    let p = ProtectedPathsSnapshot::default();
    assert_eq!(
        refresh.read_with(&p, true, false, || {}).unwrap().0,
        "Owner rule."
    );
    assert!(refresh.read_with(&p, true, true, || {}).is_err());
}

#[test]
fn windows_agents_refresh_production_requires_initialized_auth_owner() {
    // This test executable has no initialized production auth owner. Native
    // mechanical reads above do not install or spoof one.
    let fixture = fixture();
    rules(
        &fixture.path().join("AGENTS.md"),
        "Must not reach a request.",
    );
    let refresh = AgentsRefresh::new(None, fixture.path()).unwrap();
    assert!(refresh.read_global().is_err());
    assert!(refresh.read_project().is_err());
    assert!(refresh.read_sources().is_err());
    assert!(refresh.reach().is_err());
    let prompt = crate::prompt::assemble_always_on("", "", &[]).with_agents_refresh(refresh);
    assert!(prompt.is_err());
}
