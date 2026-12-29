//! Canonical boolean environment-variable parsing split by variable ownership (#3552).
//!
//! | Function | Rule | Unknown value | Use for |
//! |---|---|---|---|
//! | [`flag`] / [`flag_value`] | allowlist | **off** | `CLUD_*` (owned switches, default off) |
//! | [`is_disabled`] / [`is_off_value`] | explicit off | **not off** | `CLUD_*` (owned switches, default on) |
//! | [`foreign_flag`] / [`foreign_flag_value`] | denylist | **on** | `GITHUB_ACTIONS`, `CI`, `NO_COLOR`, `RUNNING_PROCESS_IS_DAEMON` |
//!
//! Owned switches default unknown values to off so typos (e.g. `CLUD_NO_UNLOCK=maybe`
//! or `CLUD_NO_SOUL=0`) never silently trigger an opt-out or bypass.
//!
//! Foreign variables default unknown non-empty values to on because external tools
//! define their own value spaces.
//!
//! Mirrors `forge-ci/soldr`'s `crates/soldr-core/src/core/env_flag.rs` and
//! `src/clud/_env.py` byte-for-byte.

/// Spellings that turn an owned switch on. Nothing else does.
const OWNED_ON: &[&str] = &["1", "true", "yes", "on"];

/// Spellings that explicitly turn a switch off.
///
/// The empty string is deliberately NOT here: `VAR=` means *absent*, not
/// *explicitly off*, so an empty value never disables a default-on switch.
/// Callers that want empty to count as off use [`foreign_flag_value`].
const EXPLICIT_OFF: &[&str] = &["0", "false", "no", "off"];

/// Is `value` an "on" spelling for a clud-owned switch?
///
/// Pure, trimmed, and ASCII case-insensitive; anything unrecognised is off.
#[must_use]
pub fn flag_value(value: &str) -> bool {
    let trimmed = value.trim();
    OWNED_ON.iter().any(|&s| s.eq_ignore_ascii_case(trimmed))
}

/// Is `value` an explicit "off" spelling?
///
/// Pure, trimmed, and ASCII case-insensitive. Empty/whitespace is absent, not off.
#[must_use]
pub fn is_off_value(value: &str) -> bool {
    let trimmed = value.trim();
    EXPLICIT_OFF
        .iter()
        .any(|&s| s.eq_ignore_ascii_case(trimmed))
}

/// Is `value` an "on" spelling for a foreign environment variable?
///
/// Pure, trimmed, and ASCII case-insensitive: non-empty and not an explicit off spelling.
#[must_use]
pub fn foreign_flag_value(value: &str) -> bool {
    !value.trim().is_empty() && !is_off_value(value)
}

/// Parse an optional owned boolean override, returning `default` when absent,
/// empty, or unrecognised.
#[must_use]
pub fn parse_bool_override(raw: Option<&str>, default: bool) -> bool {
    match raw {
        Some(value) if flag_value(value) => true,
        Some(value) if is_off_value(value) => false,
        _ => default,
    }
}

/// Read a clud-owned switch from the process environment. Absent or unrecognised is off.
#[must_use]
pub fn flag(key: &str) -> bool {
    std::env::var(key).is_ok_and(|value| flag_value(&value))
}

/// Read a default-on clud-owned switch and return `true` when explicitly disabled
/// (`0`, `false`, `no`, `off`). Absent, empty, or unrecognised returns `false`.
#[must_use]
pub fn is_disabled(key: &str) -> bool {
    std::env::var(key).is_ok_and(|value| is_off_value(&value))
}

/// Read a foreign boolean variable from the process environment.
/// Absent or empty is off; present with anything but an explicit off spelling is on.
#[must_use]
pub fn foreign_flag(key: &str) -> bool {
    std::env::var(key).is_ok_and(|value| foreign_flag_value(&value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_spelling_matrix_agrees_on_known_values_and_splits_on_unknowns() {
        for value in ["1", "true", "TRUE", "Yes", "on", " 1 ", "ON", "\tTrue\n"] {
            assert!(flag_value(value), "owned: {value:?} should be on");
            assert!(foreign_flag_value(value), "foreign: {value:?} should be on");
            assert!(!is_off_value(value), "off: {value:?} must not be off");
        }
        for value in ["0", "false", "FALSE", "no", "NO", "off", "OFF", " off "] {
            assert!(!flag_value(value), "owned: {value:?} should be off");
            assert!(
                !foreign_flag_value(value),
                "foreign: {value:?} should be off"
            );
            assert!(is_off_value(value), "off: {value:?} should be explicit off");
        }
        for value in ["", "   ", "\t"] {
            assert!(!flag_value(value), "owned: empty {value:?} should be off");
            assert!(
                !foreign_flag_value(value),
                "foreign: empty {value:?} should be off"
            );
            assert!(
                !is_off_value(value),
                "empty {value:?} is absent, not explicit off"
            );
        }
        for value in ["maybe", "enabled", "serde", "2"] {
            assert!(
                !flag_value(value),
                "owned: unknown {value:?} must default off"
            );
            assert!(
                !is_off_value(value),
                "off: unknown {value:?} is not explicit off"
            );
            assert!(
                foreign_flag_value(value),
                "foreign: unknown {value:?} must default on"
            );
        }
    }

    #[test]
    fn parse_bool_override_respects_explicit_on_off_and_default() {
        assert!(parse_bool_override(Some("on"), false));
        assert!(parse_bool_override(Some("YES"), false));
        assert!(!parse_bool_override(Some("off"), true));
        assert!(!parse_bool_override(Some("no"), true));
        assert!(parse_bool_override(None, true));
        assert!(!parse_bool_override(None, false));
        assert!(parse_bool_override(Some(""), true));
        assert!(!parse_bool_override(Some(""), false));
        assert!(parse_bool_override(Some("maybe"), true));
        assert!(!parse_bool_override(Some("maybe"), false));
    }

    #[test]
    fn absent_variable_is_off_and_not_disabled() {
        let key = "CLUD_ENV_FLAG_TEST_DEFINITELY_ABSENT_3552";
        assert!(!flag(key));
        assert!(!foreign_flag(key));
        assert!(!is_disabled(key));
    }
}
