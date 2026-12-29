//! Flat PopCap directory parsing and transformed payload I/O.

use std::io::{self, Read, Seek, SeekFrom};

use crate::archive::{PakEntryInfo, PakEntryKind, PakTimestamp};
use crate::error::{FormatAttempt, PakError, Result};
use crate::limits::DecodeLimits;
use crate::options::{
    CompatibilityMode, DecodeOptions, FlatProfile, PakCompression, PakDirectoryLayout, PakFormat,
    PakFormatHint, PakSourceInfo, PathSeparator, ValidationMode,
};
use crate::path::PakPath;
use crate::wire::{PAK_MAGIC, PAK_VERSION, PC_MAGIC, PC_XOR_KEY};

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

/// The second length in a PS3 directory is also a storage marker. Resolve it
/// before checking limits, including during the metadata-only probe.
#[derive(Clone, Copy)]
struct EntrySizes {
    stored: u32,
    logical: u32,
    compression: PakCompression,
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
            directory_layout: Some(self.layout),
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

pub(crate) fn index<R: Read + Seek>(
    reader: &mut R,
    archive_len: u64,
    raw_magic: u32,
    options: DecodeOptions,
) -> Result<FlatIndex> {
    enforce_limit(
        "archive bytes",
        archive_len,
        options.limits.max_archive_bytes,
    )?;
    let candidates = candidates(raw_magic, options)?;
    let mut successes: Vec<(Candidate, usize)> = Vec::new();
    let mut attempts = Vec::new();
    for candidate in candidates {
        // A PS3 archive containing only zlib streams has the exact same wire
        // layout as canonical Xbox 360 zlib. Preserve the existing auto result
        // and avoid a second scan. An exact PS3 hint has only one candidate.
        if candidate.profile == FlatProfile::Ps3
            && successes.iter().any(|(c, _)| {
                c.profile == FlatProfile::Xbox360 && c.layout == PakDirectoryLayout::CanonicalZlib
            })
        {
            continue;
        }
        match probe_candidate(reader, archive_len, candidate, options) {
            Ok(entry_count) => successes.push((candidate, entry_count)),
            Err(error) => attempts.push(FormatAttempt {
                candidate: candidate.source(),
                reason: error.to_string(),
            }),
        }
    }

    if successes.is_empty() {
        return Err(PakError::NoMatchingFormat { attempts });
    }

    // Empty archives have no payload from which compression or alignment can
    // be inferred. Auto mode intentionally resolves them to the simplest form.
    if matches!(options.format_hint, PakFormatHint::Auto)
        && successes.len() > 1
        && successes.iter().all(|(_, entry_count)| *entry_count == 0)
    {
        successes.retain(|(candidate, _)| {
            matches!(
                candidate.format(),
                PakFormat::Flat {
                    compression: PakCompression::None,
                    ..
                }
            )
        });
        if successes.len() > 1 {
            successes.retain(|(candidate, _)| {
                matches!(
                    candidate.format(),
                    PakFormat::Flat {
                        profile: FlatProfile::Plain,
                        ..
                    }
                )
            });
        }
    }

    // When both size orders are indistinguishable (for example equal sizes),
    // canonical Twinning order is the stable choice.
    let canonical_formats = successes
        .iter()
        .filter(|(candidate, _)| candidate.layout == PakDirectoryLayout::CanonicalZlib)
        .map(|(candidate, _)| candidate.format())
        .collect::<Vec<_>>();
    successes.retain(|(candidate, _)| {
        candidate.layout != PakDirectoryLayout::LegacyToolkitZlib
            || !canonical_formats.contains(&candidate.format())
    });

    if successes.len() != 1 {
        return Err(PakError::AmbiguousFormat {
            candidates: successes
                .iter()
                .map(|(candidate, _)| candidate.source())
                .collect(),
        });
    }
    parse_candidate(reader, archive_len, successes.remove(0).0, options)
}

/// Validate a candidate without retaining paths or full entry metadata. This
/// keeps heuristic detection bounded even when several layouts must be tried.
fn probe_candidate<R: Read + Seek>(
    reader: &mut R,
    archive_len: u64,
    candidate: Candidate,
    options: DecodeOptions,
) -> Result<usize> {
    let mut cursor = WireCursor::new(reader, archive_len, xor_key(candidate.profile));
    cursor.seek(0, "PAK header")?;
    let magic = cursor.u32("PAK magic")?;
    if magic != PAK_MAGIC {
        return Err(PakError::InvalidMagic {
            found: magic.to_le_bytes(),
        });
    }
    let version = cursor.u32("PAK version")?;
    if version != PAK_VERSION {
        return Err(PakError::InvalidVersion { found: version });
    }

    let mut sizes = Vec::new();
    let mut total_uncompressed = 0_u64;
    let mut total_path_bytes = 0_u64;
    while cursor.next_entry(candidate.profile)? {
        if sizes.len() >= options.limits.max_entries {
            return Err(PakError::LimitExceeded {
                resource: "entry count",
                requested: sizes.len() as u64 + 1,
                limit: options.limits.max_entries as u64,
            });
        }
        let path_length = cursor.u8("entry path length")? as usize;
        total_path_bytes =
            total_path_bytes
                .checked_add(path_length as u64)
                .ok_or(PakError::IntegerOverflow {
                    context: "total path bytes",
                })?;
        enforce_limit(
            "total path bytes",
            total_path_bytes,
            options.limits.max_total_path_bytes,
        )?;
        let mut path = [0; u8::MAX as usize];
        let path = &mut path[..path_length];
        cursor.read_exact(path, "entry path")?;
        let size = cursor.entry_sizes(candidate.layout)?;
        let _time = cursor.u64("entry time")?;
        enforce_entry_limits(
            size.stored as u64,
            size.logical as u64,
            &mut total_uncompressed,
            options.limits,
        )?;
        sizes
            .try_reserve(1)
            .map_err(|_| PakError::AllocationFailed {
                context: "candidate entry sizes",
                requested: sizes.len() as u64 + 1,
            })?;
        sizes.push((size, candidate.profile.alignment(size.compression, path)));
    }
    enforce_limit(
        "directory bytes",
        cursor.position()?,
        options.limits.max_directory_bytes,
    )?;

    for (size, alignment) in &sizes {
        let offset = cursor.skip_payload(
            *alignment,
            options.validation,
            size.stored as u64,
            size.compression,
        )?;
        if candidate.profile == FlatProfile::Xbox360
            && candidate.layout == PakDirectoryLayout::CanonicalZlib
            && size.logical == 0
            && options.format_hint == PakFormatHint::Auto
        {
            // A raw PS3 file can itself begin with a valid zlib header.
            // Only a genuinely empty stream can be an Xbox file of size zero.
            check_empty_stream(&mut cursor, offset, size.stored as u64)?;
        }
    }
    let final_position = cursor.position()?;
    if final_position != archive_len {
        return Err(PakError::invalid(
            "PAK payload",
            final_position,
            format!("{} trailing bytes remain", archive_len - final_position),
        ));
    }
    Ok(sizes.len())
}

fn candidates(raw_magic: u32, options: DecodeOptions) -> Result<Vec<Candidate>> {
    let mut output = Vec::new();
    match options.format_hint {
        PakFormatHint::Exact(PakFormat::TvZip { .. } | PakFormat::Xbox360Xctd) => {
            return Err(PakError::InvalidMagic {
                found: raw_magic.to_le_bytes(),
            });
        }
        PakFormatHint::Exact(PakFormat::Flat {
            profile,
            compression,
        }) => {
            let expected = match profile {
                FlatProfile::PcXor => PC_MAGIC,
                FlatProfile::Plain | FlatProfile::Xbox360 | FlatProfile::Ps3 => PAK_MAGIC,
            };
            if raw_magic != expected {
                return Err(PakError::InvalidMagic {
                    found: raw_magic.to_le_bytes(),
                });
            }
            append_layouts(&mut output, profile, compression, options.compatibility);
        }
        PakFormatHint::Auto => {
            let profiles: &[FlatProfile] = if raw_magic == PC_MAGIC {
                &[FlatProfile::PcXor]
            } else if raw_magic == PAK_MAGIC {
                &[FlatProfile::Plain, FlatProfile::Xbox360]
            } else {
                return Err(PakError::InvalidMagic {
                    found: raw_magic.to_le_bytes(),
                });
            };
            for profile in profiles {
                append_layouts(
                    &mut output,
                    *profile,
                    PakCompression::None,
                    options.compatibility,
                );
                append_layouts(
                    &mut output,
                    *profile,
                    PakCompression::Zlib,
                    options.compatibility,
                );
            }
            if raw_magic == PAK_MAGIC {
                append_layouts(
                    &mut output,
                    FlatProfile::Ps3,
                    PakCompression::Zlib,
                    options.compatibility,
                );
            }
        }
    }
    Ok(output)
}

fn append_layouts(
    output: &mut Vec<Candidate>,
    profile: FlatProfile,
    compression: PakCompression,
    compatibility: CompatibilityMode,
) {
    if profile == FlatProfile::Ps3 {
        output.push(Candidate {
            profile,
            compression,
            layout: PakDirectoryLayout::Ps3PerEntry,
        });
        return;
    }
    match compression {
        PakCompression::None => output.push(Candidate {
            profile,
            compression,
            layout: PakDirectoryLayout::Uncompressed,
        }),
        PakCompression::Zlib => {
            output.push(Candidate {
                profile,
                compression,
                layout: PakDirectoryLayout::CanonicalZlib,
            });
            if compatibility == CompatibilityMode::LegacyToolkit {
                output.push(Candidate {
                    profile,
                    compression,
                    layout: PakDirectoryLayout::LegacyToolkitZlib,
                });
            }
        }
    }
}

fn parse_candidate<R: Read + Seek>(
    reader: &mut R,
    archive_len: u64,
    candidate: Candidate,
    options: DecodeOptions,
) -> Result<FlatIndex> {
    let xor_key = xor_key(candidate.profile);
    let mut cursor = WireCursor::new(reader, archive_len, xor_key);
    cursor.seek(0, "PAK header")?;
    let magic = cursor.u32("PAK magic")?;
    if magic != PAK_MAGIC {
        return Err(PakError::InvalidMagic {
            found: magic.to_le_bytes(),
        });
    }
    let version = cursor.u32("PAK version")?;
    if version != PAK_VERSION {
        return Err(PakError::InvalidVersion { found: version });
    }

    let mut entries = Vec::new();
    let mut total_uncompressed = 0_u64;
    let mut total_path_bytes = 0_u64;
    while cursor.next_entry(candidate.profile)? {
        if entries.len() >= options.limits.max_entries {
            return Err(PakError::LimitExceeded {
                resource: "entry count",
                requested: entries.len() as u64 + 1,
                limit: options.limits.max_entries as u64,
            });
        }
        entries
            .try_reserve(1)
            .map_err(|_| PakError::AllocationFailed {
                context: "entry metadata",
                requested: (entries.len() + 1) as u64,
            })?;

        let path_length = cursor.u8("entry path length")? as usize;
        total_path_bytes =
            total_path_bytes
                .checked_add(path_length as u64)
                .ok_or(PakError::IntegerOverflow {
                    context: "total path bytes",
                })?;
        enforce_limit(
            "total path bytes",
            total_path_bytes,
            options.limits.max_total_path_bytes,
        )?;
        let path = PakPath::from(cursor.bytes(path_length, "entry path")?);
        let size = cursor.entry_sizes(candidate.layout)?;
        let time = cursor.u64("entry time")?;
        enforce_entry_limits(
            size.stored as u64,
            size.logical as u64,
            &mut total_uncompressed,
            options.limits,
        )?;
        entries.push(FlatEntry {
            info: PakEntryInfo {
                path,
                kind: PakEntryKind::File,
                timestamp: PakTimestamp::PopCap(time),
                stored_size: size.stored as u64,
                original_size: size.logical as u64,
                flat_compression: Some(size.compression),
                zip: None,
            },
            payload_offset: 0,
        });
    }
    enforce_limit(
        "directory bytes",
        cursor.position()?,
        options.limits.max_directory_bytes,
    )?;

    for entry in &mut entries {
        let method = entry.info.flat_compression.expect("flat entry");
        entry.payload_offset = cursor.skip_payload(
            candidate
                .profile
                .alignment(method, entry.info.path.as_bytes()),
            options.validation,
            entry.info.stored_size,
            method,
        )?;
    }
    let final_position = cursor.position()?;
    if final_position != archive_len {
        return Err(PakError::invalid(
            "PAK payload",
            final_position,
            format!("{} trailing bytes remain", archive_len - final_position),
        ));
    }

    let separator = detect_path_separator(entries.iter().map(|entry| &entry.info.path));
    let mut source = candidate.source();
    source.path_separator = separator;
    if candidate.profile == FlatProfile::Ps3
        && options.format_hint == PakFormatHint::Auto
        && entries
            .iter()
            .all(|e| e.info.flat_compression == Some(PakCompression::None))
    {
        source.format = PakFormat::ps3(PakCompression::None);
    }
    Ok(FlatIndex { source, entries })
}

fn read_alignment<R: Read + Seek>(
    cursor: &mut WireCursor<'_, R>,
    validation: ValidationMode,
    alignment: u16,
) -> Result<()> {
    let prefix_offset = cursor.position()?;
    let padding = cursor.u16("payload alignment length")? as usize;
    if validation == ValidationMode::Strict && !(1..=usize::from(alignment)).contains(&padding) {
        return Err(PakError::invalid(
            "flat payload alignment",
            prefix_offset,
            format!("padding length {padding} is outside 1..={alignment}"),
        ));
    }
    let padding_is_zero = cursor.consume_and_check_zero(padding, "payload alignment")?;
    if validation == ValidationMode::Strict && !padding_is_zero {
        return Err(PakError::invalid(
            "flat payload alignment",
            prefix_offset,
            "padding contains non-zero bytes",
        ));
    }
    let position = cursor.position()?;
    // Older Xbox writers also gave PTX entries ordinary 8-byte alignment.
    let boundary = if padding <= 8 || validation == ValidationMode::Permissive {
        8
    } else {
        u64::from(alignment)
    };
    if !position.is_multiple_of(boundary) {
        return Err(PakError::invalid(
            "flat payload alignment",
            position,
            format!("payload does not begin on a {boundary}-byte boundary"),
        ));
    }
    Ok(())
}

fn check_empty_stream<R: Read + Seek>(
    cursor: &mut WireCursor<'_, R>,
    offset: u64,
    stored: u64,
) -> Result<()> {
    use flate2::{Decompress, FlushDecompress, Status};

    cursor.seek(offset, "empty zlib stream")?;
    let mut decoder = Decompress::new(true);
    let mut chunk = [0; 256];
    while decoder.total_in() < stored {
        let before = decoder.total_in();
        let length = (stored - before).min(chunk.len() as u64) as usize;
        cursor.read_exact(&mut chunk[..length], "empty zlib stream")?;
        let status = decoder.decompress(&chunk[..length], &mut [0], FlushDecompress::None);
        if decoder.total_out() != 0 || decoder.total_in() != before + length as u64 {
            break;
        }
        match status {
            Ok(Status::StreamEnd) if decoder.total_in() == stored => return Ok(()),
            Ok(Status::Ok) => {}
            _ => break,
        }
    }
    Err(PakError::invalid(
        "zlib payload",
        offset,
        "expected an empty zlib stream",
    ))
}

fn validate_zlib_header_at<R: Read + Seek>(
    cursor: &mut WireCursor<'_, R>,
    payload_offset: u64,
    stored_size: u64,
) -> Result<()> {
    if stored_size < 2 {
        return Err(PakError::invalid(
            "zlib payload",
            payload_offset,
            "payload is shorter than the zlib header",
        ));
    }
    let header = cursor.array::<2>("zlib header")?;
    let cmf = header[0];
    let flg = header[1];
    let header_value = u16::from(cmf) << 8 | u16::from(flg);
    if cmf & 0x0F != 8 || cmf >> 4 > 7 || header_value % 31 != 0 || flg & 0x20 != 0 {
        return Err(PakError::invalid(
            "zlib payload",
            payload_offset,
            format!("invalid zlib header {cmf:02X} {flg:02X}"),
        ));
    }
    Ok(())
}

fn enforce_entry_limits(
    stored_size: u64,
    original_size: u64,
    total_uncompressed: &mut u64,
    limits: DecodeLimits,
) -> Result<()> {
    enforce_limit(
        "stored entry bytes",
        stored_size,
        limits.max_entry_stored_bytes,
    )?;
    enforce_limit(
        "uncompressed entry bytes",
        original_size,
        limits.max_entry_uncompressed_bytes,
    )?;
    *total_uncompressed =
        total_uncompressed
            .checked_add(original_size)
            .ok_or(PakError::IntegerOverflow {
                context: "total uncompressed bytes",
            })?;
    enforce_limit(
        "total uncompressed bytes",
        *total_uncompressed,
        limits.max_total_uncompressed_bytes,
    )
}

pub(crate) fn enforce_limit(resource: &'static str, requested: u64, limit: u64) -> Result<()> {
    if requested > limit {
        Err(PakError::LimitExceeded {
            resource,
            requested,
            limit,
        })
    } else {
        Ok(())
    }
}

pub(crate) fn detect_path_separator<'a>(paths: impl Iterator<Item = &'a PakPath>) -> PathSeparator {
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

pub(crate) const fn xor_key(profile: FlatProfile) -> Option<u8> {
    match profile {
        FlatProfile::PcXor => Some(PC_XOR_KEY),
        FlatProfile::Plain | FlatProfile::Xbox360 | FlatProfile::Ps3 => None,
    }
}

pub(crate) struct StoredReader<'a, R> {
    reader: &'a mut R,
    remaining: u64,
    xor_key: Option<u8>,
}

impl<'a, R: Read + Seek> StoredReader<'a, R> {
    pub(crate) fn new(
        reader: &'a mut R,
        offset: u64,
        length: u64,
        xor_key: Option<u8>,
    ) -> Result<Self> {
        reader.seek(SeekFrom::Start(offset))?;
        Ok(Self {
            reader,
            remaining: length,
            xor_key,
        })
    }

    pub(crate) const fn remaining(&self) -> u64 {
        self.remaining
    }
}

impl<R: Read> Read for StoredReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buffer.is_empty() {
            return Ok(0);
        }
        let maximum = usize::try_from(self.remaining)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let read = self.reader.read(&mut buffer[..maximum])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "PAK entry payload ended early",
            ));
        }
        if let Some(key) = self.xor_key {
            for byte in &mut buffer[..read] {
                *byte ^= key;
            }
        }
        self.remaining -= read as u64;
        Ok(read)
    }
}

struct WireCursor<'a, R> {
    reader: &'a mut R,
    archive_len: u64,
    xor_key: Option<u8>,
}

impl<'a, R: Read + Seek> WireCursor<'a, R> {
    const fn new(reader: &'a mut R, archive_len: u64, xor_key: Option<u8>) -> Self {
        Self {
            reader,
            archive_len,
            xor_key,
        }
    }

    fn position(&mut self) -> Result<u64> {
        Ok(self.reader.stream_position()?)
    }

    fn next_entry(&mut self, profile: FlatProfile) -> Result<bool> {
        let offset = self.position()?;
        let marker = self.u8("directory marker")?;
        match marker {
            // Console readers test the sign bit only. Writers emit 00 and 80.
            flags if matches!(profile, FlatProfile::Ps3 | FlatProfile::Xbox360) => {
                Ok(flags & 0x80 == 0)
            }
            0 => Ok(true),
            0x80 => Ok(false),
            _ => Err(PakError::InvalidMarker { offset, marker }),
        }
    }

    fn entry_sizes(&mut self, layout: PakDirectoryLayout) -> Result<EntrySizes> {
        let first = self.u32("entry size")?;
        let (stored, logical, compression) = match layout {
            PakDirectoryLayout::Uncompressed => (first, first, PakCompression::None),
            PakDirectoryLayout::CanonicalZlib => (
                first,
                self.u32("entry original size")?,
                PakCompression::Zlib,
            ),
            PakDirectoryLayout::LegacyToolkitZlib => {
                (self.u32("entry stored size")?, first, PakCompression::Zlib)
            }
            PakDirectoryLayout::Ps3PerEntry => match self.u32("entry original size")? {
                0 => (first, first, PakCompression::None),
                original => (first, original, PakCompression::Zlib),
            },
        };
        Ok(EntrySizes {
            stored,
            logical,
            compression,
        })
    }

    fn skip_payload(
        &mut self,
        alignment: Option<u16>,
        validation: ValidationMode,
        stored: u64,
        compression: PakCompression,
    ) -> Result<u64> {
        if let Some(alignment) = alignment {
            read_alignment(self, validation, alignment)?;
        }
        let offset = self.position()?;
        if compression == PakCompression::Zlib {
            validate_zlib_header_at(self, offset, stored)?;
        }
        let end = offset
            .checked_add(stored)
            .ok_or(PakError::IntegerOverflow {
                context: "entry payload end",
            })?;
        self.seek(end, "entry payload")?;
        Ok(offset)
    }

    fn seek(&mut self, position: u64, context: &'static str) -> Result<()> {
        if position > self.archive_len {
            return Err(PakError::invalid(
                context,
                self.archive_len,
                format!("offset {position} exceeds archive length"),
            ));
        }
        self.reader.seek(SeekFrom::Start(position))?;
        Ok(())
    }

    fn bytes(&mut self, length: usize, context: &'static str) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        output
            .try_reserve_exact(length)
            .map_err(|_| PakError::AllocationFailed {
                context,
                requested: length as u64,
            })?;
        output.resize(length, 0);
        self.read_exact(&mut output, context)?;
        Ok(output)
    }

    fn array<const N: usize>(&mut self, context: &'static str) -> Result<[u8; N]> {
        let mut output = [0_u8; N];
        self.read_exact(&mut output, context)?;
        Ok(output)
    }

    fn read_exact(&mut self, output: &mut [u8], context: &'static str) -> Result<()> {
        let position = self.position()?;
        let end = position
            .checked_add(output.len() as u64)
            .ok_or(PakError::IntegerOverflow { context })?;
        if end > self.archive_len {
            return Err(PakError::invalid(
                context,
                position,
                format!(
                    "need {} bytes but only {} remain",
                    output.len(),
                    self.archive_len - position
                ),
            ));
        }
        self.reader.read_exact(output)?;
        if let Some(key) = self.xor_key {
            for byte in output {
                *byte ^= key;
            }
        }
        Ok(())
    }

    fn consume_and_check_zero(&mut self, mut length: usize, context: &'static str) -> Result<bool> {
        let mut all_zero = true;
        let mut buffer = [0_u8; 4096];
        while length != 0 {
            let chunk = length.min(buffer.len());
            self.read_exact(&mut buffer[..chunk], context)?;
            all_zero &= buffer[..chunk].iter().all(|byte| *byte == 0);
            length -= chunk;
        }
        Ok(all_zero)
    }

    fn u8(&mut self, context: &'static str) -> Result<u8> {
        Ok(self.array::<1>(context)?[0])
    }

    fn u16(&mut self, context: &'static str) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array(context)?))
    }

    fn u32(&mut self, context: &'static str) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array(context)?))
    }

    fn u64(&mut self, context: &'static str) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array(context)?))
    }
}
