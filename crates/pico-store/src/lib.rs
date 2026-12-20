//! Versioned segmented JSONL store, indexes, recovery, quotas.
#![forbid(unsafe_code)]

/// Crate marker used by `picohermes doctor` until real functionality lands.
pub const CRATE: &str = "pico-store";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_marker() {
        assert_eq!(super::CRATE, "pico-store");
    }
}
