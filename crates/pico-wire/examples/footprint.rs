//! Minimal footprint probe: builds the TLS client and prints its provider.
//! Used to inspect linked objects without test-only dependencies such as rcgen.
#![forbid(unsafe_code)]

use pico_wire::tls::{provider_name, TlsClient};

fn main() {
    let client = TlsClient::new(None).expect("build rustls client with webpki-roots");
    println!(
        "pico-wire provider={} trust_anchors={}",
        provider_name(),
        client.root_count()
    );
}
