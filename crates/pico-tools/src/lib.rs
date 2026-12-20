//! Tool schemas, permissions, workspace file access, Proxmox probes.
#![forbid(unsafe_code)]

/// Crate marker used by `picohermes doctor` until real functionality lands.
pub const CRATE: &str = "pico-tools";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_marker() {
        assert_eq!(super::CRATE, "pico-tools");
    }
}
