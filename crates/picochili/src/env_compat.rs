//! Backward-compatible environment lookups for the PicoHermes → PicoChili
//! rename.
//!
//! Every `PICOCHILI_*` lookup falls back to the matching `PICOHERMES_*`
//! variable when the new name is unset. Using a legacy variable emits one
//! deprecation warning per variable per process on stderr:
//!
//! `warning: PICOHERMES_X is deprecated; use PICOCHILI_X`
//!
//! Non-PicoChili variables (for example `RUST_LOG` or a provider-specific
//! `*_API_KEY`) are returned unchanged with plain `std::env` semantics.

use std::collections::HashSet;
use std::ffi::OsString;
use std::sync::{Mutex, OnceLock};

pub const NEW_PREFIX: &str = "PICOCHILI_";
pub const LEGACY_PREFIX: &str = "PICOHERMES_";

fn warned() -> &'static Mutex<HashSet<String>> {
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    WARNED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn legacy_name(name: &str) -> Option<String> {
    let suffix = name.strip_prefix(NEW_PREFIX)?;
    Some(format!("{LEGACY_PREFIX}{suffix}"))
}

/// Return the matching legacy variable name for a `PICOCHILI_*` variable.
pub fn legacy_for(name: &str) -> Option<String> {
    legacy_name(name)
}

/// Read a string environment variable, falling back to the legacy
/// `PICOHERMES_*` name for `PICOCHILI_*` variables.
pub fn var(name: &str) -> Option<String> {
    lookup_os(
        name,
        |key| std::env::var_os(key),
        legacy_name,
        |line| eprintln!("{line}"),
    )
    .and_then(|value| value.into_string().ok())
}

/// Read an OS-string environment variable, falling back to the legacy
/// `PICOHERMES_*` name for `PICOCHILI_*` variables.
pub fn var_os(name: &str) -> Option<OsString> {
    lookup_os(
        name,
        |key| std::env::var_os(key),
        legacy_name,
        |line| eprintln!("{line}"),
    )
}

fn lookup_os<G, L, W>(name: &str, get: G, legacy_for: L, mut emit: W) -> Option<OsString>
where
    G: Fn(&str) -> Option<OsString>,
    L: FnOnce(&str) -> Option<String>,
    W: FnMut(&str),
{
    if let Some(value) = get(name) {
        return Some(value);
    }
    let legacy = legacy_for(name)?;
    let value = get(&legacy)?;
    let should_warn = {
        let mut set = warned().lock().unwrap_or_else(|e| e.into_inner());
        set.insert(legacy.clone())
    };
    if should_warn {
        emit(&format!("warning: {legacy} is deprecated; use {name}"));
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn legacy_name_for(name: &str) -> Option<String> {
        name.strip_prefix(NEW_PREFIX)
            .map(|suffix| format!("{LEGACY_PREFIX}{suffix}"))
    }

    #[test]
    fn new_variable_wins_without_warning() {
        let name = "PICOCHILI_ENV_COMPAT_TEST_NEW_WINS";
        let legacy = "PICOHERMES_ENV_COMPAT_TEST_NEW_WINS";
        let get = |key: &str| match key {
            k if k == name => Some(OsString::from("new")),
            k if k == legacy => Some(OsString::from("legacy")),
            _ => None,
        };
        let warnings = Rc::new(RefCell::new(Vec::new()));
        let got = lookup_os(name, get, legacy_name_for, |line| {
            warnings.borrow_mut().push(line.to_string())
        });
        assert_eq!(got, Some(OsString::from("new")));
        assert!(warnings.borrow().is_empty());
    }

    #[test]
    fn legacy_fallback_emits_exactly_one_warning_per_variable() {
        let name = "PICOCHILI_ENV_COMPAT_TEST_FALLBACK_ONCE";
        let legacy = "PICOHERMES_ENV_COMPAT_TEST_FALLBACK_ONCE";
        let get = |key: &str| match key {
            k if k == legacy => Some(OsString::from("legacy-value")),
            _ => None,
        };
        let warnings = Rc::new(RefCell::new(Vec::new()));
        for _ in 0..3 {
            let got = lookup_os(name, get, legacy_name_for, |line| {
                warnings.borrow_mut().push(line.to_string())
            });
            assert_eq!(got, Some(OsString::from("legacy-value")));
        }
        let warnings = warnings.borrow();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(
            warnings[0],
            "warning: PICOHERMES_ENV_COMPAT_TEST_FALLBACK_ONCE is deprecated; use PICOCHILI_ENV_COMPAT_TEST_FALLBACK_ONCE"
        );
    }

    #[test]
    fn absent_variables_return_none_and_non_picochili_names_pass_through() {
        let get = |key: &str| match key {
            "PICOCHILI_ENV_COMPAT_TEST_ABSENT" => None,
            "RUST_LOG" => Some(OsString::from("debug")),
            _ => None,
        };
        let warnings = Rc::new(RefCell::new(0usize));
        let absent = lookup_os(
            "PICOCHILI_ENV_COMPAT_TEST_ABSENT",
            get,
            legacy_name_for,
            |_| *warnings.borrow_mut() += 1,
        );
        assert_eq!(absent, None);
        assert_eq!(*warnings.borrow(), 0);
        let plain = lookup_os("RUST_LOG", get, legacy_name_for, |_| {
            *warnings.borrow_mut() += 1
        });
        assert_eq!(plain, Some(OsString::from("debug")));
        assert_eq!(*warnings.borrow(), 0);
        assert_eq!(
            legacy_for("PICOCHILI_MODEL").as_deref(),
            Some("PICOHERMES_MODEL")
        );
        assert_eq!(legacy_for("RUST_LOG"), None);
    }

    #[test]
    fn var_os_and_var_use_fallback_with_real_process_env() {
        let name = "PICOCHILI_ENV_COMPAT_TEST_PROCESS_REAL";
        let legacy = "PICOHERMES_ENV_COMPAT_TEST_PROCESS_REAL";
        std::env::remove_var(name);
        std::env::set_var(legacy, "fallback-value");
        assert_eq!(var_os(name), Some(OsString::from("fallback-value")));
        assert_eq!(var(name).as_deref(), Some("fallback-value"));
        std::env::remove_var(legacy);
        std::env::set_var(name, "new-value");
        assert_eq!(var(name).as_deref(), Some("new-value"));
        std::env::remove_var(name);
    }
}
