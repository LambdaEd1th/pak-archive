//! Validated, source-streaming PAK writer.

use std::fs::{File, OpenOptions};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::Compression;
use flate2::write::ZlibEncoder;

use crate::archive::{PakArchive, PakEntry, PakTimestamp, validate_entry_path};
use crate::error::{PakError, Result};
use crate::options::{
    EncodeOptions, FlatProfile, PakCompression, PakDirectoryLayout, PakFormat, XctdMetadata,
};
use crate::path::PakPath;
use crate::wire::{PAK_MAGIC, PAK_VERSION, PC_XOR_KEY};
use crate::xctd::XctdWriter;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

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

/// One entry whose payload is supplied by a reader rather than an owned
/// archive buffer.
pub struct PakWriteEntry<'a> {
    path: PakPath,
    timestamp: PakTimestamp,
    ps3_compression: Option<PakCompression>,
    original_size: u64,
    source: Box<dyn Read + 'a>,
}

impl<'a> PakWriteEntry<'a> {
    pub fn new(path: impl Into<PakPath>, original_size: u64, source: impl Read + 'a) -> Self {
        Self {
            path: path.into(),
            timestamp: PakTimestamp::None,
            ps3_compression: None,
            original_size,
            source: Box::new(source),
        }
    }

    pub fn from_entry(entry: &'a PakEntry) -> Self {
        Self {
            path: entry.path().clone(),
            timestamp: entry.timestamp(),
            ps3_compression: entry.ps3_compression(),
            original_size: entry.data().len() as u64,
            source: Box::new(Cursor::new(entry.data())),
        }
    }

    pub fn with_popcap_time(mut self, time: u64) -> Self {
        self.timestamp = PakTimestamp::PopCap(time);
        self
    }

    /// Choose a per-file storage method for PS3 output.
    pub fn with_ps3_compression(mut self, compression: PakCompression) -> Self {
        self.ps3_compression = Some(compression);
        self
    }

    pub fn path(&self) -> &PakPath {
        &self.path
    }

    pub const fn original_size(&self) -> u64 {
        self.original_size
    }
}

/// Streaming archive plan. Entry sources are consumed exactly once.
pub struct PakWriter<'a> {
    options: EncodeOptions,
    xctd: XctdMetadata,
    entries: Vec<PakWriteEntry<'a>>,
    warnings: Vec<WriteWarning>,
}

impl<'a> PakWriter<'a> {
    pub fn new(options: EncodeOptions) -> Self {
        Self {
            options,
            xctd: XctdMetadata::default(),
            entries: Vec::new(),
            warnings: Vec::new(),
        }
    }

    pub fn from_archive(archive: &'a PakArchive) -> Self {
        let mut warnings = Vec::new();
        if archive
            .source_info()
            .is_some_and(|source| source.directory_layout == PakDirectoryLayout::LegacyToolkitZlib)
        {
            warnings.push(WriteWarning::LegacyDirectoryLayoutNormalized);
        }
        Self {
            options: archive.options(),
            xctd: archive
                .source_info()
                .and_then(|source| source.xctd)
                .unwrap_or_default(),
            entries: archive
                .entries()
                .iter()
                .map(PakWriteEntry::from_entry)
                .collect(),
            warnings,
        }
    }

    pub fn options(&self) -> EncodeOptions {
        self.options
    }

    pub fn push_entry(&mut self, entry: PakWriteEntry<'a>) -> Result<usize> {
        validate_entry_path(self.entries.len(), &entry.path)?;
        let index = self.entries.len();
        self.entries.push(entry);
        Ok(index)
    }

    pub fn entries(&self) -> impl ExactSizeIterator<Item = &PakWriteEntry<'a>> {
        self.entries.iter()
    }

    /// Validate all metadata and wire-size constraints without mutating output.
    pub fn validate(&self) -> Result<()> {
        for (index, entry) in self.entries.iter().enumerate() {
            validate_wire_entry(index, entry)?;
        }
        Ok(())
    }

    pub fn write_seekable<W: Write + Seek>(self, writer: &mut W) -> Result<WriteReport> {
        self.write_seekable_with_progress(writer, |_| ControlFlow::Continue(()))
    }

    pub fn write_seekable_with_progress<W, F>(
        mut self,
        writer: &mut W,
        mut observer: F,
    ) -> Result<WriteReport>
    where
        W: Write + Seek,
        F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>,
    {
        self.validate()?;
        let total_input_size = self
            .entries
            .iter()
            .try_fold(0_u64, |total, entry| total.checked_add(entry.original_size))
            .ok_or(PakError::IntegerOverflow {
                context: "total writer input size",
            })?;
        emit_progress(
            &mut observer,
            WriteProgress {
                phase: WritePhase::Preparing,
                entry_index: None,
                entries_total: self.entries.len(),
                path: None,
                entry_bytes: 0,
                entry_total: 0,
                total_input_bytes: 0,
                total_input_size,
            },
        )?;
        let start = writer.stream_position()?;
        let input_bytes = match self.options.format {
            PakFormat::Xbox360Xctd => {
                // The first group shares space with the final group table.
                // Bound its size assuming the longest path and full PTX padding.
                let bound = total_input_size.saturating_add(9).saturating_add(
                    (self.entries.len() as u64).saturating_mul(14 + 255 + 2 + 4096),
                );
                let mut wrapped = XctdWriter::new(writer, bound, self.options.compression_level)?;
                let input = write_flat(&mut self, &mut wrapped, total_input_size, &mut observer)?;
                wrapped.finish(self.xctd)?;
                input
            }
            PakFormat::Flat { .. } => {
                write_flat(&mut self, writer, total_input_size, &mut observer)?
            }
        };
        let end = writer.stream_position()?;
        emit_progress(
            &mut observer,
            WriteProgress {
                phase: WritePhase::Finishing,
                entry_index: None,
                entries_total: self.entries.len(),
                path: None,
                entry_bytes: 0,
                entry_total: 0,
                total_input_bytes: input_bytes,
                total_input_size,
            },
        )?;
        Ok(WriteReport {
            bytes_written: end.checked_sub(start).ok_or(PakError::IntegerOverflow {
                context: "written archive length",
            })?,
            entries_written: self.entries.len(),
            input_bytes,
            warnings: self.warnings,
        })
    }
}

/// Encode into a newly allocated byte vector.
pub fn to_bytes(archive: &PakArchive) -> Result<Vec<u8>> {
    Ok(to_bytes_with_report(archive)?.0)
}

pub fn to_bytes_with_report(archive: &PakArchive) -> Result<(Vec<u8>, WriteReport)> {
    archive.validate()?;
    let mut cursor = Cursor::new(Vec::new());
    let report = PakWriter::from_archive(archive).write_seekable(&mut cursor)?;
    Ok((cursor.into_inner(), report))
}

/// Encode to a non-seekable writer through one final archive buffer.
/// Prefer [`to_seekable_writer`] for large archives.
pub fn to_writer(archive: &PakArchive, mut writer: impl Write) -> Result<WriteReport> {
    let (bytes, report) = to_bytes_with_report(archive)?;
    writer.write_all(&bytes)?;
    Ok(report)
}

/// Encode directly at the destination's current position. The caller remains
/// responsible for truncating an existing destination after the returned byte
/// count when necessary.
pub fn to_seekable_writer<W: Write + Seek>(
    archive: &PakArchive,
    writer: &mut W,
) -> Result<WriteReport> {
    archive.validate()?;
    PakWriter::from_archive(archive).write_seekable(writer)
}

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
    archive.validate()?;
    let path = path.as_ref();
    let (temporary_path, mut temporary) = create_temporary_sibling(path)?;
    let result = PakWriter::from_archive(archive)
        .write_seekable_with_progress(&mut temporary, observer)
        .and_then(|report| {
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

struct FlatSizePatch {
    offset: u64,
    method: PakCompression,
    stored: u32,
}

fn write_flat<W, F>(
    archive: &mut PakWriter<'_>,
    writer: &mut W,
    total_input_size: u64,
    observer: &mut F,
) -> Result<u64>
where
    W: Write + Seek,
    F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>,
{
    let (profile, default_compression) = archive.options.format.flat_layout();
    let base = writer.stream_position()?;
    let mut output = WireWriter::new(writer, base, profile == FlatProfile::PcXor);
    output.write_u32(PAK_MAGIC)?;
    output.write_u32(PAK_VERSION)?;

    let mut size_patches = Vec::new();
    size_patches
        .try_reserve_exact(archive.entries.len())
        .map_err(|_| PakError::AllocationFailed {
            context: "directory size patches",
            requested: archive.entries.len() as u64,
        })?;
    for entry in &archive.entries {
        let path = entry
            .path
            .normalized(archive.options.path_separator)
            .into_owned();
        output.write_all(&[0, path.len() as u8])?;
        output.write_all(&path)?;
        let size_offset = output.logical_position()?;
        let method = profile.entry_compression(
            default_compression,
            entry.ps3_compression,
            entry.original_size,
        );
        // Only zlib sizes require a backwards seek. This also lets XCTD
        // consume the complete raw inner stream in a single pass.
        output.write_u32(if method == PakCompression::None {
            entry.original_size as u32
        } else {
            0
        })?;
        if method == PakCompression::Zlib {
            output.write_u32(entry.original_size as u32)?;
        } else if profile == FlatProfile::Ps3 {
            output.write_u32(0)?;
        }
        let timestamp = match entry.timestamp {
            PakTimestamp::PopCap(value) => value,
            PakTimestamp::None => 0,
        };
        output.write_u64(timestamp)?;
        size_patches.push(FlatSizePatch {
            offset: size_offset,
            method,
            stored: 0,
        });
    }
    output.write_all(&[0x80])?;

    let mut total_input_bytes = 0_u64;
    let entries_total = archive.entries.len();
    for (index, (entry, patch)) in archive
        .entries
        .iter_mut()
        .zip(&mut size_patches)
        .enumerate()
    {
        if let Some(alignment) = profile.alignment(patch.method, entry.path.as_bytes()) {
            write_alignment(&mut output, alignment)?;
        }
        let payload_start = output.logical_position()?;
        match patch.method {
            PakCompression::None => {
                copy_entry_source(
                    index,
                    entry,
                    &mut output,
                    &mut total_input_bytes,
                    total_input_size,
                    entries_total,
                    observer,
                )?;
            }
            PakCompression::Zlib => {
                let level = Compression::new(archive.options.compression_level.zlib_level());
                let mut encoder = ZlibEncoder::new(&mut output, level);
                copy_entry_source(
                    index,
                    entry,
                    &mut encoder,
                    &mut total_input_bytes,
                    total_input_size,
                    entries_total,
                    observer,
                )?;
                encoder.finish()?;
            }
        }
        let stored_size = output
            .logical_position()?
            .checked_sub(payload_start)
            .ok_or(PakError::IntegerOverflow {
                context: "stored entry size",
            })?;
        patch.stored = u32::try_from(stored_size).map_err(|_| PakError::LimitExceeded {
            resource: "stored entry bytes",
            requested: stored_size,
            limit: u32::MAX as u64,
        })?;
    }

    if size_patches
        .iter()
        .any(|p| p.method == PakCompression::Zlib)
    {
        let archive_end = output.absolute_position()?;
        for patch in size_patches
            .iter()
            .filter(|p| p.method == PakCompression::Zlib)
        {
            output.seek_logical(patch.offset)?;
            output.write_u32(patch.stored)?;
        }
        output.seek_absolute(archive_end)?;
    }
    output.flush()?;
    Ok(total_input_bytes)
}

fn copy_entry_source<W, F>(
    index: usize,
    entry: &mut PakWriteEntry<'_>,
    output: &mut W,
    total_input_bytes: &mut u64,
    total_input_size: u64,
    entries_total: usize,
    observer: &mut F,
) -> Result<()>
where
    W: Write,
    F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>,
{
    let mut entry_bytes = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    emit_entry_progress(
        observer,
        index,
        (entries_total, total_input_size),
        &entry.path,
        0,
        entry.original_size,
        *total_input_bytes,
    )?;
    while entry_bytes < entry.original_size {
        let remaining = usize::try_from(entry.original_size - entry_bytes).unwrap_or(usize::MAX);
        let maximum = remaining.min(buffer.len());
        let read = loop {
            match entry.source.read(&mut buffer[..maximum]) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => break result?,
            }
        };
        if read == 0 {
            return Err(PakError::SourceLengthMismatch {
                entry: index,
                declared: entry.original_size,
                consumed: entry_bytes,
            });
        }
        output.write_all(&buffer[..read])?;
        entry_bytes += read as u64;
        *total_input_bytes =
            total_input_bytes
                .checked_add(read as u64)
                .ok_or(PakError::IntegerOverflow {
                    context: "writer input progress",
                })?;
        emit_entry_progress(
            observer,
            index,
            (entries_total, total_input_size),
            &entry.path,
            entry_bytes,
            entry.original_size,
            *total_input_bytes,
        )?;
    }
    let mut probe = [0_u8; 1];
    if entry.source.read(&mut probe)? != 0 {
        return Err(PakError::SourceLengthMismatch {
            entry: index,
            declared: entry.original_size,
            consumed: entry.original_size + 1,
        });
    }
    Ok(())
}

fn emit_entry_progress<F>(
    observer: &mut F,
    entry_index: usize,
    totals: (usize, u64),
    path: &PakPath,
    entry_bytes: u64,
    entry_total: u64,
    total_input_bytes: u64,
) -> Result<()>
where
    F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>,
{
    emit_progress(
        observer,
        WriteProgress {
            phase: WritePhase::Entry,
            entry_index: Some(entry_index),
            entries_total: totals.0,
            path: Some(path),
            entry_bytes,
            entry_total,
            total_input_bytes,
            total_input_size: totals.1,
        },
    )
}

fn emit_progress<F>(observer: &mut F, progress: WriteProgress<'_>) -> Result<()>
where
    F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>,
{
    if observer(&progress).is_break() {
        Err(PakError::Cancelled)
    } else {
        Ok(())
    }
}

fn validate_wire_entry(index: usize, entry: &PakWriteEntry<'_>) -> Result<()> {
    validate_entry_path(index, &entry.path)?;
    // Replacing a path separator never changes the encoded length.
    let path = entry.path.as_bytes();
    if path.len() > u8::MAX as usize {
        return Err(PakError::invalid(
            "entry path",
            index as u64,
            format!("{} bytes exceeds the 255-byte format limit", path.len()),
        ));
    }
    if entry.original_size > u32::MAX as u64 {
        return Err(PakError::LimitExceeded {
            resource: "entry bytes",
            requested: entry.original_size,
            limit: u32::MAX as u64,
        });
    }
    Ok(())
}

fn write_alignment<W: Write + Seek>(output: &mut WireWriter<'_, W>, alignment: u16) -> Result<()> {
    let alignment = u64::from(alignment);
    let padding = alignment - ((output.logical_position()? % alignment + 2) % alignment);
    output.write_u16(padding as u16)?;
    output.write_all(&[0_u8; 4096][..padding as usize])?;
    debug_assert_eq!(output.logical_position()? % alignment, 0);
    Ok(())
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

struct WireWriter<'a, W> {
    writer: &'a mut W,
    base: u64,
    xor: bool,
}

impl<'a, W: Write + Seek> WireWriter<'a, W> {
    const fn new(writer: &'a mut W, base: u64, xor: bool) -> Self {
        Self { writer, base, xor }
    }

    fn absolute_position(&mut self) -> Result<u64> {
        Ok(self.writer.stream_position()?)
    }

    fn logical_position(&mut self) -> Result<u64> {
        self.absolute_position()?
            .checked_sub(self.base)
            .ok_or(PakError::IntegerOverflow {
                context: "logical output position",
            })
    }

    fn seek_logical(&mut self, position: u64) -> Result<()> {
        let absolute = self
            .base
            .checked_add(position)
            .ok_or(PakError::IntegerOverflow {
                context: "absolute output position",
            })?;
        self.seek_absolute(absolute)
    }

    fn seek_absolute(&mut self, position: u64) -> Result<()> {
        self.writer.seek(SeekFrom::Start(position))?;
        Ok(())
    }

    fn write_u16(&mut self, value: u16) -> Result<()> {
        self.write_all(&value.to_le_bytes())?;
        Ok(())
    }

    fn write_u32(&mut self, value: u32) -> Result<()> {
        self.write_all(&value.to_le_bytes())?;
        Ok(())
    }

    fn write_u64(&mut self, value: u64) -> Result<()> {
        self.write_all(&value.to_le_bytes())?;
        Ok(())
    }
}

impl<W: Write> Write for WireWriter<'_, W> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if !self.xor {
            return self.writer.write(buffer);
        }
        let mut transformed = [0_u8; 8192];
        let length = transformed.len().min(buffer.len());
        if length == 0 {
            return Ok(0);
        }
        for (output, input) in transformed[..length].iter_mut().zip(buffer) {
            *output = *input ^ PC_XOR_KEY;
        }
        self.writer.write(&transformed[..length])
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}
