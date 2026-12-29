//! Report input progress independently of the output codec.

use super::PakWriteEntry;
use crate::{PakError, PakPath, Result};
use std::ops::ControlFlow;

/// Stage reported by a source-streaming write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WritePhase {
    Preparing,
    Entry,
    Finishing,
}

/// Monotonic write progress. Returning [`ControlFlow::Break`] from the
/// observer cancels the operation at the next chunk boundary.
#[derive(Debug, Clone, Copy)]
pub struct WriteProgress<'a> {
    pub phase: WritePhase,
    pub entry_index: Option<usize>,
    pub entries_total: usize,
    pub path: Option<&'a PakPath>,
    pub entry_bytes: u64,
    pub entry_total: u64,
    pub total_input_bytes: u64,
    pub total_input_size: u64,
}

/// Non-fatal normalization performed by a canonical writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteWarning {
    LegacyDirectoryLayoutNormalized,
}

/// Summary of a completed write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteReport {
    pub bytes_written: u64,
    pub entries_written: usize,
    pub input_bytes: u64,
    pub warnings: Vec<WriteWarning>,
}

pub(super) struct Progress<F> {
    observer: F,
    entries: usize,
    total: u64,
    completed: u64,
}

impl<F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>> Progress<F> {
    pub fn start(observer: F, entries: usize, total: u64) -> Result<Self> {
        let mut progress = Self {
            observer,
            entries,
            total,
            completed: 0,
        };
        progress.report(WritePhase::Preparing, None, 0)?;
        Ok(progress)
    }

    pub fn entry(&mut self, index: usize, entry: &PakWriteEntry<'_>, bytes: u64) -> Result<()> {
        self.report(WritePhase::Entry, Some((index, entry)), bytes)?;
        if bytes == entry.original_size {
            self.completed += bytes;
        }
        Ok(())
    }

    pub fn finish(&mut self) -> Result<()> {
        debug_assert_eq!(self.completed, self.total);
        self.report(WritePhase::Finishing, None, 0)
    }

    fn report(
        &mut self,
        phase: WritePhase,
        entry: Option<(usize, &PakWriteEntry<'_>)>,
        bytes: u64,
    ) -> Result<()> {
        let progress = WriteProgress {
            phase,
            entry_index: entry.map(|(i, _)| i),
            entries_total: self.entries,
            path: entry.map(|(_, e)| e.path()),
            entry_bytes: bytes,
            entry_total: entry.map_or(0, |(_, e)| e.original_size),
            total_input_bytes: self.completed + bytes,
            total_input_size: self.total,
        };
        if (self.observer)(&progress).is_break() {
            return Err(PakError::Cancelled);
        }
        Ok(())
    }
}
