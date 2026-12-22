# Migrating from PicoHermes to PicoChili

PicoChili is the rebranded continuation of PicoHermes. The crate, binary,
environment variable prefix, default filesystem paths, release assets and
repository URL changed; on-disk formats and the configuration schema did not.

Existing installations keep working after upgrade:

- legacy `PICOHERMES_*` environment variables are still read (with one
  deprecation warning per variable per process);
- `picochili migrate` copies legacy config/data into the new locations without
  moving or deleting anything;
- `doctor`, `run` and `daemon` perform the same safe check automatically on
  startup when a paired legacy location is found.

## Breaking changes

| Area | PicoHermes (old) | PicoChili (new) |
| --- | --- | --- |
| Binary name | `picohermes` | `picochili` |
| Crate / directory | `crates/picohermes` | `crates/picochili` |
| Environment prefix | `PICOHERMES_*` | `PICOCHILI_*` |
| Config path | `/etc/picohermes/config.toml` | `/etc/picochili/config.toml` |
| Data directory | `/var/lib/picohermes` | `/var/lib/picochili` |
| User config dir | `~/.config/picohermes` | `~/.config/picochili` |
| User data dir | `~/.local/share/picohermes` | `~/.local/share/picochili` |
| Release assets | `picohermes-<target>` | `picochili-<target>` (see `docs/RELEASE.md`) |
| Repository URL | `github.com/hermespromox/picohermes` | `github.com/hermespromox/picochili` |
| Systemd / scripts | paths and binary named `picohermes` | paths and binary named `picochili` |

Release asset names are now `picochili-x86_64-unknown-linux-musl`,
`picochili-aarch64-unknown-linux-musl`,
`picochili-armv7-unknown-linux-musleabihf`,
`picochili-riscv64gc-unknown-linux-gnu` and `SHA256SUMS`, downloaded from
`https://github.com/hermespromox/picochili/releases`.

Environment variables that are not owned by PicoChili (for example
`RUST_LOG`, `AWS_*`, or a provider-specific `*_API_KEY` referenced by
`key_env`) are unchanged.

## Upgrade steps

1. Stop the old service and back up `/etc/picohermes` and
   `/var/lib/picohermes` if you want a separate archive. No migration step
   requires this; legacy files are never modified or deleted.
2. Install the `picochili` binary (release asset or
   `cargo install --git https://github.com/hermespromox/picochili --locked`)
   and move any systemd unit / wrapper scripts to the `picochili` binary name.
3. Preview the migration:

   ```sh
   picochili migrate --dry-run
   ```

   With a custom config or a non-default legacy location:

   ```sh
   picochili migrate --dry-run --from /path/to/picohermes-data --config /etc/picochili/config.toml
   ```

4. Run the migration for real:

   ```sh
   picochili migrate
   ```

   Or simply start `picochili doctor`, `picochili run ...` or
   `picochili daemon`: the automatic check detects paired legacy locations
   (`/etc/picohermes` → `/etc/picochili`, `/var/lib/picohermes` →
   `/var/lib/picochili`, and the `~/.config` / `~/.local/share` user pairs)
   when the new locations are missing or empty.
5. Update environment variables from `PICOHERMES_*` to `PICOCHILI_*` in unit
   files and scripts. Rename any `picohermes` paths to `picochili`.
6. If the migrated `config.toml` contains explicit old-style paths (for example
   `data_dir = "/var/lib/picohermes"` or `/etc/picohermes/...` key files),
   update those values to the new paths. Migration copies files verbatim and
   does not rewrite config contents or `PICOHERMES_*` references.
7. Run `picochili doctor` and confirm the provider, data dir and channels.

## What is copied

`picochili migrate` copies regular files from the legacy config/data tree into
the target locations:

- config: `config.toml` (and sidecar files in a legacy config directory),
- sessions, memories (`MEMORY.md`, `USER.md`), tasks, semantic index,
- skills and skill state, attachments, imported data,
- credentials / secret files under `secrets/` and OAuth tokens under `oauth/`.

Write target details:

- **Copy only.** Source files are opened read-only; migration never moves,
  truncates or deletes anything in the legacy directories.
- **No overwrites.** If a destination file already exists it is skipped and
  reported explicitly (listed as `target exists (not overwritten)`).
- **Permissions preserved.** File modes are copied; credential files that were
  `0600` remain `0600`. The manifest itself is written `0600`.
- **Symlinks refused.** A symlinked source root is rejected; symlinks inside
  the tree are skipped and recorded in the manifest's `refused_symlinks`.
- **Bounded.** A migration copies at most 5000 files / 256 MiB; if the bound is
  hit the remaining files are not copied and status is `partial`.
- **Manifest.** Every real run writes
  `<data_dir>/migration/legacy-picohermes.json` containing timestamp, source
  path(s), copied files (source, target, relative path, bytes, mode), skipped
  files with reasons, refused symlinks, errors, limit flag and overall
  `status` (`completed`, `partial`, `skipped`, `error`).
- **Dry run writes nothing.** `--dry-run` prints the copy/skip plan and summary
  only; it creates no directories and no manifest.
- **Existing new data.** Automatic startup skips a legacy location when the
  paired new location already exists and is non-empty, printing what was
  skipped. Explicit `--from` merges per file and skips conflicts individually.

## What is never touched

- Legacy directories and their contents (`~/.config/picohermes`,
  `~/.local/share/picohermes`, `/etc/picohermes`, `/var/lib/picohermes`).
- Any existing file in the new locations.
- Files outside the source tree, symlink targets, sockets/FIFOs/device nodes.
- The running config's contents: `PICOHERMES_*` references and old path
  strings are not rewritten.

## Rollback

Migration is non-destructive, so rollback is procedural:

1. Stop the `picochili` service.
2. Remove only the newly created copies under `/etc/picochili`,
   `/var/lib/picochili` (or the equivalent `~/.config/picochili`,
   `~/.local/share/picochili` paths) if you want a clean state. The manifest
   at `<data_dir>/migration/legacy-picohermes.json` lists every copied file.
3. The legacy PicoHermes directories are still intact and unmodified; start
   the old `picohermes` binary/unit against them as before.

If you prefer not to delete new files, leave both trees in place: the old
`picohermes` binary ignores the `picochili` locations, and `picochili` skips
conflicting files on re-run.

## Legacy environment variable timeline

- During the **0.2.x line**, every `PICOCHILI_*` lookup falls back to the
  matching `PICOHERMES_*` variable when the new variable is unset. The new
  name always wins when both are set.
- The first use of a legacy variable in a process prints one warning on
  stderr:

  ```text
  warning: PICOHERMES_MODEL is deprecated; use PICOCHILI_MODEL
  ```

- Deprecation warnings are emitted once per variable per process (not per
  lookup and not per request).
- The legacy fallback is intended to be removed after the 0.2.x line; scripts
  and unit files should migrate to `PICOCHILI_*` during 0.2.x.
