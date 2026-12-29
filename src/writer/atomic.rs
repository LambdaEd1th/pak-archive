//! Transactional file replacement. All encoder paths use the same cleanup.

use super::{PakWriter, WriteProgress, WriteReport};
use crate::{PakArchive, PakError, Result};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Transactionally replace a filesystem path using a temporary file in the
/// same directory. A failed or cancelled write leaves the destination intact.
pub fn to_path_atomic(archive: &PakArchive, path: impl AsRef<Path>) -> Result<WriteReport> {
    to_path_atomic_with_progress(archive, path, |_| ControlFlow::Continue(()))
}

pub fn to_path_atomic_with_progress<F>(
    archive: &PakArchive,
    path: impl AsRef<Path>,
    observer: F,
) -> Result<WriteReport>
where
    F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>,
{
    archive.validate_for_write()?;
    replace(path.as_ref(), |file| {
        PakWriter::from_archive(archive).write_seekable_with_progress(file, observer)
    })
}

pub(super) fn replace<T>(path: &Path, write: impl FnOnce(&mut File) -> Result<T>) -> Result<T> {
    let (temporary_path, mut temporary) = create_temporary_sibling(path)?;
    let result = write(&mut temporary).and_then(|report| {
        temporary.flush()?;
        temporary.sync_all()?;
        Ok(report)
    });
    drop(temporary);
    match result {
        Ok(report) => match std::fs::rename(&temporary_path, path) {
            Ok(()) => Ok(report),
            Err(error) => {
                let _ = std::fs::remove_file(&temporary_path);
                Err(error.into())
            }
        },
        Err(error) => {
            let _ = std::fs::remove_file(&temporary_path);
            Err(error)
        }
    }
}

fn create_temporary_sibling(path: &Path) -> Result<(PathBuf, File)> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("pak-output");
    for _ in 0..128 {
        let sequence = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{file_name}.{}.{}.tmp",
            std::process::id(),
            sequence
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(PakError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique temporary PAK path",
    )))
}
