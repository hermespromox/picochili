//! Typed events, budgets, cancellation, clock and pure state transitions.
#![forbid(unsafe_code)]

/// Crate marker used by `picohermes doctor` until real functionality lands.
pub const CRATE: &str = "pico-core";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_marker() {
        assert_eq!(super::CRATE, "pico-core");
    }
}
