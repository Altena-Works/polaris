//! Credential initialization follows argument validation and retained entry
//! admission. Static and unsupported commands must not create an auth root.
use crate::{Args, Command, WebSearchArg};
use polaris_auth::AuthError;

pub(super) fn prepare(command: Option<&Command>) -> Result<(), AuthError> {
    prepare_with(command, initialize_native)
}

/// Native startup calls after argument checks and entry admission, before
/// protected continuation reads or credentials. Provider setup revalidates it.
pub(super) fn initialize_native() -> Result<(), AuthError> {
    polaris_auth::windows_store::initialize(verify_entry)
}

pub(super) fn reject_legacy_helper(args: &Args) -> Result<(), String> {
    if args.confined_read || args.confined_apply {
        return Err(
            "Legacy confined helper flags are not available on Windows. Nothing was started."
                .into(),
        );
    }
    Ok(())
}

pub(super) fn prepare_turn(args: &Args) -> Result<(), String> {
    prepare_turn_with(args, || {
        verify_entry().map_err(|error| error.to_string())?;
        // No auth root, provider/onboarding or helper cache may be created
        // before the actual token and containing-job contract is accepted.
        polaris_sandbox::windows::host_preflight().map_err(|error| error.to_string())?;
        initialize_native().map_err(|error| error.to_string())
    })
}

fn prepare_turn_with(
    args: &Args,
    initialize: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    reject_legacy_helper(args)?;
    if args.command.is_some() {
        return Err("A subcommand cannot enter the ordinary Windows turn".into());
    }
    if args.web_search != WebSearchArg::Disabled {
        return Err("Web search capability is unverified".into());
    }
    args.validate_tool_memory()?;
    for id in [args.resume.as_deref(), args.fork.as_deref()]
        .into_iter()
        .flatten()
    {
        if !crate::valid_legacy_session_id(id) {
            return Err("Invalid saved session ID".into());
        }
    }
    initialize()
}

pub(super) fn has_legacy_credentials() -> Result<bool, AuthError> {
    let path = polaris_auth::store::default_path()?;
    Ok(polaris_auth::store::credential_identity(&path)?.is_some())
}

fn verify_entry() -> Result<(), AuthError> {
    polaris_mcp::entry_gate::verify_current_entry().map_err(|_| AuthError::Protection)
}

fn prepare_with(
    command: Option<&Command>,
    initialize: impl FnOnce() -> Result<(), AuthError>,
) -> Result<(), AuthError> {
    if matches!(
        command,
        Some(Command::Login | Command::Logout | Command::Account(_))
    ) {
        initialize()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Args;
    use clap::Parser;

    #[test]
    fn windows_auth_turn_rejects_arguments_before_storage_initialization() {
        for tail in [
            vec!["--confined-read"],
            vec!["--confined-apply"],
            vec!["--confined-read", "account", "list"],
            vec!["--web-search", "live"],
            vec!["login"],
            vec!["--resume", "../fixture"],
            vec!["--fork", "C:\\fixture"],
        ] {
            let args = Args::try_parse_from(std::iter::once("polaris").chain(tail)).unwrap();
            assert!(
                prepare_turn_with(&args, || panic!(
                    "invalid arguments cannot create auth storage"
                ))
                .is_err()
            );
        }
        let args = Args::try_parse_from(["polaris", "-p", "fixture"]).unwrap();
        let mut calls = 0;
        prepare_turn_with(&args, || {
            calls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 1);
        assert!(prepare_turn_with(&args, || Err(AuthError::Protection.to_string())).is_err());
    }

    #[test]
    fn windows_auth_turn_invalid_session_ids_do_not_reach_protected_reads() {
        for id in [
            "",
            ".",
            "..",
            "../fixture",
            "..\\fixture",
            "C:\\fixture",
            "a:b",
            "日本語",
        ] {
            assert_eq!(
                crate::validate_windows_continuation(std::path::Path::new(r"D:\fixture"), id)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
    }

    #[tokio::test]
    async fn windows_auth_native_turn_without_entry_starts_nothing() {
        const CHILD: &str = "POLARIS_TEST_NATIVE_TURN_WITHOUT_ENTRY";
        if std::env::var_os(CHILD).is_none() {
            use std::os::windows::process::CommandExt;
            let fixture = tempfile::tempdir_in(
                std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir),
            )
            .unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "windows_auth::tests::windows_auth_native_turn_without_entry_starts_nothing",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("POLARIS_DATA_DIR", fixture.path().join("not-created"))
                .env("POLARIS_PROVIDER", "openai")
                .env("POLARIS_API_KEY", "synthetic-unusable-fixture-key")
                .env("POLARIS_BASE_URL", "http://127.0.0.1:9")
                .creation_flags(0x08000000)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), 0);
            return;
        }
        let args = Args::try_parse_from(["polaris", "-p", "fixture"]).unwrap();
        assert_eq!(
            prepare_turn(&args).unwrap_err(),
            AuthError::Protection.to_string()
        );
        assert_eq!(
            crate::run_native_turn(args, None).await,
            std::process::ExitCode::FAILURE
        );
        let cwd = std::env::current_dir().unwrap();
        let state =
            std::path::PathBuf::from(std::env::var_os("POLARIS_DATA_DIR").unwrap()).join("state");
        assert!(crate::windows_session::begin_activity(&cwd, &state).is_err());
        assert!(!std::path::PathBuf::from(std::env::var_os("POLARIS_DATA_DIR").unwrap()).exists());
    }

    #[test]
    fn windows_auth_only_credential_commands_initialize() {
        for tail in [
            vec!["login"],
            vec!["logout"],
            vec!["account", "list"],
            vec!["account", "login", "--label", "fixture"],
            vec!["account", "reauth", "fixture"],
            vec!["account", "logout", "fixture"],
            vec!["account", "label", "fixture", "name"],
        ] {
            let args = Args::try_parse_from(std::iter::once("polaris").chain(tail)).unwrap();
            let mut calls = 0;
            prepare_with(args.command.as_ref(), || {
                calls += 1;
                Ok(())
            })
            .unwrap();
            assert_eq!(calls, 1);
        }
        for tail in [
            vec![],
            vec!["--prompt", "fixture"],
            vec!["exec", "fixture"],
            vec!["sandbox", "cmd.exe"],
            vec!["common-tests", "-"],
            vec!["doctor"],
            vec!["static-component-manifest"],
            vec!["completion", "powershell"],
            vec!["decided", "list"],
            vec!["windows-grants", "list"],
        ] {
            let args = Args::try_parse_from(std::iter::once("polaris").chain(tail)).unwrap();
            prepare_with(args.command.as_ref(), || {
                panic!("This command must not initialize authentication storage")
            })
            .unwrap();
        }
    }

    #[test]
    fn windows_auth_initialization_failure_is_returned_without_retry() {
        let args = Args::try_parse_from(["polaris", "login"]).unwrap();
        let mut calls = 0;
        assert!(matches!(
            prepare_with(args.command.as_ref(), || {
                calls += 1;
                Err(AuthError::Protection)
            }),
            Err(AuthError::Protection)
        ));
        assert_eq!(calls, 1);
    }

    #[test]
    fn windows_auth_production_initializer_requires_retained_entry() {
        let args = Args::try_parse_from(["polaris", "login"]).unwrap();
        // No entry owner is installed in this test process. This must fail
        // before resolving the real OS home or creating a private auth root.
        assert!(matches!(
            prepare(args.command.as_ref()),
            Err(AuthError::Protection)
        ));
    }
}
