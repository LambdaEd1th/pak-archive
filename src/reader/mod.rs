//! Indexed access and container selection.

mod entry;
mod range;

use std::io::{Read, Seek, SeekFrom};

use flate2::read::ZlibDecoder;

use crate::error::{PakError, Result};
use crate::flat::{self, StoredReader};
use crate::wire::{PAK_MAGIC, PC_MAGIC};
use crate::xctd::{self, XctdReader};
use crate::{DecodeOptions, PakCompression, PakFormat, PakFormatHint, PakSourceInfo};
use crate::{PakArchive, PakEntry, PakEntryInfo, PakIndex};
use entry::EntryReaderBackend;
pub use entry::PakEntryReader;
pub use range::PakRange;

enum ReaderBackend<R> {
    Flat(PakRange<R>),
    Xctd(Box<XctdReader<R>>),
}

struct Source<R> {
    backend: ReaderBackend<R>,
    raw_magic: u32,
    archive_len: u64,
    options: DecodeOptions,
}

impl<R: Read + Seek> Source<R> {
    fn open(mut reader: R, options: DecodeOptions) -> Result<Self> {
        let archive_len = reader.seek(SeekFrom::End(0))?;
        crate::limits::enforce_limit(
            "archive bytes",
            archive_len,
            options.limits.max_archive_bytes,
        )?;
        reader.seek(SeekFrom::Start(0))?;
        let raw_magic = read_magic(&mut reader)?;
        reader.seek(SeekFrom::Start(0))?;

        let magic = raw_magic.to_le_bytes();
        let backend = match options.format_hint {
            PakFormatHint::Auto | PakFormatHint::Exact(PakFormat::Xbox360Xctd)
                if magic == xctd::MAGIC =>
            {
                ReaderBackend::Xctd(Box::new(XctdReader::new(reader, archive_len, options)?))
            }
            PakFormatHint::Auto | PakFormatHint::Exact(PakFormat::Flat { .. })
                if matches!(raw_magic, PAK_MAGIC | PC_MAGIC) =>
            {
                ReaderBackend::Flat(PakRange::at_start(reader, 0, archive_len))
            }
            _ => return Err(PakError::InvalidMagic { found: magic }),
        };
        Ok(Self {
            backend,
            raw_magic,
            archive_len,
            options,
        })
    }

    fn indexed(mut self) -> Result<PakReader<R>> {
        let index = match &mut self.backend {
            ReaderBackend::Xctd(wrapped) => {
                let len = wrapped.len();
                let mut index = flat::index_xctd(wrapped, len, self.options)?;
                index.source.format = PakFormat::Xbox360Xctd;
                index.source.xctd = Some(wrapped.metadata());
                index
            }
            ReaderBackend::Flat(reader) => {
                flat::index(reader, self.archive_len, self.raw_magic, self.options)?
            }
        };
        Ok(PakReader {
            backend: self.backend,
            index: PakIndex::new(self.archive_len, index, self.options),
        })
    }
}

/// Complete XCTD reads can consume the directory, alignment and payloads in
/// stream order. Only the indexed API needs to visit the alignment twice.
pub(crate) fn read_owned<R: Read + Seek>(reader: R, options: DecodeOptions) -> Result<PakArchive> {
    let mut source = Source::open(reader, options)?;
    if let ReaderBackend::Xctd(wrapped) = &mut source.backend {
        return flat::read_xctd(wrapped, options);
    }
    source.indexed()?.into_archive()
}

/// A directory plus an independent file position and decoder state.
pub struct PakReader<R> {
    backend: ReaderBackend<R>,
    index: PakIndex,
}

impl<R: Read + Seek> PakReader<R> {
    pub fn new(reader: R) -> Result<Self> {
        Self::with_options(reader, DecodeOptions::default())
    }

    pub fn with_options(reader: R, options: DecodeOptions) -> Result<Self> {
        Source::open(reader, options)?.indexed()
    }

    pub fn source_info(&self) -> PakSourceInfo {
        self.index.source_info()
    }

    pub fn index_snapshot(&self) -> PakIndex {
        self.index.clone()
    }

    pub fn entries(&self) -> impl ExactSizeIterator<Item = &PakEntryInfo> {
        self.index.entries()
    }

    pub fn entry_info(&self, index: usize) -> Option<&PakEntryInfo> {
        self.index.entry_info(index)
    }

    pub fn find_entry(&self, path: impl AsRef<[u8]>) -> Option<usize> {
        self.index.find_entry(path)
    }

    pub fn entries_by_path<'a>(
        &'a self,
        path: &'a [u8],
    ) -> impl Iterator<Item = (usize, &'a PakEntryInfo)> + 'a {
        self.index.entries_by_path(path)
    }

    /// Open one payload without materializing other archive entries.
    ///
    /// Reading through EOF validates the declared uncompressed length. Use
    /// [`Self::read_entry`] when exact compressed-input consumption must also
    /// be reported as a [`PakError`].
    pub fn open_entry(&mut self, index: usize) -> Result<PakEntryReader<'_, R>> {
        let entry = self
            .index
            .entries
            .get(index)
            .ok_or(PakError::InvalidEntryIndex {
                index,
                entries: self.index.entries.len(),
            })?;
        let expected_size = entry.info.original_size;
        let stored_size = entry.info.stored_size;
        let payload_offset = entry.payload_offset;
        let backend = match &mut self.backend {
            ReaderBackend::Xctd(reader) => EntryReaderBackend::Xctd(StoredReader::new(
                reader.as_mut(),
                payload_offset,
                stored_size,
                None,
            )?),
            ReaderBackend::Flat(reader) => {
                let (profile, _) = self.index.source_info().format.flat_layout();
                let stored =
                    StoredReader::new(reader, payload_offset, stored_size, profile.xor_key())?;
                match entry.info.flat_compression {
                    PakCompression::None => EntryReaderBackend::Stored(stored),
                    PakCompression::Zlib => EntryReaderBackend::Zlib(ZlibDecoder::new(stored)),
                }
            }
        };
        Ok(PakEntryReader {
            index,
            backend,
            remaining_output: expected_size,
            stored_size,
            validated: false,
        })
    }

    pub fn read_entry(&mut self, index: usize) -> Result<Vec<u8>> {
        let expected = self
            .entry_info(index)
            .ok_or(PakError::InvalidEntryIndex {
                index,
                entries: self.index.entries.len(),
            })?
            .original_size;
        let expected_usize = usize::try_from(expected).map_err(|_| PakError::AllocationFailed {
            context: "entry output",
            requested: expected,
        })?;
        let mut output = Vec::new();
        output
            .try_reserve_exact(expected_usize)
            .map_err(|_| PakError::AllocationFailed {
                context: "entry output",
                requested: expected,
            })?;
        self.open_entry(index)?
            .read_to_end(&mut output)
            .map_err(|source| PakError::EntryIo { index, source })?;
        if output.len() != expected_usize {
            return Err(PakError::invalid(
                "entry payload",
                0,
                format!(
                    "entry {index} decoded to {} bytes; expected {expected_usize}",
                    output.len()
                ),
            ));
        }
        Ok(output)
    }

    pub fn read_archive(&mut self) -> Result<PakArchive> {
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(self.index.entries.len())
            .map_err(|_| {
                PakError::allocation::<PakEntry>("archive entries", self.index.entries.len())
            })?;
        for index in 0..self.index.entries.len() {
            let info = self.index.entries[index].info.clone();
            let data = self.read_entry(index)?;
            entries.push(PakEntry::decoded(
                info,
                self.index.source_info().format,
                data,
            ));
        }
        PakArchive::decoded(self.index.source_info(), entries)
    }

    pub fn into_archive(mut self) -> Result<PakArchive> {
        self.read_archive()
    }

    pub fn into_inner(self) -> R {
        match self.backend {
            ReaderBackend::Flat(reader) => reader.into_inner(),
            ReaderBackend::Xctd(reader) => reader.into_inner(),
        }
    }

    pub fn options(&self) -> DecodeOptions {
        self.index.options
    }
}

impl PakIndex {
    /// Attach this index to another handle of the same archive. Length and
    /// container magic are checked before the cached offsets are trusted.
    pub fn attach<R: Read + Seek>(&self, mut reader: R) -> Result<PakReader<R>> {
        let length = reader.seek(SeekFrom::End(0))?;
        if length != self.archive_len {
            return Err(PakError::invalid(
                "indexed archive length",
                length,
                format!("expected {} bytes", self.archive_len),
            ));
        }
        reader.seek(SeekFrom::Start(0))?;
        let raw_magic = read_magic(&mut reader)?;
        reader.seek(SeekFrom::Start(0))?;
        let backend = match self.source_info().format {
            PakFormat::Xbox360Xctd => {
                ReaderBackend::Xctd(Box::new(XctdReader::new(reader, length, self.options)?))
            }
            PakFormat::Flat { profile, .. } => {
                let expected = profile.magic();
                if raw_magic != expected {
                    return Err(PakError::InvalidMagic {
                        found: raw_magic.to_le_bytes(),
                    });
                }
                ReaderBackend::Flat(PakRange::at_start(reader, 0, length))
            }
        };
        Ok(PakReader {
            backend,
            index: self.clone(),
        })
    }
}

fn read_magic(reader: &mut impl Read) -> Result<u32> {
    let mut bytes = [0_u8; 4];
    let mut read = 0;
    while read < bytes.len() {
        let count = reader.read(&mut bytes[read..])?;
        if count == 0 {
            break;
        }
        read += count;
    }
    if read < bytes.len() {
        return Err(PakError::InvalidMagic { found: bytes });
    }
    Ok(u32::from_le_bytes(bytes))
}
