//! Windows terminal ownership without acquiring the test runner's console.

use super::*;
use std::{cell::Cell, io};

#[test]
fn windows_terminal_guard_reentry_owns_only_the_new_acquisitions() {
    let restored = RefCell::new(Vec::new());
    let (mut old, ()) = enter_terminal_with(|_| Ok(()), || Ok(()), |_| Ok(())).unwrap();
    old.cursor = true;
    old.restore_with(|step| {
        restored.borrow_mut().push(step);
        Ok(())
    })
    .unwrap();
    let calls = Cell::new(0);
    let result = enter_terminal_with(
        |_| {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                Err(io::Error::other("raw mode unavailable after reentry"))
            } else {
                Ok(())
            }
        },
        || -> io::Result<()> { panic!("a failed acquisition cannot construct the terminal") },
        |step| {
            restored.borrow_mut().push(step);
            Ok(())
        },
    );
    assert!(
        result
            .err()
            .unwrap()
            .contains("raw mode unavailable after reentry")
    );
    old.restore_with(|_| panic!("the old owner must not restore twice"))
        .unwrap();
    assert_eq!(
        *restored.borrow(),
        [
            LinuxTerminalStep::Cursor,
            LinuxTerminalStep::Raw,
            LinuxTerminalStep::Alternate,
            LinuxTerminalStep::Alternate,
        ]
    );
}

#[test]
fn windows_terminal_guard_cleanup_failure_cannot_report_a_successful_exit() {
    for requested in [ExitCode::SUCCESS, ExitCode::FAILURE] {
        let (mut guard, ()) = enter_terminal_with(|_| Ok(()), || Ok(()), |_| Ok(())).unwrap();
        guard.cursor = true;
        guard.mouse = true;
        let mut restored = Vec::new();
        let result = linux_finish_guarded_terminal(Ok(requested), &mut guard, |step| {
            restored.push(step);
            if step == LinuxTerminalStep::Cursor {
                Err(io::Error::other("cursor unavailable"))
            } else {
                Ok(())
            }
        });
        assert!(result.unwrap_err().contains("cursor unavailable"));
        assert_eq!(
            restored,
            [
                LinuxTerminalStep::Cursor,
                LinuxTerminalStep::Mouse,
                LinuxTerminalStep::Raw,
                LinuxTerminalStep::Alternate,
            ]
        );
        guard
            .restore_with(|_| panic!("cleanup must not repeat"))
            .unwrap();
    }
}

#[test]
fn windows_terminal_guard_preserves_requested_success_and_failure_after_cleanup() {
    for requested in [ExitCode::SUCCESS, ExitCode::FAILURE] {
        let (mut guard, ()) = enter_terminal_with(|_| Ok(()), || Ok(()), |_| Ok(())).unwrap();
        let mut restored = Vec::new();
        let code = linux_finish_guarded_terminal(Ok(requested), &mut guard, |step| {
            restored.push(step);
            Ok(())
        })
        .unwrap();
        assert_eq!(code, requested);
        assert_eq!(
            restored,
            [LinuxTerminalStep::Raw, LinuxTerminalStep::Alternate]
        );
    }
}
