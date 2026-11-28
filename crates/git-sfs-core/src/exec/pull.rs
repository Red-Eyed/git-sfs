//! `git-sfs pull`: download missing cache objects from the remote.
//!
//! Like `push`, this composes existing ports and pure planning. The remote
//! work is intentionally batch-shaped: one metadata listing for disk-space
//! planning and one `copy_from_remote` transfer for the object list.

use std::collections::BTreeSet;
use std::io;

use camino::{Utf8Path, Utf8PathBuf};
use rayon::prelude::*;
use thiserror::Error;

use crate::cancel::Cancel;
use crate::domain::hash::{ALGORITHM, Sha256};
use crate::error::Error;
use crate::plan::{
    InsufficientDiskSpace, TrackedLink, check_disk_space, plan_pull, sum_needed_bytes,
};
use crate::ports::{
    DownloadVerification, PullStore, Remote, RemoteError, Repo, RepoError, ScannedEntry, Store,
    StoreError,
};

/// Pull execution policy chosen by the command-line edge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PullOptions {
    /// Maximum concurrent adoptions; zero lets rayon choose for this machine.
    pub jobs: usize,
    /// Whether downloaded bytes are trusted or re-hashed before publication.
    pub verification: DownloadVerification,
}

/// What `pull` completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullOutcome {
    /// Logical bytes across unique objects handled by this operation.
    pub total_bytes: u128,
    /// Objects downloaded and accepted into the cache.
    pub downloaded: Vec<Sha256>,
}

/// Why `pull` failed.
#[derive(Debug, Error)]
pub enum PullError {
    /// The repository scan failed.
    #[error(transparent)]
    Repo(#[from] RepoError),
    /// Local cache inspection, cleanup, or download adoption failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// Remote metadata or download failed.
    #[error(transparent)]
    Remote(#[from] RemoteError),
    /// The remote does not contain an object this working tree references.
    #[error("remote object missing: {hash}")]
    MissingRemoteObject {
        /// Hash that was needed but absent from the remote listing.
        hash: Sha256,
    },
    /// The cache volume lacks enough free space for the planned download.
    #[error(transparent)]
    DiskSpace(#[from] InsufficientDiskSpace),
    /// rclone reported success without creating a requested staged object.
    #[error("downloaded object missing from cache after pull: {hash}")]
    DownloadedObjectMissing {
        /// Hash that should have arrived.
        hash: Sha256,
    },
    /// Scratch-space setup for staged downloads failed.
    #[error("{path}: {source}")]
    Scratch {
        /// The path being prepared.
        path: Utf8PathBuf,
        /// The underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// The bounded adoption worker pool could not be created.
    #[error("could not create pull worker pool: {0}")]
    Workers(#[source] rayon::ThreadPoolBuildError),
}

impl From<PullError> for Error {
    fn from(err: PullError) -> Self {
        match err {
            PullError::Repo(RepoError::Canceled)
            | PullError::Store(StoreError::Canceled)
            | PullError::Remote(RemoteError::Canceled) => Error::Canceled,
            PullError::Repo(err) => Error::from(err),
            PullError::Store(err) => Error::from(err),
            PullError::Remote(err) => Error::from(err),
            PullError::MissingRemoteObject { .. } | PullError::DownloadedObjectMissing { .. } => {
                Error::Missing(err.to_string())
            }
            PullError::DiskSpace(err) => Error::Unavailable(err.to_string()),
            PullError::Scratch { .. } | PullError::Workers(_) => {
                Error::Unavailable(err.to_string())
            }
        }
    }
}

/// Downloads every cache object referenced by git-sfs symlinks at or below
/// `scope` that is not already verified locally.
///
/// Invalid symlinks are ignored here; `verify` reports them instead.
///
/// # Errors
///
/// Returns [`PullError`] if the repository cannot be scanned, local cache state
/// cannot be determined or repaired, the remote cannot satisfy the batch, or
/// download adoption fails.
pub fn pull(
    repo: &dyn Repo,
    store: &dyn PullStore,
    remote: &dyn Remote,
    cache_files_dir: &Utf8Path,
    scope: &Utf8Path,
    options: PullOptions,
    cancel: &Cancel,
) -> Result<PullOutcome, PullError> {
    let links = tracked_links(repo.scan(scope, cancel)?);
    let cache_state = inspect_cache(store, &links, cancel)?;
    let plan = plan_pull(&links, &cache_state.present);
    if plan.download.is_empty() {
        return Ok(PullOutcome {
            total_bytes: 0,
            downloaded: Vec::new(),
        });
    }

    let remote_sizes = remote.file_sizes(&plan.download, cancel)?;
    if let Some(&hash) = plan
        .download
        .iter()
        .find(|hash| !remote_sizes.contains_key(hash))
    {
        return Err(PullError::MissingRemoteObject { hash });
    }
    let needed = sum_needed_bytes(&plan.download, &remote_sizes);
    check_disk_space(needed, store.available_bytes()?)?;

    for hash in cache_state.untrusted {
        if plan.download.contains(&hash) {
            store.remove_object(hash)?;
        }
    }

    let rel_paths = plan
        .download
        .iter()
        .map(|hash| remote_rel_path(*hash))
        .collect::<Vec<_>>();
    let staged = staged_download(cache_files_dir)?;
    remote.copy_from_remote(&staged.files_dir, &rel_paths, cancel)?;

    let downloads = staged_objects(&staged.files_dir, &plan.download)?;
    let mut total_bytes = 0u128;
    for (_, path) in &downloads {
        cancel.check().map_err(|_| StoreError::Canceled)?;
        total_bytes += u128::from(
            std::fs::metadata(path)
                .map_err(|source| StoreError::Io {
                    path: path.clone(),
                    source,
                })?
                .len(),
        );
    }
    AdoptionExecutor::new(options.jobs)?.run(store, &downloads, options.verification, cancel)?;
    Ok(PullOutcome {
        total_bytes,
        downloaded: plan.download,
    })
}

fn staged_objects(
    files_dir: &Utf8Path,
    hashes: &[Sha256],
) -> Result<Vec<(Sha256, Utf8PathBuf)>, PullError> {
    hashes
        .iter()
        .map(|&hash| {
            let path = files_dir.join(remote_rel_path(hash));
            if path.is_file() {
                Ok((hash, path))
            } else {
                Err(PullError::DownloadedObjectMissing { hash })
            }
        })
        .collect()
}

struct AdoptionExecutor {
    pool: rayon::ThreadPool,
}

impl AdoptionExecutor {
    fn new(jobs: usize) -> Result<Self, PullError> {
        let mut builder = rayon::ThreadPoolBuilder::new();
        if jobs > 0 {
            builder = builder.num_threads(jobs);
        }
        Ok(Self {
            pool: builder.build().map_err(PullError::Workers)?,
        })
    }

    fn run(
        &self,
        store: &dyn PullStore,
        downloads: &[(Sha256, Utf8PathBuf)],
        verification: DownloadVerification,
        cancel: &Cancel,
    ) -> Result<(), PullError> {
        self.pool.install(|| {
            downloads.par_iter().try_for_each(|(hash, path)| {
                store
                    .accept_download(path, *hash, verification, cancel)
                    .map(|_| ())
                    .map_err(PullError::Store)
            })
        })
    }
}

#[derive(Debug, Default)]
struct CacheState {
    present: BTreeSet<Sha256>,
    untrusted: BTreeSet<Sha256>,
}

fn tracked_links(entries: Vec<ScannedEntry>) -> Vec<TrackedLink> {
    entries
        .into_iter()
        .filter_map(|entry| match entry {
            ScannedEntry::Tracked { path, hash } => Some(TrackedLink { path, hash }),
            ScannedEntry::Invalid { .. } | ScannedEntry::Unrepresentable { .. } => None,
        })
        .collect()
}

fn inspect_cache(
    store: &dyn Store,
    links: &[TrackedLink],
    cancel: &Cancel,
) -> Result<CacheState, PullError> {
    let mut state = CacheState::default();
    let mut seen = BTreeSet::new();
    for link in links {
        if !seen.insert(link.hash) {
            continue;
        }
        match store.verified(link.hash, cancel) {
            Ok(Some(_)) => {
                state.present.insert(link.hash);
            }
            Ok(None) => {}
            Err(StoreError::HashMismatch { .. }) => {
                state.untrusted.insert(link.hash);
            }
            Err(error) => return Err(PullError::Store(error)),
        }
    }
    Ok(state)
}

fn remote_rel_path(hash: Sha256) -> Utf8PathBuf {
    Utf8PathBuf::from(format!("{ALGORITHM}/{}/{}", hash.prefix(), hash.to_hex()))
}

struct StagedDownload {
    _scratch: tempfile::TempDir,
    files_dir: Utf8PathBuf,
}

fn staged_download(cache_files_dir: &Utf8Path) -> Result<StagedDownload, PullError> {
    let scratch_root = cache_files_dir
        .parent()
        .map(|cache_root| cache_root.join("tmp"))
        .unwrap_or_else(|| Utf8PathBuf::from("tmp"));
    std::fs::create_dir_all(&scratch_root).map_err(|source| PullError::Scratch {
        path: scratch_root.clone(),
        source,
    })?;
    let scratch = tempfile::Builder::new()
        .prefix("git-sfs-pull-")
        .tempdir_in(&scratch_root)
        .map_err(|source| PullError::Scratch {
            path: scratch_root,
            source,
        })?;
    let files_dir = Utf8PathBuf::from_path_buf(scratch.path().join("files")).map_err(|path| {
        PullError::Scratch {
            path: Utf8PathBuf::from(path.to_string_lossy().into_owned()),
            source: io::Error::new(
                io::ErrorKind::InvalidData,
                "staged pull path is not valid UTF-8",
            ),
        }
    })?;
    std::fs::create_dir_all(&files_dir).map_err(|source| PullError::Scratch {
        path: files_dir.clone(),
        source,
    })?;
    Ok(StagedDownload {
        _scratch: scratch,
        files_dir,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    use crate::domain::symlink::git_link_target;
    use crate::ports::{FakeRemote, FakeRepo, FsStore};

    use super::*;

    /// Advertise real metadata but simulate a transfer that reports success
    /// without creating the requested files.
    struct MissingDownload(FakeRemote);

    impl Remote for MissingDownload {
        fn check_backend(&self, cancel: &Cancel) -> Result<(), RemoteError> {
            self.0.check_backend(cancel)
        }

        fn check_path(&self, cancel: &Cancel) -> Result<(), RemoteError> {
            self.0.check_path(cancel)
        }

        fn file_sizes(
            &self,
            hashes: &[Sha256],
            cancel: &Cancel,
        ) -> Result<std::collections::HashMap<Sha256, u64>, RemoteError> {
            self.0.file_sizes(hashes, cancel)
        }

        fn copy_to_remote(
            &self,
            root: &Utf8Path,
            paths: &[Utf8PathBuf],
            cancel: &Cancel,
        ) -> Result<(), RemoteError> {
            self.0.copy_to_remote(root, paths, cancel)
        }

        fn copy_from_remote(
            &self,
            _root: &Utf8Path,
            _paths: &[Utf8PathBuf],
            _cancel: &Cancel,
        ) -> Result<(), RemoteError> {
            Ok(())
        }
    }

    #[test]
    fn successful_transfer_with_a_missing_object_is_rejected_and_can_retry() {
        let cache = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap();
        let files = root.join("files");
        let store = FsStore::new(root);
        let repo = FakeRepo::new("/repo");
        let remote = FakeRemote::new();
        let content = b"complete remote object";
        let hash = hash_bytes(content);
        seed_link(&repo, "data.bin", hash);
        seed_remote(&remote, &files, hash, content);
        let missing = MissingDownload(remote);

        let error = pull(
            &repo,
            &store,
            &missing,
            &files,
            Utf8Path::new("."),
            PullOptions::default(),
            &Cancel::new(),
        )
        .unwrap_err();

        assert!(matches!(error, PullError::DownloadedObjectMissing { hash: got } if got == hash));
        assert!(!store.object_path(hash).exists());
        assert_eq!(
            std::fs::read_dir(cache.path().join("tmp")).unwrap().count(),
            0
        );
        let outcome = pull(
            &repo,
            &store,
            &missing.0,
            &files,
            Utf8Path::new("."),
            PullOptions::default(),
            &Cancel::new(),
        )
        .unwrap();
        assert_eq!(outcome.downloaded, [hash]);
        assert_eq!(std::fs::read(store.object_path(hash)).unwrap(), content);
    }

    #[test]
    fn staging_directory_failure_preserves_existing_state_and_can_retry() {
        let cache = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap();
        let files = root.join("files");
        let scratch = root.join("tmp");
        std::fs::write(&scratch, b"caller-owned metadata").unwrap();
        let store = FsStore::new(root);
        let repo = FakeRepo::new("/repo");
        let remote = FakeRemote::new();
        let content = b"remote bytes";
        let hash = hash_bytes(content);
        seed_link(&repo, "data.bin", hash);
        seed_remote(&remote, &files, hash, content);

        let error = pull(
            &repo,
            &store,
            &remote,
            &files,
            Utf8Path::new("."),
            PullOptions::default(),
            &Cancel::new(),
        )
        .unwrap_err();

        assert!(matches!(error, PullError::Scratch { path, .. } if path == scratch));
        assert_eq!(std::fs::read(&scratch).unwrap(), b"caller-owned metadata");
        assert!(!store.object_path(hash).exists());
        std::fs::rename(&scratch, cache.path().join("saved-metadata")).unwrap();
        pull(
            &repo,
            &store,
            &remote,
            &files,
            Utf8Path::new("."),
            PullOptions::default(),
            &Cancel::new(),
        )
        .unwrap();
        assert_eq!(std::fs::read(store.object_path(hash)).unwrap(), content);
        assert_eq!(
            std::fs::read(cache.path().join("saved-metadata")).unwrap(),
            b"caller-owned metadata"
        );
    }

    fn hash_bytes(bytes: &[u8]) -> Sha256 {
        use sha2::{Digest, Sha256 as Sha256Hasher};
        Sha256::from_digest(Sha256Hasher::digest(bytes).into())
    }

    fn seed_link(repo: &FakeRepo, path: &str, hash: Sha256) {
        let root = Utf8Path::new("/repo");
        let file = root.join(path);
        let target = git_link_target(root, &file, hash).unwrap();
        repo.seed(path, target.to_string());
    }

    fn write_file(path: &Utf8Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::File::create(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    fn store_bytes(store: &FsStore, hash: Sha256, bytes: &[u8]) {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8PathBuf::from_path_buf(dir.path().join("object")).unwrap();
        write_file(&path, bytes);
        store.store(&path, hash, &Cancel::new()).unwrap();
    }

    fn seed_remote(remote: &FakeRemote, cache_files_dir: &Utf8Path, hash: Sha256, bytes: &[u8]) {
        let rel = remote_rel_path(hash);
        write_file(&cache_files_dir.join(&rel), bytes);
        remote
            .copy_to_remote(cache_files_dir, &[rel], &Cancel::new())
            .unwrap();
        std::fs::remove_file(cache_files_dir.join(remote_rel_path(hash))).unwrap();
    }

    #[test]
    fn downloads_missing_objects_and_accepts_them() {
        let repo = FakeRepo::new("/repo");
        let remote = FakeRemote::new();
        let cache = tempfile::tempdir().unwrap();
        let cache_root = Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap();
        let cache_files_dir = cache_root.join("files");
        let store = FsStore::new(cache_root);
        let bytes = b"remote-only object";
        let hash = hash_bytes(bytes);
        seed_link(&repo, "data.bin", hash);
        seed_remote(&remote, &cache_files_dir, hash, bytes);

        let outcome = pull(
            &repo,
            &store,
            &remote,
            &cache_files_dir,
            Utf8Path::new("."),
            PullOptions::default(),
            &Cancel::new(),
        )
        .unwrap();

        assert_eq!(outcome.downloaded, vec![hash]);
        assert!(store.verified(hash, &Cancel::new()).unwrap().is_some());
    }

    #[test]
    fn trusted_pull_accepts_remote_bytes_without_rehashing() {
        let repo = FakeRepo::new("/repo");
        let remote = FakeRemote::new();
        let cache = tempfile::tempdir().unwrap();
        let cache_root = Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap();
        let cache_files_dir = cache_root.join("files");
        let store = FsStore::new(cache_root);
        let hash = hash_bytes(b"expected bytes");
        seed_link(&repo, "data.bin", hash);
        seed_remote(&remote, &cache_files_dir, hash, b"remote bytes are trusted");

        let outcome = pull(
            &repo,
            &store,
            &remote,
            &cache_files_dir,
            Utf8Path::new("."),
            PullOptions::default(),
            &Cancel::new(),
        )
        .unwrap();

        assert_eq!(outcome.downloaded, vec![hash]);
        assert_eq!(
            std::fs::read(store.object_path(hash)).unwrap(),
            b"remote bytes are trusted"
        );
    }

    #[test]
    fn verified_pull_rejects_remote_hash_mismatch() {
        let repo = FakeRepo::new("/repo");
        let remote = FakeRemote::new();
        let cache = tempfile::tempdir().unwrap();
        let cache_root = Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap();
        let cache_files_dir = cache_root.join("files");
        let store = FsStore::new(cache_root);
        let hash = hash_bytes(b"expected bytes");
        seed_link(&repo, "data.bin", hash);
        seed_remote(&remote, &cache_files_dir, hash, b"corrupt remote bytes");
        let options = PullOptions {
            jobs: 2,
            verification: DownloadVerification::VerifySha256,
        };

        let error = pull(
            &repo,
            &store,
            &remote,
            &cache_files_dir,
            Utf8Path::new("."),
            options,
            &Cancel::new(),
        )
        .unwrap_err();

        assert!(matches!(
            error,
            PullError::Store(StoreError::HashMismatch { want, .. }) if want == hash
        ));
        assert!(!store.object_path(hash).exists());
        assert_eq!(
            std::fs::read_dir(cache.path().join("tmp")).unwrap().count(),
            0
        );

        let repaired_remote = FakeRemote::new();
        seed_remote(&repaired_remote, &cache_files_dir, hash, b"expected bytes");
        let outcome = pull(
            &repo,
            &store,
            &repaired_remote,
            &cache_files_dir,
            Utf8Path::new("."),
            options,
            &Cancel::new(),
        )
        .unwrap();

        assert_eq!(outcome.downloaded, vec![hash]);
        assert_eq!(
            std::fs::read(store.object_path(hash)).unwrap(),
            b"expected bytes"
        );
        assert_eq!(
            std::fs::read_dir(cache.path().join("tmp")).unwrap().count(),
            0
        );
    }

    #[test]
    fn configured_adoption_pool_is_bounded() {
        let executor = AdoptionExecutor::new(3).unwrap();

        assert_eq!(executor.pool.current_num_threads(), 3);
    }

    #[test]
    fn already_verified_objects_are_not_downloaded() {
        let repo = FakeRepo::new("/repo");
        let remote = FakeRemote::new();
        let cache = tempfile::tempdir().unwrap();
        let cache_root = Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap();
        let cache_files_dir = cache_root.join("files");
        let store = FsStore::new(cache_root);
        let bytes = b"already local";
        let hash = hash_bytes(bytes);
        seed_link(&repo, "data.bin", hash);
        store_bytes(&store, hash, bytes);

        let outcome = pull(
            &repo,
            &store,
            &remote,
            &cache_files_dir,
            Utf8Path::new("."),
            PullOptions::default(),
            &Cancel::new(),
        )
        .unwrap();

        assert!(outcome.downloaded.is_empty());
    }

    #[test]
    fn corrupt_writable_object_is_removed_before_the_batch_download() {
        let repo = FakeRepo::new("/repo");
        let remote = FakeRemote::new();
        let cache = tempfile::tempdir().unwrap();
        let cache_root = Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap();
        let cache_files_dir = cache_root.join("files");
        let store = FsStore::new(cache_root);
        let bytes = b"correct remote bytes";
        let hash = hash_bytes(bytes);
        seed_link(&repo, "data.bin", hash);
        seed_remote(&remote, &cache_files_dir, hash, bytes);

        let object_path = store.object_path(hash);
        write_file(&object_path, b"local rot");
        let mut perms = std::fs::metadata(&object_path).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&object_path, perms).unwrap();

        let outcome = pull(
            &repo,
            &store,
            &remote,
            &cache_files_dir,
            Utf8Path::new("."),
            PullOptions::default(),
            &Cancel::new(),
        )
        .unwrap();

        assert_eq!(outcome.downloaded, vec![hash]);
        assert_eq!(std::fs::read(store.object_path(hash)).unwrap(), bytes);
        assert!(store.verified(hash, &Cancel::new()).unwrap().is_some());
    }

    #[test]
    fn remote_absence_is_reported_before_download() {
        let repo = FakeRepo::new("/repo");
        let remote = FakeRemote::new();
        let cache = tempfile::tempdir().unwrap();
        let cache_root = Utf8PathBuf::from_path_buf(cache.path().to_owned()).unwrap();
        let cache_files_dir = cache_root.join("files");
        let store = FsStore::new(cache_root);
        let hash = Sha256::from_digest([9; 32]);
        seed_link(&repo, "data.bin", hash);

        let error = pull(
            &repo,
            &store,
            &remote,
            &cache_files_dir,
            Utf8Path::new("."),
            PullOptions::default(),
            &Cancel::new(),
        )
        .unwrap_err();

        assert!(matches!(error, PullError::MissingRemoteObject { hash: got } if got == hash));
    }
}
