//! Owned archive, entry metadata, and validated editing operations.

use crate::index::PathIndex;
use std::sync::Arc;

use crate::error::{PakError, Result};
use crate::path::PakPath;
use crate::{EncodeOptions, PakCompression, PakFormat, PakSourceInfo};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// Optional 64-bit timestamp stored in the PAK directory.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    serde(tag = "kind", content = "value", rename_all = "snake_case")
)]
pub enum PakTimestamp {
    #[default]
    None,
    PopCap(u64),
}

/// Metadata known without materializing an entry payload.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PakEntryInfo {
    pub(crate) path: PakPath,
    pub(crate) timestamp: PakTimestamp,
    pub(crate) stored_size: u64,
    pub(crate) original_size: u64,
    pub(crate) flat_compression: PakCompression,
}

impl PakEntryInfo {
    pub fn path(&self) -> &PakPath {
        &self.path
    }

    pub const fn timestamp(&self) -> PakTimestamp {
        self.timestamp
    }

    pub const fn stored_size(&self) -> u64 {
        self.stored_size
    }

    pub const fn original_size(&self) -> u64 {
        self.original_size
    }

    /// Storage method of the file inside the PAK.
    pub const fn flat_compression(&self) -> PakCompression {
        self.flat_compression
    }
}

/// One editable file stored in a PAK.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PakEntry {
    path: PakPath,
    timestamp: PakTimestamp,
    #[cfg_attr(feature = "serde", serde(with = "shared_bytes"))]
    data: Arc<Vec<u8>>,
    #[cfg_attr(feature = "serde", serde(default))]
    ps3_compression: Option<PakCompression>,
}

impl PakEntry {
    pub fn new(path: impl Into<PakPath>, data: impl Into<Vec<u8>>) -> Self {
        Self {
            path: path.into(),
            timestamp: PakTimestamp::None,
            data: Arc::new(data.into()),
            ps3_compression: None,
        }
    }

    pub fn with_popcap_time(mut self, time: u64) -> Self {
        self.timestamp = PakTimestamp::PopCap(time);
        self
    }

    /// Choose a storage method for PS3 output. Other formats ignore this setting.
    pub fn with_ps3_compression(mut self, compression: PakCompression) -> Self {
        self.ps3_compression = Some(compression);
        self
    }

    /// Recorded PS3 override. See [`PakArchive::entry_flat_compression`] for the
    /// effective method after applying the output format and empty-file rule.
    pub const fn ps3_compression(&self) -> Option<PakCompression> {
        self.ps3_compression
    }

    pub fn path(&self) -> &PakPath {
        &self.path
    }

    pub const fn timestamp(&self) -> PakTimestamp {
        self.timestamp
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn into_data(self) -> Vec<u8> {
        Arc::unwrap_or_clone(self.data)
    }

    pub(crate) fn decoded(info: PakEntryInfo, format: PakFormat, data: Vec<u8>) -> Self {
        Self {
            path: info.path,
            timestamp: info.timestamp,
            data: Arc::new(data),
            ps3_compression: format.ps3_default().map(|_| info.flat_compression),
        }
    }
}

/// Complete, editable PAK archive. Clones share immutable payloads and the
/// path lookup table. Replacing one file leaves existing snapshots intact.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone)]
pub struct PakArchive {
    options: EncodeOptions,
    /// Original wire properties. This remains provenance after edits.
    source: Option<PakSourceInfo>,
    entries: Vec<PakEntry>,
    #[cfg_attr(feature = "serde", serde(skip, default))]
    path_index: PathIndex,
}

impl PartialEq for PakArchive {
    fn eq(&self, other: &Self) -> bool {
        self.options == other.options
            && self.source == other.source
            && self.entries == other.entries
    }
}

impl Eq for PakArchive {}

impl Default for PakArchive {
    fn default() -> Self {
        Self::empty(EncodeOptions::default())
    }
}

impl PakArchive {
    pub fn empty(options: EncodeOptions) -> Self {
        Self {
            options,
            source: None,
            entries: Vec::new(),
            path_index: PathIndex::default(),
        }
    }

    pub fn new(options: EncodeOptions, entries: Vec<PakEntry>) -> Result<Self> {
        let archive = Self {
            options,
            source: None,
            entries,
            path_index: PathIndex::default(),
        };
        archive.validate()?;
        Ok(archive)
    }

    pub(crate) fn decoded(source: PakSourceInfo, entries: Vec<PakEntry>) -> Result<Self> {
        let archive = Self {
            options: EncodeOptions {
                format: source.format,
                path_separator: source.path_separator,
                ..EncodeOptions::default()
            },
            source: Some(source),
            entries,
            path_index: PathIndex::default(),
        };
        archive.validate()?;
        Ok(archive)
    }

    pub const fn options(&self) -> EncodeOptions {
        self.options
    }

    pub const fn source_info(&self) -> Option<PakSourceInfo> {
        self.source
    }

    pub fn entries(&self) -> &[PakEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entry_at(&self, index: usize) -> Option<&PakEntry> {
        self.entries.get(index)
    }

    /// The storage method the writer will use, or `None` for a missing entry.
    pub fn entry_flat_compression(&self, index: usize) -> Option<PakCompression> {
        let entry = self.entry_at(index)?;
        let (profile, compression) = self.options.format.flat_layout();
        Some(profile.entry_compression(compression, entry.ps3_compression, entry.data.len() as u64))
    }

    /// Override PS3 storage for one file. Pass `None` to use the archive default.
    /// Empty PS3 files are always written raw.
    pub fn set_entry_ps3_compression(
        &mut self,
        index: usize,
        compression: Option<PakCompression>,
    ) -> Result<()> {
        if self.options.format.ps3_default().is_none() {
            return Err(PakError::IncompatibleMetadata {
                entry: Some(index),
                message: "per-file flat compression requires PS3 output",
            });
        }
        let entries = self.entries.len();
        self.entries
            .get_mut(index)
            .ok_or(PakError::InvalidEntryIndex { index, entries })?
            .ps3_compression = compression;
        Ok(())
    }

    pub fn find_entry(&self, path: impl AsRef<[u8]>) -> Option<usize> {
        self.entries_by_path(path.as_ref()).next().map(|(i, _)| i)
    }

    pub fn entry(&self, path: impl AsRef<[u8]>) -> Option<&PakEntry> {
        self.find_entry(path)
            .and_then(|index| self.entries.get(index))
    }

    pub fn entries_by_path<'a>(
        &'a self,
        path: &'a [u8],
    ) -> impl Iterator<Item = (usize, &'a PakEntry)> + 'a {
        self.path_index
            .candidates(path, self.entries.iter().map(PakEntry::path))
            .filter(move |index| self.entries[*index].path.as_bytes() == path)
            .map(|index| (index, &self.entries[index]))
    }

    pub fn push_entry(&mut self, entry: PakEntry) -> Result<usize> {
        validate_entry_path(self.entries.len(), &entry.path)?;
        let index = self.entries.len();
        self.entries.push(entry);
        self.invalidate_index();
        Ok(index)
    }

    pub fn insert_entry(&mut self, index: usize, entry: PakEntry) -> Result<()> {
        if index > self.entries.len() {
            return Err(PakError::InvalidEntryIndex {
                index,
                entries: self.entries.len(),
            });
        }
        validate_entry_path(index, &entry.path)?;
        self.entries.insert(index, entry);
        self.invalidate_index();
        Ok(())
    }

    pub fn remove_entry(&mut self, index: usize) -> Result<PakEntry> {
        if index >= self.entries.len() {
            return Err(PakError::InvalidEntryIndex {
                index,
                entries: self.entries.len(),
            });
        }
        let entry = self.entries.remove(index);
        self.invalidate_index();
        Ok(entry)
    }

    /// Remove original directory positions in one pass and return the number
    /// removed. Duplicates are ignored. An invalid position leaves the archive
    /// and its lookup table unchanged.
    pub fn remove_entries(&mut self, indices: impl Into<Vec<usize>>) -> Result<usize> {
        let mut indices = indices.into();
        let Some(&max) = indices.iter().max() else {
            return Ok(0);
        };
        if max >= self.entries.len() {
            return Err(PakError::InvalidEntryIndex {
                index: max,
                entries: self.entries.len(),
            });
        }
        indices.sort_unstable();
        indices.dedup();
        let removed = indices.len();
        let mut next = indices.into_iter().peekable();
        let mut position = 0;
        self.entries.retain(|_| {
            let keep = next.next_if_eq(&position).is_none();
            position += 1;
            keep
        });
        self.invalidate_index();
        Ok(removed)
    }

    pub fn rename_entry(&mut self, index: usize, path: impl Into<PakPath>) -> Result<()> {
        let entries = self.entries.len();
        let entry = self
            .entries
            .get_mut(index)
            .ok_or(PakError::InvalidEntryIndex { index, entries })?;
        let path = path.into();
        validate_entry_path(index, &path)?;
        entry.path = path;
        self.invalidate_index();
        Ok(())
    }

    pub fn replace_entry_data(
        &mut self,
        index: usize,
        data: impl Into<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        self.swap_entry_data(index, data).map(Arc::unwrap_or_clone)
    }

    /// Replace a file without copying the old bytes when a snapshot shares them.
    pub fn set_entry_data(&mut self, index: usize, data: impl Into<Vec<u8>>) -> Result<()> {
        self.swap_entry_data(index, data).map(drop)
    }

    fn swap_entry_data(&mut self, index: usize, data: impl Into<Vec<u8>>) -> Result<Arc<Vec<u8>>> {
        let entries = self.entries.len();
        let entry = self
            .entries
            .get_mut(index)
            .ok_or(PakError::InvalidEntryIndex { index, entries })?;
        Ok(std::mem::replace(&mut entry.data, Arc::new(data.into())))
    }

    pub fn set_entry_timestamp(&mut self, index: usize, timestamp: PakTimestamp) -> Result<()> {
        let entries = self.entries.len();
        let entry = self
            .entries
            .get_mut(index)
            .ok_or(PakError::InvalidEntryIndex { index, entries })?;
        entry.timestamp = timestamp;
        Ok(())
    }

    /// Change the output settings without modifying entries or their timestamps.
    pub fn set_options(&mut self, options: EncodeOptions) {
        self.options = options;
    }

    /// Switch the output format. Stored PS3 overrides survive a switch back.
    pub fn set_format(&mut self, format: PakFormat) {
        self.options.format = format;
    }

    /// Check the editable document. Use [`Self::validate_for_write`] for wire limits.
    pub fn validate(&self) -> Result<()> {
        for (index, entry) in self.entries.iter().enumerate() {
            validate_entry_path(index, &entry.path)?;
        }
        Ok(())
    }

    fn invalidate_index(&mut self) {
        self.path_index.clear();
    }
}

pub(crate) fn validate_entry_path(index: usize, path: impl AsRef<[u8]>) -> Result<()> {
    if path.as_ref().is_empty() {
        return Err(PakError::IncompatibleMetadata {
            entry: Some(index),
            message: "entry path cannot be empty",
        });
    }
    Ok(())
}

// Keep the binary payload representation independent of the in-process sharing.
#[cfg(feature = "serde")]
mod shared_bytes {
    use serde::{Deserializer, Serializer};
    use std::sync::Arc;

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serde_bytes::serialize(bytes, serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<Vec<u8>>, D::Error> {
        serde_bytes::deserialize(deserializer).map(Arc::new)
    }
}
