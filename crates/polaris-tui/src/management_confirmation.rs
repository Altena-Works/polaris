//! A management confirmation shared by account and local file actions.
use crate::{approver::KeyReader, render};
use ratatui::{Terminal, backend::Backend};
use std::cell::RefCell;

pub(crate) fn confirm<B: Backend, R: KeyReader>(
    terminal: &RefCell<Terminal<B>>,
    reader: &mut R,
    operation: &str,
    target: &str,
    detail: &str,
) -> bool {
    loop {
        let mut ready = false;
        if terminal
            .borrow_mut()
            .draw(|frame| {
                ready = render::render_management_confirmation(frame, operation, target, detail);
            })
            .is_err()
        {
            return false;
        }
        match reader.read_key() {
            Ok(ratatui::crossterm::event::KeyCode::Esc) | Err(_) => return false,
            Ok(ratatui::crossterm::event::KeyCode::Char('y')) => {
                return ready;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, crossterm::event::KeyCode};

    struct Key(KeyCode);
    impl KeyReader for Key {
        fn read_key(&mut self) -> std::io::Result<KeyCode> {
            Ok(self.0)
        }
    }

    #[test]
    fn confirmation_requires_a_visible_target_and_explicit_acceptance() {
        let terminal = RefCell::new(Terminal::new(TestBackend::new(100, 30)).unwrap());
        assert!(confirm(
            &terminal,
            &mut Key(KeyCode::Char('y')),
            "T17",
            "fixture",
            "Save report"
        ));
        assert!(!confirm(
            &terminal,
            &mut Key(KeyCode::Esc),
            "T17",
            "fixture",
            "Save report"
        ));
        let small = RefCell::new(Terminal::new(TestBackend::new(8, 2)).unwrap());
        assert!(!confirm(
            &small,
            &mut Key(KeyCode::Char('y')),
            "T17",
            "fixture",
            "Save report"
        ));
    }
}
