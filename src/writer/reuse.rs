//! Opt-in reuse of verified compressed bytes. An unavailable or incompatible
//! source is a cache miss. Destination errors and cancellation are final.

use super::{
    EntrySource, PakWriteEntry, PakWriter, Progress, WritePlan, WriteProgress, WriteReport, atomic,
    encode,
};
use crate::xctd::GroupEdits;
use crate::{
    CompressionLevel, DecodeOptions, PakArchive, PakCompression, PakError, PakFormat,
    PakFormatHint, PakIndex, PakReader, Result,
};
use std::io::{Cursor, Read, Seek, Write};
use std::ops::ControlFlow;
use std::path::Path;

/// Which compressed units were retained during an opt-in repack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reuse {
    /// The source was unavailable, incompatible or had no reusable payloads.
    FullRebuild,
    Zlib {
        copied_entries: usize,
    },
    /// Original physical slot boundaries were preserved.
    Xctd {
        copied_groups: usize,
        rewritten_groups: usize,
    },
}

/// Output summary, including the actual reuse strategy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepackReport {
    pub write: WriteReport,
    pub reuse: Reuse,
}

impl PakArchive {
    /// Whether the current output settings permit reuse of original compressed
    /// data. Actual eligibility requires comparing the bytes at save time.
    pub fn can_reuse_compression(&self) -> bool {
        let options = self.options();
        self.source_info().is_some_and(|source| {
            source.format == options.format
                && source.path_separator == options.path_separator
                && options.compression_level == CompressionLevel::Default
                && matches!(
                    source.format,
                    PakFormat::Xbox360Xctd
                        | PakFormat::Flat {
                            compression: PakCompression::Zlib,
                            ..
                        }
                )
        })
    }
}

/// Encode an edited archive, reusing verified streams or groups from
/// `original`. Pass an empty slice to request an unconditional full rebuild.
pub fn to_bytes_reusing(archive: &PakArchive, original: &[u8]) -> Result<(Vec<u8>, RepackReport)> {
    let mut output = Cursor::new(Vec::new());
    let report = repack(
        archive,
        original,
        &mut output,
        |_| ControlFlow::Continue(()),
    )?;
    Ok((output.into_inner(), report))
}

/// Atomically save with the same reuse rules as [`to_bytes_reusing`].
pub fn to_path_atomic_reusing(
    archive: &PakArchive,
    original: &[u8],
    path: impl AsRef<Path>,
) -> Result<RepackReport> {
    to_path_atomic_reusing_with_progress(archive, original, path, |_| ControlFlow::Continue(()))
}

/// Cancellable variant of [`to_path_atomic_reusing`]. A failed group fit
/// restarts the canonical encoder without regressing reported progress.
pub fn to_path_atomic_reusing_with_progress<F>(
    archive: &PakArchive,
    original: &[u8],
    path: impl AsRef<Path>,
    observer: F,
) -> Result<RepackReport>
where
    F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>,
{
    archive.validate_for_write()?;
    atomic::replace(path.as_ref(), |file| {
        repack(archive, original, file, observer)
    })
}

fn repack<W: Write + Seek, F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>>(
    archive: &PakArchive,
    original: &[u8],
    output: &mut W,
    mut observer: F,
) -> Result<RepackReport> {
    let mut writer = PakWriter::from_archive(archive);
    let eligible = !original.is_empty() && archive.can_reuse_compression();
    let mut zlib = None;
    // The comparison sink never touches the destination. If it rejects a
    // group, keep checking for cancellation while replaying the same input.
    let mut high_water: Option<WriteProgress<'_>> = None;
    let mut notify = |event: &WriteProgress<'_>| {
        if let Some(last) = &high_water
            && (event.total_input_bytes < last.total_input_bytes
                || (event.phase != super::WritePhase::Finishing
                    && event.entry_index < last.entry_index))
        {
            return observer(last);
        }
        high_water = Some(WriteProgress {
            path: event.entry_index.map(|i| archive.entries()[i].path()),
            ..*event
        });
        observer(event)
    };
    if eligible {
        match archive.options().format {
            PakFormat::Xbox360Xctd => {
                if let Some(report) = try_xctd(&mut writer, original, output, &mut notify)? {
                    return Ok(report);
                }
            }
            PakFormat::Flat { .. } => zlib = ZlibSource::open(archive, original),
        }
    }
    let write = writer.write_with_source(output, notify, zlib.as_mut())?;
    let reuse = match zlib.map(|s| s.copied) {
        Some(copied_entries) if copied_entries > 0 => Reuse::Zlib { copied_entries },
        _ => Reuse::FullRebuild,
    };
    Ok(RepackReport { write, reuse })
}

fn try_xctd<W: Write, F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>>(
    writer: &mut PakWriter<'_>,
    original: &[u8],
    output: &mut W,
    observer: F,
) -> Result<Option<RepackReport>> {
    let mut plan = WritePlan::new(writer)?;
    let Some(mut edits) = plan
        .xctd_len(writer)
        .and_then(|length| GroupEdits::new(original, writer.xctd, length))
    else {
        return Ok(None);
    };
    let mut progress = Progress::start(observer, writer.entries.len(), plan.input_size)?;
    match encode::write_flat(writer, &mut plan, &mut edits, &mut progress, None) {
        Ok(_) if edits.complete() => {}
        // Only the in-memory source comparison can fail with I/O here.
        Ok(_) | Err(PakError::Io(_)) => return Ok(None),
        Err(error) => return Err(error),
    }
    let (copied_groups, rewritten_groups) = edits.write_to(output)?;
    output.flush()?;
    progress.finish()?;
    Ok(Some(RepackReport {
        write: WriteReport {
            bytes_written: original.len() as u64,
            entries_written: writer.entries.len(),
            input_bytes: plan.input_size,
            warnings: std::mem::take(&mut writer.warnings),
        },
        reuse: Reuse::Xctd {
            copied_groups,
            rewritten_groups,
        },
    }))
}

pub(super) struct ZlibSource<'a> {
    original: &'a [u8],
    reader: PakReader<Cursor<&'a [u8]>>,
    index: PakIndex,
    copied: usize,
}

impl<'a> ZlibSource<'a> {
    fn open(archive: &PakArchive, original: &'a [u8]) -> Option<Self> {
        let source = archive.source_info()?;
        let options = DecodeOptions {
            format_hint: PakFormatHint::Exact(source.format),
            ..Default::default()
        };
        let reader = PakReader::with_options(Cursor::new(original), options).ok()?;
        if reader.source_info() != source {
            return None;
        }
        Some(Self {
            original,
            index: reader.index_snapshot(),
            reader,
            copied: 0,
        })
    }

    // A matching name or position only selects a candidate. Validate every
    // decoded byte, exact input consumption and EOF before copying its stream.
    fn candidate(&self, index: usize, entry: &PakWriteEntry<'_>) -> Option<(usize, &'a [u8])> {
        let candidate = if self
            .index
            .entry_info(index)
            .is_some_and(|info| info.path() == entry.path())
        {
            index
        } else {
            self.index
                .find_entry(entry.path.as_bytes())
                .unwrap_or(index)
        };
        let record = self.index.entries.get(candidate)?;
        if record.info.flat_compression() != PakCompression::Zlib
            || record.info.original_size() != entry.original_size
        {
            return None;
        }
        let start = usize::try_from(record.payload_offset).ok()?;
        let end = start.checked_add(usize::try_from(record.info.stored_size()).ok()?)?;
        Some((candidate, self.original.get(start..end)?))
    }

    pub(super) fn matching<F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>>(
        &mut self,
        index: usize,
        entry: &PakWriteEntry<'_>,
        scratch: &mut [u8],
        progress: &mut Progress<F>,
    ) -> Result<Option<&'a [u8]>> {
        let EntrySource::Bytes(bytes) = &entry.source else {
            return Ok(None);
        };
        let Some((candidate, stored)) = self.candidate(index, entry) else {
            return Ok(None);
        };
        let Ok(mut stream) = self.reader.open_entry(candidate) else {
            return Ok(None);
        };
        let mut checked = 0;
        for chunk in bytes.chunks(scratch.len()) {
            progress.entry(index, entry, checked)?;
            let previous = &mut scratch[..chunk.len()];
            if stream.read_exact(previous).is_err() || previous != chunk {
                return Ok(None);
            }
            checked += chunk.len() as u64;
        }
        if stream.finish().is_err() {
            return Ok(None);
        }
        self.copied += 1;
        Ok(Some(stored))
    }
}
