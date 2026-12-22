# syntax=docker/dockerfile:1

# ---- Builder: locked release build of the picohermes binary ----
FROM rust:1.85-slim AS builder

# The workspace pins Rust 1.100.1 in rust-toolchain.toml, and locked
# dependencies require >1.85 (e.g. aes 1.89, sha2 1.88), so install the pinned
# toolchain on the required 1.85-slim builder base before building.
RUN rustup toolchain install 1.100.1 --profile minimal \
    && rustup default 1.100.1

# Build with the pinned 1.100.1 toolchain (workspace rust-version = 1.85).
# Drop the repo's rust-toolchain.toml so rustup does not install extra
# components (clippy/rustfmt) inside the build.
ENV CARGO_TARGET_DIR=/app/target

WORKDIR /app

# .dockerignore excludes target/, .git/ and data/.
COPY . .

RUN rm -f rust-toolchain.toml \
    && cargo build --release --locked --bin picohermes

# ---- Runtime: minimal Debian with CA roots, non-root user, no secrets ----
FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 picohermes \
    && useradd --uid 1000 --gid 1000 --create-home --shell /usr/sbin/nologin picohermes \
    && mkdir -p /etc/picohermes /var/lib/picohermes /srv/picohermes/work \
    && chown -R picohermes:picohermes /var/lib/picohermes /srv/picohermes/work \
    && chmod 700 /var/lib/picohermes \
    && printf '%s\n' \
        'schema_version = 1' \
        'data_dir = "/var/lib/picohermes"' \
        'workspace = "/srv/picohermes/work"' \
        '' \
        '[provider]' \
        'kind = "openai-compatible"' \
        'base_url = "https://llm.example.invalid/v1"' \
        'model = "replace-with-tested-model"' \
        'key_file = "/etc/picohermes/secrets/model"' \
        'context_tokens = 8192' \
        'reserve_output_tokens = 1024' \
        '' \
        '[telegram]' \
        'token_file = "/etc/picohermes/secrets/telegram"' \
        'owner_id = 123456789' \
        'chat_id = 123456789' \
        '' \
        '[limits]' \
        'active_turns = 1' \
        'queue_depth = 16' \
        'turn_timeout_secs = 180' \
        'max_calls = 16' \
        'storage_mib = 64' \
        > /etc/picohermes/config.example.toml

COPY --from=builder /app/target/release/picohermes /usr/local/bin/picohermes

USER picohermes
WORKDIR /srv/picohermes/work

# Mount config at /etc/picohermes/config.toml, secrets at /etc/picohermes/secrets,
# and persistent state at /var/lib/picohermes. No secrets are baked into the image.
ENTRYPOINT ["picohermes"]
