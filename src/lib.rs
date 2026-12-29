//! Pure Rust indexed reader and canonical writer for PopCap PAK archives.
//!
//! The crate supports XOR-obfuscated PC archives, canonical plain archives,
//! aligned Xbox 360 archives (including XCTD/LZX), and PS3 PvZ archives.
//! [`PakReader`] indexes seekable inputs and decodes XCTD groups on demand.
//! [`PakWriter`] accepts independent `Read` sources so large archives can be
//! created without owning every payload. Flat writers emit Twinning's canonical
//! `stored_size`, `original_size`, `time` directory order. The decoder also
//! accepts the historical Toolkit order in compatibility mode.

#![forbid(unsafe_code)]

mod archive;
pub mod error;
mod flat;
mod format;
mod index;
pub mod limits;
mod options;
mod path;
mod reader;
mod wire;
mod writer;
mod xctd;

use std::io::{Cursor, Read, Seek};

pub use archive::{PakArchive, PakEntry, PakEntryInfo, PakTimestamp};
pub use error::{FormatAttempt, PakError, Result};
pub use format::{
    FlatProfile, PakCompression, PakDirectoryLayout, PakFormat, PakSourceInfo, XctdMetadata,
};
pub use index::PakIndex;
pub use limits::DecodeLimits;
pub use options::{
    CompatibilityMode, CompressionLevel, DecodeOptions, EncodeOptions, PakFormatHint,
    ValidationMode,
};
pub use path::{PakPath, PakPathError, PathSeparator};
pub use reader::{PakEntryReader, PakRange, PakReader};
pub use writer::{
    PakWriteEntry, PakWriter, RepackReport, Reuse, WritePhase, WriteProgress, WriteReport,
    WriteWarning, to_bytes, to_bytes_reusing, to_bytes_with_report, to_path_atomic,
    to_path_atomic_reusing, to_path_atomic_reusing_with_progress, to_path_atomic_with_progress,
    to_seekable_writer, to_writer, validate_entry_for_write,
};

/// Decode one complete PAK byte slice with default resource limits.
pub fn from_bytes(bytes: &[u8]) -> Result<PakArchive> {
    from_bytes_with_options(bytes, DecodeOptions::default())
}

/// Decode one complete PAK byte slice with caller-provided resource limits.
pub fn from_bytes_with_limits(bytes: &[u8], limits: DecodeLimits) -> Result<PakArchive> {
    from_bytes_with_options(
        bytes,
        DecodeOptions {
            limits,
            ..DecodeOptions::default()
        },
    )
}

/// Decode one complete byte slice with full caller-provided options.
pub fn from_bytes_with_options(bytes: &[u8], options: DecodeOptions) -> Result<PakArchive> {
    from_seekable_reader_with_options(Cursor::new(bytes), options)
}

/// Read and decode one complete PAK with default resource limits.
pub fn from_reader(reader: impl Read) -> Result<PakArchive> {
    from_reader_with_options(reader, DecodeOptions::default())
}

/// Read and decode one complete PAK with caller-provided resource limits.
pub fn from_reader_with_limits(reader: impl Read, limits: DecodeLimits) -> Result<PakArchive> {
    from_reader_with_options(
        reader,
        DecodeOptions {
            limits,
            ..DecodeOptions::default()
        },
    )
}

/// Buffer a non-seekable input under the configured archive limit and decode it.
pub fn from_reader_with_options(
    mut reader: impl Read,
    options: DecodeOptions,
) -> Result<PakArchive> {
    let read_limit =
        options
            .limits
            .max_archive_bytes
            .checked_add(1)
            .ok_or(PakError::IntegerOverflow {
                context: "archive read limit",
            })?;
    let mut bytes = Vec::new();
    reader.by_ref().take(read_limit).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > options.limits.max_archive_bytes {
        return Err(PakError::LimitExceeded {
            resource: "archive bytes",
            requested: bytes.len() as u64,
            limit: options.limits.max_archive_bytes,
        });
    }
    from_bytes_with_options(&bytes, options)
}

/// Decode a seekable source into a complete owned archive without first
/// buffering the encoded container. Use [`PakReader`] to keep payloads lazy.
pub fn from_seekable_reader(reader: impl Read + Seek) -> Result<PakArchive> {
    from_seekable_reader_with_options(reader, DecodeOptions::default())
}

/// Decode a seekable source into a complete owned archive with full options.
pub fn from_seekable_reader_with_options(
    reader: impl Read + Seek,
    options: DecodeOptions,
) -> Result<PakArchive> {
    reader::read_owned(reader, options)
}
