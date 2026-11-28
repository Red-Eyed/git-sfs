# Safety

`git-sfs` is built around content hashes and retry-safe file operations.

## Hash Verification

Every cached file path includes the SHA-256 hash of its bytes:

```text
files/sha256/ab/<full_hash>
```

`git-sfs` verifies bytes during local ingest. Pull trusts rclone's successful
transfer result by default so large downloads are not read from disk a second
time. Use `git-sfs pull --verify` to recalculate SHA-256 before accepting each
download.

## Local Writes

Local writes stage on the destination filesystem and then rename into place.

This avoids publishing partial files as final cache entries.

If a move import fails before publishing its cache object, git-sfs attempts to
restore the source bytes and original permissions. It will not overwrite a
source path recreated in the meantime. If the bytes cannot be returned, the
error names the recovery file retained in a directory beneath `<cache>/tmp/`.
Stale-file cleanup preserves these directories. Recover the reported file
before removing its recovery directory. If only permission restoration fails,
the bytes remain at the source path and the error reports the metadata failure.

An error syncing the cache directory after publication leaves a complete,
read-only object; the error identifies its cache path.

## Moving Symlinks

Directory moves replace each symlink atomically so a failed replacement keeps
the previous link. Cancellation or failure can leave the directory relocated
with some targets still referring to the old location. Successfully retargeted
links are reported; cache bytes are preserved. Inspect the reported failure
before retrying or repairing the remaining links.

For a single-file move, failure removing the source triggers rollback of the
new link. If rollback also fails, both links remain and the original error is
reported.

## Cancellation

Long-running operations are cancelable with `Ctrl-C` (SIGINT). The hash, copy,
and download loops check for cancellation on every chunk, so an interrupt stops
work promptly instead of running to completion.

Cancellation is safe: in-progress writes go to a temporary file that is only
renamed into place once complete, so an interrupted `add`, `import`, or `pull`
never publishes a partial cache file. Rerun the command to resume — already
accepted files are skipped.

An interrupted run reports `canceled` and exits with status `130`.

## Remote Writes

Remote writes should upload to a temporary remote path and then publish to the
final path.

If an upload is interrupted, rerun:

```sh
git-sfs push
```

Existing valid remote files are skipped.

## Broken Symlinks

Check for broken or stale symlinks:

```sh
git-sfs verify
```

Repair local cache binding with `git-sfs setup`.

## Cache Corruption

If a cached file is corrupt, `git-sfs verify --with-integrity` reports it.
This re-hashes every cache file referenced by a tracked symlink.

For cache-wide bit rot detection (including orphaned files not referenced by any
symlink), use `--rehash`:

```sh
git-sfs verify --rehash               # re-hash every file in the cache
git-sfs verify --rehash --rehash-sample 500  # spot-check 500 random files
```

If the remote still has a valid copy, remove the corrupt cached file and pull:

```sh
git-sfs pull --verify <path>
git-sfs verify
```

## Cache Eviction

Use `git sfs cache rm --dry-run <path>...` or `git sfs cache prune --dry-run`
to preview object paths and total logical bytes without changing cache bytes,
permissions, or symlinks. Both commands delete when `--dry-run` is omitted.

`git sfs cache rm <path>...` intentionally removes local bytes while preserving
symlinks. `git sfs cache prune` removes objects unreferenced by the current
working tree, including objects used only by other branches or repositories
sharing the cache. Neither command checks whether another copy exists remotely.

Selection is validated before deletion. Each object is atomically unlinked;
readers that already have it open retain access to the complete bytes. A batch
may finish partially on cancellation or error and can safely be retried. Run
these commands while other cache and working-tree mutations are idle.

Use `git sfs pull <path>` to restore evicted objects from an available remote.

## Git Safety

Git-tracked symlink targets must be relative and point into `.git-sfs/cache`.

This prevents absolute machine-local cache paths from being committed.

## What git-sfs Does Not Protect

`git-sfs` does not provide:

- encryption
- access control
- team file locking
- permissions tracking
- timestamp tracking
- automatic Git hooks

Use filesystem permissions, rclone configuration, and normal Git review for
those concerns.
