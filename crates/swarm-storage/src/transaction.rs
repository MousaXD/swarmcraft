use crate::{Storage, StorageError};
use fs2::FileExt;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use swarm_protocol::WorldId;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Kernel-backed serialization guard for one world's durable control/head state.
///
/// The lock file is stable and intentionally never deleted. File locks are
/// released by the operating system when this handle is dropped or a process
/// exits, so a crashed writer cannot leave a permanently wedged logical lock.
#[derive(Debug)]
pub(crate) struct WorldTransactionGuard {
    _file: File,
}

impl Storage {
    pub(crate) fn lock_world_transaction(&self, world: WorldId) -> Result<WorldTransactionGuard, StorageError> {
        self.ensure_stale_publication_clear(world)?;
        let guard = self.lock_world_transaction_for_replay(world)?;
        self.ensure_stale_publication_clear(world)?;
        Ok(guard)
    }

    /// Only isolated replay downloads may access a crash-retired anchor.
    /// Once canonical publication starts, downloads also remain fenced.
    pub(crate) fn lock_world_transaction_for_stale_download(
        &self,
        world: WorldId,
    ) -> Result<WorldTransactionGuard, StorageError> {
        let guard = self.lock_world_transaction_for_replay(world)?;
        if self.stale_publication_pending(world)? {
            return Err(StorageError::StaleReplayPublicationIncomplete(world));
        }
        Ok(guard)
    }

    /// Only the replay implementation may use the raw lock. All ordinary
    /// state writers must use the guarded lock.
    pub(crate) fn lock_world_transaction_for_replay(
        &self,
        world: WorldId,
    ) -> Result<WorldTransactionGuard, StorageError> {
        let metadata = self.world_dir(world).join("metadata");
        fs::create_dir_all(&metadata).map_err(|source| io_error(&metadata, source))?;
        let path = metadata.join(".storage-control.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|source| io_error(&path, source))?;
        FileExt::lock_exclusive(&file).map_err(|source| io_error(&path, source))?;
        Ok(WorldTransactionGuard { _file: file })
    }
}

/// Check whether a signed control record is present without allowing a dangling
/// symbolic link, directory, or filesystem error to masquerade as absence.
pub(crate) fn canonical_file_exists(path: &Path) -> Result<bool, StorageError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(StorageError::SymlinkUnsupported(path.to_path_buf())),
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(StorageError::WorldMetadataMismatch),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(io_error(path, source)),
    }
}

/// Read a canonical on-disk record without treating a dangling symlink as
/// missing state. The same rule applies to all signed control/promise files.
pub(crate) fn read_canonical_file(path: &Path) -> Result<Vec<u8>, StorageError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| io_error(path, source))?;
    if metadata.file_type().is_symlink() {
        return Err(StorageError::SymlinkUnsupported(path.to_path_buf()));
    }
    if !metadata.is_file() {
        return Err(StorageError::WorldMetadataMismatch);
    }
    fs::read(path).map_err(|source| io_error(path, source))
}

/// Confirm an already visible record without creating or replacing it.
/// Readers may race a cooperating writer, so require the same exact bytes
/// before and after synchronizing the file and its containing namespace.
pub(crate) fn confirm_existing_exact(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let parent = path.parent().ok_or(StorageError::WorldMetadataMismatch)?;
    if read_canonical_file(path)? != bytes {
        return Err(StorageError::WorldMetadataMismatch);
    }
    #[cfg(windows)]
    let file = OpenOptions::new().write(true).open(path);
    #[cfg(not(windows))]
    let file = File::open(path);
    file.and_then(|file| file.sync_all()).map_err(|error| io_error(path, error))?;
    sync_parent(parent)?;
    if let Some(container) = parent.parent().filter(|path| !path.as_os_str().is_empty()) {
        sync_parent(container)?;
    }
    if read_canonical_file(path)? != bytes {
        return Err(StorageError::WorldMetadataMismatch);
    }
    Ok(())
}

pub(crate) fn durable_atomic_write(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let parent = path.parent().ok_or_else(|| StorageError::UnsafeRelativePath(path.to_string_lossy().into_owned()))?;
    fs::create_dir_all(parent).map_err(|source| io_error(parent, source))?;
    let (temporary_path, mut temporary_file) = create_unique_temp(parent, "atomic", "tmp")?;
    let written = temporary_file.write_all(bytes).and_then(|()| temporary_file.sync_all());
    // Close before removing the owned staging file (also required on Windows).
    drop(temporary_file);
    if let Err(source) = written {
        let _ = fs::remove_file(&temporary_path);
        return Err(io_error(&temporary_path, source));
    }

    #[cfg(not(windows))]
    let published = fs::rename(&temporary_path, path);
    #[cfg(windows)]
    let published = move_file_write_through(&temporary_path, path, true);
    if let Err(source) = published {
        let _ = fs::remove_file(&temporary_path);
        return Err(io_error(path, source));
    }
    #[cfg(test)]
    if FAIL_NEXT_ATOMIC_POST_RENAME_SYNC.with(|target| {
        let mut target = target.borrow_mut();
        if target.as_deref() == Some(path) {
            *target = None;
            true
        } else {
            false
        }
    }) {
        fail_next_directory_sync_for_test(parent);
    }
    sync_parent(parent)
}

/// Publish immutable exact bytes under the caller's canonical world lock.
/// An archive already visible after a failed sync is not yet evidence that
/// the old live record can be retired. Recheck and synchronize that exact
/// file and its directory on retry, including the directory's own name.
/// Never repair conflicting bytes by overwriting historical evidence.
pub(crate) fn durable_write_exact_or_absent(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    durable_write_exact_or_absent_with_sync(path, bytes, sync_parent)
}

fn durable_write_exact_or_absent_with_sync(
    path: &Path,
    bytes: &[u8],
    mut sync_directory: impl FnMut(&Path) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let parent = path.parent().ok_or(StorageError::WorldMetadataMismatch)?;
    match fs::symlink_metadata(parent) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(StorageError::SymlinkUnsupported(parent.to_path_buf()));
        }
        Ok(metadata) if !metadata.is_dir() => return Err(StorageError::WorldMetadataMismatch),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(parent, error)),
    }
    if canonical_file_exists(path)? {
        if read_canonical_file(path)? != bytes {
            return Err(StorageError::WorldMetadataMismatch);
        }
        // A legacy create-once writer may have failed before syncing its
        // exact contents. Confirm file durability as well as the name.
        #[cfg(windows)]
        let file = OpenOptions::new().write(true).open(path);
        #[cfg(not(windows))]
        let file = File::open(path);
        file.and_then(|file| file.sync_all()).map_err(|error| io_error(path, error))?;
    } else {
        // The world lock serializes all supported writers of these names.
        // Stage and sync the complete record before publishing it, rather
        // than creating an empty/partial canonical history file.
        durable_atomic_write(path, bytes)?;
    }
    sync_directory(parent)?;
    if let Some(container) = parent.parent().filter(|path| !path.as_os_str().is_empty()) {
        sync_directory(container)?;
    }
    Ok(())
}

pub(crate) fn durable_create_once(path: &Path, bytes: &[u8]) -> Result<bool, StorageError> {
    let parent = path.parent().ok_or_else(|| StorageError::UnsafeRelativePath(path.to_string_lossy().into_owned()))?;
    fs::create_dir_all(parent).map_err(|source| io_error(parent, source))?;
    let mut file = match OpenOptions::new().create_new(true).write(true).open(path) {
        Ok(file) => file,
        Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(source) => return Err(io_error(path, source)),
    };
    if let Err(source) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(path);
        return Err(io_error(path, source));
    }
    drop(file);
    sync_parent(parent)?;
    Ok(true)
}

/// Publish a synced streaming temporary file without replacing an existing
/// canonical value. Callers serialize the destination namespace.
pub(crate) fn durable_rename_new(source: &Path, destination: &Path) -> Result<(), StorageError> {
    if canonical_file_exists(destination)? {
        return Err(StorageError::WorldMetadataMismatch);
    }
    #[cfg(windows)]
    move_file_write_through(source, destination, false).map_err(|error| io_error(destination, error))?;
    #[cfg(not(windows))]
    fs::rename(source, destination).map_err(|error| io_error(destination, error))?;
    sync_parent(destination.parent().ok_or(StorageError::WorldMetadataMismatch)?)
}

pub(crate) fn durable_remove(path: &Path) -> Result<bool, StorageError> {
    let parent = path.parent().ok_or_else(|| StorageError::UnsafeRelativePath(path.to_string_lossy().into_owned()))?;

    #[cfg(unix)]
    {
        match fs::remove_file(path) {
            Ok(()) => {
                sync_parent(parent)?;
                Ok(true)
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(source) => Err(io_error(path, source)),
        }
    }

    #[cfg(windows)]
    {
        if !path.exists() {
            return Ok(false);
        }
        let tombstone = unique_tombstone_path(parent);
        match move_file_write_through(path, &tombstone, false) {
            Ok(()) => {}
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(source) => return Err(io_error(path, source)),
        }
        // Once the write-through rename succeeds the canonical name is durably
        // gone. A crash during this best-effort cleanup can only resurrect the
        // hidden tombstone, which is never interpreted as live control state.
        match fs::remove_file(&tombstone) {
            Ok(()) => {}
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(io_error(&tombstone, source)),
        }
        Ok(true)
    }

    #[cfg(all(not(unix), not(windows)))]
    {
        match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(source) => Err(io_error(path, source)),
        }
    }
}

pub(crate) fn create_unique_temp(
    parent: &Path,
    prefix: &str,
    extension: &str,
) -> Result<(PathBuf, File), StorageError> {
    fs::create_dir_all(parent).map_err(|source| io_error(parent, source))?;
    for _ in 0..256 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".{prefix}-{}-{counter}.{extension}", std::process::id()));
        match OpenOptions::new().create_new(true).read(true).write(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(io_error(&path, source)),
        }
    }
    Err(io_error(
        parent,
        std::io::Error::new(std::io::ErrorKind::AlreadyExists, "unable to allocate unique transaction temporary file"),
    ))
}

#[cfg(windows)]
fn unique_tombstone_path(parent: &Path) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".deleted-{}-{counter}.tmp", std::process::id()))
}

#[cfg(windows)]
fn move_file_write_through(source: &Path, destination: &Path, replace_existing: bool) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing_file_name: *const u16, new_file_name: *const u16, flags: u32) -> i32;
    }

    // Rust's filesystem APIs support long Windows paths, but calling the
    // raw Win32 rename API with an ordinary absolute path does not reliably
    // do so. Canonicalize only the existing parent: the destination may not
    // exist, and the leaf must remain the entry we are actually renaming.
    // Windows canonicalize produces a verbatim (extended-length) path.
    fn native_path(path: &Path) -> std::io::Result<Vec<u16>> {
        let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let name = path
            .file_name()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing transaction filename"))?;
        let absolute = fs::canonicalize(parent)?.join(name);
        Ok(absolute.as_os_str().encode_wide().chain(std::iter::once(0)).collect())
    }
    let source = native_path(source)?;
    let destination = native_path(destination)?;
    let mut flags = MOVEFILE_WRITE_THROUGH;
    if replace_existing {
        flags |= MOVEFILE_REPLACE_EXISTING;
    }
    let result = unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) };
    if result == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// Test-only, thread-local, single-use and exact path-scoped. Never a
// production configuration, an environment variable or a process-wide hook.
#[cfg(test)]
thread_local! {
    static FAIL_NEXT_DIRECTORY_SYNC: std::cell::RefCell<Option<(PathBuf, usize)>> =
        const { std::cell::RefCell::new(None) };
    static FAIL_NEXT_ATOMIC_POST_RENAME_SYNC: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn fail_next_atomic_post_rename_sync_for_test(path: &Path) {
    FAIL_NEXT_ATOMIC_POST_RENAME_SYNC.with(|target| {
        assert!(target.borrow().is_none(), "unconsumed atomic rename test failure");
        *target.borrow_mut() = Some(path.to_path_buf());
    });
}

#[cfg(test)]
pub(crate) fn fail_next_directory_sync_for_test(directory: &Path) {
    fail_directory_sync_after_for_test(directory, 0);
}

#[cfg(test)]
pub(crate) fn fail_directory_sync_after_for_test(directory: &Path, successful_matches: usize) {
    FAIL_NEXT_DIRECTORY_SYNC.with(|target| {
        assert!(target.borrow().is_none(), "unconsumed directory sync test failure");
        *target.borrow_mut() = Some((directory.to_path_buf(), successful_matches));
    });
}

pub(crate) fn sync_parent(parent: &Path) -> Result<(), StorageError> {
    #[cfg(test)]
    if FAIL_NEXT_DIRECTORY_SYNC.with(|target| {
        let mut target = target.borrow_mut();
        let Some((directory, remaining)) = target.as_mut() else {
            return false;
        };
        if directory.as_path() != parent {
            return false;
        }
        if *remaining > 0 {
            *remaining -= 1;
            return false;
        }
        *target = None;
        true
    }) {
        return Err(io_error(parent, std::io::Error::other("injected directory sync failure")));
    }
    #[cfg(unix)]
    {
        File::open(parent).and_then(|directory| directory.sync_all()).map_err(|source| io_error(parent, source))?;
    }
    #[cfg(not(unix))]
    {
        // Windows atomic replacements and logical deletions use
        // MOVEFILE_WRITE_THROUGH above. Other non-Unix targets do not currently
        // claim stronger directory durability than their filesystem provides.
        let _ = parent;
    }
    Ok(())
}

pub(crate) fn io_error(path: impl Into<PathBuf>, source: std::io::Error) -> StorageError {
    StorageError::Io { path: path.into(), source }
}

#[cfg(test)]
mod immutable_history_tests {
    use super::*;

    #[test]
    fn exact_archive_replay_propagates_each_sync_failure_without_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("metadata/history");
        let path = parent.join("proof.postcard");
        fs::create_dir_all(&parent).unwrap();
        fs::write(&path, b"exact historical bytes").unwrap();
        // Model an interrupted prior archive write that is visible but
        // has not completed its directory durability barrier.
        for fail_at in [parent.clone(), parent.parent().unwrap().to_path_buf()] {
            let mut attempted = Vec::new();
            let result = durable_write_exact_or_absent_with_sync(&path, b"exact historical bytes", |directory| {
                attempted.push(directory.to_path_buf());
                if directory == fail_at {
                    return Err(io_error(directory, std::io::Error::other("injected directory sync failure")));
                }
                sync_parent(directory)
            });
            assert!(matches!(result, Err(StorageError::Io { path, .. }) if path == fail_at));
            assert_eq!(attempted.first(), Some(&parent));
            assert_eq!(attempted.last(), Some(&fail_at));
            assert_eq!(fs::read(&path).unwrap(), b"exact historical bytes");
        }
        durable_write_exact_or_absent(&path, b"exact historical bytes").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"exact historical bytes");
    }

    #[test]
    fn newly_published_archive_sync_failure_is_resumable_without_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("metadata/history");
        let path = parent.join("proof.postcard");
        let result = durable_write_exact_or_absent_with_sync(&path, b"complete proof", |directory| {
            if directory == parent.parent().unwrap() {
                return Err(io_error(directory, std::io::Error::other("injected new namespace sync failure")));
            }
            sync_parent(directory)
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"complete proof");
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
        durable_write_exact_or_absent(&path, b"complete proof").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"complete proof");
    }

    #[test]
    fn immutable_history_new_and_exact_replay_refuse_conflicting_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("metadata/history/proof.postcard");
        durable_write_exact_or_absent(&path, b"proof").unwrap();
        let original = fs::metadata(&path).unwrap();
        durable_write_exact_or_absent(&path, b"proof").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(original.ino(), fs::metadata(&path).unwrap().ino());
        }
        assert_eq!(original.len(), 5);
        assert!(matches!(durable_write_exact_or_absent(&path, b"conflict"), Err(StorageError::WorldMetadataMismatch)));
        assert_eq!(fs::read(&path).unwrap(), b"proof");
    }

    #[cfg(unix)]
    #[test]
    fn immutable_history_refuses_symlinked_namespace_and_entry() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let history = temp.path().join("history");
        symlink(&outside, &history).unwrap();
        let entry = history.join("proof.postcard");
        assert!(matches!(durable_write_exact_or_absent(&entry, b"proof"),
            Err(StorageError::SymlinkUnsupported(path)) if path == history));
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        fs::remove_file(&history).unwrap();
        fs::create_dir(&history).unwrap();
        let outside_entry = outside.join("proof.postcard");
        fs::write(&outside_entry, b"proof").unwrap();
        symlink(&outside_entry, &entry).unwrap();
        assert!(matches!(durable_write_exact_or_absent(&entry, b"proof"),
            Err(StorageError::SymlinkUnsupported(path)) if path == entry));
        assert_eq!(fs::read(&outside_entry).unwrap(), b"proof");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn atomic_publication_and_removal_support_deep_import_paths() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp
            .path()
            .join(".import-staging")
            .join("a".repeat(64))
            .join("worlds")
            .join("b".repeat(64))
            .join("metadata/membership-history");
        let path = parent.join(format!("{}.postcard", "c".repeat(64)));
        assert!(path.as_os_str().to_string_lossy().len() > 260);
        durable_atomic_write(&path, b"first").unwrap();
        assert_eq!(read_canonical_file(&path).unwrap(), b"first");
        durable_atomic_write(&path, b"replacement").unwrap();
        assert_eq!(read_canonical_file(&path).unwrap(), b"replacement");
        assert!(durable_remove(&path).unwrap());
        assert!(!canonical_file_exists(&path).unwrap());
    }
}

#[cfg(test)]
mod atomic_failure_tests {
    use super::*;

    #[test]
    fn failed_atomic_replacement_removes_only_owned_staging_file() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("non-file-target");
        fs::create_dir(&target).unwrap();
        let retained = target.join("retained");
        fs::write(&retained, b"preserve").unwrap();
        let previous_crash = temp.path().join(".atomic-prior-crash.tmp");
        fs::write(&previous_crash, b"evidence").unwrap();
        for _ in 0..3 {
            assert!(durable_atomic_write(&target, b"replacement").is_err());
            assert_eq!(fs::read(&retained).unwrap(), b"preserve");
            assert_eq!(fs::read(&previous_crash).unwrap(), b"evidence");
            assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
        }
    }
}
