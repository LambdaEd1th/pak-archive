//! Determine storage and validate sizes before the first output byte.

use super::PakWriter;
use crate::archive::validate_entry_path;
use crate::{PakArchive, PakCompression, PakError, PakPath, Result};

pub(super) struct WritePlan {
    pub entries: Vec<PlannedEntry>,
    pub input_size: u64,
}

pub(super) struct PlannedEntry {
    pub method: PakCompression,
    pub alignment: Option<u16>,
    pub size_offset: u64,
    pub stored: u32,
}

impl WritePlan {
    pub fn new(writer: &PakWriter<'_>) -> Result<Self> {
        let (profile, default) = writer.options.format.flat_layout();
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(writer.entries.len())
            .map_err(|_| {
                PakError::allocation::<PlannedEntry>("write plan", writer.entries.len())
            })?;
        let mut input_size = 0u64;
        for (index, entry) in writer.entries.iter().enumerate() {
            validate_wire_entry(index, &entry.path, entry.original_size)?;
            input_size =
                input_size
                    .checked_add(entry.original_size)
                    .ok_or(PakError::IntegerOverflow {
                        context: "total writer input size",
                    })?;
            let method =
                profile.entry_compression(default, entry.ps3_compression, entry.original_size);
            entries.push(PlannedEntry {
                method,
                alignment: profile.alignment(method, entry.path.as_bytes()),
                size_offset: 0,
                stored: if method == PakCompression::None {
                    entry.original_size as u32
                } else {
                    0
                },
            });
        }
        Ok(Self {
            entries,
            input_size,
        })
    }

    // Bound the space for the first group's length table before encoding starts.
    pub fn xctd_size_bound(&self) -> u64 {
        self.input_size
            .saturating_add(9)
            .saturating_add((self.entries.len() as u64).saturating_mul(14 + 255 + 2 + 4096))
    }
}

pub(super) fn validate_wire_entry(index: usize, path: &PakPath, original_size: u64) -> Result<()> {
    validate_entry_path(index, path)?;
    // Replacing a path separator never changes the encoded length.
    let path = path.as_bytes();
    if path.len() > u8::MAX as usize {
        return Err(PakError::invalid(
            "entry path",
            index as u64,
            format!("{} bytes exceeds the 255-byte format limit", path.len()),
        ));
    }
    if original_size > u32::MAX as u64 {
        return Err(PakError::LimitExceeded {
            resource: "entry bytes",
            requested: original_size,
            limit: u32::MAX as u64,
        });
    }
    Ok(())
}

impl PakArchive {
    /// Check directory field widths before committing edits or creating a file.
    /// Unlike [`Self::validate`], this rejects paths and payloads which cannot
    /// fit the on-disk representation. Compressed sizes are checked when encoded.
    pub fn validate_for_write(&self) -> Result<()> {
        for (index, entry) in self.entries().iter().enumerate() {
            validate_wire_entry(index, entry.path(), entry.data().len() as u64)?;
        }
        Ok(())
    }
}
