//! Production Structured10 with synthetic providers and protected native receipts.
#![cfg(windows)]
use polaris_auth::protection::{WindowsFamilyDirectory, WindowsPrivateRoot};
use polaris_core::{
    conversation_memory::{
        self, EmbeddingModel, StrictEmbedder, StrictFuture, StrictHistory, StrictSummaryProvider,
        StructuredSummaryWork, SummaryRequest, structured,
    },
    conversation_state::{ConversationSnapshot, HistoryMode, content_hash},
    session_store::PersistedSession,
};
use polaris_provider::Message;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
const SESSION: &str = "66666666-6666-4666-8666-666666666666";
const CHILD: &str = "77777777-7777-4777-8777-777777777777";
fn die() -> ! {
    println!("structured durable before exit");
    std::io::stdout().flush().unwrap();
    std::process::exit(37)
}
struct Summary {
    calls: AtomicUsize,
    crash: bool,
    project: String,
}
impl StrictSummaryProvider for Summary {
    fn summarize<'a>(&'a self, request: SummaryRequest) -> StrictFuture<'a, String> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.crash {
                die()
            }
            let input = request.structured_sources.expect("structured envelope");
            let mut value = serde_json::json!({"summary":{"facts":["saved fact"],"decisions":[],"constraints":[],"corrections":[],"open_items":[],"source_turn_ids":[request.source_turn_id]},"processed_source_ids":input.extraction_source_ids,"entity_candidates":[],"fact_deltas":[]});
            if let Some(source) = input
                .sources
                .iter()
                .find(|s| s.content == "Aster is production")
            {
                value["summary"]["facts"] = serde_json::json!(["Aster is production"]);
                value["entity_candidates"] = serde_json::json!([{"source_id":source.source_id,"evidence_span":{"start":0,"length":5},"speech_act":"assert","ordinal":0,"kind":"product","name":"Aster","subject_project":self.project,"evidence_text":"Aster"}]);
                value["fact_deltas"] = serde_json::json!([{"source_id":source.source_id,"evidence_span":{"start":0,"length":5},"speech_act":"assert","ordinal":0,"entity_kind":"product","entity_name":"Aster","fact_kind":"environment","value":"production","unit":"none","condition":"","relation":"assert","evidence_text":"Aster"}]);
            }
            Ok(value.to_string())
        })
    }
}
struct Embedder {
    model: EmbeddingModel,
    passages: AtomicUsize,
    queries: AtomicUsize,
    crash: bool,
}
impl StrictEmbedder for Embedder {
    fn metadata(&self) -> &EmbeddingModel {
        &self.model
    }
    fn embed_passage<'a>(&'a self, _: &'a str) -> StrictFuture<'a, Vec<f32>> {
        Box::pin(async move {
            self.passages.fetch_add(1, Ordering::SeqCst);
            if self.crash {
                die()
            }
            Ok(vec![1.0, 0.0])
        })
    }
    fn embed_query<'a>(&'a self, _: &'a str) -> StrictFuture<'a, Vec<Vec<f32>>> {
        Box::pin(async move {
            self.queries.fetch_add(1, Ordering::SeqCst);
            Ok(vec![vec![1.0, 0.0]])
        })
    }
}
fn backend(project: &str, mode: &str, phase: &str) -> (StrictHistory, Arc<Summary>, Arc<Embedder>) {
    let summary = Arc::new(Summary {
        calls: AtomicUsize::new(0),
        crash: mode == "crash_intent" && phase == "write",
        project: project.into(),
    });
    let embedder = Arc::new(Embedder {
        model: EmbeddingModel {
            model: "fixture".into(),
            revision: "native-v1".into(),
            dimension: 2,
        },
        passages: AtomicUsize::new(0),
        queries: AtomicUsize::new(0),
        crash: mode == "crash_response" && phase == "write",
    });
    (
        StrictHistory::new(summary.clone(), embedder.clone()),
        summary,
        embedder,
    )
}
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(root: &Path, at: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(at).unwrap() {
            let p = entry.unwrap().path();
            let k = p.strip_prefix(root).unwrap().into();
            if p.is_dir() {
                out.insert(k, None);
                walk(root, &p, out);
            } else {
                out.insert(
                    k,
                    Some(if fs::metadata(&p).unwrap().len() == 0 {
                        vec![]
                    } else {
                        fs::read(&p).unwrap()
                    }),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}
fn snapshot(session: &PersistedSession) -> ConversationSnapshot {
    session.store.lock().unwrap().snapshot().unwrap()
}
fn exact(a: &ConversationSnapshot, b: &ConversationSnapshot) {
    assert_eq!(a.state, b.state);
    assert_eq!(a.raw_hash, b.raw_hash);
    assert_eq!(a.raw_offset, b.raw_offset);
}
fn receipt(session: &PersistedSession) -> PathBuf {
    session
        .store
        .directory()
        .join("structured-attempts")
        .join("0")
        .join("1.json")
}
fn response(work: &StructuredSummaryWork) -> structured::ValidatedStructuredResponse {
    let value = serde_json::json!({"summary":{"facts":["saved fact"],"decisions":[],"constraints":[],"corrections":[],"open_items":[],"source_turn_ids":[work.turn]},"processed_source_ids":work.intent.sources.iter().map(|s|&s.source_id).collect::<Vec<_>>(),"entity_candidates":[],"fact_deltas":[]});
    structured::validate_response(&work.source, work.turn, &work.intent, &value.to_string())
        .unwrap()
}
fn scenario(mode: &str, phase: &str, fixture: &Path) {
    let data = fixture.join("data");
    let database = data.join("memory.sqlite3");
    // Storage remains in this case's private fixture. Use the actual repository
    // identity for normal retrieval, and retain the deep fixture identity as
    // a separate test of the unchanged evidence-token bound.
    let project = if mode == "long_scope" {
        fixture.join("project").canonicalize().unwrap()
    } else {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap()
    };
    let project_id = project.to_str().unwrap();
    if mode == "entry" {
        let before = tree(fixture);
        assert!(PersistedSession::open(&data, &database, project_id, SESSION).is_err());
        assert!(
            PersistedSession::create_with_id(
                &data,
                &database,
                project_id,
                SESSION,
                HistoryMode::Structured10,
                None
            )
            .is_err()
        );
        assert_eq!(tree(fixture), before);
        return;
    }
    let home = polaris_tools::account_home::trusted_user_home().unwrap();
    let _host = WindowsPrivateRoot::open_existing(&home.join(".polaris")).unwrap();
    let _entry = polaris_mcp::entry_gate::install_current_entry().unwrap();
    polaris_core::project::state_dir(&project).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (history, summary, embedding) = backend(project_id, mode, phase);
    if phase == "read" {
        let session = PersistedSession::open(&data, &database, project_id, SESSION).unwrap();
        let expected: ConversationSnapshot =
            serde_json::from_slice(&fs::read(fixture.join("expected.json")).unwrap()).unwrap();
        exact(&snapshot(&session), &expected);
        let before = tree(session.store.directory());
        let result =
            runtime.block_on(history.prepare(&session.store, &database, "Aster environment"));
        assert_eq!(summary.calls.load(Ordering::SeqCst), 0);
        if mode == "crash_intent" {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("will not be resent")
            );
            assert_eq!(embedding.passages.load(Ordering::SeqCst), 0);
            assert_eq!(tree(session.store.directory()), before);
        } else {
            let prepared = result.unwrap();
            assert!(
                prepared
                    .structured
                    .as_ref()
                    .unwrap()
                    .text
                    .contains("production")
            );
            assert_eq!(prepared.snapshot.raw_hash, expected.raw_hash);
            assert_eq!(prepared.snapshot.raw_offset, expected.raw_offset);
            assert_eq!(
                prepared.snapshot.state.generation,
                expected.state.generation + u64::from(mode == "crash_response")
            );
            assert_eq!(
                embedding.passages.load(Ordering::SeqCst),
                usize::from(mode == "crash_response")
            );
            let source = snapshot(&session);
            runtime
                .block_on(history.prepare(&session.store, &database, "Aster environment"))
                .unwrap();
            exact(&snapshot(&session), &source);
            assert_eq!(summary.calls.load(Ordering::SeqCst), 0);
        }
        return;
    }
    let session = PersistedSession::create_with_id(
        &data,
        &database,
        project_id,
        SESSION,
        HistoryMode::Structured10,
        None,
    )
    .unwrap();
    for turn in 1..=if mode == "ten" { 10 } else { 11 } {
        session
            .append(
                Message::user(if turn == 1 {
                    "Aster is production".into()
                } else {
                    format!("filler {turn}")
                }),
                true,
                None,
            )
            .unwrap();
        session
            .append(Message::assistant("accepted"), false, None)
            .unwrap();
    }
    let source = snapshot(&session);
    if phase == "write" {
        fs::write(
            fixture.join("expected.json"),
            serde_json::to_vec(&source).unwrap(),
        )
        .unwrap();
    }
    if mode == "long_scope" {
        let recovered = runtime
            .block_on(history.recover_pending(&session.store, &database))
            .unwrap();
        assert_eq!(
            recovered
                .snapshot
                .state
                .visible_structured_publication_ids
                .len(),
            1
        );
        let durable = snapshot(&session);
        let error = runtime
            .block_on(history.prepare(&session.store, &database, "Aster environment"))
            .unwrap_err();
        assert!(format!("{error:?}").contains("EvidenceBudgetExceeded"));
        assert_eq!(summary.calls.load(Ordering::SeqCst), 1);
        exact(&snapshot(&session), &durable);
        return;
    }
    if matches!(
        mode,
        "loose" | "inherited" | "tamper" | "quota" | "stale" | "foreign"
    ) {
        if mode == "loose" {
            fs::create_dir(session.store.directory().join("structured-attempts")).unwrap();
            let before = tree(session.store.directory());
            assert!(
                runtime
                    .block_on(history.prepare(&session.store, &database, "Aster"))
                    .is_err()
            );
            assert_eq!(summary.calls.load(Ordering::SeqCst), 0);
            assert_eq!(tree(session.store.directory()), before);
            assert!(
                WindowsFamilyDirectory::open_existing(
                    &session.store.directory().join("structured-attempts")
                )
                .is_err()
            );
            return;
        }
        let work =
            conversation_memory::begin_structured_summary(&session.store, &database, &source, 1)
                .unwrap();
        assert!(work.newly_started);
        if mode == "stale" {
            let validated = response(&work);
            {
                let mut lock = session.store.lock().unwrap();
                lock.publish(&source, source.state.clone()).unwrap();
            }
            let before = tree(session.store.directory());
            assert!(
                conversation_memory::save_structured_summary_response(
                    &session.store,
                    &database,
                    &source,
                    1,
                    &validated
                )
                .is_err()
            );
            assert_eq!(tree(session.store.directory()), before);
            return;
        }
        let path = receipt(&session);
        if mode == "inherited" {
            let bytes = fs::read(&path).unwrap();
            fs::rename(&path, fixture.join("retained-receipt.json")).unwrap();
            fs::write(&path, bytes).unwrap();
            let parent = WindowsFamilyDirectory::open_existing(path.parent().unwrap()).unwrap();
            assert!(parent.open_file("1.json".as_ref(), false, false).is_err());
        }
        if mode == "foreign" {
            let other = PersistedSession::create_with_id(
                &data,
                &database,
                project_id,
                CHILD,
                HistoryMode::Structured10,
                None,
            )
            .unwrap();
            for n in 1..=11 {
                other
                    .append(Message::user(format!("foreign {n}")), true, None)
                    .unwrap();
                other
                    .append(Message::assistant("foreign answer"), false, None)
                    .unwrap();
            }
            let foreign = snapshot(&other);
            conversation_memory::begin_structured_summary(&other.store, &database, &foreign, 1)
                .unwrap();
            let bytes = fs::read(receipt(&other)).unwrap();
            let parent = WindowsFamilyDirectory::open_existing(path.parent().unwrap()).unwrap();
            let mut file = parent.open_file("1.json".as_ref(), true, false).unwrap();
            file.set_len(0).unwrap();
            file.write_all(&bytes).unwrap();
            file.sync_all().unwrap();
        }
        if matches!(mode, "tamper" | "quota") {
            let parent = WindowsFamilyDirectory::open_existing(path.parent().unwrap()).unwrap();
            let mut file = parent.open_file("1.json".as_ref(), true, false).unwrap();
            if mode == "quota" {
                file.set_len(1024 * 1024 + 1).unwrap();
            } else {
                file.write_all(b"{}").unwrap();
            }
            file.sync_all().unwrap();
        }
        let before = tree(session.store.directory());
        let error = runtime
            .block_on(history.prepare(&session.store, &database, "Aster"))
            .unwrap_err();
        assert!(!error.to_string().is_empty());
        assert_eq!(summary.calls.load(Ordering::SeqCst), 0);
        assert_eq!(embedding.passages.load(Ordering::SeqCst), 0);
        assert_eq!(tree(session.store.directory()), before);
        exact(&snapshot(&session), &source);
        return;
    }
    let prepared = runtime
        .block_on(history.prepare(&session.store, &database, "Aster environment"))
        .unwrap();
    if mode == "ten" {
        assert_eq!(summary.calls.load(Ordering::SeqCst), 0);
        assert_eq!(embedding.passages.load(Ordering::SeqCst), 0);
        exact(&prepared.snapshot, &source);
        assert!(
            !session
                .store
                .directory()
                .join("structured-attempts")
                .exists()
        );
        return;
    }
    assert_eq!(summary.calls.load(Ordering::SeqCst), 1);
    assert_eq!(embedding.passages.load(Ordering::SeqCst), 1);
    assert!(
        prepared
            .structured
            .as_ref()
            .unwrap()
            .text
            .contains("production")
    );
    assert_eq!(
        prepared
            .snapshot
            .state
            .visible_structured_publication_ids
            .len(),
        1
    );
    assert!(prepared.snapshot.state.structured_coverage.is_some());
    assert_eq!(prepared.snapshot.raw_hash, source.raw_hash);
    assert_eq!(prepared.snapshot.raw_offset, source.raw_offset);
    assert_eq!(
        prepared.snapshot.state.generation,
        source.state.generation + 1
    );
    let receipt_dir =
        WindowsFamilyDirectory::open_existing(receipt(&session).parent().unwrap()).unwrap();
    receipt_dir
        .open_file("1.json".as_ref(), false, false)
        .unwrap();
    if mode == "crash_published" {
        fs::write(
            fixture.join("expected.json"),
            serde_json::to_vec(&prepared.snapshot).unwrap(),
        )
        .unwrap();
        die();
    }
    session.accept_publication(&prepared.snapshot).unwrap();
    if mode == "fork" {
        let child = session
            .fork_with_id(CHILD, &content_hash(b"structured native fork"))
            .unwrap();
        child
            .append(Message::user("Aster environment"), true, None)
            .unwrap();
        let (child_history, child_summary, child_embedding) = backend(project_id, "fork", "once");
        let fork = runtime
            .block_on(child_history.prepare(&child.store, &database, "Aster environment"))
            .unwrap();
        assert!(
            fork.structured
                .as_ref()
                .unwrap()
                .text
                .contains("production")
        );
        assert_eq!(child_summary.calls.load(Ordering::SeqCst), 1);
        assert_eq!(child_embedding.passages.load(Ordering::SeqCst), 1);
        assert!(!fork.snapshot.state.ancestors.is_empty());
        assert_eq!(
            fork.snapshot.state.ancestors[0].visible_structured_publication_ids,
            prepared.snapshot.state.visible_structured_publication_ids
        );
        let parent =
            WindowsFamilyDirectory::open_existing(receipt(&session).parent().unwrap()).unwrap();
        let mut file = parent.open_file("1.json".as_ref(), true, false).unwrap();
        file.write_all(b"{}").unwrap();
        file.sync_all().unwrap();
        drop(file);
        let durable = snapshot(&child);
        assert!(
            runtime
                .block_on(child_history.prepare(&child.store, &database, "Aster environment"))
                .is_err()
        );
        exact(&snapshot(&child), &durable);
        assert_eq!(child_summary.calls.load(Ordering::SeqCst), 1);
        return;
    }
    if mode == "clear" {
        let bytes = fs::read(receipt(&session)).unwrap();
        session.clear().unwrap();
        let cleared = snapshot(&session);
        assert_eq!(cleared.state.epoch, 1);
        assert!(cleared.state.visible_structured_publication_ids.is_empty());
        assert!(cleared.state.structured_coverage.is_none());
        assert_eq!(fs::read(receipt(&session)).unwrap(), bytes);
        let prepared = runtime
            .block_on(history.prepare(&session.store, &database, "Aster environment"))
            .unwrap();
        assert!(
            !prepared
                .structured
                .as_ref()
                .unwrap()
                .text
                .contains("production")
        );
        assert_eq!(summary.calls.load(Ordering::SeqCst), 1);
        return;
    }
    let before = tree(session.store.directory());
    let repeated = runtime
        .block_on(history.prepare(&session.store, &database, "Aster environment"))
        .unwrap();
    exact(&repeated.snapshot, &prepared.snapshot);
    assert_eq!(summary.calls.load(Ordering::SeqCst), 1);
    assert_eq!(embedding.passages.load(Ordering::SeqCst), 1);
    assert_eq!(tree(session.store.directory()), before);
    let reopened = PersistedSession::open(&data, &database, project_id, SESSION).unwrap();
    exact(&snapshot(&reopened), &prepared.snapshot);
    let uri = prepared
        .structured
        .as_ref()
        .unwrap()
        .source_uris
        .first()
        .expect("verified source URI");
    assert!(
        conversation_memory::read_source(&reopened.store, &database, uri)
            .unwrap()
            .contains("Aster")
    );
}
fn run(name: &str, mode: &str) {
    let base = PathBuf::from(
        std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT").expect("explicit fixture root"),
    );
    if std::env::var_os("POLARIS_STRUCTURED_CHILD").is_some() {
        let fixture = PathBuf::from(std::env::var_os("POLARIS_STRUCTURED_FIXTURE").unwrap());
        assert!(
            fixture
                .canonicalize()
                .unwrap()
                .starts_with(base.canonicalize().unwrap())
        );
        scenario(
            mode,
            &std::env::var("POLARIS_STRUCTURED_PHASE").unwrap(),
            &fixture,
        );
        return;
    }
    let fixture = tempfile::Builder::new()
        .prefix("production-structured-")
        .tempdir_in(base)
        .unwrap()
        .keep();
    fs::create_dir_all(fixture.join("project/.git")).unwrap();
    let phases = if mode.starts_with("crash_") {
        vec!["write", "read"]
    } else {
        vec!["once"]
    };
    for phase in phases {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1", "--nocapture"])
            .env("POLARIS_STRUCTURED_CHILD", mode)
            .env("POLARIS_STRUCTURED_FIXTURE", &fixture)
            .env("POLARIS_STRUCTURED_PHASE", phase)
            .env("POLARIS_DATA_DIR", fixture.join("data"))
            .env("HOME", fixture.join("forged-home"))
            .env("USERPROFILE", fixture.join("forged-profile"))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if phase == "write" {
            assert_eq!(
                out.status.code(),
                Some(37),
                "{mode}/{phase}: {stdout}{stderr}"
            );
            assert!(stdout.contains("structured durable before exit"));
        } else {
            assert!(
                out.status.success()
                    && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
                "{mode}/{phase}: {stdout}{stderr}"
            );
        }
    }
}
macro_rules! case {
    ($name:ident,$mode:literal) => {
        #[test]
        fn $name() {
            run(stringify!($name), $mode)
        }
    };
}
case!(windows_structured_first_ten_turns_create_no_receipts, "ten");
case!(
    windows_structured_publication_retrieval_and_receipt_roundtrip,
    "roundtrip"
);
case!(
    windows_structured_crash_intent_never_resends,
    "crash_intent"
);
case!(
    windows_structured_crash_saved_response_resumes_without_provider,
    "crash_response"
);
case!(
    windows_structured_crash_published_does_not_republish,
    "crash_published"
);
case!(windows_structured_loose_root_is_not_repaired, "loose");
case!(
    windows_structured_inherited_receipt_is_not_repaired,
    "inherited"
);
case!(windows_structured_corrupt_receipt_is_retained, "tamper");
case!(windows_structured_actual_receipt_byte_bound, "quota");
case!(windows_structured_stale_response_is_readonly, "stale");
case!(windows_structured_foreign_receipt_is_readonly, "foreign");
case!(
    windows_structured_fork_reads_verified_ancestor_receipts,
    "fork"
);
case!(
    windows_structured_clear_revokes_grants_but_keeps_receipts,
    "clear"
);
case!(windows_structured_requires_real_entry, "entry");
case!(
    windows_structured_long_scope_retains_evidence_budget_refusal,
    "long_scope"
);
