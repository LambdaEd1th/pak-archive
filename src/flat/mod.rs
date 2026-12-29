//! The common inner PAK layout, including the raw stream wrapped by XCTD.

mod detect;
mod directory;
mod payload;

use crate::wire::WireCursor;
use crate::{
    DecodeOptions, FlatProfile, PakCompression, PakDirectoryLayout, PakEntryInfo, PakError,
    PakFormat, PakFormatHint, PakPath, PakSourceInfo, PakTimestamp, PathSeparator, Result,
};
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

// The wrapper determines the inner dialect. Parse once, since walking the
// alignment prefixes can itself require decoding most of the LZX groups.
pub(crate) fn index_xctd<R: Read + Seek>(
    reader: &mut R,
    archive_len: u64,
    options: DecodeOptions,
) -> Result<FlatIndex> {
    parse_candidate(
        reader,
        archive_len,
        Candidate {
            profile: FlatProfile::Xbox360,
            compression: PakCompression::None,
            layout: PakDirectoryLayout::Uncompressed,
        },
        options,
    )
}

fn parse_candidate<R: Read + Seek>(
    reader: &mut R,
    archive_len: u64,
    candidate: Candidate,
    options: DecodeOptions,
) -> Result<FlatIndex> {
    let mut cursor = WireCursor::new(reader, archive_len, candidate.profile.xor_key());
    let mut entries = directory::scan(
        &mut cursor,
        candidate,
        options.limits,
        |path, size, time| {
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
        },
    )?;
    for entry in &mut entries {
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
