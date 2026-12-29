//! A bounded view of a PAK embedded in another stream.

use super::PakReader;
use crate::{DecodeOptions, PakError, Result};
use std::io::{self, Read, Seek, SeekFrom};

/// Seekable view over one bounded region of a larger source.
pub struct PakRange<R> {
    inner: R,
    base: u64,
    length: u64,
    position: u64,
    positioned: bool,
}

impl<R: Read + Seek> PakRange<R> {
    pub fn new(mut inner: R, base: u64, length: u64) -> Result<Self> {
        let end = base.checked_add(length).ok_or(PakError::IntegerOverflow {
            context: "PAK source range end",
        })?;
        let source_len = inner.seek(SeekFrom::End(0))?;
        if end > source_len {
            return Err(PakError::invalid(
                "PAK source range",
                base,
                format!("range ends at {end}, source contains {source_len} bytes"),
            ));
        }
        inner.seek(SeekFrom::Start(base))?;
        Ok(Self::at_start(inner, base, length))
    }

    /// The caller has already validated the length and positioned the source at base.
    pub(super) fn at_start(inner: R, base: u64, length: u64) -> Self {
        Self {
            inner,
            base,
            length,
            position: 0,
            positioned: true,
        }
    }

    fn move_to(&mut self, position: u64) -> io::Result<()> {
        if self.positioned && position == self.position {
            return Ok(());
        }
        // A failed seek may have moved the underlying stream. Retry absolutely
        // before trusting the cached position for another read.
        let delta = i128::from(position) - i128::from(self.position);
        let relative = self.positioned.then(|| i64::try_from(delta).ok()).flatten();
        self.positioned = false;
        match relative {
            Some(delta) => self.inner.seek_relative(delta)?,
            None => {
                self.inner.seek(SeekFrom::Start(self.base + position))?;
            }
        }
        self.position = position;
        self.positioned = true;
        Ok(())
    }

    pub fn into_inner(self) -> R {
        self.inner
    }

    pub const fn base(&self) -> u64 {
        self.base
    }

    pub const fn len(&self) -> u64 {
        self.length
    }

    pub const fn is_empty(&self) -> bool {
        self.length == 0
    }
}

impl<R: Read + Seek> Read for PakRange<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.length || buffer.is_empty() {
            return Ok(0);
        }
        let available = usize::try_from(self.length - self.position).unwrap_or(usize::MAX);
        let maximum = available.min(buffer.len());
        self.move_to(self.position)?;
        self.positioned = false;
        let read = self.inner.read(&mut buffer[..maximum])?;
        self.positioned = true;
        self.position += read as u64;
        Ok(read)
    }
}

impl<R: Read + Seek> Seek for PakRange<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let requested = match position {
            SeekFrom::Start(position) => i128::from(position),
            SeekFrom::End(delta) => i128::from(self.length) + i128::from(delta),
            SeekFrom::Current(delta) => i128::from(self.position) + i128::from(delta),
        };
        if requested < 0 || requested > i128::from(self.length) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek is outside the bounded PAK source range",
            ));
        }
        self.move_to(requested as u64)?;
        Ok(self.position)
    }
}

impl<R: Read + Seek> PakReader<PakRange<R>> {
    pub fn from_range(reader: R, base: u64, length: u64) -> Result<Self> {
        Self::from_range_with_options(reader, base, length, DecodeOptions::default())
    }

    pub fn from_range_with_options(
        reader: R,
        base: u64,
        length: u64,
        options: DecodeOptions,
    ) -> Result<Self> {
        Self::with_options(PakRange::new(reader, base, length)?, options)
    }
}
