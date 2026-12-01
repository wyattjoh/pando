//! Copies the Git-ignored files a `.worktreeinclude` selects into a new worktree.
//!
//! The file uses gitignore syntax and is read from the source worktree. Only
//! untracked files that Git also ignores are candidates, so tracked content is
//! never duplicated and an overly broad pattern cannot pull in stray work.
//! Existing destination entries are never overwritten, and symbolic links are
//! recreated rather than followed.

use std::{
    fs, io,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

use crate::git::RepositoryObservation;

/// The include file's name, read from the root of the source worktree.
pub(crate) const FILE_NAME: &str = ".worktreeinclude";

/// Returns the include file inside `source` when one exists.
#[must_use]
pub(crate) fn include_file(source: &Path) -> Option<PathBuf> {
    let path = source.join(FILE_NAME);
    path.is_file().then_some(path)
}

/// Copies every selected file from `source` into `destination`.
///
/// Returns how many entries were copied; entries already present in
/// `destination` are skipped rather than counted.
///
/// # Errors
///
/// Returns an error when Git cannot list the selection or a copy fails.
pub(crate) struct CopyReport {
    pub(crate) copied: usize,
    pub(crate) cloned: Vec<PathBuf>,
    pub(crate) skipped: Vec<Skipped>,
    pub(crate) absolute_path_warnings: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, schemars::JsonSchema, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SkipReason {
    CloneUnsupported,
    DestinationExists,
    ContainsWorktree,
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::CloneUnsupported => "clone_unsupported",
            Self::DestinationExists => "destination_exists",
            Self::ContainsWorktree => "contains_worktree",
        })
    }
}

#[derive(Clone, Debug, schemars::JsonSchema, serde::Serialize)]
pub(crate) struct Skipped {
    pub(crate) path: crate::protocol::BytePath,
    pub(crate) reason: SkipReason,
}

#[derive(schemars::JsonSchema, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EffectDetails {
    pub(crate) include_file: crate::protocol::BytePath,
    pub(crate) copied: Option<usize>,
    pub(crate) cloned: Option<Vec<crate::protocol::BytePath>>,
    pub(crate) skipped: Option<Vec<Skipped>>,
    pub(crate) absolute_path_warnings: Option<Vec<crate::protocol::BytePath>>,
}

pub(crate) fn copy(
    source: &Path,
    destination: &Path,
    include_file: &Path,
    registered_worktrees: &[PathBuf],
) -> Result<CopyReport> {
    let selected = RepositoryObservation::new(source).included_ignored_files(include_file)?;
    let mut report = CopyReport {
        copied: 0,
        cloned: Vec::new(),
        skipped: Vec::new(),
        absolute_path_warnings: Vec::new(),
    };
    for selection in selected {
        let from = source.join(&selection.path);
        let to = destination.join(&selection.path);
        if selection.directory {
            let canonical_source = from.canonicalize().unwrap_or_else(|_| from.clone());
            if registered_worktrees.iter().any(|worktree| {
                worktree
                    .canonicalize()
                    .unwrap_or_else(|_| worktree.clone())
                    .starts_with(&canonical_source)
            }) {
                report.skipped.push(Skipped {
                    path: crate::protocol::BytePath::path(&selection.path),
                    reason: SkipReason::ContainsWorktree,
                });
                continue;
            }
            // Atomic directory clones cannot omit embedded repositories. Inspect directory
            // entries before cloning, without opening or copying leaf-file contents.
            if contains_git_directory(&from).with_context(|| {
                format!(
                    "failed to inspect {} for nested repositories",
                    from.display()
                )
            })? {
                continue;
            }
            if fs::symlink_metadata(&to).is_ok() {
                report.skipped.push(Skipped {
                    path: crate::protocol::BytePath::path(&selection.path),
                    reason: SkipReason::DestinationExists,
                });
                continue;
            }
            match clone_directory(&from, &to) {
                Ok(CloneResult::Cloned) => {
                    if from.join("pyvenv.cfg").is_file() || from.join("CMakeCache.txt").is_file() {
                        report.absolute_path_warnings.push(selection.path.clone());
                    }
                    report.cloned.push(selection.path);
                }
                Ok(CloneResult::Skipped(reason)) => report.skipped.push(Skipped {
                    path: crate::protocol::BytePath::path(&selection.path),
                    reason,
                }),
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to clone {}", selection.path.display()));
                }
            }
        } else if copy_entry(&from, &to)
            .with_context(|| format!("failed to copy {}", selection.path.display()))?
        {
            report.copied += 1;
        }
    }
    Ok(report)
}

#[derive(Debug)]
enum CloneResult {
    Cloned,
    Skipped(SkipReason),
}

fn contains_git_directory(root: &Path) -> Result<bool> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if entry.file_name() == ".git" {
                return Ok(true);
            }
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(false)
}

fn clone_directory(source: &Path, destination: &Path) -> Result<CloneResult> {
    clone_directory_with(source, destination, clonefile)
}

fn clone_directory_with(
    source: &Path,
    destination: &Path,
    clone: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<CloneResult> {
    let parent = destination
        .parent()
        .context("clone destination has no parent")?;
    fs::create_dir_all(parent)?;
    let name = destination
        .file_name()
        .context("clone destination has no name")?;
    let staging = parent.join(clone_staging_name(name));
    if staging.exists() {
        anyhow::bail!("clone staging path already exists");
    }
    match clone(source, &staging) {
        Ok(()) => {
            if let Err(error) = publish_no_replace(&staging, destination) {
                let _ = fs::remove_dir_all(&staging);
                if error.kind() == io::ErrorKind::AlreadyExists {
                    return Ok(CloneResult::Skipped(SkipReason::DestinationExists));
                }
                return Err(error).context(format!(
                    "failed to publish clone staging {} into {}",
                    staging.display(),
                    destination.display()
                ));
            }
            Ok(CloneResult::Cloned)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Ok(CloneResult::Skipped(SkipReason::DestinationExists))
        }
        Err(error) if clone_unsupported(&error) => {
            let _ = fs::remove_dir_all(&staging);
            Ok(CloneResult::Skipped(SkipReason::CloneUnsupported))
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            Err(error.into())
        }
    }
}

#[cfg(target_os = "macos")]
fn publish_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let source =
        CString::new(source.as_os_str().as_bytes()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    // RENAME_EXCL makes the directory publication atomic and refuses any existing path.
    // SAFETY: both C strings remain alive for the duration of renamex_np.
    if unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn publish_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let source =
        CString::new(source.as_os_str().as_bytes()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: both C strings remain alive for the duration of renameat2.
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn publish_no_replace(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

fn clone_staging_name(name: &std::ffi::OsStr) -> std::ffi::OsString {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let mut bytes = Vec::from(b".".as_slice());
    bytes.extend_from_slice(name.as_bytes());
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    bytes.extend_from_slice(
        format!(
            ".pando-clone-{}-{nonce}-{}",
            std::process::id(),
            CLONE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
        .as_bytes(),
    );
    std::ffi::OsString::from_vec(bytes)
}

static CLONE_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(target_os = "macos")]
fn clonefile(source: &Path, destination: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    unsafe extern "C" {
        fn clonefile(src: *const i8, dst: *const i8, flags: u32) -> i32;
    }
    let source =
        CString::new(source.as_os_str().as_bytes()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let destination = CString::new(destination.as_os_str().as_bytes())
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    // SAFETY: both C strings remain alive for the duration of clonefile.
    if unsafe { clonefile(source.as_ptr(), destination.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn clonefile(source: &Path, destination: &Path) -> io::Result<()> {
    clone_linux_tree(source, destination)
}

#[cfg(target_os = "linux")]
fn clone_linux_tree(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() {
        return symlink(fs::read_link(source)?, destination);
    }
    if metadata.is_dir() {
        fs::create_dir(destination)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            clone_linux_tree(&entry.path(), &destination.join(entry.file_name()))?;
        }
        fs::set_permissions(destination, fs::Permissions::from_mode(metadata.mode()))?;
        fs::File::open(destination)?.set_times(
            fs::FileTimes::new()
                .set_accessed(metadata.accessed()?)
                .set_modified(metadata.modified()?),
        )?;
        return Ok(());
    }
    if !metadata.is_file() {
        return Ok(());
    }

    let input = fs::File::open(source)?;
    let output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    // FICLONE: the kernel rejects unsupported filesystems; never fall back to a byte copy.
    // SAFETY: both descriptors are valid for the duration of the ioctl call.
    if unsafe { libc::ioctl(output.as_raw_fd(), 0x4004_9409_u64, input.as_raw_fd()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    fs::set_permissions(destination, fs::Permissions::from_mode(metadata.mode()))?;
    output.set_times(
        fs::FileTimes::new()
            .set_accessed(metadata.accessed()?)
            .set_modified(metadata.modified()?),
    )?;
    Ok(())
}

#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn clonefile(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

fn clone_unsupported(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported
        || matches!(error.raw_os_error(), Some(22 | 18 | 45 | 95 | 38))
}

fn copy_entry(from: &Path, to: &Path) -> Result<bool> {
    match fs::symlink_metadata(to) {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = match fs::symlink_metadata(from) {
        Ok(metadata) => metadata,
        // The file disappeared after Git listed it; there is nothing to copy.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    if metadata.file_type().is_symlink() {
        symlink(fs::read_link(from)?, to)?;
    } else if metadata.is_file() {
        fs::copy(from, to)?;
    } else {
        return Ok(false);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::{fs, io};

    use super::copy_entry;

    #[test]
    fn clone_stages_then_renames_directory_as_one_unit() -> anyhow::Result<()> {
        use super::clone_directory_with;
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let destination = temp.path().join("new/directory");
        fs::create_dir_all(&source)?;
        fs::write(source.join("marker"), "data")?;
        assert!(matches!(
            clone_directory_with(&source, &destination, |source, staging| {
                fs::create_dir(staging)?;
                fs::copy(source.join("marker"), staging.join("marker"))?;
                Ok(())
            })?,
            super::CloneResult::Cloned
        ));
        assert_eq!(fs::read_to_string(destination.join("marker"))?, "data");
        assert_eq!(fs::read_dir(destination.parent().unwrap())?.count(), 1);
        Ok(())
    }

    #[test]
    fn unsupported_clone_removes_its_staging_path_without_copying() -> anyhow::Result<()> {
        use super::clone_directory_with;
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let destination = temp.path().join("new/directory");
        fs::create_dir_all(&source)?;
        assert!(matches!(
            clone_directory_with(&source, &destination, |_source, staging| {
                fs::create_dir(staging)?;
                Err(io::Error::from(io::ErrorKind::Unsupported))
            })?,
            super::CloneResult::Skipped(super::SkipReason::CloneUnsupported)
        ));
        assert!(!destination.exists());
        assert_eq!(fs::read_dir(destination.parent().unwrap())?.count(), 0);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_reflink_walk_preserves_tree_metadata_and_symlinks() -> anyhow::Result<()> {
        use super::{clone_directory_with, clonefile};
        use std::{
            os::unix::fs::{PermissionsExt, symlink},
            path::PathBuf,
        };

        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        fs::create_dir_all(source.join("nested"))?;
        let file = source.join("nested/file");
        fs::write(&file, "contents")?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640))?;
        let modified =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        fs::File::open(&file)?.set_times(fs::FileTimes::new().set_modified(modified))?;
        symlink("../outside", source.join("nested/link"))?;

        match clone_directory_with(&source, &destination, clonefile)? {
            super::CloneResult::Cloned => {
                assert_eq!(fs::read(destination.join("nested/file"))?, b"contents");
                assert_eq!(
                    fs::metadata(destination.join("nested/file"))?
                        .permissions()
                        .mode()
                        & 0o777,
                    0o640
                );
                assert_eq!(
                    fs::metadata(destination.join("nested/file"))?.modified()?,
                    modified
                );
                assert_eq!(
                    fs::read_link(destination.join("nested/link"))?,
                    PathBuf::from("../outside")
                );
            }
            super::CloneResult::Skipped(reason) => {
                assert_eq!(reason, super::SkipReason::CloneUnsupported);
                assert!(!destination.exists());
                assert_eq!(fs::read_dir(temp.path())?.count(), 1);
            }
        }
        Ok(())
    }

    #[test]
    fn failed_clone_removes_its_partial_staging_path() -> anyhow::Result<()> {
        use super::clone_directory_with;
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let destination = temp.path().join("new/directory");
        fs::create_dir_all(&source)?;
        let error = clone_directory_with(&source, &destination, |_source, staging| {
            fs::create_dir(staging)?;
            fs::write(staging.join("partial"), "partial")?;
            Err(io::Error::from(io::ErrorKind::Other))
        })
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Other
        );
        assert!(!destination.exists());
        assert_eq!(fs::read_dir(destination.parent().unwrap())?.count(), 0);
        Ok(())
    }

    #[test]
    fn clone_publication_never_replaces_a_concurrent_destination() -> anyhow::Result<()> {
        use super::{CloneResult, clone_directory_with};
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("source");
        let destination = temp.path().join("new/directory");
        fs::create_dir_all(&source)?;
        assert!(matches!(
            clone_directory_with(&source, &destination, |_, staging| {
                fs::create_dir(staging)?;
                fs::create_dir_all(&destination)?;
                fs::write(destination.join("marker"), "concurrent")?;
                Ok(())
            })?,
            CloneResult::Skipped(super::SkipReason::DestinationExists)
        ));
        assert_eq!(
            fs::read_to_string(destination.join("marker"))?,
            "concurrent"
        );
        Ok(())
    }

    #[test]
    fn existing_destination_entries_are_never_overwritten() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let from = temp.path().join("from");
        let to = temp.path().join("to");
        fs::write(&from, "source")?;
        fs::write(&to, "kept")?;
        assert!(!copy_entry(&from, &to)?);
        assert_eq!(fs::read_to_string(&to)?, "kept");
        Ok(())
    }

    #[test]
    fn symbolic_links_are_recreated_not_followed() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let from = temp.path().join("link");
        std::os::unix::fs::symlink("missing-target", &from)?;
        let to = temp.path().join("nested/link");
        assert!(copy_entry(&from, &to)?);
        assert_eq!(fs::read_link(&to)?, fs::read_link(&from)?);
        Ok(())
    }
}
