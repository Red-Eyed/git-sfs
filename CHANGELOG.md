# Changelog

## v2.0.12

### Developers

- Enforce ownership, allocation, error-documentation, and production `unwrap`
  rules through workspace Clippy lints; retain unwraps for test assertions.
- Run local and CI Clippy and unit-test checks with all features enabled.
- Remove redundant test clones, borrow read-only helper inputs, and simplify
  an infallible repository helper.

## v2.0.11

### Bug Fixes

- Reject non-regular cache objects before trusting them, preserving move-import
  sources when a read-only directory occupies the expected object path and
  avoiding permission changes through cache-object symlinks.
- Sync downloaded files and their destination directory before reporting a
  successful default pull, without adding a second hash pass.

## v2.0.10

### Documentation

- Use the Codecov-hosted coverage badge and automatic OIDC uploads, matching
  DatasetRT, and remove the custom SVG renderer and badge publishing job.

## v2.0.9

### Documentation

- Show measured Rust line coverage in the README badge and refresh it after
  successful main-branch coverage runs without requiring Codecov.

## v2.0.8

### Documentation

- Generate GitHub release notes with PyPI installation and uv upgrades, label
  attached build artifacts, and distinguish GitHub tags from PyPI availability.
- Include prerelease opt-in flags in preview release installation instructions.

## v2.0.7

### Documentation

- Make PyPI installation and uv upgrades the README's primary workflow, clarify
  that rclone is bundled, and link other installation methods from the guide.

## v2.0.6

### Bug Fixes

- Replace directory-move symlinks atomically so replacement failures preserve
  the existing link.
- Restore staged move-import sources after publication failures. If restoration
  fails, retain recoverable bytes outside stale-file cleanup and report their
  location. Report the complete cache object after a post-publication sync error.

### Improvements

- Inject filesystem failures to verify move rollback, partial directory moves,
  adoption recovery, and preservation of recreated source files.
- Test missing staged uploads, conflicting remote sizes, missing downloads,
  and pull staging failures, including retry behavior and cleanup.

## v2.0.5

### Improvements

- Exercise file and directory moves through the CLI, including collision
  rejection, link retargeting, and preservation of cached bytes.
- Test doctor failures for invalid configuration, disabled symlinks, version
  floors, missing remote configuration, and invalid cache bindings.
- Test explicit cache rehashing, duplicate download adoption, and rejection of
  non-object entries during cache listing.
- Verify that a move import preserves its source when an existing cache object
  is corrupt and can retry after repair.
- Confirm that malformed cache metadata produces errors instead of empty-cache
  results, and rejected move inputs preserve files.

## v2.0.4

### Improvements

- Include differential, lock, cancellation, cache integrity, and downgrade
  harnesses in the measured Rust coverage report.
- Test failed cache publication, post-publication directory-sync errors,
  canceled download adoption, and failed or canceled cross-device copies.
- Test rejection and retry of truncated staged uploads and corrupt verified
  downloads, including preservation of source bytes and temporary-file cleanup.

## v2.0.3

### Backwards Incompatible Changes

- Remove `git-sfs self update` and its HTTP/archive dependencies. Upgrade PyPI
  installations with `uv tool upgrade git-sfs` so package metadata and both
  bundled executables stay synchronized. Standalone installations can rerun
  the installer.

## v2.0.2

### Improvements

- Add coverage-report, PyPI, documentation, and MIT license badges alongside CI
  status.
- Report Rust unit and installed-command workflow coverage locally and in CI,
  with downloadable HTML and LCOV reports and optional Codecov upload.
- Run cancellation, cache integrity, downgrade, and contract checks in CI.

## v2.0.1

### Improvements

- Show human-readable sizes consistently and include logical byte totals in
  add, import, push, pull, and cache summaries. JSON retains exact byte counts.

## v2.0.0

### Highlights

- Install both git-sfs and rclone from prebuilt Python wheels for macOS and
  Linux on ARM64 and x86_64, with dependency notices and rebuildable sources.
- Ship the Rust implementation as the stable `git-sfs` release line.
- Make cache, remote, and installer writes atomic: bytes stage in project-owned
  temp locations and publish only after the producing operation completes.
- Batch remote transfers and metadata checks through rclone instead of spawning
  one process per object.
- Show rclone's live transfer progress, speed, and ETA during `push` and
  `pull`.
- Show elapsed status spinners for long-running local work instead of leaving
  the terminal blank.

### Backwards Incompatible Changes

#### Source Builds

##### Source builds use the Rust workspace

The repository now ships the Rust workspace as the maintained implementation.
Contributors building from source should use the Rust toolchain, `cargo`, and
the `just` recipes documented in `docs/development.md`. The retired source tree
and module files have been removed.

#### Configuration

##### `config.toml` is validated as a closed schema

Unknown top-level keys, unknown sections, unknown remote fields, and unknown
settings now fail validation. Local cache configuration is also rejected from
the committed config file. Remove misspelled or local-only keys before
upgrading.

##### Ambiguous string values are rejected

Values that would be read differently by the compatibility scanner and strict
TOML parsing now fail with an ambiguity error. For example, a quoted `#` inside
a remote path is reported instead of silently choosing one interpretation.
Rewrite the value to the path shown by the error before continuing.

#### Status Output

##### `status --json` represents unknown remote state explicitly

Remote lookup failures are no longer collapsed into `false`. JSON consumers
must handle a remote state that can be present, absent, or unknown with a cause.

#### Pull Integrity

##### Pull trusts successful rclone transfers by default

Earlier prereleases recalculated SHA-256 for every download after rclone had
finished, requiring a second complete disk read before adoption. Pull now
atomically renames completed staged files into the cache without rereading them.
Users who do not trust the remote or transport must run `git-sfs pull --verify`
to retain pre-adoption SHA-256 verification.

### New Features

- Import multiple sources expanded by shell wildcards into a directory, and
  accept directory destinations for single files while preserving filenames.
  Preview mappings, copy/move actions, file counts, and sizes with
  `import --dry-run`; the complete batch is validated before ingestion.
- Evict cached bytes while preserving tracked symlinks with `cache rm`, or
  remove objects unreferenced by the working tree with `cache prune`. Both
  commands support `--dry-run`, validate selection first, and unlink objects
  atomically.
- Add `git-sfs self update` to update both `git-sfs` and `rclone` with checksum
  verification and atomic binary replacement.
- Add `--pre` to the installer and `git-sfs self update` to opt into eligible
  prerelease versions while keeping stable releases as the default.
- Add `git-sfs llms-txt` for an offline, bundled reference document.
- Add `git-sfs doctor` checks for repository, config, cache, version, rclone,
  and remote preconditions.
- Add `git-sfs status` and `git-sfs remotes` JSON output for automation.
- Add `git-sfs verify --rehash` and `--rehash-sample` for explicit cache-wide
  integrity audits.

### Improvements

- Default new cache bindings under the private Git directory so `git clean -x`
  does not remove unpushed cache objects.
- Preserve existing cache bindings during `setup`, including the old
  `.git-sfs/.cache` location when no `.git-sfs/cache` symlink exists.
- Make `add`, `import`, `mv`, `pull`, and byte-moving operations cancellable;
  interrupted writes leave no final partial cache object.
- Stage `push` uploads under a remote temp prefix and publish final remote
  objects only after the batch transfer and size verification pass.
- Stage `pull` downloads in cache-owned temp storage, then atomically adopt
  completed objects into the cache.
- Show rclone's own transfer progress for `push` and `pull`, and silence it
  with `--quiet`.
- Render rclone's full transfer progress in place by giving its stdout renderer
  a sized terminal instead of appending a new block for every refresh.
- Show elapsed status spinners while scanning, hashing, verifying, importing,
  moving, setup, and self-update phases are running.
- Skip downloading or hashing already-verified cache objects during ordinary
  pulls; writable cache objects are treated as unverified, hash-checked, and
  protected again.
- Keep `push`, `pull`, `status`, and `verify` scoped to the requested path
  rather than scanning or transferring unrelated siblings.
- Surface unreachable remotes as unavailable or unknown state instead of
  reporting an empty remote.
- Retry only rclone's temporary-error exit class; permanent backend failures now
  fail promptly.

### Bug Fixes

- Let prerelease binaries satisfy older `min_git_sfs_version` floors while
  correctly remaining below the matching final release.
- Refuse to convert files that are already tracked by Git when running
  `git-sfs add`.
- Let a freshly initialized repository run local verification without requiring
  a configured remote.
- Reject truncated or corrupt remote objects during remote integrity checks.
- Prevent `push` from overwriting a good remote object with a protected local
  object whose bytes no longer match its hash.
- Make `import --move` consume the source only after a verified cache object has
  been published, including cross-filesystem moves.
- Make `git-sfs mv` rewrite relative symlink targets when moving files across
  directory depths.
- Keep stale temp cleanup selective so one command does not remove another
  command's in-flight staging.

### Performance

- Use batched `rclone copy --files-from` transfers for push and pull.
- Make `-j` and `[settings].n_jobs` cap rclone transfer concurrency and pull's
  bounded adoption workers.
- Avoid a second complete disk read after pull unless `--verify` is requested.
- Query remote metadata by requested object prefixes instead of listing the
  entire remote for small scoped operations.
- Deduplicate work by object hash so identical file contents are stored,
  uploaded, and downloaded once.

### Documentation

- Replace rewrite-era documentation with stable contract, architecture,
  configuration, command, workflow, installation, and safety docs.
- Reset the changelog for the stable release line.

### Developers

- Build all four distributable Python wheels into `dist/` with `just build`
  on macOS; use `just rust-build` for the native Rust binary alone. Successful
  builds replace old artifacts, while failed builds preserve them.
- Add the Rust workspace, release archive builder, installer path, and CI checks
  for the maintained implementation.
- Publish semantic-version prerelease tags as non-latest GitHub prereleases and
  pin release-page install commands to the exact tag.
- Accept both static ELF and static PIE descriptions when validating portable
  Linux release binaries.
- Add the conformance harness for workflow parity, cancellation safety, cache
  mode behavior, lock contention, downgrade/round-trip behavior, and stable
  behavior coverage.

## v2.0.0-rc.12

### New Features

- Accept multiple `import` sources, including paths expanded by shell wildcards,
  placing each under its basename in the destination directory. Single files
  also accept existing directory destinations or a trailing slash to create a
  directory while keeping the source filename; explicit renaming still works.
- Add `import --dry-run` to preview copy/move mappings, file counts, and logical
  sizes without hashing, creating locks, or modifying source, cache, or
  destination files. The whole batch is validated before ingestion, rejecting
  duplicate destinations, existing files, blocked parents, and metadata paths.

## v2.0.0-rc.11

### Improvements

- Make `just build` produce all four macOS and manylinux wheels directly in
  `dist/` on a macOS host. Each wheel includes git-sfs and rclone; successful
  builds replace old distribution artifacts, while failed builds preserve them.
  Use `just rust-build` to build only the native Rust binary.

## v2.0.0-rc.10

### New Features

- Add Python wheels for `uv tool install git-sfs`, bundling both `git-sfs`
  and rclone for Linux and macOS on x86_64 and ARM64. Wheels include rclone's
  dependency license notices, corresponding sources, and rebuild instructions,
  and omit its optional cgo-based `cmount` integration.
  Upgrade both tools with `uv tool upgrade git-sfs`.

## v2.0.0-rc.9

### New Features

- Add optional `--dry-run` to `git sfs cache rm` and `git sfs cache prune`,
  listing selected cache objects and total logical bytes without changing
  files, permissions, or symlinks. Both commands still delete by default.

## v2.0.0-rc.8

### New Features

- Add `git sfs cache rm <path>...` to evict local bytes while preserving
  symlinks, and `git sfs cache prune` to remove objects unreferenced by the
  current repository working tree. Selection is validated before eviction;
  each removal is atomic and interrupted batches are safe to retry.
