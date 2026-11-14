//! Dedicated read/apply process; no host CLI, provider, account or TUI dispatch.
use std::process::ExitCode;

#[cfg(windows)]
fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let full = match (args.next(), args.next()) {
        (Some(value), None) if value == "--serve" => false,
        (Some(value), None) if value == "--serve-full-access" => true,
        _ => {
            eprintln!("windows_helper_invalid_entry");
            return ExitCode::FAILURE;
        }
    };
    match polaris_tools::windows_helper::serve_current(
        full,
        std::io::stdin().lock(),
        std::io::stdout().lock(),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => {
            eprintln!("windows_helper_refused");
            ExitCode::FAILURE
        }
    }
}
#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("windows_helper_unavailable");
    ExitCode::FAILURE
}
