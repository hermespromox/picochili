//! Telegram polling/outbox, scheduler, incident state machine.
#![forbid(unsafe_code)]

/// Crate marker used by `picohermes doctor` until real functionality lands.
pub const CRATE: &str = "pico-gateway";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_marker() {
        assert_eq!(super::CRATE, "pico-gateway");
    }
}
