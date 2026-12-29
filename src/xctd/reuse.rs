//! Compare a sequential inner PAK against the original XCTD layout. Stage
//! only changed physical slots until every group has been checked.

use super::{FRAME, XctdReader, writer};
use crate::{CompressionLevel, DecodeOptions, XctdMetadata};
use std::io::{self, Cursor, Read, Write};
use std::ops::Range;

// Larger groups are valid, but should use the streaming canonical encoder
// rather than allocating arbitrarily large buffers for this optimization.
const MAX_STAGED_GROUP: usize = 16 * 1024 * 1024;

pub(crate) struct GroupEdits<'a> {
    original: &'a [u8],
    reader: XctdReader<Cursor<&'a [u8]>>,
    current: usize,
    pending: Vec<u8>,
    edits: Vec<(Range<usize>, Vec<u8>)>,
}

impl<'a> GroupEdits<'a> {
    pub(crate) fn new(original: &'a [u8], metadata: XctdMetadata, length: u64) -> Option<Self> {
        let reader = XctdReader::new(
            Cursor::new(original),
            original.len() as u64,
            DecodeOptions::default(),
        )
        .ok()?;
        if reader.metadata() != metadata || reader.len() != length {
            return None;
        }
        let largest = (0..reader.groups())
            .map(|i| reader.expanded_size(i))
            .max()?;
        if largest > MAX_STAGED_GROUP {
            return None;
        }
        let mut pending = Vec::new();
        pending.try_reserve_exact(largest).ok()?;
        let mut edits = Vec::new();
        edits.try_reserve(reader.groups()).ok()?;
        Some(Self {
            original,
            reader,
            current: 0,
            pending,
            edits,
        })
    }

    fn compare_group(&mut self) -> io::Result<()> {
        let mut scratch = [0; FRAME];
        let mut same = true;
        for chunk in self.pending.chunks(FRAME) {
            let previous = &mut scratch[..chunk.len()];
            self.reader.read_exact(previous)?;
            same &= previous == chunk;
        }
        if !same {
            let slot = self.reader.slot(self.current);
            let range = slot.start as usize..slot.end as usize;
            let packed = encode_group(&self.pending, &self.original[range.clone()])
                .ok_or(io::ErrorKind::InvalidData)?;
            self.edits.push((range, packed));
        }
        self.current += 1;
        self.pending.clear();
        Ok(())
    }

    pub(crate) fn complete(&self) -> bool {
        self.current == self.reader.groups() && self.pending.is_empty()
    }

    pub(crate) fn write_to(self, output: &mut impl Write) -> io::Result<(usize, usize)> {
        debug_assert!(self.complete());
        let changed = self.edits.len();
        let mut position = 0;
        for (range, replacement) in self.edits {
            output.write_all(&self.original[position..range.start])?;
            output.write_all(&replacement)?;
            position = range.end;
        }
        output.write_all(&self.original[position..])?;
        Ok((self.current - changed, changed))
    }
}

impl Write for GroupEdits<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        if self.current >= self.reader.groups() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let size = self.reader.expanded_size(self.current);
        let count = data.len().min(size - self.pending.len());
        self.pending.extend_from_slice(&data[..count]);
        if self.pending.len() == size {
            self.compare_group()?;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_group(input: &[u8], slot: &[u8]) -> Option<Vec<u8>> {
    let mut packed = Vec::new();
    packed.try_reserve_exact(slot.len()).ok()?;
    let raw_fits = input.len() + 2 <= slot.len();
    if !slot.starts_with(&[0, 0]) {
        let mut encoder = writer::encoder(CompressionLevel::Default);
        for frame in input.chunks(FRAME) {
            if !writer::append_frame(&mut packed, slot.len(), &encoder.encode_chunk(frame)) {
                packed.clear();
                break;
            }
        }
    }
    if raw_fits && (packed.is_empty() || input.len() + 2 <= packed.len()) {
        packed.clear();
        packed.extend_from_slice(&[0, 0]);
        packed.extend_from_slice(input);
    }
    if packed.is_empty() {
        return None;
    }
    packed.resize(slot.len(), 0);
    Some(packed)
}
