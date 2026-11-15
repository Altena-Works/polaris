//! Windows login browser dispatch: trusted URLs only, sanitized failures and COM balance.
use super::*;
use crate::{accounts::owner::AccountOwner, login, store, token};
use std::{
    collections::HashMap, fs, os::windows::process::CommandExt, path::Path, process::Command,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

static ADMITTED: AtomicBool = AtomicBool::new(true);
fn verify_entry() -> Result<(), AuthError> {
    if ADMITTED.load(Ordering::SeqCst) {
        Ok(())
    } else {
        Err(AuthError::Protection)
    }
}

#[test]
fn windows_m2_browser_dispatch_preserves_url_and_sanitizes_failure() {
    let url = login::authorize_url("synthetic-challenge", "synthetic-private-state");
    let check = |info: &mut SHELLEXECUTEINFOW| {
        assert_eq!(
            info.cbSize as usize,
            std::mem::size_of::<SHELLEXECUTEINFOW>()
        );
        assert_eq!(
            info.fMask,
            SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS
        );
        assert_eq!(info.nShow, SW_SHOWNORMAL);
        assert!(info.lpParameters.is_null());
        assert!(info.lpDirectory.is_null());
        assert!(info.hwnd.is_null());
        assert!(info.hProcess.is_null());
        let wide = validated_url(&url).unwrap();
        assert_eq!(
            unsafe { std::slice::from_raw_parts(info.lpFile, wide.len()) },
            wide
        );
        assert_eq!(
            unsafe { std::slice::from_raw_parts(info.lpVerb, 5) },
            [111, 112, 101, 110, 0]
        );
    };
    dispatch(&url, |info| {
        check(info);
        true
    })
    .unwrap();
    let error = dispatch(&url, |info| {
        check(info);
        false
    })
    .unwrap_err()
    .to_string();
    assert!(error.contains("browser_launcher_failed"));
    assert!(!error.contains("synthetic-private-state"));
    assert!(!error.contains("auth.openai.com"));
}

#[test]
fn windows_m2_browser_rejects_untrusted_url_before_dispatch() {
    for url in [
        "https://auth.openai.com.evil.example/oauth/authorize?x=y",
        "https://evil.example/auth.openai.com/oauth/authorize?x=y",
        "https://auth.openai.com@evil.example/oauth/authorize?x=y",
        "https://user@auth.openai.com/oauth/authorize?x=y",
        "http://auth.openai.com/oauth/authorize?x=y",
        "https://auth.openai.com:444/oauth/authorize?x=y",
        "https://auth.openai.com/oauth/authorize/extra?x=y",
        "https://auth.openai.com/oauth/authorize?x=y#fragment",
        "https://auth.openai.com/oauth/authorize",
        "https://auth.openai.com/oauth/authorize?x=\0y",
        "https://auth.openai.com/oauth/authorize?x=\ny",
        "file:///C:/Windows/System32/cmd.exe",
    ] {
        assert!(dispatch(url, |_| panic!("untrusted URL reached shell")).is_err());
    }
    let long = format!(
        "https://auth.openai.com/oauth/authorize?state={}",
        "x".repeat(16_384)
    );
    assert!(dispatch(&long, |_| panic!("oversize URL reached shell")).is_err());
}

#[test]
fn windows_m2_browser_com_apartment_balances_repeated_initialization() {
    std::thread::spawn(|| {
        let first = Apartment::initialize().unwrap();
        let second = Apartment::initialize().unwrap();
        drop(second);
        drop(first);
        Apartment::initialize().unwrap();
    })
    .join()
    .unwrap();
}

async fn callback(url: String, state: String) -> Result<String, AuthError> {
    let url = url::Url::parse(&url).unwrap();
    let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(query.get("state"), Some(&state));
    assert_eq!(query.get("redirect_uri").unwrap(), crate::REDIRECT_URI);
    assert_eq!(query.get("code_challenge_method").unwrap(), "S256");
    assert!(!query.get("code_challenge").unwrap().is_empty());
    Ok("synthetic-code".into())
}

async fn server(status: u16, delay: u64) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(status).set_body_json(serde_json::json!({
            "access_token": "synthetic-access", "refresh_token": "synthetic-refresh",
            "id_token": token::id_token_with_account("synthetic-account"), "expires_in": 3600,
        })).set_delay(std::time::Duration::from_millis(delay)))
        .mount(&server).await;
    server
}

async fn scenario(mode: &str, phase: &str, home: &Path) {
    let path = store::default_path().unwrap();
    assert_eq!(path, home.join(".polaris/auth.json"));
    match mode {
        "cancel" | "revoked" | "wrong_path" | "unsafe_leaf" => {
            let server = server(200, 0).await;
            if mode == "unsafe_leaf" {
                fs::create_dir(&path).unwrap();
            }
            let destination = if mode == "wrong_path" {
                home.join("wrong-auth.json")
            } else {
                path.clone()
            };
            let result =
                login::run_with_callback(&server.uri(), &destination, |url, state| async move {
                    assert!(
                        !matches!(mode, "wrong_path" | "unsafe_leaf"),
                        "unsafe destination reached callback"
                    );
                    callback(url, state).await?;
                    if mode == "revoked" {
                        ADMITTED.store(false, Ordering::SeqCst);
                        Ok("synthetic-code".into())
                    } else {
                        Err(AuthError::Denied("cancelled".into()))
                    }
                })
                .await;
            assert!(
                matches!(result, Err(AuthError::Protection))
                    || mode == "cancel" && matches!(result, Err(AuthError::Denied(_)))
            );
            ADMITTED.store(true, Ordering::SeqCst);
            assert!(server.received_requests().await.unwrap().is_empty());
            if mode == "unsafe_leaf" {
                assert!(path.is_dir());
                assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
            } else {
                assert!(store::load_from(&path).unwrap().is_none());
                assert!(!destination.exists());
            }
        }
        "restart" => {
            if phase == "write" {
                let server = server(200, 0).await;
                let credentials = login::run_with_callback(&server.uri(), &path, callback)
                    .await
                    .unwrap();
                assert_eq!(credentials.account_id, "synthetic-account");
                let requests = server.received_requests().await.unwrap();
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].url.path(), "/oauth/token");
                let form: HashMap<_, _> = url::form_urlencoded::parse(&requests[0].body)
                    .into_owned()
                    .collect();
                assert_eq!(form.get("code").unwrap(), "synthetic-code");
                assert_eq!(form.get("grant_type").unwrap(), "authorization_code");
                assert!(!form.get("code_verifier").unwrap().is_empty());
                assert_eq!(store::load_from(&path).unwrap(), Some(credentials));
            } else {
                let credentials = store::load_from(&path).unwrap().unwrap();
                assert_eq!(credentials.account_id, "synthetic-account");
                assert_eq!(credentials.access_token, "synthetic-access");
            }
        }
        "failure" => {
            let server = server(503, 0).await;
            let credentials = crate::Credentials {
                access_token: "synthetic-old".into(),
                refresh_token: "synthetic-old-refresh".into(),
                account_id: "synthetic-account".into(),
                expires_at: None,
            };
            store::save_to(&path, &credentials).unwrap();
            let before = fs::read(&path).unwrap();
            assert!(
                login::run_with_callback(&server.uri(), &path, callback)
                    .await
                    .is_err()
            );
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
            assert_eq!(fs::read(&path).unwrap(), before);
        }
        "accounts" => {
            let server = server(200, 0).await;
            let owner = AccountOwner::open(&server.uri()).unwrap();
            let registered = owner
                .register(
                    Some("synthetic label".into()),
                    callback,
                    std::future::pending(),
                )
                .await
                .unwrap();
            let refreshed = owner
                .refresh_after_unauthorized(
                    &registered.registration_id,
                    registered.generation,
                    registered.token_revision,
                )
                .await
                .unwrap();
            assert!(refreshed.token_revision > registered.token_revision);
            let reauthenticated = owner
                .reauthenticate(
                    &registered.registration_id,
                    registered.generation,
                    callback,
                    std::future::pending(),
                )
                .await
                .unwrap();
            assert!(reauthenticated.generation > registered.generation);
            assert_eq!(server.received_requests().await.unwrap().len(), 3);
            owner
                .logout(&reauthenticated.registration_id, reauthenticated.generation)
                .unwrap();
            assert!(
                owner
                    .token(&reauthenticated.registration_id, reauthenticated.generation)
                    .await
                    .is_err()
            );
        }
        "account_cancel" | "account_after_post_cancel" => {
            let server = server(200, 150).await;
            let owner = AccountOwner::open(&server.uri()).unwrap();
            let cancel = async {
                if mode == "account_after_post_cancel" {
                    tokio::time::timeout(std::time::Duration::from_secs(3), async {
                        while server.received_requests().await.unwrap().is_empty() {
                            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .unwrap();
                }
            };
            let result = owner
                .register(
                    None,
                    |url, state| async move {
                        if mode == "account_cancel" {
                            std::future::pending::<()>().await;
                        }
                        callback(url, state).await
                    },
                    cancel,
                )
                .await;
            assert!(matches!(result, Err(AuthError::Denied(reason)) if reason == "cancelled"));
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            let snapshot = owner.snapshot().unwrap();
            assert_eq!(snapshot.accounts.len(), 1);
            assert_eq!(
                snapshot.accounts[0].state,
                crate::accounts::store::AccountState::Disconnected
            );
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                usize::from(mode == "account_after_post_cancel")
            );
            drop(owner);
            let reopened = AccountOwner::open(&server.uri()).unwrap();
            assert_eq!(
                reopened.snapshot().unwrap().accounts[0].state,
                crate::accounts::store::AccountState::Disconnected
            );
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                usize::from(mode == "account_after_post_cancel")
            );
        }
        _ => panic!("unknown fixture scenario"),
    }
}

async fn run_case(name: &str, mode: &str) {
    const CHILD: &str = "POLARIS_M2_LOGIN_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let home = std::path::PathBuf::from(std::env::var_os("POLARIS_M2_LOGIN_HOME").unwrap());
        let allowed =
            std::path::PathBuf::from(std::env::var_os("POLARIS_WINDOWS_TEST_ROOT").unwrap())
                .canonicalize()
                .unwrap();
        assert!(home.canonicalize().unwrap().starts_with(allowed));
        crate::windows_store::install_test_home_with_verifier(&home, verify_entry).unwrap();
        scenario(
            mode,
            &std::env::var("POLARIS_M2_LOGIN_PHASE").unwrap(),
            &home,
        )
        .await;
        return;
    }
    let fixture = tempfile::Builder::new()
        .prefix("m2-login-")
        .tempdir_in(
            std::env::var_os("POLARIS_WINDOWS_TEST_ROOT").expect("explicit native test root"),
        )
        .unwrap();
    let home = fixture.path().join("個人 home");
    fs::create_dir(&home).unwrap();
    let phases = if mode == "restart" {
        vec!["write", "read"]
    } else {
        vec!["once"]
    };
    for phase in phases {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("login::windows::tests::{name}"),
                "--test-threads=1",
            ])
            .env(CHILD, mode)
            .env("POLARIS_M2_LOGIN_HOME", &home)
            .env("POLARIS_M2_LOGIN_PHASE", phase)
            .env("HOME", fixture.path().join("forged-home"))
            .env("USERPROFILE", fixture.path().join("forged-profile"))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success()
                && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
            "{mode}/{phase}: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

macro_rules! native_case {
    ($name:ident, $mode:literal) => {
        #[tokio::test]
        async fn $name() {
            run_case(stringify!($name), $mode).await;
        }
    };
}
native_case!(windows_m2_login_cancel_never_posts_or_saves, "cancel");
native_case!(
    windows_m2_login_readmits_after_callback_before_post,
    "revoked"
);
native_case!(
    windows_m2_login_fixed_destination_before_callback,
    "wrong_path"
);
native_case!(windows_m2_login_unsafe_leaf_before_callback, "unsafe_leaf");
native_case!(
    windows_m2_login_synthetic_exchange_persists_across_restart,
    "restart"
);
native_case!(windows_m2_login_failed_exchange_preserves_bytes, "failure");
native_case!(
    windows_m2_login_accounts_register_refresh_reauthenticate_logout,
    "accounts"
);
native_case!(
    windows_m2_login_account_cancel_before_post,
    "account_cancel"
);
native_case!(
    windows_m2_login_account_cancel_after_post_discards_without_resend,
    "account_after_post_cancel"
);
