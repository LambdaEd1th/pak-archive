//! Determine storage and validate sizes before the first output byte.

use super::PakWriter;
use crate::archive::validate_entry_path;
use crate::{PakArchive, PakCompression, PakError, Result};

pub(super) struct WritePlan {
    pub entries: Vec<PlannedEntry>,
    pub input_size: u64,
}

pub(super) struct PlannedEntry {
    pub method: PakCompression,
    pub alignment: Option<u16>,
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
            validate_entry_for_write(index, entry.path(), entry.original_size)?;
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

    // XCTD always contains raw Xbox entries. Reject incompatible layouts
    // before starting a potentially expensive group comparison.
    pub(super) fn xctd_len(&self, writer: &PakWriter<'_>) -> Option<u64> {
        let mut offset = writer.entries.iter().try_fold(9u64, |pos, entry| {
            pos.checked_add(14 + entry.path.as_bytes().len() as u64)
        })?;
        for item in &self.entries {
            let padding = super::encode::padding(offset, item.alignment?);
            offset = offset.checked_add(2 + padding + u64::from(item.stored))?;
        }
        Some(offset)
    }

    // Bound the space for the first group's length table before encoding starts.
    pub fn xctd_size_bound(&self) -> u64 {
        self.input_size
            .saturating_add(9)
            .saturating_add((self.entries.len() as u64).saturating_mul(14 + 255 + 2 + 4096))
    }
}

/// Check one proposed path and payload length before applying a batch edit.
/// The index is used only for error reporting. Separator conversion preserves
/// the encoded path length.
pub fn validate_entry_for_write(
    index: usize,
    path: impl AsRef<[u8]>,
    original_size: u64,
) -> Result<()> {
    let path = path.as_ref();
    validate_entry_path(index, path)?;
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
            validate_entry_for_write(index, entry.path(), entry.data().len() as u64)?;
        }
        Ok(())
    }
}
