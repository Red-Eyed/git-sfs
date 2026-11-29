//! The cache: content-addressed, write-once, read-only-after-storage.
//!
//! **Never stages in the OS-wide temp directory.** Every write goes through
//! `tempfile::Builder::tempfile_in`, pointed at the cache's own `tmp/`
//! (`domain::cache_layout::tmp_dir`), never the bare `NamedTempFile::new()`
//! that defaults to `std::env::temp_dir()`. A cache write that depends on
//! system `/tmp` having room is a real outage: a full system `/tmp` on a
//! shared machine has taken git-sfs down before even though the cache itself,
//! on a different filesystem, had plenty of space.

use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::time::SystemTime;

use camino::{Utf8Path, Utf8PathBuf};
use thiserror::Error;

use crate::cancel::Cancel;
use crate::domain::cache_layout::{object_path, tmp_dir};
use crate::domain::hash::{ALGORITHM, Sha256};
use crate::error::Error;

use super::cancellable_io::{Cancellable, is_canceled};
use super::hashing;

/// Proof that a hash's bytes are, at time of construction, accepted in the
/// cache.
///
/// No public constructor and no public fields: the only way to obtain one is
/// through a store operation. Protected objects downloaded without explicit
/// verification are trusted on rclone's successful transfer result; callers
/// that require byte-level proof must request a rehash.
///
/// This proves "accepted at construction", not "unchanged now": another
/// process can still chmod or truncate the file after this value is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheEntry {
    hash: Sha256,
    // `path` is derived solely from `hash` and the store root, so it is not
    // stored -- keeping the type to exactly the fields that can vary would
    // otherwise invite two copies of the same information to drift apart.
}

/// Whether a downloaded object is accepted from the remote as-is or checked
/// against the SHA-256 encoded in its destination path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DownloadVerification {
    /// Trust rclone's successful transfer and publish without reading the bytes.
    #[default]
    TrustRemote,
    /// Re-read the complete download and reject a SHA-256 mismatch.
    VerifySha256,
}

/// Removes stale top-level files from `<cache_root>/tmp`, returning how many
/// entries were removed.
///
/// This is deliberately selective: `tmp/` is where live writes stage, and
/// add/import/push/pull can run under different locks. Directories are left
/// alone because their own mtime does not prove every child is stale.
///
/// # Errors
///
/// Returns [`StoreError::Io`] if the tmp directory cannot be created, listed,
/// chmod'd, or if a stale file cannot be removed.
pub fn purge_stale_tmp_files(
    cache_root: &Utf8Path,
    older_than: SystemTime,
) -> Result<usize, StoreError> {
    let tmp = tmp_dir(cache_root);
    std::fs::create_dir_all(&tmp).map_err(|source| StoreError::Io {
        path: tmp.clone(),
        source,
    })?;
    set_dir_mode(&tmp, 0o755)?;

    let mut removed = 0usize;
    for entry in std::fs::read_dir(&tmp).map_err(|source| StoreError::Io {
        path: tmp.clone(),
        source,
    })? {
        let entry = entry.map_err(|source| StoreError::Io {
            path: tmp.clone(),
            source,
        })?;
        let Ok(path) = Utf8PathBuf::from_path_buf(entry.path()) else {
            continue;
        };
        if remove_if_stale_tmp_file(&path, older_than)? {
            removed += 1;
        }
    }
    Ok(removed)
}

fn remove_if_stale_tmp_file(path: &Utf8Path, older_than: SystemTime) -> Result<bool, StoreError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(StoreError::Io {
                path: path.to_owned(),
                source,
            });
        }
    };
    let file_type = metadata.file_type();
    if !(file_type.is_file() || file_type.is_symlink()) {
        return Ok(false);
    }
    let Ok(modified) = metadata.modified() else {
        return Ok(false);
    };
    if modified > older_than {
        return Ok(false);
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(StoreError::Io {
            path: path.to_owned(),
            source,
        }),
    }
}

fn set_dir_mode(path: &Utf8Path, mode: u32) -> Result<(), StoreError> {
    let mut perms = std::fs::metadata(path)
        .map_err(|source| StoreError::Io {
            path: path.to_owned(),
            source,
        })?
        .permissions();
    perms.set_mode(mode);
    std::fs::set_permissions(path, perms).map_err(|source| StoreError::Io {
        path: path.to_owned(),
        source,
    })
}

impl CacheEntry {
    /// The hash this entry proves is accepted in the cache.
    #[must_use]
    pub fn hash(&self) -> Sha256 {
        self.hash
    }
}

/// Why a [`Store`] operation failed.
#[derive(Debug, Error)]
pub enum StoreError {
    /// An I/O operation failed for a reason other than "the object is absent".
    /// A permission-denied `stat` on a cache object is not the same fact as the
    /// object not existing, and this variant keeps the two from being
    /// conflated at the type level.
    #[error("{path}: {source}")]
    Io {
        /// The path the failing operation was on.
        path: Utf8PathBuf,
        /// The underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// The bytes at `path` do not hash to the name they are stored under.
    /// Corrupt, not missing.
    #[error("cached object corrupt: {path} does not hash to its own name (want {want}, got {got})")]
    HashMismatch {
        /// The corrupt object's path.
        path: Utf8PathBuf,
        /// The hash the object is supposed to have.
        want: Sha256,
        /// The hash its actual bytes produce.
        got: Sha256,
    },
    /// The caller asked to stop.
    #[error("canceled")]
    Canceled,
}

impl From<StoreError> for Error {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::Io { .. } => Error::Unavailable(err.to_string()),
            StoreError::HashMismatch { .. } => Error::Integrity(err.to_string()),
            StoreError::Canceled => Error::Canceled,
        }
    }
}

/// The cache: a content-addressed object store.
pub trait Store {
    /// Where `hash`'s object lives, whether or not it currently exists.
    fn object_path(&self, hash: Sha256) -> Utf8PathBuf;

    /// Whether `hash` is present and accepted by the configured trust policy.
    ///
    /// Three outcomes, not two: `Ok(None)` means genuinely absent;
    /// `Ok(Some(_))` means present and accepted. Read-only objects are trusted
    /// without re-hashing, including pull downloads accepted from rclone;
    /// writable objects are hash-verified and protected in place. `Err` means
    /// the question could not be answered. A caller that cannot reach the cache
    /// must never mistake that for an empty cache.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] if presence could not be determined, and
    /// [`StoreError::HashMismatch`] if an object exists at the path but its
    /// writable content does not match `hash` — corrupt, not absent.
    fn verified(&self, hash: Sha256, cancel: &Cancel) -> Result<Option<CacheEntry>, StoreError>;

    /// Force-hash `hash`'s local bytes, returning `None` only when the object
    /// is confirmed absent.
    ///
    /// This is the expensive local half of `verify --with-integrity`.
    /// Ordinary commands use [`Store::verified`], which can trust read-only
    /// objects without re-reading them.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::HashMismatch`] if the bytes do not hash to
    /// `hash`, [`StoreError::Io`] if presence could not be determined, and
    /// [`StoreError::Canceled`] if `cancel` fires.
    fn rehash_object(
        &self,
        hash: Sha256,
        cancel: &Cancel,
    ) -> Result<Option<CacheEntry>, StoreError>;

    /// `hash`'s local cache size, or `None` if it is absent.
    ///
    /// This is a metadata query for `status`, not an integrity check: it
    /// deliberately does not hash bytes or repair writable objects.
    /// Commands that need trustworthy bytes use [`Store::verified`] instead.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] if the size could not be determined for a
    /// reason other than absence.
    fn object_size(&self, hash: Sha256) -> Result<Option<u64>, StoreError>;

    /// Every valid hash-named object currently present in the cache.
    ///
    /// Used by `verify` for orphan reporting only. Invalid names are ignored:
    /// they are not reachable by git-sfs symlinks and cannot be acted on as
    /// content-addressed objects.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] if the object tree cannot be listed.
    fn object_hashes(&self) -> Result<Vec<Sha256>, StoreError>;

    /// Bytes available on the filesystem that stores this cache.
    ///
    /// Used by `pull` before downloads, so the command fails before rclone
    /// starts writing when the cache volume is known not to have enough room.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] if the filesystem capacity could not be
    /// determined.
    fn available_bytes(&self) -> Result<u64, StoreError>;

    /// Copies `source`'s bytes into the store under `hash`, verifying the
    /// written bytes before the object becomes visible at its final path.
    /// A no-op if `hash` is already present and verified.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::HashMismatch`] if `source`'s content does not
    /// actually hash to `hash`; the object is never published in that case.
    /// Returns [`StoreError::Io`] for any other failure, and
    /// [`StoreError::Canceled`] if `cancel` fires mid-copy.
    fn store(
        &self,
        source: &Utf8Path,
        hash: Sha256,
        cancel: &Cancel,
    ) -> Result<CacheEntry, StoreError>;

    /// Moves `source`'s bytes into the store under `hash` — `import --move`'s
    /// primitive. `source` is consumed on success: it no
    /// longer exists at its original path.
    ///
    /// `source` is hash-verified **before** it is touched. Verifying first
    /// means a mismatch leaves `source` exactly where the caller left it.
    ///
    /// Prefers a same-filesystem `rename` (cheap, and safe post-verify since
    /// a rename cannot alter content) and falls back to copy-then-remove on
    /// [`io::ErrorKind::CrossesDevices`]. The fallback re-verifies the copy
    /// at its staging path before removing `source`, since a copy — unlike a
    /// rename — can be corrupted in transit; `source` only disappears once
    /// the bytes that will replace it are confirmed good.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::HashMismatch`] if `source`'s content does not
    /// hash to `hash`, [`StoreError::Io`] for any other failure, and
    /// [`StoreError::Canceled`] if `cancel` fires mid-operation. In every
    /// error case `source` is left intact.
    fn adopt(
        &self,
        source: &Utf8Path,
        hash: Sha256,
        cancel: &Cancel,
    ) -> Result<CacheEntry, StoreError>;

    /// Atomically unlinks `hash`'s object if it exists, without truncating bytes
    /// or changing permissions. Already-open readers retain the complete object.
    ///
    /// This is intentionally a blunt cache-object primitive for `pull`'s
    /// pre-download cleanup of known-untrusted bytes. Callers must decide the
    /// policy before invoking it; a store cannot tell whether the caller has a
    /// remote source ready to repair the object.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] if an existing object could not be removed.
    fn remove_object(&self, hash: Sha256) -> Result<(), StoreError>;
}

/// Cache operations used specifically to publish completed pull downloads.
///
/// Pull can either trust rclone or request the same full verification used by
/// [`Store::adopt`]. Implementations must publish atomically so an incomplete
/// object is never visible at its final cache path.
pub trait PullStore: Store + Sync {
    /// Moves one completed download into the cache according to `verification`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::HashMismatch`] when verification is requested and
    /// the bytes do not match `hash`, [`StoreError::Io`] when publication
    /// fails, or [`StoreError::Canceled`] when cancellation is observed.
    fn accept_download(
        &self,
        source: &Utf8Path,
        hash: Sha256,
        verification: DownloadVerification,
        cancel: &Cancel,
    ) -> Result<CacheEntry, StoreError>;
}

/// The real, filesystem-backed [`Store`].
pub struct FsStore {
    root: Utf8PathBuf,
}

impl FsStore {
    /// A store rooted at `root` — the already-resolved cache directory
    /// chosen by local-state resolution above this type.
    #[must_use]
    pub fn new(root: impl Into<Utf8PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn accept_trusted_download(
        &self,
        source: &Utf8Path,
        hash: Sha256,
        cancel: &Cancel,
    ) -> Result<CacheEntry, StoreError> {
        self.accept_trusted_download_with_operation(source, hash, cancel, apply_adopt_operation)
    }

    fn accept_trusted_download_with_operation(
        &self,
        source: &Utf8Path,
        hash: Sha256,
        cancel: &Cancel,
        mut operation: impl FnMut(AdoptOperation<'_>) -> io::Result<()>,
    ) -> Result<CacheEntry, StoreError> {
        if let Some(entry) = self.verified(hash, cancel)? {
            if !same_file(source, &self.object_path(hash))? {
                std::fs::remove_file(source).map_err(|source_err| StoreError::Io {
                    path: source.to_owned(),
                    source: source_err,
                })?;
            }
            return Ok(entry);
        }
        if cancel.is_canceled() {
            return Err(StoreError::Canceled);
        }

        let dst = self.object_path(hash);
        let parent = dst
            .parent()
            .expect("cache object paths always have a parent directory");
        std::fs::create_dir_all(parent).map_err(|source_err| StoreError::Io {
            path: parent.to_owned(),
            source: source_err,
        })?;

        let source_mode = std::fs::metadata(source)
            .map_err(|source_err| StoreError::Io {
                path: source.to_owned(),
                source: source_err,
            })?
            .permissions()
            .mode();
        // Trusting remote bytes skips hashing, not durable publication.
        match finish_adoption(source, &dst, source_mode, &mut operation) {
            Ok(()) => {}
            Err(AdoptFailure::Staged(error)) => return Err(error),
            Err(AdoptFailure::Published(error)) => {
                return Err(StoreError::Io {
                    path: dst,
                    source: io::Error::other(format!(
                        "complete cache object published, but durability check failed: {error}"
                    )),
                });
            }
        }
        Ok(CacheEntry { hash })
    }
}

impl FsStore {
    fn adopt_with_operation(
        &self,
        source: &Utf8Path,
        hash: Sha256,
        cancel: &Cancel,
        mut operation: impl FnMut(AdoptOperation<'_>) -> io::Result<()>,
    ) -> Result<CacheEntry, StoreError> {
        let dst = self.object_path(hash);

        if let Some(entry) = self.verified(hash, cancel)? {
            // Already cached under this hash. Unless `source` literally *is*
            // that cache object (dev+ino identity, not path text -- a
            // symlink or `..` can make two different-looking paths the same
            // file), it is now a redundant duplicate that `adopt`'s "source
            // is consumed" contract requires removing.
            if !same_file(source, &dst)? {
                std::fs::remove_file(source).map_err(|source_err| StoreError::Io {
                    path: source.to_owned(),
                    source: source_err,
                })?;
            }
            return Ok(entry);
        }

        // Verify before touching `source`; a mismatch leaves it untouched.
        let got = hash_file(source, cancel)?;
        if got != hash {
            return Err(StoreError::HashMismatch {
                path: source.to_owned(),
                want: hash,
                got,
            });
        }

        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|source_err| StoreError::Io {
                path: parent.to_owned(),
                source: source_err,
            })?;
        }
        let staging = tmp_dir(&self.root);
        std::fs::create_dir_all(&staging).map_err(|source_err| StoreError::Io {
            path: staging.clone(),
            source: source_err,
        })?;

        // Mode must be read before any move below -- once the rename or
        // remove happens, `source` no longer exists to stat.
        let source_mode = std::fs::metadata(source)
            .map_err(|source_err| StoreError::Io {
                path: source.to_owned(),
                source: source_err,
            })?
            .permissions()
            .mode();

        let stage_dir = tempfile::Builder::new()
            .prefix("git-sfs-adopt-")
            .tempdir_in(&staging)
            .map_err(|source| StoreError::Io {
                path: staging,
                source,
            })?;
        let tmp_path = Utf8PathBuf::from_path_buf(stage_dir.path().join("object"))
            .expect("temporary names in a UTF-8 cache root are UTF-8");
        stage_adopt_source(source, &tmp_path, hash, cancel, |src, dst| {
            std::fs::rename(src, dst)
        })?;

        match finish_adoption(&tmp_path, &dst, source_mode, &mut operation) {
            Ok(()) => {}
            Err(AdoptFailure::Published(error)) => {
                return Err(StoreError::Io {
                    path: dst,
                    source: io::Error::other(format!(
                        "complete cache object published, but durability check failed: {error}"
                    )),
                });
            }
            Err(AdoptFailure::Staged(error)) => {
                return Err(recover_failed_adoption(
                    stage_dir,
                    &tmp_path,
                    source,
                    source_mode,
                    error,
                    &mut operation,
                ));
            }
        }

        Ok(CacheEntry { hash })
    }
}

impl Store for FsStore {
    fn object_path(&self, hash: Sha256) -> Utf8PathBuf {
        object_path(&self.root, hash)
    }

    fn verified(&self, hash: Sha256, cancel: &Cancel) -> Result<Option<CacheEntry>, StoreError> {
        let path = self.object_path(hash);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(StoreError::Io { path, source }),
        };

        require_regular_object(&path, &metadata)?;
        let mode = metadata.permissions().mode();
        if mode & 0o222 == 0 {
            // Read-only objects were either verified locally or accepted from
            // rclone under pull's default trust policy. In both cases the
            // protected mode is the cache fast-path marker.
            return Ok(Some(CacheEntry { hash }));
        }

        // Writable objects are not trusted. Verify once, then protect them so
        // future checks can use the fast read-only path.
        let got = hash_file(&path, cancel)?;
        if got != hash {
            return Err(StoreError::HashMismatch {
                path,
                want: hash,
                got,
            });
        }
        let mut perms = metadata.permissions();
        perms.set_mode(mode & !0o222);
        std::fs::set_permissions(&path, perms).map_err(|source| StoreError::Io {
            path: path.clone(),
            source,
        })?;
        Ok(Some(CacheEntry { hash }))
    }

    fn rehash_object(
        &self,
        hash: Sha256,
        cancel: &Cancel,
    ) -> Result<Option<CacheEntry>, StoreError> {
        let path = self.object_path(hash);
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(StoreError::Io { path, source }),
        };
        require_regular_object(&path, &metadata)?;
        let got = hash_file(&path, cancel)?;
        if got != hash {
            return Err(StoreError::HashMismatch {
                path,
                want: hash,
                got,
            });
        }
        let mode = metadata.permissions().mode();
        if mode & 0o222 != 0 {
            let mut perms = metadata.permissions();
            perms.set_mode(mode & !0o222);
            std::fs::set_permissions(&path, perms).map_err(|source| StoreError::Io {
                path: path.clone(),
                source,
            })?;
        }
        Ok(Some(CacheEntry { hash }))
    }

    fn object_size(&self, hash: Sha256) -> Result<Option<u64>, StoreError> {
        let path = self.object_path(hash);
        match std::fs::metadata(&path) {
            Ok(metadata) => Ok(Some(metadata.len())),
            Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(StoreError::Io { path, source }),
        }
    }

    fn object_hashes(&self) -> Result<Vec<Sha256>, StoreError> {
        let root = self.root.join("files").join(ALGORITHM);
        let metadata = match std::fs::symlink_metadata(&root) {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => return Err(StoreError::Io { path: root, source }),
        };
        if !metadata.is_dir() {
            return Ok(Vec::new());
        }

        let mut hashes = Vec::new();
        for prefix in std::fs::read_dir(&root).map_err(|source| StoreError::Io {
            path: root.clone(),
            source,
        })? {
            let prefix = prefix.map_err(|source| StoreError::Io {
                path: root.clone(),
                source,
            })?;
            let prefix_path =
                Utf8PathBuf::from_path_buf(prefix.path()).map_err(|path| StoreError::Io {
                    path: root.clone(),
                    source: io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("cache path is not valid UTF-8: {}", path.display()),
                    ),
                })?;
            let prefix_metadata =
                std::fs::symlink_metadata(&prefix_path).map_err(|source| StoreError::Io {
                    path: prefix_path.clone(),
                    source,
                })?;
            if !prefix_metadata.is_dir() {
                continue;
            }

            let Some(prefix_name) = prefix.file_name().to_str().map(ToOwned::to_owned) else {
                continue;
            };
            for object in std::fs::read_dir(&prefix_path).map_err(|source| StoreError::Io {
                path: prefix_path.clone(),
                source,
            })? {
                let object = object.map_err(|source| StoreError::Io {
                    path: prefix_path.clone(),
                    source,
                })?;
                let Some(name) = object.file_name().to_str().map(ToOwned::to_owned) else {
                    continue;
                };
                if let Ok(hash) = Sha256::parse(&name)
                    && hash.prefix() == prefix_name
                {
                    hashes.push(hash);
                }
            }
        }
        hashes.sort_unstable();
        hashes.dedup();
        Ok(hashes)
    }

    fn available_bytes(&self) -> Result<u64, StoreError> {
        let stats = nix::sys::statvfs::statvfs(self.root.as_std_path()).map_err(|errno| {
            StoreError::Io {
                path: self.root.clone(),
                source: io::Error::from_raw_os_error(errno as i32),
            }
        })?;
        Ok((stats.blocks_available() as u64).saturating_mul(stats.fragment_size()))
    }

    fn store(
        &self,
        source: &Utf8Path,
        hash: Sha256,
        cancel: &Cancel,
    ) -> Result<CacheEntry, StoreError> {
        if let Some(entry) = self.verified(hash, cancel)? {
            return Ok(entry);
        }

        let dst = self.object_path(hash);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|source| StoreError::Io {
                path: parent.to_owned(),
                source,
            })?;
        }
        let staging = tmp_dir(&self.root);
        std::fs::create_dir_all(&staging).map_err(|source| StoreError::Io {
            path: staging.clone(),
            source,
        })?;

        let source_mode = std::fs::metadata(source)
            .map_err(|source_err| StoreError::Io {
                path: source.to_owned(),
                source: source_err,
            })?
            .permissions()
            .mode();

        // `tempfile_in`, never the bare `NamedTempFile::new()` -- see the
        // module doc. `NamedTempFile`'s `Drop` is what makes every early
        // return below (a copy error, a hash mismatch) leave nothing behind:
        // there is no branch an author has to remember to clean up.
        let mut tmp = tempfile::Builder::new()
            .tempfile_in(&staging)
            .map_err(|source| StoreError::Io {
                path: staging,
                source,
            })?;

        {
            let src_file = File::open(source).map_err(|source_err| StoreError::Io {
                path: source.to_owned(),
                source: source_err,
            })?;
            let mut reader = Cancellable::new(src_file, cancel.clone());
            io::copy(&mut reader, tmp.as_file_mut())
                .map_err(|err| classify_copy_error(err, source))?;
        }

        prepare_store_temp(&mut tmp, &dst, source_mode, hash, cancel)?;
        persist_store_temp(tmp, &dst, fsync_dir)?;

        Ok(CacheEntry { hash })
    }

    fn adopt(
        &self,
        source: &Utf8Path,
        hash: Sha256,
        cancel: &Cancel,
    ) -> Result<CacheEntry, StoreError> {
        self.adopt_with_operation(source, hash, cancel, apply_adopt_operation)
    }

    fn remove_object(&self, hash: Sha256) -> Result<(), StoreError> {
        let path = self.object_path(hash);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(StoreError::Io { path, source }),
        }
    }
}

impl PullStore for FsStore {
    fn accept_download(
        &self,
        source: &Utf8Path,
        hash: Sha256,
        verification: DownloadVerification,
        cancel: &Cancel,
    ) -> Result<CacheEntry, StoreError> {
        match verification {
            DownloadVerification::TrustRemote => self.accept_trusted_download(source, hash, cancel),
            DownloadVerification::VerifySha256 => self.adopt(source, hash, cancel),
        }
    }
}

fn require_regular_object(path: &Utf8Path, metadata: &std::fs::Metadata) -> Result<(), StoreError> {
    if !metadata.is_file() {
        return Err(StoreError::Io {
            path: path.to_owned(),
            source: io::Error::new(
                io::ErrorKind::InvalidData,
                "cache object is not a regular file",
            ),
        });
    }
    Ok(())
}

/// Whether `a` and `b` name the same file, by device+inode rather than path
/// text -- the identity that actually matters when deciding whether removing
/// one would remove the other (a symlink or `..` component can make two
/// different-looking paths resolve to one file).
fn same_file(a: &Utf8Path, b: &Utf8Path) -> Result<bool, StoreError> {
    let am = std::fs::metadata(a).map_err(|source| StoreError::Io {
        path: a.to_owned(),
        source,
    })?;
    let bm = std::fs::metadata(b).map_err(|source| StoreError::Io {
        path: b.to_owned(),
        source,
    })?;
    Ok(am.dev() == bm.dev() && am.ino() == bm.ino())
}

fn prepare_store_temp(
    tmp: &mut tempfile::NamedTempFile,
    dst: &Utf8Path,
    source_mode: u32,
    hash: Sha256,
    cancel: &Cancel,
) -> Result<(), StoreError> {
    // The final mode is set before publishing. It comes from the source file's
    // mode with write bits stripped, so executable bits survive.
    let mut perms = tmp
        .as_file()
        .metadata()
        .map_err(|source| StoreError::Io {
            path: dst.to_owned(),
            source,
        })?
        .permissions();
    perms.set_mode(source_mode & !0o222);
    tmp.as_file()
        .set_permissions(perms)
        .map_err(|source| StoreError::Io {
            path: dst.to_owned(),
            source,
        })?;
    tmp.as_file().sync_all().map_err(|source| StoreError::Io {
        path: dst.to_owned(),
        source,
    })?;

    // Verify before publishing. While bytes are still hidden in `tmp/`, a
    // corrupt object is never visible at its final trusted path.
    tmp.as_file_mut()
        .seek(SeekFrom::Start(0))
        .map_err(|source| StoreError::Io {
            path: dst.to_owned(),
            source,
        })?;
    let got = hash_reader(tmp.as_file(), cancel).map_err(|err| classify_copy_error(err, dst))?;
    if got != hash {
        // `tmp`'s Drop removes the staging file; nothing to roll back.
        return Err(StoreError::HashMismatch {
            path: dst.to_owned(),
            want: hash,
            got,
        });
    }
    Ok(())
}

fn persist_store_temp(
    tmp: tempfile::NamedTempFile,
    dst: &Utf8Path,
    fsync_parent: impl FnOnce(&Utf8Path) -> io::Result<()>,
) -> Result<(), StoreError> {
    let persisted = tmp.persist(dst).map_err(|e| StoreError::Io {
        path: dst.to_owned(),
        source: e.error,
    })?;
    drop(persisted);

    // Atomic rename is not durable until the parent directory is synced.
    if let Some(parent) = dst.parent() {
        fsync_parent(parent).map_err(|source| StoreError::Io {
            path: parent.to_owned(),
            source,
        })?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum AdoptOperation<'a> {
    Protect {
        path: &'a Utf8Path,
        mode: u32,
    },
    SyncFile(&'a Utf8Path),
    Rename {
        from: &'a Utf8Path,
        to: &'a Utf8Path,
    },
    Restore {
        staged: &'a Utf8Path,
        source: &'a Utf8Path,
    },
    SyncDirectory(&'a Utf8Path),
}

impl AdoptOperation<'_> {
    fn execute(self, operation: &mut impl FnMut(Self) -> io::Result<()>) -> Result<(), StoreError> {
        let path = match self {
            Self::Protect { path, .. } | Self::SyncFile(path) | Self::SyncDirectory(path) => path,
            Self::Rename { to, .. } => to,
            Self::Restore { source, .. } => source,
        };
        operation(self).map_err(|source| StoreError::Io {
            path: path.to_owned(),
            source,
        })
    }
}

fn apply_adopt_operation(operation: AdoptOperation<'_>) -> io::Result<()> {
    match operation {
        AdoptOperation::Protect { path, mode } => {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        }
        AdoptOperation::SyncFile(path) => File::open(path)?.sync_all(),
        AdoptOperation::Rename { from, to } => std::fs::rename(from, to),
        AdoptOperation::Restore { staged, source } => {
            // Refuse to overwrite a source path recreated after staging.
            std::fs::hard_link(staged, source)?;
            std::fs::remove_file(staged)
        }
        AdoptOperation::SyncDirectory(path) => fsync_dir(path),
    }
}

// Publication determines where the complete bytes live after an error.
enum AdoptFailure {
    Staged(StoreError),
    Published(StoreError),
}

fn finish_adoption(
    staged: &Utf8Path,
    destination: &Utf8Path,
    source_mode: u32,
    operation: &mut impl FnMut(AdoptOperation<'_>) -> io::Result<()>,
) -> Result<(), AdoptFailure> {
    for step in [
        AdoptOperation::Protect {
            path: staged,
            mode: source_mode & !0o222,
        },
        AdoptOperation::SyncFile(staged),
        AdoptOperation::Rename {
            from: staged,
            to: destination,
        },
    ] {
        step.execute(operation).map_err(AdoptFailure::Staged)?;
    }
    let parent = destination
        .parent()
        .expect("cache object paths have a parent");
    AdoptOperation::SyncDirectory(parent)
        .execute(operation)
        .map_err(AdoptFailure::Published)
}

fn recover_failed_adoption(
    staging: tempfile::TempDir,
    staged: &Utf8Path,
    source: &Utf8Path,
    source_mode: u32,
    cause: StoreError,
    operation: &mut impl FnMut(AdoptOperation<'_>) -> io::Result<()>,
) -> StoreError {
    if let Err(recovery) = (AdoptOperation::Restore { staged, source }).execute(operation) {
        // Stale-file cleanup skips directories. Retain the sole copy on disk
        // when moving it back fails, including a cross-device recovery.
        let retained = staging.keep();
        return StoreError::Io {
            path: staged.to_owned(),
            source: io::Error::other(format!(
                "adoption failed: {cause}; restoring source failed: {recovery}; recovery directory retained at {}",
                retained.display()
            )),
        };
    }
    if let Err(recovery) = (AdoptOperation::Protect {
        path: source,
        mode: source_mode,
    })
    .execute(operation)
    {
        return StoreError::Io {
            path: source.to_owned(),
            source: io::Error::other(format!(
                "adoption failed: {cause}; source bytes restored, but restoring permissions failed: {recovery}"
            )),
        };
    }
    cause
}

fn stage_adopt_source(
    source: &Utf8Path,
    tmp_path: &Utf8Path,
    hash: Sha256,
    cancel: &Cancel,
    rename: impl FnOnce(&Utf8Path, &Utf8Path) -> io::Result<()>,
) -> Result<(), StoreError> {
    match rename(source, tmp_path) {
        Ok(()) => {
            // Same filesystem: a rename cannot alter content, and `source`
            // was already verified above, so the bytes now at `tmp_path` are
            // known-good without re-reading them.
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
            copy_adopt_source_across_devices(source, tmp_path, hash, cancel)
        }
        Err(source_err) => Err(StoreError::Io {
            path: source.to_owned(),
            source: source_err,
        }),
    }
}

fn copy_adopt_source_across_devices(
    source: &Utf8Path,
    tmp_path: &Utf8Path,
    hash: Sha256,
    cancel: &Cancel,
) -> Result<(), StoreError> {
    // Cross-filesystem: the copy itself can corrupt data in a way a rename
    // cannot, so the copy is independently verified and `source` is removed
    // only once that passes.
    copy_with_cancel(source, tmp_path, cancel)?;
    let copied = hash_file(tmp_path, cancel)?;
    if copied != hash {
        // `source` is still intact; only the staging copy is corrupt, so
        // cleanup here is a courtesy, not a correctness requirement -- a
        // leftover is inert and gets overwritten by the next adopt of this
        // hash.
        #[allow(
            clippy::let_underscore_must_use,
            reason = "best-effort cleanup of a corrupt staging file; source is already confirmed intact above"
        )]
        let _ = std::fs::remove_file(tmp_path);
        return Err(StoreError::HashMismatch {
            path: tmp_path.to_owned(),
            want: hash,
            got: copied,
        });
    }
    std::fs::remove_file(source).map_err(|source_err| StoreError::Io {
        path: source.to_owned(),
        source: source_err,
    })
}

/// Streams `source`'s bytes to a freshly created file at `dst`, checking
/// `cancel` every chunk. Used by [`Store::adopt`]'s cross-device fallback,
/// where -- unlike [`Store::store`] -- there is no [`tempfile::NamedTempFile`]
/// already open to copy into, since `dst` here is a plain deterministic path.
fn copy_with_cancel(source: &Utf8Path, dst: &Utf8Path, cancel: &Cancel) -> Result<(), StoreError> {
    let src_file = File::open(source).map_err(|source_err| StoreError::Io {
        path: source.to_owned(),
        source: source_err,
    })?;
    let mut reader = Cancellable::new(src_file, cancel.clone());
    let mut dst_file = File::create(dst).map_err(|source_err| StoreError::Io {
        path: dst.to_owned(),
        source: source_err,
    })?;
    io::copy(&mut reader, &mut dst_file).map_err(|err| classify_copy_error(err, source))?;
    dst_file.sync_all().map_err(|source_err| StoreError::Io {
        path: dst.to_owned(),
        source: source_err,
    })
}

/// Maps a copy failure to the right [`StoreError`], recovering cancellation
/// from the marker [`Cancellable`] leaves on the [`io::Error`] rather than
/// letting it read as an ordinary I/O failure.
fn classify_copy_error(err: io::Error, source: &Utf8Path) -> StoreError {
    if is_canceled(&err) {
        StoreError::Canceled
    } else {
        StoreError::Io {
            path: source.to_owned(),
            source: err,
        }
    }
}

/// Hashes the file at `path`, checking `cancel` every chunk, and classifies
/// any failure as this store's own error type.
fn hash_file(path: &Utf8Path, cancel: &Cancel) -> Result<Sha256, StoreError> {
    hashing::hash_file(path, cancel).map_err(|err| classify_copy_error(err, path))
}

/// Hashes `reader`'s remaining bytes, checking `cancel` every chunk.
fn hash_reader(reader: impl io::Read, cancel: &Cancel) -> io::Result<Sha256> {
    hashing::hash_reader(reader, cancel)
}

/// Fsyncs a directory's entries — opening a directory read-only and syncing
/// it is the standard Unix technique for making a rename durable, not just
/// atomic. Matches this project's Unix-only platform scope.
fn fsync_dir(path: &Utf8Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// An in-memory [`Store`], for tests above this layer that need a cache
/// without a filesystem.
#[derive(Default)]
pub struct FakeStore {
    objects: std::sync::Mutex<std::collections::HashMap<Sha256, Vec<u8>>>,
}

impl FakeStore {
    /// An empty in-memory store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Store for FakeStore {
    fn object_path(&self, hash: Sha256) -> Utf8PathBuf {
        Utf8PathBuf::from(format!("fake:///{}", hash.to_hex()))
    }

    fn verified(&self, hash: Sha256, _cancel: &Cancel) -> Result<Option<CacheEntry>, StoreError> {
        let objects = self.objects.lock().expect("fake store mutex poisoned");
        Ok(objects.get(&hash).map(|_| CacheEntry { hash }))
    }

    fn rehash_object(
        &self,
        hash: Sha256,
        _cancel: &Cancel,
    ) -> Result<Option<CacheEntry>, StoreError> {
        let objects = self.objects.lock().expect("fake store mutex poisoned");
        let Some(bytes) = objects.get(&hash) else {
            return Ok(None);
        };
        let got = {
            use sha2::{Digest, Sha256 as Sha256Hasher};
            Sha256::from_digest(Sha256Hasher::digest(bytes).into())
        };
        if got != hash {
            return Err(StoreError::HashMismatch {
                path: self.object_path(hash),
                want: hash,
                got,
            });
        }
        Ok(Some(CacheEntry { hash }))
    }

    fn object_size(&self, hash: Sha256) -> Result<Option<u64>, StoreError> {
        let objects = self.objects.lock().expect("fake store mutex poisoned");
        Ok(objects.get(&hash).map(|bytes| bytes.len() as u64))
    }

    fn object_hashes(&self) -> Result<Vec<Sha256>, StoreError> {
        let objects = self.objects.lock().expect("fake store mutex poisoned");
        let mut hashes = objects.keys().copied().collect::<Vec<_>>();
        hashes.sort_unstable();
        Ok(hashes)
    }

    fn available_bytes(&self) -> Result<u64, StoreError> {
        Ok(u64::MAX)
    }

    fn store(
        &self,
        source: &Utf8Path,
        hash: Sha256,
        cancel: &Cancel,
    ) -> Result<CacheEntry, StoreError> {
        if let Some(entry) = self.verified(hash, cancel)? {
            return Ok(entry);
        }
        let bytes = std::fs::read(source).map_err(|source_err| StoreError::Io {
            path: source.to_owned(),
            source: source_err,
        })?;
        let got = {
            use sha2::{Digest, Sha256 as Sha256Hasher};
            Sha256::from_digest(Sha256Hasher::digest(&bytes).into())
        };
        if got != hash {
            return Err(StoreError::HashMismatch {
                path: source.to_owned(),
                want: hash,
                got,
            });
        }
        self.objects
            .lock()
            .expect("fake store mutex poisoned")
            .insert(hash, bytes);
        Ok(CacheEntry { hash })
    }

    fn adopt(
        &self,
        source: &Utf8Path,
        hash: Sha256,
        cancel: &Cancel,
    ) -> Result<CacheEntry, StoreError> {
        // No cache-relative path of its own to alias against, so the
        // same-file guard `FsStore` needs does not apply here: `source` can
        // never *be* the in-memory entry.
        let entry = self.store(source, hash, cancel)?;
        std::fs::remove_file(source).map_err(|source_err| StoreError::Io {
            path: source.to_owned(),
            source: source_err,
        })?;
        Ok(entry)
    }

    fn remove_object(&self, hash: Sha256) -> Result<(), StoreError> {
        self.objects
            .lock()
            .expect("fake store mutex poisoned")
            .remove(&hash);
        Ok(())
    }
}

impl PullStore for FakeStore {
    fn accept_download(
        &self,
        source: &Utf8Path,
        hash: Sha256,
        verification: DownloadVerification,
        cancel: &Cancel,
    ) -> Result<CacheEntry, StoreError> {
        if verification == DownloadVerification::VerifySha256 {
            return self.adopt(source, hash, cancel);
        }
        if cancel.is_canceled() {
            return Err(StoreError::Canceled);
        }

        let bytes = std::fs::read(source).map_err(|source_err| StoreError::Io {
            path: source.to_owned(),
            source: source_err,
        })?;
        self.objects
            .lock()
            .expect("fake store mutex poisoned")
            .insert(hash, bytes);
        std::fs::remove_file(source).map_err(|source_err| StoreError::Io {
            path: source.to_owned(),
            source: source_err,
        })?;
        Ok(CacheEntry { hash })
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn write_temp_file(dir: &tempfile::TempDir, name: &str, content: &[u8]) -> Utf8PathBuf {
        let path = Utf8PathBuf::from_path_buf(dir.path().join(name)).unwrap();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(content)
            .unwrap();
        path
    }

    fn hash_of(content: &[u8]) -> Sha256 {
        use sha2::{Digest, Sha256 as Sha256Hasher};
        Sha256::from_digest(Sha256Hasher::digest(content).into())
    }

    #[test]
    fn explicit_rehash_repairs_valid_writable_objects_and_rejects_read_only_corruption() {
        let cache = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let hash = hash_of(b"valid");
        let path = store.object_path(hash);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"valid").unwrap();

        let entry = store.rehash_object(hash, &Cancel::new()).unwrap().unwrap();

        assert_eq!(entry.hash(), hash);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o222,
            0
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&path, b"wrong").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let error = store.rehash_object(hash, &Cancel::new()).unwrap_err();
        assert!(matches!(error, StoreError::HashMismatch { want, got, .. }
            if want == hash && got == hash_of(b"wrong")));
        assert_eq!(std::fs::read(&path).unwrap(), b"wrong");
    }

    #[test]
    fn cache_checks_reject_symlinks_without_changing_the_target() {
        let cache = tempfile::tempdir().unwrap();
        let inputs = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let content = b"external bytes";
        let target = write_temp_file(&inputs, "target", content);
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        let hash = hash_of(content);
        let path = store.object_path(hash);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();

        for result in [
            store.verified(hash, &Cancel::new()),
            store.rehash_object(hash, &Cancel::new()),
        ] {
            assert!(matches!(result, Err(StoreError::Io { source, .. })
                if source.kind() == io::ErrorKind::InvalidData));
        }
        assert_eq!(std::fs::read(&target).unwrap(), content);
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert!(std::fs::symlink_metadata(path).unwrap().is_symlink());
    }

    #[test]
    fn trusted_publication_failures_keep_complete_bytes_and_can_retry() {
        for failed_step in ["file sync", "rename", "directory sync"] {
            let cache = tempfile::tempdir().unwrap();
            let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
            let source = write_temp_file(&cache, "download", b"trusted bytes");
            let hash = hash_of(b"different bytes");
            let destination = store.object_path(hash);
            let mut file_synced = false;

            let error = store
                .accept_trusted_download_with_operation(
                    &source,
                    hash,
                    &Cancel::new(),
                    |operation| {
                        let step = match operation {
                            AdoptOperation::SyncFile(_) => "file sync",
                            AdoptOperation::Rename { .. } => {
                                assert!(file_synced);
                                "rename"
                            }
                            AdoptOperation::SyncDirectory(_) => {
                                assert!(!source.exists());
                                assert_eq!(std::fs::read(&destination).unwrap(), b"trusted bytes");
                                "directory sync"
                            }
                            AdoptOperation::Protect { .. } => "protect",
                            AdoptOperation::Restore { .. } => panic!("download must not restore"),
                        };
                        if step == failed_step {
                            return Err(io::Error::other(failed_step));
                        }
                        apply_adopt_operation(operation)?;
                        if step == "file sync" {
                            file_synced = true;
                        }
                        Ok(())
                    },
                )
                .unwrap_err();

            assert!(error.to_string().contains(failed_step));
            if failed_step == "directory sync" {
                assert!(
                    error
                        .to_string()
                        .contains("complete cache object published")
                );
                assert_eq!(std::fs::read(&destination).unwrap(), b"trusted bytes");
                assert_eq!(
                    std::fs::metadata(&destination)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o222,
                    0
                );
                assert!(store.verified(hash, &Cancel::new()).unwrap().is_some());
            } else {
                assert!(!destination.exists());
                assert_eq!(std::fs::read(&source).unwrap(), b"trusted bytes");
                store
                    .accept_trusted_download(&source, hash, &Cancel::new())
                    .unwrap();
                assert_eq!(std::fs::read(&destination).unwrap(), b"trusted bytes");
            }
        }
    }

    #[test]
    fn trusted_duplicate_download_preserves_the_cached_object_even_when_source_aliases_it() {
        let cache = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let source = write_temp_file(&source_dir, "original", b"cached bytes");
        let hash = hash_of(b"cached bytes");
        store.store(&source, hash, &Cancel::new()).unwrap();
        let duplicate = write_temp_file(&source_dir, "download", b"unneeded download");

        store
            .accept_trusted_download(&duplicate, hash, &Cancel::new())
            .unwrap();

        assert!(!duplicate.exists());
        let cached = store.object_path(hash);
        store
            .accept_trusted_download(&cached, hash, &Cancel::new())
            .unwrap();
        assert_eq!(std::fs::read(&cached).unwrap(), b"cached bytes");
        assert_eq!(
            std::fs::metadata(&cached).unwrap().permissions().mode() & 0o222,
            0
        );
        assert_eq!(std::fs::read(&source).unwrap(), b"cached bytes");
    }

    #[test]
    fn cache_listing_ignores_non_objects_and_wrong_hash_prefixes() {
        let cache = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let root = store.root.join("files/sha256");
        std::fs::create_dir_all(&root).unwrap();
        let hash = hash_of(b"cached bytes");
        let path = store.object_path(hash);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"cached bytes").unwrap();
        std::fs::write(path.parent().unwrap().join("not-an-object"), b"ignore").unwrap();
        std::fs::write(root.join("plain-file"), b"ignore").unwrap();
        let wrong_prefix = root.join("wrong-prefix");
        std::fs::create_dir(&wrong_prefix).unwrap();
        std::fs::write(wrong_prefix.join(hash.to_hex()), b"ignore").unwrap();
        std::os::unix::fs::symlink(path.parent().unwrap(), root.join("alias")).unwrap();

        assert_eq!(store.object_hashes().unwrap(), vec![hash]);
        assert_eq!(std::fs::read(&path).unwrap(), b"cached bytes");
    }

    #[test]
    fn malformed_cache_metadata_is_an_error_rather_than_an_empty_cache() {
        let cache = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap();
        std::fs::write(root.join("files"), b"unexpected metadata").unwrap();
        let store = FsStore::new(root);
        let hash = hash_of(b"missing object");

        assert!(matches!(
            store.object_size(hash),
            Err(StoreError::Io { .. })
        ));
        assert!(matches!(store.object_hashes(), Err(StoreError::Io { .. })));
        assert!(matches!(
            store.verified(hash, &Cancel::new()),
            Err(StoreError::Io { .. })
        ));
        assert!(matches!(
            store.rehash_object(hash, &Cancel::new()),
            Err(StoreError::Io { .. })
        ));
        assert_eq!(
            std::fs::read(store.root.join("files")).unwrap(),
            b"unexpected metadata"
        );
    }

    #[test]
    fn adoption_failures_before_publication_restore_the_source_and_allow_retry() {
        for failed_step in 0..3 {
            let cache = tempfile::tempdir().unwrap();
            let inputs = tempfile::tempdir().unwrap();
            let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
            let content = b"only original copy";
            let source = write_temp_file(&inputs, "source", content);
            let source_mode = std::fs::metadata(&source).unwrap().permissions().mode();
            let hash = hash_of(content);
            let mut step = 0;

            let error = store
                .adopt_with_operation(&source, hash, &Cancel::new(), |operation| {
                    let current = step;
                    step += 1;
                    if current == failed_step {
                        return Err(io::Error::other("injected adoption failure"));
                    }
                    apply_adopt_operation(operation)
                })
                .unwrap_err();

            assert!(
                matches!(error, StoreError::Io { source, .. } if source.to_string() == "injected adoption failure")
            );
            assert_eq!(std::fs::read(&source).unwrap(), content);
            assert_eq!(
                std::fs::metadata(&source).unwrap().permissions().mode(),
                source_mode
            );
            assert!(!store.object_path(hash).exists());
            assert_eq!(std::fs::read_dir(tmp_dir(&store.root)).unwrap().count(), 0);
            store.adopt(&source, hash, &Cancel::new()).unwrap();
            assert_eq!(std::fs::read(store.object_path(hash)).unwrap(), content);
            assert!(!source.exists());
        }
    }

    #[test]
    fn adoption_directory_sync_failure_leaves_a_complete_protected_object() {
        let cache = tempfile::tempdir().unwrap();
        let inputs = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let content = b"published bytes";
        let source = write_temp_file(&inputs, "source", content);
        let hash = hash_of(content);

        let error = store
            .adopt_with_operation(&source, hash, &Cancel::new(), |operation| {
                if matches!(operation, AdoptOperation::SyncDirectory(_)) {
                    return Err(io::Error::other("directory sync failed"));
                }
                apply_adopt_operation(operation)
            })
            .unwrap_err();

        assert!(matches!(error, StoreError::Io { path, source }
                if path == store.object_path(hash)
                && source.to_string().contains("complete cache object published")
                && source.to_string().contains("directory sync failed")));
        assert!(!source.exists());
        let destination = store.object_path(hash);
        assert_eq!(std::fs::read(&destination).unwrap(), content);
        assert_eq!(
            std::fs::metadata(&destination)
                .unwrap()
                .permissions()
                .mode()
                & 0o222,
            0
        );
        assert_eq!(std::fs::read_dir(tmp_dir(&store.root)).unwrap().count(), 0);
        store.adopt(&destination, hash, &Cancel::new()).unwrap();
    }

    #[test]
    fn failed_source_recovery_retains_bytes_beyond_stale_cleanup() {
        let cache = tempfile::tempdir().unwrap();
        let inputs = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let content = b"must survive cleanup";
        let source = write_temp_file(&inputs, "source", content);
        File::open(&source)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let hash = hash_of(content);

        let error = store
            .adopt_with_operation(&source, hash, &Cancel::new(), |operation| {
                if matches!(
                    operation,
                    AdoptOperation::SyncFile(_) | AdoptOperation::Restore { .. }
                ) {
                    return Err(io::Error::other("injected recovery failure"));
                }
                apply_adopt_operation(operation)
            })
            .unwrap_err();

        let StoreError::Io {
            path: retained,
            source: reason,
        } = error
        else {
            panic!("expected recovery error")
        };
        assert!(reason.to_string().contains("recovery directory retained"));
        assert!(!source.exists());
        assert!(!store.object_path(hash).exists());
        assert_eq!(
            purge_stale_tmp_files(&store.root, SystemTime::now()).unwrap(),
            0
        );
        assert_eq!(std::fs::read(&retained).unwrap(), content);
        store.adopt(&retained, hash, &Cancel::new()).unwrap();
        assert_eq!(std::fs::read(store.object_path(hash)).unwrap(), content);
    }

    #[test]
    fn adoption_recovery_never_overwrites_a_recreated_source_path() {
        let cache = tempfile::tempdir().unwrap();
        let inputs = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let source = write_temp_file(&inputs, "source", b"original bytes");
        let hash = hash_of(b"original bytes");

        let error = store
            .adopt_with_operation(&source, hash, &Cancel::new(), |operation| {
                if matches!(operation, AdoptOperation::SyncFile(_)) {
                    std::fs::write(&source, b"new caller-owned bytes").unwrap();
                    return Err(io::Error::other("sync failed"));
                }
                apply_adopt_operation(operation)
            })
            .unwrap_err();

        let StoreError::Io { path: retained, .. } = error else {
            panic!("expected retained recovery file")
        };
        assert_eq!(std::fs::read(&source).unwrap(), b"new caller-owned bytes");
        assert_eq!(std::fs::read(&retained).unwrap(), b"original bytes");
        assert!(!store.object_path(hash).exists());
        assert_eq!(
            purge_stale_tmp_files(&store.root, SystemTime::now()).unwrap(),
            0
        );
        assert_eq!(std::fs::read(&retained).unwrap(), b"original bytes");
    }

    #[test]
    fn failed_permission_restoration_reports_where_the_source_bytes_survive() {
        let cache = tempfile::tempdir().unwrap();
        let inputs = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let source = write_temp_file(&inputs, "source", b"source bytes");
        let hash = hash_of(b"source bytes");

        let error = store
            .adopt_with_operation(&source, hash, &Cancel::new(), |operation| {
                if matches!(operation, AdoptOperation::SyncFile(_))
                    || matches!(operation, AdoptOperation::Protect { path, .. } if path == source)
                {
                    return Err(io::Error::other("injected metadata failure"));
                }
                apply_adopt_operation(operation)
            })
            .unwrap_err();

        assert!(matches!(error, StoreError::Io { path, source: reason }
            if path == source && reason.to_string().contains("source bytes restored")));
        assert_eq!(std::fs::read(&source).unwrap(), b"source bytes");
        assert!(!store.object_path(hash).exists());
        assert_eq!(std::fs::read_dir(tmp_dir(&store.root)).unwrap().count(), 0);
    }

    #[test]
    fn an_absent_object_is_none_not_an_error() {
        let cache = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();
        assert!(store.verified(hash_of(b"nope"), &cancel).unwrap().is_none());
    }

    #[test]
    fn storing_publishes_a_read_only_verified_object() {
        let cache = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();

        let content = b"large research dataset bytes";
        let source = write_temp_file(&source_dir, "data.bin", content);
        let hash = hash_of(content);

        let entry = store.store(&source, hash, &cancel).unwrap();
        assert_eq!(entry.hash(), hash);

        let path = store.object_path(hash);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o222, 0, "published object must be read-only");

        // A second store() of the same content is a verified no-op, not an error.
        assert_eq!(store.store(&source, hash, &cancel).unwrap().hash(), hash);
    }

    #[test]
    fn trusted_download_is_renamed_without_hashing() {
        let cache = tempfile::tempdir().unwrap();
        let cache_root = Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap();
        let source_dir = cache_root.join("pull-staging");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = source_dir.join("object");
        std::fs::write(&source, b"trusted remote bytes").unwrap();
        let source_inode = std::fs::metadata(&source).unwrap().ino();
        let claimed_hash = hash_of(b"different bytes");
        let store = FsStore::new(cache_root);

        store
            .accept_download(
                &source,
                claimed_hash,
                DownloadVerification::TrustRemote,
                &Cancel::new(),
            )
            .unwrap();

        let object = store.object_path(claimed_hash);
        assert!(!source.exists());
        assert_eq!(std::fs::metadata(&object).unwrap().ino(), source_inode);
        assert_eq!(std::fs::read(&object).unwrap(), b"trusted remote bytes");
        assert_eq!(
            std::fs::metadata(&object).unwrap().permissions().mode() & 0o222,
            0
        );
    }

    #[test]
    fn storing_never_stages_in_the_system_temp_directory() {
        // The whole reason `tempfile_in` is used instead of the bare
        // constructor: a full system /tmp must not be able to break this.
        let cache = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();

        let content = b"staging location matters";
        let source = write_temp_file(&source_dir, "data.bin", content);
        store.store(&source, hash_of(content), &cancel).unwrap();

        let staged = std::fs::read_dir(cache.path().join("tmp")).unwrap().count();
        // The temp file was persisted (renamed) out of tmp/ on success, so
        // tmp/ is empty again -- but it must have been *created*, proving
        // that is where staging happened rather than system temp.
        assert_eq!(staged, 0);
        assert!(cache.path().join("tmp").is_dir());
    }

    #[test]
    fn purging_stale_tmp_files_is_selective_and_recreates_tmp() {
        let cache = tempfile::tempdir().unwrap();
        let cache_root = Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap();
        let tmp = tmp_dir(&cache_root);
        let stale = tmp.join("stale");
        let fresh = tmp.join("fresh");
        let nested = tmp.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(&stale, b"old scratch").unwrap();
        let stale_time = std::fs::metadata(&stale).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(&fresh, b"new scratch").unwrap();

        let removed = purge_stale_tmp_files(&cache_root, stale_time).unwrap();

        assert_eq!(removed, 1);
        assert!(!stale.exists(), "stale file should be purged");
        assert!(fresh.exists(), "newer file should not be purged");
        assert!(
            nested.exists(),
            "directories are not safe to purge by mtime"
        );
        let mode = std::fs::metadata(&tmp).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn rejects_content_that_does_not_match_the_claimed_hash() {
        let cache = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();

        let source = write_temp_file(&source_dir, "data.bin", b"actual content");
        let source_mode = std::fs::metadata(&source).unwrap().permissions().mode();
        let wrong_hash = hash_of(b"a different content entirely");

        let err = store.store(&source, wrong_hash, &cancel).unwrap_err();
        assert!(matches!(err, StoreError::HashMismatch { .. }));
        // Nothing is published on mismatch.
        assert!(store.verified(wrong_hash, &cancel).unwrap().is_none());
        assert_eq!(std::fs::read(&source).unwrap(), b"actual content");
        assert_eq!(
            std::fs::metadata(&source).unwrap().permissions().mode(),
            source_mode
        );
        assert_eq!(std::fs::read_dir(tmp_dir(&store.root)).unwrap().count(), 0);
    }

    #[test]
    fn store_temp_gets_final_mode_before_publish() {
        let cache = tempfile::tempdir().unwrap();
        let staging = Utf8PathBuf::from_path_buf(cache.path().join("tmp")).unwrap();
        std::fs::create_dir_all(&staging).unwrap();
        let dst = Utf8PathBuf::from_path_buf(cache.path().join("files/sha256/ab/object")).unwrap();
        let content = b"mode is final before rename";
        let hash = hash_of(content);
        let mut tmp = tempfile::Builder::new().tempfile_in(&staging).unwrap();
        tmp.as_file_mut().write_all(content).unwrap();

        prepare_store_temp(&mut tmp, &dst, 0o755, hash, &Cancel::new()).unwrap();

        let mode = std::fs::metadata(tmp.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o555, "temp file must have final mode before rename");
        assert!(
            !dst.exists(),
            "prepared temp file must not be published yet"
        );
    }

    #[test]
    fn persist_store_temp_fsyncs_parent_directory_after_rename() {
        let cache = tempfile::tempdir().unwrap();
        let staging = Utf8PathBuf::from_path_buf(cache.path().join("tmp")).unwrap();
        std::fs::create_dir_all(&staging).unwrap();
        let dst = Utf8PathBuf::from_path_buf(cache.path().join("files/sha256/ab/object")).unwrap();
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        let mut tmp = tempfile::Builder::new().tempfile_in(&staging).unwrap();
        tmp.as_file_mut().write_all(b"durable rename").unwrap();
        let mut synced = Vec::new();

        persist_store_temp(tmp, &dst, |parent| {
            synced.push(parent.to_owned());
            Ok(())
        })
        .unwrap();

        assert!(dst.is_file(), "temp file must be renamed into place");
        assert_eq!(
            synced,
            vec![dst.parent().unwrap().to_owned()],
            "parent directory must be fsynced after publishing"
        );
    }

    #[test]
    fn failed_publication_cleans_staging_without_changing_the_destination() {
        let cache = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap();
        let staging = tmp_dir(&root);
        std::fs::create_dir_all(&staging).unwrap();
        let dst = root.join("occupied");
        std::fs::create_dir(&dst).unwrap();
        std::fs::write(dst.join("keep"), b"existing bytes").unwrap();
        let mut tmp = tempfile::Builder::new().tempfile_in(&staging).unwrap();
        tmp.write_all(b"new bytes").unwrap();

        let error = persist_store_temp(tmp, &dst, |_| {
            panic!("failed publication must not sync the destination")
        })
        .unwrap_err();

        assert!(matches!(error, StoreError::Io { .. }));
        assert_eq!(std::fs::read(dst.join("keep")).unwrap(), b"existing bytes");
        assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
    }

    #[test]
    fn directory_sync_failure_reports_error_but_leaves_a_complete_retryable_object() {
        let cache = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let content = b"verified before publication";
        let hash = hash_of(content);
        let source = write_temp_file(&source_dir, "source", content);
        let dst = store.object_path(hash);
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        let mut tmp = tempfile::Builder::new().tempfile_in(cache.path()).unwrap();
        tmp.write_all(content).unwrap();
        prepare_store_temp(&mut tmp, &dst, 0o644, hash, &Cancel::new()).unwrap();

        let error = persist_store_temp(tmp, &dst, |_| {
            Err(io::Error::other("injected parent sync failure"))
        })
        .unwrap_err();

        assert!(
            matches!(error, StoreError::Io { source, .. } if source.to_string() == "injected parent sync failure")
        );
        assert_eq!(std::fs::read(&dst).unwrap(), content);
        assert_eq!(
            std::fs::metadata(&dst).unwrap().permissions().mode() & 0o222,
            0
        );
        assert_eq!(
            store.store(&source, hash, &Cancel::new()).unwrap().hash(),
            hash
        );
        assert_eq!(std::fs::read(&source).unwrap(), content);
    }

    #[test]
    fn canceled_download_adoption_preserves_staged_bytes_and_permissions() {
        for verification in [
            DownloadVerification::TrustRemote,
            DownloadVerification::VerifySha256,
        ] {
            let cache = tempfile::tempdir().unwrap();
            let source_dir = tempfile::tempdir().unwrap();
            let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
            let content = b"complete staged download";
            let source = write_temp_file(&source_dir, "download", content);
            let mode = std::fs::metadata(&source).unwrap().permissions().mode();
            let hash = hash_of(content);
            let cancel = Cancel::new();
            cancel.cancel();

            let error = store
                .accept_download(&source, hash, verification, &cancel)
                .unwrap_err();

            assert!(matches!(error, StoreError::Canceled));
            assert!(!store.object_path(hash).exists());
            assert_eq!(std::fs::read(&source).unwrap(), content);
            assert_eq!(
                std::fs::metadata(&source).unwrap().permissions().mode(),
                mode
            );
            store
                .accept_download(&source, hash, verification, &Cancel::new())
                .unwrap();
            assert_eq!(std::fs::read(store.object_path(hash)).unwrap(), content);
            assert!(!source.exists());
        }
    }

    #[test]
    fn a_writable_object_is_verified_and_repaired_in_place() {
        // A writable object with intact content is repaired in place by
        // protecting it read-only.
        let cache = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();

        let content = b"pre-existing writable object";
        let hash = hash_of(content);
        let path = store.object_path(hash);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        // Left writable, as a pre-write-protection-era cache object would be.
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&path, perms).unwrap();

        let entry = store
            .verified(hash, &cancel)
            .unwrap()
            .expect("valid content should verify");
        assert_eq!(entry.hash(), hash);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o222,
            0,
            "verifying a writable object must protect it in place"
        );
    }

    #[test]
    fn a_writable_object_with_wrong_content_is_corrupt_not_absent() {
        let cache = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();

        let hash = hash_of(b"the real content");
        let path = store.object_path(hash);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"tampered bytes").unwrap();

        let err = store.verified(hash, &cancel).unwrap_err();
        assert!(matches!(err, StoreError::HashMismatch { .. }));
    }

    /// A `stat` failure that is *not* "not found" must never collapse to the
    /// same `Ok(None)` an actually-absent object produces.
    #[test]
    fn a_stat_failure_that_is_not_absence_is_an_error_not_none() {
        let cache = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();
        let hash = hash_of(b"unreachable");

        let path = store.object_path(hash);
        let parent = path.parent().unwrap();
        std::fs::create_dir_all(parent).unwrap();
        std::fs::write(&path, b"content").unwrap();
        // Revoke traversal on the parent directory so `stat` on the object
        // itself fails with permission-denied, not not-found.
        let mut perms = std::fs::metadata(parent).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(parent, perms).unwrap();

        let result = store.verified(hash, &cancel);

        // Restore permissions unconditionally so the tempdir can clean itself
        // up -- deleting the entries inside `parent` needs write+execute on
        // it, which the revoked mode above denies.
        let mut restore = std::fs::metadata(parent).unwrap().permissions();
        restore.set_mode(0o755);
        std::fs::set_permissions(parent, restore).unwrap();

        match result {
            Err(StoreError::Io { .. }) => {}
            // Root (or an equivalent privilege, common in some CI containers)
            // bypasses the permission bit entirely -- nothing to assert then,
            // rather than trying to predict root ahead of time.
            Ok(_) => {}
            other => panic!("expected an Io error or a root-bypassed success, got {other:?}"),
        }
    }

    #[test]
    fn cancellation_during_a_store_is_reported_as_canceled() {
        let cache = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();
        cancel.cancel();

        let content = vec![0u8; 1 << 20];
        let source = write_temp_file(&source_dir, "data.bin", &content);
        let err = store
            .store(&source, hash_of(&content), &cancel)
            .unwrap_err();
        assert!(matches!(err, StoreError::Canceled));
        assert_eq!(std::fs::read(&source).unwrap(), content);
        assert!(!store.object_path(hash_of(&content)).exists());
        assert_eq!(std::fs::read_dir(tmp_dir(&store.root)).unwrap().count(), 0);
    }

    #[test]
    fn fake_store_satisfies_the_same_contract_as_the_real_one() {
        let store = FakeStore::new();
        let cancel = Cancel::new();
        let dir = tempfile::tempdir().unwrap();
        let content = b"in memory only";
        let source = write_temp_file(&dir, "data.bin", content);
        let hash = hash_of(content);

        assert!(store.verified(hash, &cancel).unwrap().is_none());
        let entry = store.store(&source, hash, &cancel).unwrap();
        assert_eq!(entry.hash(), hash);
        assert!(store.verified(hash, &cancel).unwrap().is_some());
    }

    #[test]
    fn remove_object_deletes_present_objects_and_accepts_absence() {
        let cache = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();
        let content = b"remove me before redownload";
        let source = write_temp_file(&source_dir, "data.bin", content);
        let hash = hash_of(content);

        store.store(&source, hash, &cancel).unwrap();
        assert!(store.object_path(hash).exists());

        store.remove_object(hash).unwrap();
        assert!(!store.object_path(hash).exists());
        store.remove_object(hash).unwrap();
    }

    #[test]
    fn available_bytes_reports_cache_volume_capacity() {
        let cache = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        assert!(store.available_bytes().unwrap() > 0);
    }

    #[test]
    fn adopting_consumes_the_source_and_publishes_a_verified_object() {
        let cache = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();

        let content = b"moved into the cache";
        let source = write_temp_file(&source_dir, "data.bin", content);
        let hash = hash_of(content);

        let entry = store.adopt(&source, hash, &cancel).unwrap();
        assert_eq!(entry.hash(), hash);
        assert!(!source.exists(), "adopt must consume the source");

        let path = store.object_path(hash);
        assert_eq!(std::fs::read(&path).unwrap(), content);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o222, 0, "published object must be read-only");
    }

    #[test]
    fn adopting_a_hash_mismatch_leaves_the_source_untouched() {
        let cache = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();

        let source = write_temp_file(&source_dir, "data.bin", b"actual content");
        let wrong_hash = hash_of(b"a different content entirely");

        let err = store.adopt(&source, wrong_hash, &cancel).unwrap_err();
        assert!(matches!(err, StoreError::HashMismatch { .. }));
        // A mismatch must never have consumed the source.
        assert!(source.exists());
        assert_eq!(std::fs::read(&source).unwrap(), b"actual content");
        assert!(store.verified(wrong_hash, &cancel).unwrap().is_none());
    }

    #[test]
    fn adopting_an_already_cached_hash_removes_the_duplicate_source() {
        let cache = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();

        let content = b"already present";
        let hash = hash_of(content);
        let first_source = write_temp_file(&source_dir, "first.bin", content);
        store.store(&first_source, hash, &cancel).unwrap();

        let duplicate_source = write_temp_file(&source_dir, "duplicate.bin", content);
        let entry = store.adopt(&duplicate_source, hash, &cancel).unwrap();
        assert_eq!(entry.hash(), hash);
        assert!(
            !duplicate_source.exists(),
            "a redundant duplicate must still be consumed"
        );
    }

    #[test]
    fn adopting_a_source_that_is_already_the_cache_object_does_not_delete_it() {
        // The pathological case the same-file (dev+ino) guard exists for:
        // if `source` and the object path resolve to one file, "consuming
        // the source" must not mean deleting the only copy of the object.
        let cache = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();

        let content = b"self-adopted object";
        let hash = hash_of(content);
        let object_path = store.object_path(hash);
        std::fs::create_dir_all(object_path.parent().unwrap()).unwrap();
        std::fs::write(&object_path, content).unwrap();
        let mut perms = std::fs::metadata(&object_path).unwrap().permissions();
        perms.set_mode(0o444);
        std::fs::set_permissions(&object_path, perms).unwrap();

        let entry = store.adopt(&object_path, hash, &cancel).unwrap();
        assert_eq!(entry.hash(), hash);
        assert!(object_path.exists(), "must not delete the object it names");
        assert_eq!(std::fs::read(&object_path).unwrap(), content);
    }

    #[test]
    fn adopting_is_cancellable() {
        let cache = tempfile::tempdir().unwrap();
        let source_dir = tempfile::tempdir().unwrap();
        let store = FsStore::new(Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap());
        let cancel = Cancel::new();
        cancel.cancel();

        let content = vec![0u8; 1 << 20];
        let source = write_temp_file(&source_dir, "data.bin", &content);
        let err = store
            .adopt(&source, hash_of(&content), &cancel)
            .unwrap_err();
        assert!(matches!(err, StoreError::Canceled));
        assert!(
            source.exists(),
            "cancellation must not have consumed the source"
        );
    }

    #[test]
    fn copy_with_cancel_reproduces_the_cross_device_fallback_mechanics() {
        // Genuine EXDEV needs two real filesystems, which is not portable to
        // exercise in CI. This drives the fallback's actual copy primitive
        // directly, so the mechanics `adopt` depends on for that branch --
        // full-content copy, and prompt stop on cancellation -- are still
        // covered even though the `ErrorKind::CrossesDevices` branch itself
        // is not.
        let dir = tempfile::tempdir().unwrap();
        let content = b"copied across a simulated device boundary";
        let source = write_temp_file(&dir, "source.bin", content);
        let dst = Utf8PathBuf::from_path_buf(dir.path().join("dst.bin")).unwrap();

        copy_with_cancel(&source, &dst, &Cancel::new()).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), content);

        let cancel = Cancel::new();
        cancel.cancel();
        let large_source = write_temp_file(&dir, "large.bin", &vec![0u8; 1 << 20]);
        let large_dst = Utf8PathBuf::from_path_buf(dir.path().join("large_dst.bin")).unwrap();
        let err = copy_with_cancel(&large_source, &large_dst, &cancel).unwrap_err();
        assert!(matches!(err, StoreError::Canceled));
    }

    #[test]
    fn adopt_cross_device_fallback_removes_source_only_after_verified_copy() {
        let dir = tempfile::tempdir().unwrap();
        let content = b"moved across a simulated device boundary";
        let source = write_temp_file(&dir, "source.bin", content);
        let tmp_path = Utf8PathBuf::from_path_buf(dir.path().join("staged.adopt")).unwrap();
        let cancel = Cancel::new();

        stage_adopt_source(
            &source,
            &tmp_path,
            hash_of(content),
            &cancel,
            |_src, _dst| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::CrossesDevices,
                    "simulated EXDEV",
                ))
            },
        )
        .unwrap();

        assert!(
            !source.exists(),
            "verified cross-device adopt consumes source"
        );
        assert_eq!(std::fs::read(&tmp_path).unwrap(), content);

        let source = write_temp_file(&dir, "bad-source.bin", content);
        let bad_tmp_path = Utf8PathBuf::from_path_buf(dir.path().join("bad-staged.adopt")).unwrap();
        let wrong_hash = hash_of(b"not the bytes that will be copied");

        let err = stage_adopt_source(&source, &bad_tmp_path, wrong_hash, &cancel, |_src, _dst| {
            Err(std::io::Error::new(
                std::io::ErrorKind::CrossesDevices,
                "simulated EXDEV",
            ))
        })
        .unwrap_err();

        assert!(matches!(err, StoreError::HashMismatch { .. }));
        assert!(source.exists(), "failed fallback must leave source intact");
        assert!(
            !bad_tmp_path.exists(),
            "failed fallback should clean the bad staging copy"
        );
    }

    #[test]
    fn failed_cross_device_copy_preserves_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = write_temp_file(&dir, "source", b"only remaining copy");
        let mode = std::fs::metadata(&source).unwrap().permissions().mode();
        let blocker = write_temp_file(&dir, "blocker", b"keep this too");
        let staged = blocker.join("staged.adopt");

        let error = stage_adopt_source(
            &source,
            &staged,
            hash_of(b"only remaining copy"),
            &Cancel::new(),
            |_, _| Err(io::Error::from(io::ErrorKind::CrossesDevices)),
        )
        .unwrap_err();

        assert!(matches!(error, StoreError::Io { .. }));
        assert_eq!(std::fs::read(&source).unwrap(), b"only remaining copy");
        assert_eq!(
            std::fs::metadata(&source).unwrap().permissions().mode(),
            mode
        );
        assert_eq!(std::fs::read(&blocker).unwrap(), b"keep this too");
    }

    #[test]
    fn canceled_cross_device_copy_preserves_the_source_and_can_retry() {
        let dir = tempfile::tempdir().unwrap();
        let content = b"retry without losing the source";
        let source = write_temp_file(&dir, "source", content);
        let staged = source.with_file_name("staged.adopt");
        let hash = hash_of(content);
        let cancel = Cancel::new();
        cancel.cancel();

        let error = stage_adopt_source(&source, &staged, hash, &cancel, |_, _| {
            Err(io::Error::from(io::ErrorKind::CrossesDevices))
        })
        .unwrap_err();

        assert!(matches!(error, StoreError::Canceled));
        assert_eq!(std::fs::read(&source).unwrap(), content);
        stage_adopt_source(&source, &staged, hash, &Cancel::new(), |_, _| {
            Err(io::Error::from(io::ErrorKind::CrossesDevices))
        })
        .unwrap();
        assert_eq!(std::fs::read(&staged).unwrap(), content);
        assert!(!source.exists());
    }

    #[test]
    fn fake_store_adopt_also_consumes_the_source() {
        let store = FakeStore::new();
        let cancel = Cancel::new();
        let dir = tempfile::tempdir().unwrap();
        let content = b"in memory, adopted";
        let source = write_temp_file(&dir, "data.bin", content);
        let hash = hash_of(content);

        let entry = store.adopt(&source, hash, &cancel).unwrap();
        assert_eq!(entry.hash(), hash);
        assert!(!source.exists());
        assert!(store.verified(hash, &cancel).unwrap().is_some());
    }
}
