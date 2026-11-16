//! Credential initialization follows argument validation and retained entry
//! admission. Static and unsupported commands must not create an auth root.
use crate::Command;
use polaris_auth::AuthError;

pub(super) fn prepare(command: Option<&Command>) -> Result<(), AuthError> {
    prepare_with(command, initialize_native)
}

/// Native startup calls after argument checks and entry admission, before
/// protected continuation reads or credentials. Provider setup revalidates it.
pub(super) fn initialize_native() -> Result<(), AuthError> {
    polaris_auth::windows_store::initialize(verify_entry)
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
