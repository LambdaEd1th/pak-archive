//! Length-checked primitives for the PAK wire format.

use crate::{PakError, Result};
use std::io::{Read, Seek, SeekFrom, Write};

pub(crate) const PAK_MAGIC: u32 = 0xBAC0_4AC0;
pub(crate) const PAK_VERSION: u32 = 0;
pub(crate) const PC_XOR_KEY: u8 = 0xF7;
pub(crate) const PC_MAGIC: u32 = PAK_MAGIC ^ u32::from_le_bytes([PC_XOR_KEY; 4]);

pub(crate) struct WireCursor<'a, R> {
    reader: &'a mut R,
    archive_len: u64,
    position: u64,
    pending_seek: bool,
    xor_key: Option<u8>,
}

impl<'a, R: Read + Seek> WireCursor<'a, R> {
    pub(crate) const fn new(reader: &'a mut R, archive_len: u64, xor_key: Option<u8>) -> Self {
        Self {
            reader,
            archive_len,
            position: 0,
            pending_seek: true,
            xor_key,
        }
    }

    pub(crate) const fn position(&self) -> u64 {
        self.position
    }

    pub(crate) fn check_end(&self) -> Result<()> {
        let end = self.position();
        if end != self.archive_len {
            return Err(PakError::invalid(
                "PAK payload",
                end,
                format!("{} trailing bytes remain", self.archive_len - end),
            ));
        }
        Ok(())
    }

    pub(crate) fn seek(&mut self, position: u64, context: &'static str) -> Result<()> {
        if position > self.archive_len {
            return Err(PakError::invalid(
                context,
                self.archive_len,
                format!("offset {position} exceeds archive length"),
            ));
        }
        // Coalesce successive payload skips. A raw directory needs no physical
        // seek per file, and a buffered source can keep its current read-ahead.
        self.pending_seek |= self.position != position;
        self.position = position;
        Ok(())
    }

    pub(crate) fn array<const N: usize>(&mut self, context: &'static str) -> Result<[u8; N]> {
        let mut output = [0_u8; N];
        self.read_exact(&mut output, context)?;
        Ok(output)
    }

    fn checked_end(&self, length: u64, context: &'static str) -> Result<u64> {
        let position = self.position();
        let end = position
            .checked_add(length)
            .ok_or(PakError::IntegerOverflow { context })?;
        if end > self.archive_len {
            return Err(PakError::invalid(
                context,
                position,
                format!(
                    "need {} bytes but only {} remain",
                    length,
                    self.archive_len - position
                ),
            ));
        }
        Ok(end)
    }

    pub(crate) fn read_payload(&mut self, length: u64) -> Result<Vec<u8>> {
        self.checked_end(length, "entry payload")?;
        let allocation_error = || PakError::AllocationFailed {
            context: "entry output",
            requested: length,
        };
        let size = usize::try_from(length).map_err(|_| allocation_error())?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| allocation_error())?;
        bytes.resize(size, 0);
        self.read_exact(&mut bytes, "entry payload")?;
        Ok(bytes)
    }

    pub(crate) fn read_exact(&mut self, output: &mut [u8], context: &'static str) -> Result<()> {
        let end = self.checked_end(output.len() as u64, context)?;
        if self.pending_seek {
            self.reader.seek(SeekFrom::Start(self.position))?;
            self.pending_seek = false;
        }
        self.reader.read_exact(output)?;
        self.position = end;
        if let Some(key) = self.xor_key {
            for byte in output {
                *byte ^= key;
            }
        }
        Ok(())
    }

    pub(crate) fn consume_and_check_zero(
        &mut self,
        mut length: usize,
        context: &'static str,
    ) -> Result<bool> {
        let mut all_zero = true;
        let mut buffer = [0_u8; 4096];
        while length != 0 {
            let chunk = length.min(buffer.len());
            self.read_exact(&mut buffer[..chunk], context)?;
            all_zero &= buffer[..chunk].iter().all(|byte| *byte == 0);
            length -= chunk;
        }
        Ok(all_zero)
    }

    pub(crate) fn u8(&mut self, context: &'static str) -> Result<u8> {
        Ok(self.array::<1>(context)?[0])
    }

    pub(crate) fn u16(&mut self, context: &'static str) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array(context)?))
    }

    pub(crate) fn u32(&mut self, context: &'static str) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array(context)?))
    }

    pub(crate) fn u64(&mut self, context: &'static str) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array(context)?))
    }
}

/// Count logical bytes without requiring the inner stream to support seeking.
pub(crate) struct WireWriter<'a, W> {
    writer: &'a mut W,
    transformed: [u8; 8192],
    position: u64,
    xor_key: Option<u8>,
}

impl<'a, W: Write> WireWriter<'a, W> {
    pub(crate) fn new(writer: &'a mut W, xor_key: Option<u8>) -> Self {
        Self {
            writer,
            transformed: [0; 8192],
            position: 0,
            xor_key,
        }
    }

    pub(crate) const fn position(&self) -> u64 {
        self.position
    }

    // Stored bytes are already encoded for this profile, including PC XOR.
    pub(crate) fn copy_encoded(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer.write_all(bytes)?;
        self.position =
            self.position
                .checked_add(bytes.len() as u64)
                .ok_or(PakError::IntegerOverflow {
                    context: "encoded output position",
                })?;
        Ok(())
    }

    pub(crate) fn write_u16(&mut self, value: u16) -> Result<()> {
        self.write_all(&value.to_le_bytes())?;
        Ok(())
    }

    pub(crate) fn write_u32(&mut self, value: u32) -> Result<()> {
        self.write_all(&value.to_le_bytes())?;
        Ok(())
    }

    pub(crate) fn write_u64(&mut self, value: u64) -> Result<()> {
        self.write_all(&value.to_le_bytes())?;
        Ok(())
    }
}

impl<W: Write> Write for WireWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = if let Some(key) = self.xor_key {
            let transformed = &mut self.transformed;
            let len = bytes.len().min(transformed.len());
            for (out, byte) in transformed[..len].iter_mut().zip(bytes) {
                *out = byte ^ key;
            }
            self.writer.write(&transformed[..len])?
        } else {
            self.writer.write(bytes)?
        };
        self.position = self
            .position
            .checked_add(written as u64)
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}
