# backup-system

Rust CLI for tree-based project backups to S3/R2.

## Setup

```
cp .env.example .env   # fill in S3/R2 + server name
docker compose build
```

## Use

```
docker compose run --rm backup scan    # list found .backup projects
docker compose run --rm backup audit   # size + skipped-file report
docker compose run --rm backup tree     # preview the snapshot tree (included + skipped)
docker compose run --rm backup run      # one snapshot + upload + retention + telegram
docker compose run --rm backup run --strict  # reject any failed selected-file capture
docker compose run --rm backup tui      # browse/download/extract past backups
producer | docker compose run --rm -T backup put NAME --ext dump
docker compose run --rm -T backup get KEY > file
```

The image `ghcr.io/n1ades/backup-system` is built by GitHub Actions on every push to `master`
(tags `v*` also publish a GitHub Release with the binary). Update the server with `docker compose pull`.

## Rules recap

- `.backup` marks a project root (optional `#name` first line).
- `.backupignore` = strict `.gitignore` syntax, scoped to that project only.
- Nested `.backup` → separate child project, stored in the same snapshot.
- Files/dirs over `MAX_FILE_SIZE_MB` / `MAX_DIR_FILE_COUNT` are skipped + logged
  in audit, unless force-included with `!path` in `.backupignore`.
- One snapshot per run: `server--YYYY-MM-DD-HHMMSS-NNNNNNNNN-UTC-ID.zip`, containing
  `_snapshot/TREE.txt` (everything included, and everything skipped with the reason).


## Snapshot identity, retention and recovery

- New keys contain an absolute UTC instant (seconds + nanoseconds) plus a random
  128-bit ID. Repeated/concurrent runs cannot normally share a name. Ambiguous
  name components are reversibly encoded, rather than silently collapsing
  distinct owners into one history. Name each host with a distinct SERVER_NAME.
- Final S3/R2 writes are create-only (If-None-Match: * on PutObject and
  CompleteMultipartUpload). A separate per-invocation metadata ID and exact
  byte count must match HEAD before source cleanup or retention. An ambiguous
  response is reconciled by that ID, never merely by the size of an existing
  object. This requires a provider that supports these operations; there is
  deliberately no fallback to unconditional overwrite.
- After a successful, verified upload, retention touches ONLY that server,
  chain and extension. A missing fresh key in the bucket listing skips pruning.
  A positive RETENTION_KEEP is required; fresh objects aren't immediately
  deleted due to clock skew. Existing old-format backup names remain readable.
  Historic timestamps/identities that cannot be established unambiguously
  (including old lossy sanitized names containing hyphens or underscores)
  are preserved for review rather than automatically pruned. This can keep
  some additional legacy objects during migration.
- TUI restores are written to a unique staging directory within DOWNLOAD_DIR,
  validate the listed byte count and finish ZIP extraction/CRC before publishing
  a new, separate version directory. Repeated restores never merge into earlier
  directories. Failed downloads/extractions do not publish a restored file/tree.
  A process forcibly interrupted during restore may leave an explicitly named
  .partial-restore-* directory; it is NOT a complete restore. Ensure enough
  local disk for both a ZIP and its extracted contents.
- CLI get still streams to stdout: an interrupted caller can leave a partial
  redirected file. Check the exit status and publish your target only after
  the command succeeds.

### Optional strict capture mode

`run --strict` rejects an archive if a previously selected file disappears,
becomes unreadable/non-regular, changes its planned length, has a read error,
or shows changed size/modification time over the read. A duplicate ZIP entry
or any ZIP write/finalization failure also rejects it. No upload, retention,
or success notification takes place after such failure. Intended exclusions
from `.backupignore` and normal planning limits remain exclusions, not errors.

The option is disabled by default; ordinary `run` retains the existing best-
effort warning behavior. `run --strict --dry-run` is useful for testing: the
ZIP is finalized and flushed in a uniquely named `.partial-snapshot-*.zip`
sibling, then published create-only via a same-filesystem hard link (requires
hard-link support, e.g. NTFS/ext4). A failed link never overwrites another
archive; an abruptly interrupted process may leave a clearly named partial.

Strict means *capture of the selected file plan*, not a point-in-time
filesystem snapshot. It does not detect all same-size writes, timestamp
aliasing, files omitted from discovery, or cross-file transactional inconsistency.
For a live database use a consistent database dump and stream via `put`.
Always inspect the planned tree and exclusions as well as the result.
