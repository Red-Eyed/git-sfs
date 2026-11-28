#!/usr/bin/env bash

seed_filesystem_repo() {
  local repo="$1"
  local remote="$2"
  mkdir -p "$remote"
  init_repo "$repo" "$3"
  write_local_remote_config "$repo" "$remote"
  (
    cd "$repo"
    # Start from a normal repo state so later clones exercise the same tracked
    # symlinks users would commit and push through Git.
    git check-ignore -q .git-sfs/cache || fail ".git-sfs/cache must be ignored local state"
    git add .git-sfs/config.toml .gitignore
    git commit -qm "initialize git-sfs"
    mkdir -p data
    printf "train shard\n" > data/train-000.tar.zst
    git_sfs add data/train-000.tar.zst >/dev/null
    git add data/train-000.tar.zst
    git commit -qm "track train shard"
    git_sfs push >/dev/null

    mkdir -p data/validation
    printf "validation one\n" > data/validation/one.bin
    printf "validation two\n" > data/validation/two.bin
    git_sfs add data/validation >/dev/null
    git add data/validation
    git commit -qm "track validation shards"
    git_sfs push >/dev/null

    git diff --cached --stat >/dev/null
  )
}

assert_filesystem_seeded() {
  local repo="$1"
  local cache="$2"
  local remote="$3"
  local hash_train="$4"

  assert_symlink "$repo/data/train-000.tar.zst"
  [ -f "$(cache_file_for "$cache" "$hash_train")" ] || fail "missing cached train shard"
  [ -f "$remote/files/sha256/${hash_train:0:2}/$hash_train" ] || fail "missing remote train shard"
}

clone_and_pull_repo() {
  local src_repo="$1"
  local dst_repo="$2"
  local cache="$3"

  git clone -q "$src_repo" "$dst_repo"
  git_setup_user "$dst_repo"
  (
    cd "$dst_repo"
    git_sfs setup --cache "$cache" >/dev/null
    git_sfs pull >/dev/null
    git_sfs verify >/dev/null
  )
}

assert_clone_contents() {
  local repo="$1"
  assert_eq "$(cat "$repo/data/train-000.tar.zst")" "train shard" "full clone pull"
  assert_eq "$(cat "$repo/data/validation/one.bin")" "validation one" "full directory pull"
}

restore_selected_file() {
  local repo="$1"
  local cache="$2"
  local hash="$3"
  local path="$4"

  rm -f "$(cache_file_for "$cache" "$hash")"
  (
    cd "$repo"
    git_sfs pull "$path" >/dev/null
    git_sfs verify >/dev/null
  )
  [ -f "$(cache_file_for "$cache" "$hash")" ] || fail "selected file was not restored"
}

restore_selected_directory() {
  local repo="$1"
  local cache="$2"
  local hash_a="$3"
  local hash_b="$4"
  local path="$5"

  rm -f "$(cache_file_for "$cache" "$hash_a")" "$(cache_file_for "$cache" "$hash_b")"
  (
    cd "$repo"
    git_sfs pull "$path" >/dev/null
    git_sfs verify >/dev/null
  )
  [ -f "$(cache_file_for "$cache" "$hash_a")" ] || fail "selected directory file was not restored"
  [ -f "$(cache_file_for "$cache" "$hash_b")" ] || fail "selected directory file was not restored"
}

pull_with_configured_cache() {
  local src_repo="$1"
  local dst_repo="$2"
  local cache="$3"
  local path="$4"

  git clone -q "$src_repo" "$dst_repo"
  (
    cd "$dst_repo"
    git_sfs setup --cache "$cache" >/dev/null
    git_sfs pull "$path" >/dev/null
  )
}

pull_with_bound_cache() {
  local src_repo="$1"
  local dst_repo="$2"
  local cache="$3"
  local path="$4"

  git clone -q "$src_repo" "$dst_repo"
  (
    cd "$dst_repo"
    git_sfs setup --cache "$cache" >/dev/null
    git_sfs pull "$path" >/dev/null
  )
}

rebind_repo_cache() {
  local repo="$1"
  local cache="$2"
  local pull_path="${3:-__skip_pull__}"

  (
    cd "$repo"
    rm -f .git-sfs/cache
    git_sfs setup --cache "$cache" >/dev/null
    if [ "$pull_path" != "__skip_pull__" ]; then
      git_sfs pull "$pull_path" >/dev/null
    fi
    git_sfs verify >/dev/null
  )
}

assert_cache_populated() {
  local cache="$1"
  shift
  local hash
  for hash in "$@"; do
    [ -f "$(cache_file_for "$cache" "$hash")" ] || fail "cache move did not populate new cache"
  done
}

assert_path_arguments_scope_remote_commands() {
  local repo="$1"
  local cache="$2"
  local remote="$3"
  local hash_train="$4"
  local hash_valid="$5"
  local hash_metrics="$6"
  local train_cache valid_cache metrics_cache
  local train_remote valid_remote metrics_remote

  train_cache="$(cache_file_for "$cache" "$hash_train")"
  valid_cache="$(cache_file_for "$cache" "$hash_valid")"
  metrics_cache="$(cache_file_for "$cache" "$hash_metrics")"
  train_remote="$remote/files/sha256/${hash_train:0:2}/$hash_train"
  valid_remote="$remote/files/sha256/${hash_valid:0:2}/$hash_valid"
  metrics_remote="$remote/files/sha256/${hash_metrics:0:2}/$hash_metrics"

  (
    cd "$repo"
    local status_json
    status_json="$(git_sfs status --json data/validation)"
    assert_contains "$status_json" "data/validation/one.bin" "path-scoped status includes selected subtree"
    case "$status_json" in
      *"data/train-000.tar.zst"*) fail "path-scoped status leaked a sibling object" ;;
    esac

    rm -f "$train_cache"
    git_sfs verify data/validation >/dev/null
    if git_sfs verify . >/dev/null 2>&1; then
      fail "path-scoped verify should ignore only the missing sibling object"
    fi
    git_sfs pull data/train-000.tar.zst >/dev/null

    rm -f "$train_remote" "$valid_remote" "$metrics_remote"
    git_sfs push data/validation >/dev/null
    [ -f "$valid_remote" ] || fail "path-scoped push did not upload selected object"
    [ -f "$metrics_remote" ] || fail "path-scoped push did not upload selected subtree object"
    [ ! -f "$train_remote" ] || fail "path-scoped push leaked a sibling object"
    git_sfs push data/train-000.tar.zst >/dev/null

    rm -f "$train_cache" "$valid_cache" "$metrics_cache"
    git_sfs pull data/validation >/dev/null
    [ -f "$valid_cache" ] || fail "path-scoped pull did not restore selected object"
    [ -f "$metrics_cache" ] || fail "path-scoped pull did not restore selected subtree object"
    [ ! -f "$train_cache" ] || fail "path-scoped pull leaked a sibling object"
    git_sfs pull data/train-000.tar.zst >/dev/null
  )
}

assert_tmp_cleanup_is_pull_scoped_before_lock() {
  local repo="$1"
  local cache="$2"
  local stale="$cache/tmp/stale-before-pull"
  local lock_path="$cache/locks/pull.lock"
  local pull_pid

  mkdir -p "$cache/tmp" "$cache/locks"
  printf "abandoned scratch\n" > "$stale"
  touch -t 200001010000 "$stale"

  (
    cd "$repo"
    git_sfs status data/validation >/dev/null
    [ -f "$stale" ] || fail "status must not purge tmp"
    git_sfs verify data/validation >/dev/null
    [ -f "$stale" ] || fail "verify must not purge tmp"
    git_sfs push data/validation >/dev/null
    [ -f "$stale" ] || fail "push must not purge tmp"
  )

  mkdir -p "$lock_path"
  printf 'pid: %s\n' "$$" > "$lock_path/owner"
  (
    cd "$repo"
    git_sfs pull data/train-000.tar.zst >/dev/null
  ) &
  pull_pid="$!"

  for _ in 1 2 3 4 5 6 7 8 9 10; do
    [ ! -e "$stale" ] && break
    sleep 0.1
  done
  if [ -e "$stale" ]; then
    rm -rf "$lock_path"
    wait "$pull_pid" || true
    fail "pull must purge stale tmp before waiting on pull.lock"
  fi

  rm -rf "$lock_path"
  wait "$pull_pid"
}


scenario_filesystem_workflows() {
  note "exercise documented filesystem workflows"
  local repo_a="$WORK/repo-a"
  local repo_b="$WORK/repo-b"
  local repo_c="$WORK/repo-c"
  local repo_d="$WORK/repo-d"
  local cache_a="$WORK/cache-a"
  local cache_b="$WORK/cache-b"
  local shared_cache="$WORK/shared-cache"
  local temp_cache="$WORK/temp-cache"
  local remote="$REMOTE_ROOT/filesystem"
  local hash_train hash_valid hash_metrics

  seed_filesystem_repo "$repo_a" "$remote" "$cache_a"

  hash_train="$(hash_from_link "$repo_a" "data/train-000.tar.zst")"
  hash_valid="$(hash_from_link "$repo_a" "data/validation/one.bin")"
  hash_metrics="$(hash_from_link "$repo_a" "data/validation/two.bin")"
  assert_filesystem_seeded "$repo_a" "$cache_a" "$remote" "$hash_train"

  # A fresh clone with an empty cache should be able to materialize everything
  # from the committed symlinks plus the configured remote.
  clone_and_pull_repo "$repo_a" "$repo_b" "$cache_b"
  assert_clone_contents "$repo_b"

  # Removing one cached object should only require fetching that object again.
  restore_selected_file "$repo_b" "$cache_b" "$hash_train" "data/train-000.tar.zst"

  # Pulling a directory should repopulate only the files needed under that path.
  restore_selected_directory "$repo_b" "$cache_b" "$hash_valid" "$hash_metrics" "data/validation/"

  # The clone binds a cache during setup, then pulls through the repo-local symlink.
  pull_with_configured_cache "$repo_a" "$repo_c" "$temp_cache" "data/train-000.tar.zst"
  [ -f "$(cache_file_for "$temp_cache" "$hash_train")" ] || fail "temporary cache pull failed"
  [ ! -f "$(cache_file_for "$temp_cache" "$hash_valid")" ] || fail "selected pull must not restore sibling objects"

  # A shared cache binding should work the same way for a brand-new clone.
  pull_with_bound_cache "$repo_a" "$repo_d" "$shared_cache" "data/train-000.tar.zst"
  [ -f "$(cache_file_for "$shared_cache" "$hash_train")" ] || fail "shared cache pull failed"

  # Re-pointing an existing repo at a new cache should be safe and should not
  # require any hidden state beyond the tracked symlinks and remote bytes.
  rebind_repo_cache "$repo_b" "$shared_cache" "."
  assert_cache_populated "$shared_cache" "$hash_train" "$hash_valid" "$hash_metrics"
  rebind_repo_cache "$repo_b" "$shared_cache"

  # A missing object in the replacement cache should still be recoverable from
  # the remote without disturbing the rest of the cache.
  restore_selected_file "$repo_b" "$shared_cache" "$hash_train" "data/train-000.tar.zst"

  # Every remote-aware command with a path argument must stay scoped to that
  # subtree instead of observing, uploading, verifying, or restoring siblings.
  assert_path_arguments_scope_remote_commands \
    "$repo_b" "$shared_cache" "$remote" "$hash_train" "$hash_valid" "$hash_metrics"

  # Pull is the only command that cleans stale tmp entries, and it does so
  # before waiting on pull.lock. The cleanup is selective so live staging from
  # other commands is not targeted.
  assert_tmp_cleanup_is_pull_scoped_before_lock "$repo_b" "$shared_cache"

  # Default verify is presence-only: if the files still exist in cache and on
  # remote, it should pass without recalculating hashes. Integrity mode should
  # then catch the same corruption explicitly.
  chmod u+w "$(cache_file_for "$shared_cache" "$hash_train")" "$remote/files/sha256/${hash_train:0:2}/$hash_train"
  printf "corrupt cache bytes\n" > "$(cache_file_for "$shared_cache" "$hash_train")"
  printf "corrupt remote bytes\n" > "$remote/files/sha256/${hash_train:0:2}/$hash_train"
  chmod a-w "$(cache_file_for "$shared_cache" "$hash_train")" "$remote/files/sha256/${hash_train:0:2}/$hash_train"
  (
    cd "$repo_b"
    git_sfs verify data/train-000.tar.zst >/dev/null
    if git_sfs verify --with-integrity data/train-000.tar.zst >/dev/null 2>&1; then
      fail "verify --with-integrity should fail for corrupt cache and remote files"
    fi
  )
  # Human output is free under contract-only parity, so the detection is pinned
  # by the non-zero exit above and the consequence by filesystem state here:
  # verify reports corruption, it never repairs or removes the object it found.
  assert_eq "$(cat "$(cache_file_for "$shared_cache" "$hash_train")")" \
    "corrupt cache bytes" "verify leaves the corrupt cache file untouched"

}

scenario_import_workflows() {
  note "exercise import workflows"
  local repo="$WORK/repo-import"
  local cache="$WORK/cache-import"
  local remote="$REMOTE_ROOT/import"
  local outside="$WORK/outside"
  local src_hash

  mkdir -p "$remote" "$outside"
  init_repo "$repo" "$cache"
  write_local_remote_config "$repo" "$remote"
  (
    cd "$repo"
    git add .git-sfs/config.toml .gitignore
    git commit -qm "initialize import repo"
  )

  mkdir -p "$outside/dataset/sub"
  printf "large payload\n" > "$outside/dataset/sub/blob.bin"
  (
    cd "$repo"
    git_sfs import --move "$outside/dataset" data/dataset >/dev/null
    git add data/dataset
    git commit -qm "track imported dataset"
    git_sfs push >/dev/null
  )
  [ ! -e "$outside/dataset" ] || fail "import should move the source tree"
  assert_eq "$(cat "$repo/data/dataset/sub/blob.bin")" "large payload" "imported dataset content"

  mkdir -p "$outside/follow"
  printf "resolved content\n" > "$outside/source.bin"
  ln -s "$outside/source.bin" "$outside/follow/source-link.bin"
  (
    cd "$repo"
    git_sfs import --move -L "$outside/follow" data/followed >/dev/null
    git add data/followed
    git commit -qm "track followed imports"
    git_sfs push >/dev/null
  )
  [ ! -e "$outside/follow/source-link.bin" ] || fail "followed source symlink should be consumed"
  assert_eq "$(cat "$repo/data/followed/source-link.bin")" "resolved content" "followed import content"

  src_hash="$(hash_from_link "$repo" "data/followed/source-link.bin")"
  [ -f "$remote/files/sha256/${src_hash:0:2}/$src_hash" ] || fail "import push missing remote file"
  assert_import_batch_preview "$repo" "$outside"
}

assert_import_batch_preview() {
  local repo="$1"
  local outside="$2"
  mkdir -p "$outside/batch"
  printf 'one' > "$outside/batch/a.zip"
  printf 'two!' > "$outside/batch/with spaces.zip"
  (
    cd "$repo" || exit
    local preview
    preview="$("$INSTALL_DIR/git-sfs" import --dry-run --move "$outside/batch"/*.zip data/batch/)"
    assert_contains "$preview" "would move $outside/batch/a.zip -> data/batch/a.zip (3 B)" "import preview shows first mapping"
    assert_contains "$preview" "with spaces.zip -> data/batch/with spaces.zip (4 B)" "import preview preserves spaces"
    assert_contains "$preview" '2 file(s), 7 B total; no files changed' "import preview totals metadata sizes"
    local large_output
    dd if=/dev/zero of="$outside/large.bin" bs=1536 count=1 2>/dev/null
    large_output="$("$INSTALL_DIR/git-sfs" import --dry-run "$outside/large.bin" data/large.bin)"
    assert_contains "$large_output" '(1.5 KiB)' "import preview humanizes individual sizes"
    assert_contains "$large_output" '1 file(s), 1.5 KiB total' "import preview humanizes total"
    large_output="$("$INSTALL_DIR/git-sfs" import "$outside/large.bin" data/large.bin)"
    assert_contains "$large_output" '1 file(s), 1.5 KiB total' "import execution totals cached bytes"
    rm data/large.bin
    [ ! -e data/batch ] || fail "import preview created destination directory"
    [ -f "$outside/batch/a.zip" ] || fail "import preview moved source"
    [ -f "$outside/batch/with spaces.zip" ] || fail "import preview moved spaced source"
    assert_eq "$(git_sfs import --quiet --dry-run "$outside/batch"/*.zip data/batch/)" '' "quiet import preview"
    git_sfs import --move "$outside/batch"/*.zip data/batch/ >/dev/null
    assert_eq "$(cat data/batch/a.zip)" 'one' "batch import first contents"
    assert_eq "$(cat 'data/batch/with spaces.zip')" 'two!' "batch import spaced contents"
    [ ! -e "$outside/batch/a.zip" ] || fail "batch move retained source"

    printf 'single file' > "$outside/single.txt"
    git_sfs import "$outside/single.txt" data/single/ >/dev/null
    assert_eq "$(cat data/single/single.txt)" 'single file' "single import into new directory"
    [ -f "$outside/single.txt" ] || fail "copy import consumed source"
  )
}

scenario_rclone_workflow() {
  note "exercise rclone workflow"
  local repo="$WORK/repo-rclone"
  local clone="$WORK/repo-rclone-clone"
  local cache="$WORK/cache-rclone"
  local clone_cache="$WORK/cache-rclone-clone"
  local remote_root="$REMOTE_ROOT/rclone"

  mkdir -p "$remote_root"
  init_repo "$repo" "$cache"
  write_local_remote_config "$repo" "$remote_root"
  (
    cd "$repo"
    git add .git-sfs/config.toml .gitignore
    git commit -qm "initialize rclone repo"
    mkdir -p data/nested
    printf "one\n" > data/one.bin
    printf "two\n" > data/nested/two.bin
    git_sfs add data >/dev/null
    git add data
    git commit -qm "track data for rclone"
    git_sfs push >/dev/null
    git_sfs verify >/dev/null
  )

  # The clone path mirrors the documented user workflow: clone with Git, bind a
  # local cache, then materialize tracked files from the remote.
  git clone -q "$repo" "$clone"
  (
    cd "$clone"
    git_sfs setup --cache "$clone_cache" >/dev/null
    git_sfs pull data/ >/dev/null
    git_sfs verify >/dev/null
    git_sfs verify >/dev/null
  )
  assert_eq "$(cat "$clone/data/one.bin")" "one" "rclone roundtrip file one"
  assert_eq "$(cat "$clone/data/nested/two.bin")" "two" "rclone roundtrip file two"
}

scenario_move_safety() {
  note "move safety and command reports"
  local repo="$FIXTURE_ROOT/move-safety"
  local cache="$WORK/move-safety-cache"
  init_repo "$repo" "$cache"
  (
    cd "$repo"
    mkdir -p data/nested
    printf 'dataset bytes' > data/nested/source.bin
    git_sfs add data
    local hash output
    hash="$(hash_from_link "$repo" data/nested/source.bin)"
    output="$("$INSTALL_DIR/git-sfs" mv data/nested/source.bin renamed.bin)"
    assert_contains "$output" 'moved data/nested/source.bin -> renamed.bin' "move reports the new location"
    [ ! -L data/nested/source.bin ] || fail "move left the old symlink"
    assert_eq "$(cat renamed.bin)" 'dataset bytes' "file move preserves readable bytes"
    assert_eq "$(resolve_symlink_target renamed.bin)" "$(cache_file_for "$cache" "$hash")" "file move retargets the cache link"
    printf 'keep destination' > occupied.bin
    if git_sfs mv renamed.bin occupied.bin >/dev/null 2>&1; then
      fail "move overwrote an occupied destination"
    fi
    assert_eq "$(cat occupied.bin)" 'keep destination' "rejected move preserves destination"
    assert_eq "$(cat renamed.bin)" 'dataset bytes' "rejected move preserves source"
    if git_sfs mv occupied.bin untracked-target.bin >/dev/null 2>&1; then
      fail "move accepted an unmanaged regular file"
    fi
    assert_eq "$(cat occupied.bin)" 'keep destination' "unmanaged move preserves source"
    [ ! -e untracked-target.bin ] || fail "unmanaged move created a destination"
    if git_sfs mv absent.bin missing-target.bin >/dev/null 2>&1; then
      fail "move accepted a missing source"
    fi
    [ ! -e missing-target.bin ] || fail "missing source move created a destination"
    if git_sfs mv "$(cache_file_for "$cache" "$hash")" outside-target.bin >/dev/null 2>&1; then
      fail "move accepted a source outside the repository"
    fi
    assert_eq "$(cat renamed.bin)" 'dataset bytes' "rejected external move preserves cached bytes"
    [ ! -e outside-target.bin ] || fail "external move created a destination"
    git_sfs mv renamed.bin data/nested/restored.bin
    git_sfs mv data relocated
    assert_eq "$(cat relocated/nested/restored.bin)" 'dataset bytes' "directory move preserves readable bytes"
    assert_eq "$(hash_from_link "$repo" relocated/nested/restored.bin)" "$hash" "directory move preserves object identity"
    git_sfs verify relocated >/dev/null
    local incoming cached
    incoming="$WORK/move-safety-incoming.bin"
    cached="$(cache_file_for "$cache" "$hash")"
    printf 'dataset bytes' > "$incoming"
    chmod u+w "$cached"
    printf 'corrupt' > "$cached"
    if output="$("$INSTALL_DIR/git-sfs" import --move "$incoming" recovered.bin 2>&1)"; then
      fail "move import accepted a corrupt existing cache object"
    fi
    assert_contains "$output" 'corrupt' "import reports the corrupt cache object"
    assert_eq "$(cat "$incoming")" 'dataset bytes' "failed import preserves the valid source"
    [ ! -L recovered.bin ] || fail "failed import published a destination"
    assert_eq "$(cat "$cached")" 'corrupt' "failed import leaves existing cache bytes untouched"
    printf 'dataset bytes' > "$cached"
    chmod a-w "$cached"
    git_sfs import --move "$incoming" recovered.bin
    [ ! -e "$incoming" ] || fail "successful retry did not consume the source"
    assert_eq "$(cat recovered.bin)" 'dataset bytes' "import retries after repairing the cache"
    output="$(git_sfs remotes --json)"
    assert_contains "$output" '"remotes"' "remotes exposes machine-readable output"
    output="$(git_sfs help)"
    assert_contains "$output" 'Usage:' "help remains reachable as a command"
    output="$(git_sfs llms-txt)"
    assert_contains "$output" '# git-sfs' "embedded reference remains available"
  )
}

assert_doctor_failure() {
  local expected="$1"
  shift
  local output
  if output="$(git_sfs doctor "$@" 2>&1)"; then
    fail "doctor accepted an invalid setup: $expected"
  fi
  assert_contains "$output" 'FAIL' "doctor identifies the failed check"
  assert_contains "$output" "$expected" "doctor explains the setup failure"
}

scenario_doctor_failures() {
  note "doctor diagnoses invalid configuration and cache bindings"
  (
    local outside
    outside="$(mktemp -d)"
    trap 'rmdir "$outside"' EXIT
    cd "$outside"
    assert_doctor_failure 'not a git repository'
  )
  local repo="$FIXTURE_ROOT/doctor-failures"
  local cache="$WORK/doctor-failures-cache"
  local remote="$REMOTE_ROOT/doctor-failures"
  mkdir -p "$remote"
  init_repo "$repo" "$cache"
  write_local_remote_config "$repo" "$remote"
  (
    cd "$repo"
    git_sfs doctor >/dev/null
    mv .git-sfs/config.toml "$WORK/doctor-valid.toml"
    assert_doctor_failure 'config file not found'
    printf 'version = "unfinished\n' > .git-sfs/config.toml
    assert_doctor_failure 'TOML'
    cp "$WORK/doctor-valid.toml" .git-sfs/config.toml
    git config core.symlinks false
    assert_doctor_failure 'core.symlinks is false'
    git config core.symlinks invalid
    assert_doctor_failure 'git config failed'
    git config core.symlinks true
    assert_doctor_failure 'not configured' --remote absent
    printf '\nmin_rclone_version = "9999.0.0"\n' >> .git-sfs/config.toml
    assert_doctor_failure 'rclone version'
    cp "$WORK/doctor-valid.toml" .git-sfs/config.toml
    printf '\nmin_rclone_version = "1.0.0"\n' >> .git-sfs/config.toml
    git_sfs doctor >/dev/null
    local git_only="$WORK/doctor-git-only"
    mkdir -p "$git_only"
    ln -s "$(command -v git)" "$git_only/git"
    PATH="$git_only" assert_doctor_failure 'rclone not found on PATH'
    write_rclone_config "$repo" local "$remote" missing-rclone.conf
    assert_doctor_failure 'file not found'
    write_rclone_config "$repo" unconfigured "$remote" "$WORK/rclone-local.conf"
    assert_doctor_failure 'remote backend'
    write_rclone_config "$repo" local "$remote/absent" "$WORK/rclone-local.conf"
    assert_doctor_failure 'remote path'
    cp "$WORK/doctor-valid.toml" .git-sfs/config.toml
    mv .git-sfs/cache .git-sfs/cache.saved
    assert_doctor_failure 'cache'
    printf 'not a directory' > "$WORK/doctor-cache-file"
    ln -s "$WORK/doctor-cache-file" .git-sfs/cache
    assert_doctor_failure 'not a directory'
    rm .git-sfs/cache
    mv .git-sfs/cache.saved .git-sfs/cache
    git_sfs doctor >/dev/null
  )
}

scenario_cache_eviction() {
  note "cache eviction and pull restoration"
  local repo="$FIXTURE_ROOT/cache-eviction"
  local cache="$WORK/cache-eviction"
  local remote="$REMOTE_ROOT/cache-eviction"
  mkdir -p "$remote"
  init_repo "$repo" "$cache"
  write_local_remote_config "$repo" "$remote"
  (
    cd "$repo"
    mkdir -p data
    printf 'shared bytes\n' > data/first.bin
    cp data/first.bin copy.bin
    printf 'orphan bytes\n' > orphan.bin
    local output
    output="$("$INSTALL_DIR/git-sfs" add data copy.bin orphan.bin)"
    assert_contains "$output" '3 file(s), 39 B total' "add totals destination files"
    output="$("$INSTALL_DIR/git-sfs" push)"
    assert_contains "$output" '2 file(s) to remote, 26 B total' "push totals unique objects"
    local shared_hash orphan_hash target
    shared_hash="$(hash_from_link "$repo" data/first.bin)"
    orphan_hash="$(hash_from_link "$repo" orphan.bin)"
    target="$(readlink data/first.bin)"
    git add .git-sfs .gitignore data copy.bin orphan.bin
    git commit -qm 'track eviction fixture'
    local revision
    revision="$(git rev-parse HEAD)"
    local preview shared_size orphan_size
    shared_size="$(wc -c < data/first.bin | tr -d ' ')"
    preview="$("$INSTALL_DIR/git-sfs" cache rm --dry-run data copy.bin)"
    assert_contains "$preview" "$shared_hash" "rm preview names selected object"
    assert_contains "$preview" "1 object(s), $shared_size B total; no files removed" "rm preview counts shared bytes once"
    assert_eq "$(cat copy.bin)" 'shared bytes' "rm dry run preserves bytes"
    assert_eq "$(readlink data/first.bin)" "$target" "rm dry run preserves symlink"
    assert_eq "$(git_sfs cache rm --dry-run data copy.bin)" '' "quiet rm preview"
    output="$("$INSTALL_DIR/git-sfs" cache rm data copy.bin)"
    assert_contains "$output" '1 object(s) evicted or already absent, 13 B total' "eviction totals shared objects once"
    assert_symlink data/first.bin
    assert_symlink copy.bin
    assert_eq "$(readlink data/first.bin)" "$target" "eviction preserves target"
    [ ! -e "$(cache_file_for "$cache" "$shared_hash")" ] || fail "rm retained bytes"
    git_sfs cache rm data
    output="$("$INSTALL_DIR/git-sfs" pull --verify data)"
    assert_contains "$output" '1 file(s) from remote, 13 B total' "pull totals restored objects"
    assert_eq "$(cat copy.bin)" 'shared bytes' "pull restores shared object"
    [ -z "$(git status --porcelain)" ] || fail "cache rm changed tracked state"
    rm orphan.bin
    printf 'unstaged bytes\n' > unstaged.bin
    git_sfs add unstaged.bin
    orphan_size="$(wc -c < "$(cache_file_for "$cache" "$orphan_hash")" | tr -d ' ')"
    preview="$("$INSTALL_DIR/git-sfs" cache prune --dry-run)"
    assert_contains "$preview" "$orphan_hash" "prune preview names orphan"
    assert_contains "$preview" "1 object(s), $orphan_size B total; no files removed" "prune preview reports orphan size"
    [ -f "$(cache_file_for "$cache" "$orphan_hash")" ] || fail "prune dry run removed orphan"
    git_sfs cache prune
    [ ! -e "$(cache_file_for "$cache" "$orphan_hash")" ] || fail "prune retained orphan"
    assert_eq "$(cat data/first.bin)" 'shared bytes' "prune protects references"
    assert_eq "$(cat unstaged.bin)" 'unstaged bytes' "prune protects unstaged links"
    git_sfs cache prune
    preview="$("$INSTALL_DIR/git-sfs" cache prune --dry-run)"
    assert_contains "$preview" "0 object(s), 0 B total; no files removed" "empty prune preview"
    git checkout "$revision" -- orphan.bin
    git_sfs pull --verify orphan.bin
    assert_eq "$(cat orphan.bin)" 'orphan bytes' "pull restores pruned history"
    git_sfs verify
  )
}
