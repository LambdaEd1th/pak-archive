//! Stream one bounded entry and validate its end.

use super::PakRange;
use crate::flat::StoredReader;
use crate::xctd::XctdReader;
use crate::{PakError, Result};
use flate2::read::ZlibDecoder;
use std::io::{self, Read, Seek};

pub(super) enum EntryReaderBackend<'a, R: Read + Seek> {
    Stored(StoredReader<'a, PakRange<R>>),
    Xctd(StoredReader<'a, XctdReader<R>>),
    Zlib(ZlibDecoder<StoredReader<'a, PakRange<R>>>),
}

/// Streaming reader returned by [`crate::PakReader::open_entry`].
pub struct PakEntryReader<'a, R: Read + Seek> {
    pub(super) index: usize,
    pub(super) backend: EntryReaderBackend<'a, R>,
    pub(super) remaining_output: u64,
    pub(super) stored_size: u64,
    pub(super) validated: bool,
}

impl<R: Read + Seek> PakEntryReader<'_, R> {
    /// Drain the remaining payload and verify the output length and zlib
    /// input consumption even when the caller stopped reading early.
    pub fn finish(mut self) -> Result<()> {
        let mut buffer = [0_u8; 32 * 1024];
        loop {
            let read = self.read(&mut buffer).map_err(|source| PakError::EntryIo {
                index: self.index,
                source,
            })?;
            if read == 0 {
                return Ok(());
            }
        }
    }

    pub const fn remaining_output(&self) -> u64 {
        self.remaining_output
    }

    pub const fn is_verified(&self) -> bool {
        self.validated
    }

    fn read_backend(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match &mut self.backend {
            EntryReaderBackend::Stored(reader) => reader.read(buffer),
            EntryReaderBackend::Xctd(reader) => reader.read(buffer),
            EntryReaderBackend::Zlib(reader) => reader.read(buffer),
        }
    }

    fn validate_end(&mut self) -> io::Result<()> {
        if self.validated {
            return Ok(());
        }
        let mut probe = [0_u8; 1];
        if self.read_backend(&mut probe)? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "PAK entry expands beyond its declared size",
            ));
        }
        match &self.backend {
            EntryReaderBackend::Stored(reader) if reader.remaining() != 0 => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "PAK entry did not consume its declared payload",
                ));
            }
            EntryReaderBackend::Zlib(reader)
                if reader.total_in() != self.stored_size || reader.get_ref().remaining() != 0 =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "zlib stream consumed {} of {} stored bytes",
                        reader.total_in(),
                        self.stored_size
                    ),
                ));
            }
            _ => {}
        }
        self.validated = true;
        Ok(())
    }
}

impl<R: Read + Seek> Read for PakEntryReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.remaining_output == 0 {
            self.validate_end()?;
            return Ok(0);
        }
        let maximum = usize::try_from(self.remaining_output)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let read = self.read_backend(&mut buffer[..maximum])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "PAK entry ended with {} decoded bytes still expected",
                    self.remaining_output
                ),
            ));
        }
        self.remaining_output -= read as u64;
        Ok(read)
    }
}
