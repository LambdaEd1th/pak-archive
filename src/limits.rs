//! Allocation and decompression limits for untrusted archives.

use crate::error::{PakError, Result};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// Decoder resource limits.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeLimits {
    /// Bounds both the supplied file and the expanded inner PAK for XCTD.
    pub max_archive_bytes: u64,
    pub max_entries: usize,
    /// Maximum byte span occupied by the flat directory table.
    pub max_directory_bytes: u64,
    /// Aggregate length of all entry names retained by an index.
    pub max_total_path_bytes: u64,
    pub max_entry_stored_bytes: u64,
    pub max_entry_uncompressed_bytes: u64,
    pub max_total_uncompressed_bytes: u64,
}

impl DecodeLimits {
    /// Conservative limits suitable for a browser/Wasm process.
    pub const fn web() -> Self {
        Self {
            max_archive_bytes: 256 * 1024 * 1024,
            max_entries: 100_000,
            max_directory_bytes: 32 * 1024 * 1024,
            max_total_path_bytes: 16 * 1024 * 1024,
            max_entry_stored_bytes: 128 * 1024 * 1024,
            max_entry_uncompressed_bytes: 256 * 1024 * 1024,
            max_total_uncompressed_bytes: 512 * 1024 * 1024,
        }
    }
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_archive_bytes: 2 * 1024 * 1024 * 1024,
            max_entries: 1_000_000,
            max_directory_bytes: 256 * 1024 * 1024,
            max_total_path_bytes: 128 * 1024 * 1024,
            max_entry_stored_bytes: 1024 * 1024 * 1024,
            max_entry_uncompressed_bytes: 1024 * 1024 * 1024,
            max_total_uncompressed_bytes: 4 * 1024 * 1024 * 1024,
        }
    }
}

pub(crate) fn enforce_entry_limits(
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
