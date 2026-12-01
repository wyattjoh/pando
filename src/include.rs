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
}

#[derive(serde::Serialize)]
pub(crate) struct Skipped {
    pub(crate) path: crate::protocol::BytePath,
    pub(crate) reason: &'static str,
}

pub(crate) fn copy(source: &Path, destination: &Path, include_file: &Path) -> Result<CopyReport> {
    let selected = RepositoryObservation::new(source).included_ignored_files(include_file)?;
    let mut report = CopyReport {
        copied: 0,
        cloned: Vec::new(),
        skipped: Vec::new(),
    };
    for selection in selected {
        let from = source.join(&selection.path);
        let to = destination.join(&selection.path);
        if selection.directory {
            match clone_directory(&from, &to) {
                Ok(true) => report.cloned.push(selection.path),
                Ok(false) => report.skipped.push(Skipped {
                    path: crate::protocol::BytePath::path(&selection.path),
                    reason: "clone_unsupported",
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

fn clone_directory(source: &Path, destination: &Path) -> Result<bool> {
    clone_directory_with(source, destination, clonefile)
}

fn clone_directory_with(
    source: &Path,
    destination: &Path,
    clone: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<bool> {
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
            if let Err(error) = fs::rename(&staging, destination) {
                let _ = fs::remove_dir_all(&staging);
                return Err(error).context(format!(
                    "failed to rename clone staging {} into {}",
                    staging.display(),
                    destination.display()
                ));
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(error.into()),
        Err(error) if clone_unsupported(&error) => {
            let _ = fs::remove_dir_all(&staging);
            Ok(false)
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            Err(error.into())
        }
    }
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

#[cfg(not(target_os = "macos"))]
fn clonefile(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

fn clone_unsupported(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported || matches!(error.raw_os_error(), Some(45 | 95 | 38))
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
        assert!(clone_directory_with(
            &source,
            &destination,
            |source, staging| {
                fs::create_dir(staging)?;
                fs::copy(source.join("marker"), staging.join("marker"))?;
                Ok(())
            }
        )?);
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
        assert!(!clone_directory_with(
            &source,
            &destination,
            |_source, staging| {
                fs::create_dir(staging)?;
                Err(io::Error::from(io::ErrorKind::Unsupported))
            }
        )?);
        assert!(!destination.exists());
        assert_eq!(fs::read_dir(destination.parent().unwrap())?.count(), 0);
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
