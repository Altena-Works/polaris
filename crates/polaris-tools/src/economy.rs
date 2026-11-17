//! Request-economy switches (spec 2026-11-17). Each improvement is on by
//! default; `POLARIS_ECONOMY_DISABLE`, a comma list, turns individual ones off
//! for measurement and rollback. `POLARIS_TOOL_ECONOMY` keeps its own meaning.

/// The edited lines returned with an `edit` (M1).
pub const EDIT_EXCERPT: &str = "edit-excerpt";
/// The root prompt line on issuing independent calls together (M2).
pub const BATCH_GUIDANCE: &str = "batch-guidance";
/// `read` with `mode=outline` (M3).
pub const OUTLINE: &str = "outline";
/// The non-imperative smallest-change catalog wording (M4).
pub const SKILL_WORDING: &str = "skill-wording";

/// Whether `item` was switched off for this process.
pub fn disabled(item: &str) -> bool {
    disabled_in(
        std::env::var("POLARIS_ECONOMY_DISABLE").ok().as_deref(),
        item,
    )
}

/// `disabled` against an explicit value, so the rule is testable without
/// touching the process environment.
pub fn disabled_in(value: Option<&str>, item: &str) -> bool {
    value.is_some_and(|v| v.split(',').any(|s| s.trim() == item))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_improvement_is_on_unless_named_in_the_disable_list() {
        for item in [EDIT_EXCERPT, BATCH_GUIDANCE, OUTLINE, SKILL_WORDING] {
            assert!(!disabled_in(None, item), "{item}");
            assert!(!disabled_in(Some(""), item), "{item}");
            assert!(disabled_in(Some(item), item), "{item}");
        }
        assert!(disabled_in(Some("outline, edit-excerpt"), EDIT_EXCERPT));
        assert!(!disabled_in(Some("outline"), EDIT_EXCERPT));
        assert!(
            !disabled_in(Some("edit"), EDIT_EXCERPT),
            "no prefix matching"
        );
    }
}
