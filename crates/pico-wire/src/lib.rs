//! Bounded TLS/HTTP/1.1 and SSE codecs, provider adapters.
#![forbid(unsafe_code)]

/// Crate marker used by `picohermes doctor` until real functionality lands.
pub const CRATE: &str = "pico-wire";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_marker() {
        assert_eq!(super::CRATE, "pico-wire");
    }
}
