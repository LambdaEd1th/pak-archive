//! Stream a validated archive plan to a seekable destination.

mod atomic;
mod encode;
mod plan;
mod progress;
mod reuse;

use std::borrow::Cow;
use std::io::{BufWriter, Cursor, Read, Seek, Write};
use std::ops::ControlFlow;

use crate::archive::validate_entry_path;
use crate::xctd::XctdWriter;
use crate::{
    EncodeOptions, PakArchive, PakCompression, PakDirectoryLayout, PakEntry, PakError, PakFormat,
    PakPath, PakTimestamp, Result, XctdMetadata,
};

use plan::WritePlan;
pub use plan::validate_entry_for_write;
use progress::Progress;

pub use atomic::{to_path_atomic, to_path_atomic_with_progress};
pub use progress::{WritePhase, WriteProgress, WriteReport, WriteWarning};
pub use reuse::{
    RepackReport, Reuse, to_bytes_reusing, to_path_atomic_reusing,
    to_path_atomic_reusing_with_progress,
};

/// One entry whose payload is supplied by a reader rather than an owned
/// archive buffer.
pub struct PakWriteEntry<'a> {
    path: Cow<'a, PakPath>,
    timestamp: PakTimestamp,
    ps3_compression: Option<PakCompression>,
    original_size: u64,
    source: EntrySource<'a>,
}

enum EntrySource<'a> {
    Bytes(&'a [u8]),
    Stream(Box<dyn Read + 'a>),
}

impl<'a> PakWriteEntry<'a> {
    pub fn new(path: impl Into<PakPath>, original_size: u64, source: impl Read + 'a) -> Self {
        Self {
            path: Cow::Owned(path.into()),
            timestamp: PakTimestamp::None,
            ps3_compression: None,
            original_size,
            source: EntrySource::Stream(Box::new(source)),
        }
    }

    pub fn from_entry(entry: &'a PakEntry) -> Self {
        Self {
            path: Cow::Borrowed(entry.path()),
            timestamp: entry.timestamp(),
            ps3_compression: entry.ps3_compression(),
            original_size: entry.data().len() as u64,
            source: EntrySource::Bytes(entry.data()),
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
        validate_entry_path(self.entries.len(), entry.path())?;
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
            validate_entry_for_write(index, entry.path(), entry.original_size)?;
        }
        Ok(())
    }

    pub fn write_seekable<W: Write + Seek>(self, writer: &mut W) -> Result<WriteReport> {
        self.write_seekable_with_progress(writer, |_| ControlFlow::Continue(()))
    }

    pub fn write_seekable_with_progress<W, F>(
        self,
        writer: &mut W,
        observer: F,
    ) -> Result<WriteReport>
    where
        W: Write + Seek,
        F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>,
    {
        self.write_with_source(writer, observer, None)
    }

    fn write_with_source<W, F>(
        mut self,
        writer: &mut W,
        observer: F,
        source: Option<&mut reuse::ZlibSource<'_>>,
    ) -> Result<WriteReport>
    where
        W: Write + Seek,
        F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>,
    {
        let mut plan = WritePlan::new(&self)?;
        let mut progress = Progress::start(observer, self.entries.len(), plan.input_size)?;
        let start = writer.stream_position()?;
        let mut output = BufWriter::with_capacity(64 * 1024, writer);
        let writer = &mut output;
        match self.options.format {
            PakFormat::Xbox360Xctd => {
                let mut wrapped = XctdWriter::new(
                    writer,
                    plan.xctd_size_bound(),
                    self.options.compression_level,
                )?;
                encode::write_flat(&mut self, &mut plan, &mut wrapped, &mut progress, None)?;
                wrapped.finish(self.xctd)?;
            }
            PakFormat::Flat { .. } => {
                let length =
                    encode::write_flat(&mut self, &mut plan, writer, &mut progress, source)?;
                encode::patch_sizes(writer, start, length, &plan, &self)?;
                writer.flush()?;
            }
        }
        let end = writer.stream_position()?;
        progress.finish()?;
        Ok(WriteReport {
            bytes_written: end.checked_sub(start).ok_or(PakError::IntegerOverflow {
                context: "written archive length",
            })?,
            entries_written: self.entries.len(),
            input_bytes: plan.input_size,
            warnings: self.warnings,
        })
    }
}

/// Encode into a newly allocated byte vector.
pub fn to_bytes(archive: &PakArchive) -> Result<Vec<u8>> {
    Ok(to_bytes_with_report(archive)?.0)
}

pub fn to_bytes_with_report(archive: &PakArchive) -> Result<(Vec<u8>, WriteReport)> {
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
    PakWriter::from_archive(archive).write_seekable(writer)
}
