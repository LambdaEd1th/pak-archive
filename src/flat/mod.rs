//! The common inner PAK layout, including the raw stream wrapped by XCTD.

mod detect;
mod directory;
mod payload;

use crate::wire::WireCursor;
use crate::xctd::XctdReader;
use crate::{
    DecodeOptions, FlatProfile, PakCompression, PakDirectoryLayout, PakEntryInfo, PakError,
    PakFormat, PakFormatHint, PakPath, PakSourceInfo, PakTimestamp, PathSeparator, Result,
};
use crate::{PakArchive, PakEntry};
use std::io::{Read, Seek};

pub(crate) use detect::index;
pub(crate) use payload::StoredReader;

#[derive(Debug, Clone)]
pub(crate) struct FlatEntry {
    pub info: PakEntryInfo,
    pub payload_offset: u64,
}

#[derive(Debug)]
pub(crate) struct FlatIndex {
    pub source: PakSourceInfo,
    pub entries: Vec<FlatEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Candidate {
    profile: FlatProfile,
    compression: PakCompression,
    layout: PakDirectoryLayout,
}

impl Candidate {
    const fn format(self) -> PakFormat {
        PakFormat::Flat {
            profile: self.profile,
            compression: self.compression,
        }
    }

    const fn source(self) -> PakSourceInfo {
        PakSourceInfo {
            format: self.format(),
            path_separator: PathSeparator::Preserve,
            directory_layout: self.layout,
            xctd: None,
        }
    }
}

const XCTD_INNER: Candidate = Candidate {
    profile: FlatProfile::Xbox360,
    compression: PakCompression::None,
    layout: PakDirectoryLayout::Uncompressed,
};

// The wrapper determines the inner dialect. Do not probe other layouts.
pub(crate) fn index_xctd<R: Read + Seek>(
    reader: &mut R,
    archive_len: u64,
    options: DecodeOptions,
) -> Result<FlatIndex> {
    parse_candidate(reader, archive_len, XCTD_INNER, options)
}

pub(crate) fn read_xctd<R: Read + Seek>(
    reader: &mut XctdReader<R>,
    options: DecodeOptions,
) -> Result<PakArchive> {
    let len = reader.len();
    let metadata = reader.metadata();
    let mut cursor = WireCursor::new(reader, len, None);
    let mut index = read_directory(&mut cursor, XCTD_INNER, options)?;
    index.source.format = PakFormat::Xbox360Xctd;
    index.source.xctd = Some(metadata);
    let mut entries = Vec::new();
    entries
        .try_reserve_exact(index.entries.len())
        .map_err(|_| PakError::allocation::<PakEntry>("archive entries", index.entries.len()))?;
    for (i, entry) in index.entries.into_iter().enumerate() {
        let info = entry.info;
        if let Some(alignment) = XCTD_INNER
            .profile
            .alignment(info.flat_compression, info.path.as_bytes())
        {
            payload::read_alignment(&mut cursor, options.validation, alignment)?;
        }
        let data = cursor
            .read_payload(info.stored_size)
            .map_err(|error| match error {
                PakError::Io(source) => PakError::EntryIo { index: i, source },
                other => other,
            })?;
        entries.push(PakEntry::decoded(info, index.source.format, data));
    }
    cursor.check_end()?;
    PakArchive::decoded(index.source, entries)
}

fn parse_candidate<R: Read + Seek>(
    reader: &mut R,
    archive_len: u64,
    candidate: Candidate,
    options: DecodeOptions,
) -> Result<FlatIndex> {
    let mut cursor = WireCursor::new(reader, archive_len, candidate.profile.xor_key());
    let mut index = read_directory(&mut cursor, candidate, options)?;
    for entry in &mut index.entries {
        let method = entry.info.flat_compression;
        entry.payload_offset = cursor.skip_payload(
            candidate
                .profile
                .alignment(method, entry.info.path.as_bytes()),
            options.validation,
            entry.info.stored_size,
            method,
        )?;
    }
    cursor.check_end()?;
    Ok(index)
}

fn read_directory<R: Read + Seek>(
    cursor: &mut WireCursor<'_, R>,
    candidate: Candidate,
    options: DecodeOptions,
) -> Result<FlatIndex> {
    let entries = directory::scan(cursor, candidate, options.limits, |path, size, time| {
        let mut name = Vec::new();
        name.try_reserve_exact(path.len())
            .map_err(|_| PakError::AllocationFailed {
                context: "entry path",
                requested: path.len() as u64,
            })?;
        name.extend_from_slice(path);
        Ok(FlatEntry {
            info: PakEntryInfo {
                path: PakPath::from(name),
                timestamp: PakTimestamp::PopCap(time),
                stored_size: size.stored.into(),
                original_size: size.logical.into(),
                flat_compression: size.compression,
            },
            payload_offset: 0,
        })
    })?;
    let separator = detect_path_separator(entries.iter().map(|entry| &entry.info.path));
    let mut source = candidate.source();
    source.path_separator = separator;
    if candidate.profile == FlatProfile::Ps3
        && options.format_hint == PakFormatHint::Auto
        && entries
            .iter()
            .all(|e| e.info.flat_compression == PakCompression::None)
    {
        source.format = PakFormat::ps3(PakCompression::None);
    }
    Ok(FlatIndex { source, entries })
}

fn detect_path_separator<'a>(paths: impl Iterator<Item = &'a PakPath>) -> PathSeparator {
    let mut forward = false;
    let mut backward = false;
    for path in paths {
        forward |= path.as_bytes().contains(&b'/');
        backward |= path.as_bytes().contains(&b'\\');
    }
    match (forward, backward) {
        (true, false) => PathSeparator::ForwardSlash,
        (false, true) => PathSeparator::Backslash,
        _ => PathSeparator::Preserve,
    }
}
