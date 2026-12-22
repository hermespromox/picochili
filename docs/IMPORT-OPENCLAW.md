# Importing an OpenClaw / Claw export

`picohermes import-openclaw` imports an exported OpenClaw/Claw-style data
directory into PicoHermes sessions and the memory store. It is **dry-run by
default**, bounded, and reversible through a rollback manifest.

## CLI usage

```sh
picohermes import-openclaw --from DIR [--dry-run | --apply | --rollback] [--force] [--config PATH]
```

| Flag | Meaning |
|---|---|
| `--from DIR` | Source directory to scan (required; symlinked source directories are refused). |
| `--dry-run` | Default when neither `--apply` nor `--rollback` is passed. Plans and reports counts, writes nothing. |
| `--apply` | Writes imported sessions and memory entries, creating a rollback manifest first. |
| `--rollback` | Restores the pre-import `sessions/` and `memories/` from the manifest backup and removes `<data_dir>/import-openclaw/`. Safe to repeat (reports "nothing to roll back" if no manifest exists). |
| `--force` | With `--apply`: replace an existing unapplied rollback manifest and start a new import. If the existing manifest already has a backup, the **original** pre-first-import backup and manifest are kept, so `--rollback` still restores the state from before the first import. |
| `--config PATH` | Config file providing `data_dir` (and store settings). |

`--dry-run`, `--apply` and `--rollback` are mutually exclusive; passing more
than one is a usage error.

Typical flow:

```sh
# 1. Inspect what would be imported (no changes)
picohermes import-openclaw --from ~/openclaw-export --config /etc/picohermes/config.toml

# 2. Apply, which snapshots existing sessions/memories under data_dir
picohermes import-openclaw --from ~/openclaw-export --apply --config /etc/picohermes/config.toml

# 3. Undo everything if needed
picohermes import-openclaw --from ~/openclaw-export --rollback --config /etc/picohermes/config.toml
```

## Supported export shapes

The importer walks `DIR` recursively in sorted order and recognises two file
families. Anything else is skipped and reported as `unknown`.

### Conversation files: `*.jsonl`

Each non-empty line must be a JSON object. It is parsed as a message if the
object carries `role`/`content` directly, or if it carries a nested `message`
object with `role`/`content` (Hermes/OpenClaw-style envelopes).

- `role` (case-insensitive): `user`/`human` → user; `assistant`/`ai`/`bot` →
  assistant; `system` → system; `tool`/`function` → tool result. Other roles
  are skipped as unknown.
- `content`: a string, an array of strings or `{text}`/`{content}` objects, or
  an object with a `text` field. Empty/whitespace-only content is skipped.
- Session id: derived from the file stem, sanitized (ASCII alphanumerics,
  `-`, `_`, `.`; other characters become `_`; leading/trailing `.`/`_`
  trimmed; capped at 128 chars; falls back to `session`). Duplicate ids get a
  `-2`, `-3`, ... suffix. This prevents path traversal from crafted file names.
- Imported messages are appended into PicoHermes' session store in the order
  encountered; a new turn starts on each user message after the first message
  of a turn, and turns are committed as completed.

### Memory files: `memory.md`, `MEMORY.md`, `memories/*.md`, `memories/*.json`

- Markdown: `#` heading lines and blank lines are ignored; `- ` / `* `
  bullet prefixes are stripped; each remaining trimmed line becomes one memory
  entry.
- JSON: a string, an array of strings/objects, or an object wrapping
  `memories`/`entries`/`items`. Object entries contribute their `text`,
  `content`, `memory` or `value` string field; other shapes are counted as
  unknown and skipped.
- Entries are appended to `<data_dir>/memories/MEMORY.md` through the memory
  store; entries already present (matching line) are counted as `duplicates`
  and skipped. The destination document is capped at 64 KiB; entries that
  would overflow are skipped and counted as `overflow_skipped`.

## Dry-run report

Dry-run prints the plan without writing:

```text
dry-run: no changes made (source=<DIR>)
plan: sessions=<N> messages=<N> memory_files=<N> memory_entries=<N>
scanned: files=<N> bytes=<N> limit_reached=<bool>
skipped: unknown=<N> binary=<N> oversized=<N> symlinks=<N>
session: <id> messages=<N> source=<relative path>
memory: <relative path> entries=<N>
```

`--apply` adds `apply: source=...`, `sessions_written: ...`,
`memory_written: ...` and `manifest: ...` lines. `--rollback` prints either
`rolled back import-openclaw: ...` or `nothing to roll back: ...`.

## Bounds and safety

- Source directory must be a real directory; a symlinked source is refused.
- Symlinks encountered anywhere in the walk are refused and counted, never
  followed.
- Walk bounds: at most **5,000 files** and **64 MiB total**; when a bound is
  reached the plan sets `limit_reached=true` and stops scanning further files.
- Per-file limits: memory source files > **64 KiB** and JSONL files >
  **8 MiB** are skipped as `oversized`.
- Binary/non-UTF-8 files (containing NUL or invalid UTF-8) are skipped and
  counted as `binary`.
- Rollback manifest lives at `<data_dir>/import-openclaw/manifest.json` (mode
  `0600`), with backups under `<data_dir>/import-openclaw/backup/`.
- `--apply` refuses to run if a manifest already exists unless `--force` is
  given, so a second import cannot silently overwrite the backup needed for a
  rollback.

## Limitations

- Only conversations and memory files are imported. Tools, skills, channel
  configuration, credentials, attachments/media, embeddings and other
  OpenClaw state are not translated.
- Messages are text-only; images/attachments become skipped/unknown entries.
- JSONL parsing is line-oriented and tolerant: malformed lines and unknown
  roles are skipped, not repaired.
- Memory entries are line-based plain text; formatting, links between notes
  and structured metadata are flattened.
- Session ids are derived only from the file stem (with `-N` disambiguation);
  original OpenClaw ids are not preserved separately.
- Import is a local filesystem operation; it does not validate or call any
  provider or channel.
