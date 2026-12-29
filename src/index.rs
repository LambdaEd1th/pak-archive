//! Detached read-only directory and byte-exact lookup shared with editable archives.

use crate::flat::{FlatEntry, FlatIndex};
use crate::{DecodeOptions, PakEntryInfo, PakError, PakPath, PakSourceInfo, Result};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

/// Detached directory index that can be attached to independent handles of
/// the same archive for concurrent entry reads without reparsing metadata.
#[derive(Debug, Clone)]
pub struct PakIndex {
    pub(crate) archive_len: u64,
    source: PakSourceInfo,
    pub(crate) entries: Vec<FlatEntry>,
    path_index: PathIndex,
    pub(crate) options: DecodeOptions,
}

impl PakIndex {
    pub(crate) fn new(archive_len: u64, index: FlatIndex, options: DecodeOptions) -> Result<Self> {
        let path_index = PathIndex::build(index.entries.iter().map(|e| &e.info.path))?;
        Ok(Self {
            archive_len,
            source: index.source,
            entries: index.entries,
            path_index,
            options,
        })
    }
    pub const fn source_info(&self) -> PakSourceInfo {
        self.source
    }

    pub fn entries(&self) -> impl ExactSizeIterator<Item = &PakEntryInfo> {
        self.entries.iter().map(|entry| &entry.info)
    }

    pub fn entry_info(&self, index: usize) -> Option<&PakEntryInfo> {
        self.entries.get(index).map(|entry| &entry.info)
    }

    pub fn find_entry(&self, path: impl AsRef<[u8]>) -> Option<usize> {
        self.entries_by_path(path.as_ref()).next().map(|(i, _)| i)
    }

    pub fn entries_by_path<'a>(
        &'a self,
        path: &'a [u8],
    ) -> impl Iterator<Item = (usize, &'a PakEntryInfo)> + 'a {
        self.path_index
            .candidates(path)
            .filter(move |index| self.entries[*index].info.path.as_bytes() == path)
            .map(|index| (index, &self.entries[index].info))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PathIndex(HashMap<u64, Vec<usize>>);

impl PathIndex {
    pub(crate) fn build<'a>(paths: impl ExactSizeIterator<Item = &'a PakPath>) -> Result<Self> {
        let mut index = HashMap::new();
        index
            .try_reserve(paths.len())
            .map_err(|_| PakError::allocation::<(u64, Vec<usize>)>("path index", paths.len()))?;
        for (i, path) in paths.enumerate() {
            let indices = index
                .entry(path_hash(path.as_bytes()))
                .or_insert_with(Vec::new);
            indices.try_reserve(1).map_err(|_| {
                PakError::allocation::<usize>("duplicate path index", indices.len() + 1)
            })?;
            indices.push(i);
        }
        Ok(Self(index))
    }

    // A hash narrows the candidates. Callers still compare the original path bytes.
    pub(crate) fn candidates(&self, path: &[u8]) -> impl Iterator<Item = usize> + '_ {
        self.0.get(&path_hash(path)).into_iter().flatten().copied()
    }
}

fn path_hash(path: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    hasher.finish()
}
