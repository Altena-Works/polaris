//! Codex-comparison tuning switches (2026-11-27). Each change is OFF by
//! default, so a build without `POLARIS_TUNE` behaves as v0.3.0. The variable
//! is a comma list of the names below; `all` turns every switch on.

/// Skip the end-of-run ledger write in a one-shot (`-p`) run (A1).
pub const ONESHOT_CLOSE: &str = "oneshot-close";
/// Reuse ledger lines already written for the same turn content (A2).
pub const WRITER_CACHE: &str = "writer-cache";
/// Keep the head and tail of long bash output, and stderr's tail (A5).
pub const BASH_TAIL: &str = "bash-tail";
/// Excerpt large reads as outline plus the requested range (A10).
pub const READ_EXCERPT: &str = "read-excerpt";
/// Several replacements in one `edit` call (A12).
pub const EDIT_BATCH: &str = "edit-batch";
/// Larger `memory://` pages (P06).
pub const MEMORY_PAGE: &str = "memory-page";
/// Nearest lines in the error of an edit that matched nothing (P16).
pub const EDIT_HINT: &str = "edit-hint";
/// Cap a child's reads and decline delegating large data files (A11).
pub const CHILD_READ_CAP: &str = "child-read-cap";
/// Leave configuration JSON and build output out of the data gate (A6).
pub const DATA_GATE_SCOPE: &str = "data-gate-scope";
/// Ignore negated blocker words ("no blockers", "does not exceed") (A7).
pub const BLOCKER_NEGATION: &str = "blocker-negation";
/// Keep the pre-gate answer when the gated turn changed nothing (A8).
pub const KEEP_ANSWER: &str = "keep-answer";
/// Unattended line: stop once the checks pass (B2).
pub const STOP_WHEN_VERIFIED: &str = "stop-when-verified";
/// Leave bundled skills out of the unattended catalog (A9).
pub const NO_BUNDLED_SKILLS: &str = "no-bundled-skills";
/// Drop the root prompt's spawn sentence in the unattended profile (P14).
pub const NO_SPAWN_LINE: &str = "no-spawn-line";
/// Find unknown paths with one `find`, not a read per level (P15).
pub const FIND_PATH: &str = "find-path";
/// Leave setting/environment/mcp_setup/computer out of unattended runs (P17).
pub const LEAN_TOOLS: &str = "lean-tools";
/// Root tools reduced to bash and skill (B1).
pub const SHELL_ONLY: &str = "shell-only";
/// Recall rules carried over from tc-harness (C1).
pub const RECALL_RULES: &str = "recall-rules";
/// Compact rendering of recalled evidence (C3).
pub const RECALL_COMPACT: &str = "recall-compact";
/// Dictionary section cap and de-duplication (C4).
pub const DICT_CAP: &str = "dict-cap";
/// Recall budget chosen by turn type (C2).
pub const TURN_ROUTES: &str = "turn-routes";
/// Per-turn recall record in the metrics file (C5).
pub const RECALL_METRICS: &str = "recall-metrics";
/// Forget earlier turns' read notes when turn-only drops those turns (P20).
pub const READ_SEEN_RESET: &str = "read-seen-reset";

/// Every switch, in the order above.
pub const ALL: [&str; 23] = [
    ONESHOT_CLOSE,
    WRITER_CACHE,
    BASH_TAIL,
    READ_EXCERPT,
    EDIT_BATCH,
    MEMORY_PAGE,
    EDIT_HINT,
    CHILD_READ_CAP,
    DATA_GATE_SCOPE,
    BLOCKER_NEGATION,
    KEEP_ANSWER,
    STOP_WHEN_VERIFIED,
    NO_BUNDLED_SKILLS,
    NO_SPAWN_LINE,
    FIND_PATH,
    LEAN_TOOLS,
    SHELL_ONLY,
    RECALL_RULES,
    RECALL_COMPACT,
    DICT_CAP,
    TURN_ROUTES,
    RECALL_METRICS,
    READ_SEEN_RESET,
];

/// Whether `item` is switched on for this process.
pub fn on(item: &str) -> bool {
    on_in(std::env::var("POLARIS_TUNE").ok().as_deref(), item)
}

/// `on` against an explicit value, so the rule is testable without touching
/// the process environment.
pub fn on_in(value: Option<&str>, item: &str) -> bool {
    value.is_some_and(|v| v.split(',').map(str::trim).any(|s| s == item || s == "all"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_switch_is_off_unless_named_or_all() {
        for item in ALL {
            assert!(!on_in(None, item), "{item}");
            assert!(!on_in(Some(""), item), "{item}");
            assert!(on_in(Some(item), item), "{item}");
            assert!(on_in(Some("all"), item), "{item}");
        }
        assert!(on_in(Some("bash-tail, edit-batch"), EDIT_BATCH));
        assert!(!on_in(Some("bash"), BASH_TAIL), "no prefix matching");
    }
}
