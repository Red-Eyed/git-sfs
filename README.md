# git-sfs

[![CI](https://github.com/Red-Eyed/git-sfs/actions/workflows/ci.yml/badge.svg)](https://github.com/Red-Eyed/git-sfs/actions/workflows/ci.yml)
[![Coverage](https://raw.githubusercontent.com/Red-Eyed/git-sfs/coverage-badge/coverage.svg)](https://github.com/Red-Eyed/git-sfs/actions/workflows/coverage.yml)
[![PyPI](https://img.shields.io/pypi/v/git-sfs)](https://pypi.org/project/git-sfs/)
[![Docs](https://img.shields.io/badge/docs-reference-blue)](docs/README.md)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

**SFS** stands for **Symbolic File Storage** — like Git LFS, but instead of large file pointers it uses plain symlinks that Git already understands natively.

`git-sfs` keeps large files — datasets, model checkpoints, media archives — out of
Git while Git tracks exactly where they belong.

```text
Git tracks symlinks.
git-sfs stores file bytes.
rclone moves files.
```

No LFS server. No database. No pointer files. Git commits normal symlinks;
the bytes live in a local content-addressed cache and sync to any rclone remote.

Use it when you want a repo that stays fast and cloneable, large files addressed
by SHA-256 hash, a remote you can inspect with `rclone ls`, and CI that fails
loudly when referenced files are missing.

## Install

Install from [PyPI](https://pypi.org/project/git-sfs/) with uv:

```sh
uv tool install git-sfs
```

Prebuilt wheels bundle both `git-sfs` and `rclone` for macOS and Linux on ARM64
and x86_64. Upgrade both with `uv tool upgrade git-sfs`.

See the [installation guide](docs/installation.md) for prereleases, proxies,
and other installation methods.

## Quick start

Configure the bundled rclone with `rclone config` before syncing files.
See [remote setup](docs/remotes.md) for instructions.

```sh
git-sfs init                    # create .git-sfs/config.toml
# edit config.toml: set remote backend, path, rclone config
git-sfs setup                   # bind local cache
git-sfs add data/               # hash files, replace with symlinks
git add .git-sfs/config.toml data/
git commit -m "track datasets"
git-sfs push                    # upload to remote
```

On another machine:

```sh
git clone <repo> && cd <repo>
git-sfs setup
git-sfs pull                    # download from remote
```

Files under `data/` open normally through symlinks.

## Documentation

- [Concepts](docs/concepts.md)
- [Installation](docs/installation.md)
- [Commands](docs/commands.md)
- [Configuration](docs/configuration.md)
- [Remotes](docs/remotes.md)
- [Workflows](docs/workflows.md)
- [Safety](docs/safety.md)
- [Development](docs/development.md)
