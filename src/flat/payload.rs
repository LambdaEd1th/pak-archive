//! Physical offsets and streaming transforms for flat payloads.

use std::io::{self, Read, Seek, SeekFrom};

use crate::wire::WireCursor;
use crate::{PakCompression, PakError, Result, ValidationMode};

impl<R: Read + Seek> WireCursor<'_, R> {
    pub(super) fn skip_payload(
        &mut self,
        alignment: Option<u16>,
        validation: ValidationMode,
        stored: u64,
        compression: PakCompression,
    ) -> Result<u64> {
        if let Some(alignment) = alignment {
            read_alignment(self, validation, alignment)?;
        }
        let offset = self.position();
        if compression == PakCompression::Zlib {
            validate_zlib_header_at(self, offset, stored)?;
        }
        let end = offset
            .checked_add(stored)
            .ok_or(PakError::IntegerOverflow {
                context: "entry payload end",
            })?;
        self.seek(end, "entry payload")?;
        Ok(offset)
    }
}
pub(super) fn read_alignment<R: Read + Seek>(
    cursor: &mut WireCursor<'_, R>,
    validation: ValidationMode,
    alignment: u16,
) -> Result<()> {
    let prefix_offset = cursor.position();
    let padding = cursor.u16("payload alignment length")? as usize;
    if validation == ValidationMode::Strict && !(1..=usize::from(alignment)).contains(&padding) {
        return Err(PakError::invalid(
            "flat payload alignment",
            prefix_offset,
            format!("padding length {padding} is outside 1..={alignment}"),
        ));
    }
    let padding_is_zero = cursor.consume_and_check_zero(padding, "payload alignment")?;
    if validation == ValidationMode::Strict && !padding_is_zero {
        return Err(PakError::invalid(
            "flat payload alignment",
            prefix_offset,
            "padding contains non-zero bytes",
        ));
    }
    let position = cursor.position();
    // Older Xbox writers also gave PTX entries ordinary 8-byte alignment.
    let boundary = if padding <= 8 || validation == ValidationMode::Permissive {
        8
    } else {
        u64::from(alignment)
    };
    if !position.is_multiple_of(boundary) {
        return Err(PakError::invalid(
            "flat payload alignment",
            position,
            format!("payload does not begin on a {boundary}-byte boundary"),
        ));
    }
    Ok(())
}

pub(super) fn check_empty_stream<R: Read + Seek>(
    cursor: &mut WireCursor<'_, R>,
    offset: u64,
    stored: u64,
) -> Result<()> {
    use flate2::{Decompress, FlushDecompress, Status};

    cursor.seek(offset, "empty zlib stream")?;
    let mut decoder = Decompress::new(true);
    let mut chunk = [0; 256];
    while decoder.total_in() < stored {
        let before = decoder.total_in();
        let length = (stored - before).min(chunk.len() as u64) as usize;
        cursor.read_exact(&mut chunk[..length], "empty zlib stream")?;
        let status = decoder.decompress(&chunk[..length], &mut [0], FlushDecompress::None);
        if decoder.total_out() != 0 || decoder.total_in() != before + length as u64 {
            break;
        }
        match status {
            Ok(Status::StreamEnd) if decoder.total_in() == stored => return Ok(()),
            Ok(Status::Ok) => {}
            _ => break,
        }
    }
    Err(PakError::invalid(
        "zlib payload",
        offset,
        "expected an empty zlib stream",
    ))
}

fn validate_zlib_header_at<R: Read + Seek>(
    cursor: &mut WireCursor<'_, R>,
    payload_offset: u64,
    stored_size: u64,
) -> Result<()> {
    if stored_size < 2 {
        return Err(PakError::invalid(
            "zlib payload",
            payload_offset,
            "payload is shorter than the zlib header",
        ));
    }
    let header = cursor.array::<2>("zlib header")?;
    let cmf = header[0];
    let flg = header[1];
    let header_value = u16::from(cmf) << 8 | u16::from(flg);
    if cmf & 0x0F != 8 || cmf >> 4 > 7 || header_value % 31 != 0 || flg & 0x20 != 0 {
        return Err(PakError::invalid(
            "zlib payload",
            payload_offset,
            format!("invalid zlib header {cmf:02X} {flg:02X}"),
        ));
    }
    Ok(())
}

pub(crate) struct StoredReader<'a, R> {
    reader: &'a mut R,
    remaining: u64,
    xor_key: Option<u8>,
}

impl<'a, R: Read + Seek> StoredReader<'a, R> {
    pub(crate) fn new(
        reader: &'a mut R,
        offset: u64,
        length: u64,
        xor_key: Option<u8>,
    ) -> Result<Self> {
        reader.seek(SeekFrom::Start(offset))?;
        Ok(Self {
            reader,
            remaining: length,
            xor_key,
        })
    }

    pub(crate) const fn remaining(&self) -> u64 {
        self.remaining
    }
}

impl<R: Read> Read for StoredReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buffer.is_empty() {
            return Ok(0);
        }
        let maximum = usize::try_from(self.remaining)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let read = self.reader.read(&mut buffer[..maximum])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "PAK entry payload ended early",
            ));
        }
        if let Some(key) = self.xor_key {
            for byte in &mut buffer[..read] {
                *byte ^= key;
            }
        }
        self.remaining -= read as u64;
        Ok(read)
    }
}
