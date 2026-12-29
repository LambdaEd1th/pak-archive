//! Detached read-only directory and byte-exact lookup shared with editable archives.

use crate::flat::{FlatEntry, FlatIndex};
use crate::{DecodeOptions, PakEntryInfo, PakPath, PakSourceInfo};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, OnceLock};

/// Detached directory index that can be attached to independent handles of
/// the same archive for concurrent entry reads without reparsing metadata.
#[derive(Debug, Clone)]
pub struct PakIndex {
    pub(crate) archive_len: u64,
    source: PakSourceInfo,
    pub(crate) entries: Arc<Vec<FlatEntry>>,
    path_index: PathIndex,
    pub(crate) options: DecodeOptions,
}

impl PakIndex {
    pub(crate) fn new(archive_len: u64, index: FlatIndex, options: DecodeOptions) -> Self {
        Self {
            archive_len,
            source: index.source,
            entries: Arc::new(index.entries),
            path_index: PathIndex::default(),
            options,
        }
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
            .candidates(path, self.entries.iter().map(|e| &e.info.path))
            .filter(move |index| self.entries[*index].info.path.as_bytes() == path)
            .map(|index| (index, &self.entries[index].info))
    }
}

/// Snapshots share even a not-yet-built lookup. Editing detaches it before
/// the next lookup, including when a different clone initializes it first.
#[derive(Debug, Default, Clone)]
pub(crate) struct PathIndex(Arc<OnceLock<Option<Lookup>>>);

impl PathIndex {
    pub(crate) fn clear(&mut self) {
        if let Some(cell) = Arc::get_mut(&mut self.0) {
            cell.take();
        } else {
            *self = Self::default();
        }
    }

    // A hash only narrows the candidates. Callers compare original path bytes.
    pub(crate) fn candidates<'a>(
        &self,
        path: &[u8],
        paths: impl ExactSizeIterator<Item = &'a PakPath> + DoubleEndedIterator,
    ) -> impl Iterator<Item = usize> + '_ {
        let count = paths.len();
        let lookup = self.0.get_or_init(|| Lookup::build(paths)).as_ref();
        let first = lookup.and_then(|table| table.first.get(&path_hash(path)).copied());
        let matches = std::iter::successors(first, move |&i| {
            let next = lookup?.next[i];
            (next != usize::MAX).then_some(next)
        });
        // Allocation failure affects lookup speed, never lookup results.
        matches.chain(0..if lookup.is_none() { count } else { 0 })
    }
}

#[derive(Debug)]
struct Lookup {
    first: HashMap<u64, usize>,
    next: Vec<usize>,
}

impl Lookup {
    fn build<'a>(
        paths: impl ExactSizeIterator<Item = &'a PakPath> + DoubleEndedIterator,
    ) -> Option<Self> {
        let mut first = HashMap::new();
        first.try_reserve(paths.len()).ok()?;
        let mut next = Vec::new();
        next.try_reserve_exact(paths.len()).ok()?;
        next.resize(paths.len(), usize::MAX);
        // Reverse insertion keeps duplicates in directory order without a Vec per path.
        for (i, path) in paths.enumerate().rev() {
            if let Some(previous) = first.insert(path_hash(path.as_bytes()), i) {
                next[i] = previous;
            }
        }
        Some(Self { first, next })
    }
}

fn path_hash(path: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    hasher.finish()
}
