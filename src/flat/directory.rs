//! The probe and the materialized index consume the same directory grammar.

use std::io::{Read, Seek};

use super::Candidate;
use crate::limits::{enforce_entry_limits, enforce_limit};
use crate::wire::{PAK_MAGIC, PAK_VERSION, WireCursor};
use crate::{DecodeLimits, FlatProfile, PakCompression, PakDirectoryLayout, PakError, Result};

/// The second length in a PS3 directory is also a storage marker. Resolve it
/// before checking limits, including during the metadata-only probe.
#[derive(Clone, Copy)]
pub(super) struct EntrySizes {
    pub stored: u32,
    pub logical: u32,
    pub compression: PakCompression,
}

// The path slice borrows a reusable scratch buffer. Probes only retain sizes
// and alignment, even when the candidate ultimately fails near the end.
pub(super) fn scan<R: Read + Seek, T>(
    cursor: &mut WireCursor<'_, R>,
    candidate: Candidate,
    limits: DecodeLimits,
    mut collect: impl FnMut(&[u8], EntrySizes, u64) -> Result<T>,
) -> Result<Vec<T>> {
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
    let mut path = [0; u8::MAX as usize];
    let mut total_uncompressed = 0_u64;
    let mut total_path_bytes = 0_u64;
    while cursor.next_entry(candidate.profile)? {
        if entries.len() >= limits.max_entries {
            return Err(PakError::LimitExceeded {
                resource: "entry count",
                requested: entries.len() as u64 + 1,
                limit: limits.max_entries as u64,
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
            limits.max_total_path_bytes,
        )?;
        let name = &mut path[..path_length];
        cursor.read_exact(name, "entry path")?;
        let size = cursor.entry_sizes(candidate.layout)?;
        let time = cursor.u64("entry time")?;
        enforce_entry_limits(
            size.stored.into(),
            size.logical.into(),
            &mut total_uncompressed,
            limits,
        )?;
        entries
            .try_reserve(1)
            .map_err(|_| PakError::allocation::<T>("directory entries", entries.len() + 1))?;
        entries.push(collect(name, size, time)?);
    }
    enforce_limit(
        "directory bytes",
        cursor.position()?,
        limits.max_directory_bytes,
    )?;
    Ok(entries)
}

impl<R: Read + Seek> WireCursor<'_, R> {
    fn next_entry(&mut self, profile: FlatProfile) -> Result<bool> {
        let offset = self.position()?;
        let marker = self.u8("directory marker")?;
        match marker {
            // Console readers test the sign bit only. Writers emit 00 and 80.
            flags if profile.has_flag_markers() => Ok(flags & 0x80 == 0),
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
}
