//! Host-owned grant management; no model/provider or authentication refresh.
use clap::{Args as ClapArgs, Subcommand};
use polaris_sandbox::windows::{
    grants::{GrantJournal, GrantState},
    profiles::ProfileLedger,
};
use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    List,
    Revoke { id: String },
}
fn state() -> Result<PathBuf, String> {
    polaris_auth::protection::trusted_windows_user_home()
        .map(|home| home.join(".polaris").join("state"))
        .map_err(|error| format!("Cannot locate trusted Windows state: {error}"))
}
fn revoke(id: &str) -> Result<(), String> {
    let state = state()?;
    let row = GrantJournal::inspect(&state)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|row| row.id == id)
        .ok_or_else(|| "Unknown grant ID".to_owned())?;
    println!(
        "Grant: {}\nRoot: {}\nRecorded state: {:?}",
        row.id,
        row.root.display(),
        row.state
    );
    print!("Type revoke {id} to revoke this recorded grant: ");
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut response = String::new();
    io::stdin()
        .read_line(&mut response)
        .map_err(|e| e.to_string())?;
    if !confirmed(id, &response) {
        return Err("Grant revoke cancelled. No changes were made.".into());
    }
    polaris_mcp::entry_gate::verify_current_entry().map_err(|e| e.to_string())?;
    let mut profiles = ProfileLedger::open(&state).map_err(|e| e.to_string())?;
    let mut journal = GrantJournal::open(&state).map_err(|e| e.to_string())?;
    let current = journal
        .list()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| "Grant disappeared after confirmation".to_owned())?;
    if current.root != row.root || current.state != row.state {
        return Err("Grant changed after confirmation; run revoke again to review it.".into());
    }
    journal
        .recover_execution_refs()
        .map_err(|e| e.to_string())?;
    let binding = journal.binding_for(id).map_err(|e| e.to_string())?;
    if row.state != GrantState::Revoked {
        let profile = profiles.resolve(&binding).map_err(|e| e.to_string())?;
        journal.revoke(id, &profile).map_err(|e| e.to_string())?;
        drop(profile);
    }
    println!("Revoked grant {id}.");
    match profiles.delete_unreferenced(&binding, &journal) {
        Ok(()) => println!("Removed the unreferenced owned profile."),
        Err(error) => println!("Profile retained: {error}"),
    }
    Ok(())
}
fn confirmed(id: &str, input: &str) -> bool {
    input.trim_end_matches(['\r', '\n']) == format!("revoke {id}")
}
pub fn run(args: Args) -> ExitCode {
    let result = match args.command {
        Command::List => (|| -> Result<(), String> {
            let rows = GrantJournal::inspect(&state()?).map_err(|e| e.to_string())?;
            if rows.is_empty() {
                println!("No recorded Windows grants.");
            } else {
                for row in rows {
                    println!("{}\t{}\t{:?}", row.id, row.root.display(), row.state);
                }
            }
            Ok(())
        })(),
        Command::Revoke { id } => revoke(&id),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_grants_parser_accepts_only_list_or_revoke_id() {
        use clap::Parser;
        assert!(matches!(
            crate::Args::try_parse_from(["polaris", "windows-grants", "list"])
                .unwrap()
                .command,
            Some(crate::Command::WindowsGrants(Args {
                command: Command::List
            }))
        ));
        assert!(
            matches!(crate::Args::try_parse_from(["polaris","windows-grants","revoke","abc"]).unwrap().command,Some(crate::Command::WindowsGrants(Args{command:Command::Revoke{id}})) if id=="abc")
        );
        assert!(crate::Args::try_parse_from(["polaris", "windows-grants", "revoke"]).is_err());
        assert!(crate::Args::try_parse_from(["polaris", "windows-grants", "apply"]).is_err());
    }
    #[test]
    fn windows_grants_confirmation_requires_exact_action_and_id() {
        let id = "a".repeat(32);
        assert!(confirmed(&id, &format!("revoke {id}\r\n")));
        for text in ["yes", "y", "revoke other", " revoke ", ""] {
            assert!(!confirmed(&id, text));
        }
    }
}
