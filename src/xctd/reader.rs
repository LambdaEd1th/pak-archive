use std::io::{self, Read, Seek, SeekFrom};

use lzxd::{Lzxd, WindowSize};

use super::{CONFIG, COUNT_MASK, FRAME, GROUP, HEADER, MAGIC, VERSION};
use crate::error::{PakError, Result};
use crate::limits::enforce_limit;
use crate::{DecodeOptions, ValidationMode, XctdMetadata};

/// One physical group and one decoded frame suffice even for large PAKs.
/// Seeking backwards restarts the LZX stream at the group's first frame.
pub(crate) struct XctdReader<R> {
    inner: R,
    physical_len: u64,
    starts: Vec<u64>, // logical group starts, followed by the logical EOF
    metadata: XctdMetadata,
    strict: bool,
    position: u64,
    group: Option<Group>,
}

impl<R: Read + Seek> XctdReader<R> {
    pub(crate) fn new(mut inner: R, physical_len: u64, options: DecodeOptions) -> Result<Self> {
        let mut header = [0; HEADER];
        inner.read_exact(&mut header)?;
        if header[..4] != MAGIC {
            return Err(PakError::InvalidMagic {
                found: header[..4].try_into().unwrap(),
            });
        }
        if header[4..8] != VERSION {
            return Err(PakError::invalid("XCTD version", 4, "expected version 1"));
        }
        let config = u32::from_be_bytes(header[12..].try_into().unwrap());
        if config & !(COUNT_MASK | 0xff00_0000) != CONFIG {
            return Err(PakError::invalid(
                "XCTD configuration",
                12,
                "expected 128 KiB window and groups with a 32-bit index",
            ));
        }
        let count = ((config & COUNT_MASK) >> 6) as usize;
        let header_len = HEADER + count * 4;
        if count == 0
            || count as u64 != physical_len.div_ceil(GROUP as u64)
            || (header_len + 2) as u64 >= physical_len.min(GROUP as u64)
        {
            return Err(PakError::invalid(
                "XCTD directory",
                12,
                "invalid group count or table size",
            ));
        }
        let mut starts = Vec::with_capacity(count + 1);
        let mut logical_len = 0;
        starts.push(logical_len);
        let mut table = vec![0; count * 4];
        inner.read_exact(&mut table)?;
        for (index, length) in table.as_chunks::<4>().0.iter().enumerate() {
            let size = u32::from_be_bytes(*length);
            if size == 0 {
                return Err(PakError::invalid(
                    "XCTD group length",
                    (HEADER + 4 * index) as u64,
                    "empty group",
                ));
            }
            logical_len += u64::from(size);
            enforce_limit(
                "expanded XCTD bytes",
                logical_len,
                options.limits.max_archive_bytes,
            )?;
            starts.push(logical_len);
        }
        Ok(Self {
            inner,
            physical_len,
            starts,
            metadata: XctdMetadata {
                header_word: header[8..12].try_into().unwrap(),
                config_high: header[12],
            },
            strict: options.validation == ValidationMode::Strict,
            position: 0,
            group: None,
        })
    }

    pub(crate) fn metadata(&self) -> XctdMetadata {
        self.metadata
    }

    pub(crate) fn len(&self) -> u64 {
        *self.starts.last().expect("XCTD has at least one group")
    }

    pub(crate) fn into_inner(self) -> R {
        self.inner
    }

    pub(super) fn groups(&self) -> usize {
        self.starts.len() - 1
    }

    pub(super) fn expanded_size(&self, index: usize) -> usize {
        (self.starts[index + 1] - self.starts[index]) as usize
    }

    // The first physical slot shares its space with the table. The last
    // may be short. The decoder and incremental encoder use identical bounds.
    pub(super) fn slot(&self, index: usize) -> std::ops::Range<u64> {
        let offset = index as u64 * GROUP as u64;
        let skip = if index == 0 {
            HEADER + self.groups() * 4
        } else {
            0
        };
        (offset + skip as u64)..self.physical_len.min(offset + GROUP as u64)
    }

    fn load_group(&mut self) -> io::Result<Group> {
        let index = self.starts.partition_point(|&start| start <= self.position) - 1;
        let slot = self.slot(index);
        let length = (slot.end - slot.start) as usize;
        self.inner.seek(SeekFrom::Start(slot.start))?;
        let mut data = vec![0; length];
        self.inner.read_exact(&mut data)?;
        let start = self.starts[index];
        let end = self.starts[index + 1];
        let raw = data.starts_with(&[0, 0]);
        if raw {
            let size = (end - start) as usize;
            check_tail(&data[2..], size, self.strict)?;
            data.truncate(2 + size);
        }
        Ok(Group {
            end,
            start,
            data,
            cursor: if raw { 2 } else { 0 },
            previous_odd: false,
            decoder: (!raw).then(|| Lzxd::new(WindowSize::KB128)),
            frame: Vec::new(),
        })
    }
}

impl<R: Read + Seek> Read for XctdReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.position >= self.len() {
            return Ok(0);
        }
        if !self
            .group
            .as_ref()
            .is_some_and(|g| (g.start..g.end).contains(&self.position))
        {
            self.group = Some(self.load_group()?);
        }
        let group = self.group.as_mut().unwrap();
        let available = match group.bytes_at(self.position, self.strict) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.group = None;
                return Err(error);
            }
        };
        let count = available.len().min(buf.len());
        buf[..count].copy_from_slice(&available[..count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl<R: Read + Seek> Seek for XctdReader<R> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.position = match from {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::End(delta) => self.len().checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

struct Group {
    end: u64,
    start: u64, // absolute offset of the cached frame, or of the raw group
    data: Vec<u8>,
    cursor: usize,
    previous_odd: bool,
    decoder: Option<Lzxd>,
    frame: Vec<u8>,
}

impl Group {
    fn bytes_at(&mut self, pos: u64, strict: bool) -> io::Result<&[u8]> {
        let Some(decoder) = &mut self.decoder else {
            return Ok(&self.data[2 + (pos - self.start) as usize..]);
        };
        while pos >= self.start + self.frame.len() as u64 {
            self.start += self.frame.len() as u64;
            let size = self.data[self.cursor..]
                .first_chunk::<2>()
                .map(|&bytes| u16::from_be_bytes(bytes) as usize)
                .ok_or_else(|| invalid("missing XCTD frame length"))?;
            if size == 0 || size > self.data.len() - self.cursor - 2 {
                return Err(invalid("invalid XCTD frame length"));
            }
            let mut begin = self.cursor + 2;
            self.cursor = begin + size;
            // XCTD omits the alignment byte after an odd raw LZX sub-block.
            // lzxd consumes it at the beginning of the next frame. Reuse a
            // byte of the consumed size prefix without moving the file cursor.
            if self.previous_odd {
                begin -= 1;
                self.data[begin] = 0;
            }
            self.previous_odd = size % 2 != 0;
            let expected = (self.end - self.start).min(FRAME as u64) as usize;
            let bytes = decoder
                .decompress_next(&self.data[begin..self.cursor], expected)
                .map_err(|err| invalid(format!("XCTD LZX frame at {}: {err}", self.start)))?;
            if bytes.len() != expected {
                return Err(invalid("short XCTD LZX frame"));
            }
            if self.start + expected as u64 == self.end {
                check_tail(&self.data, self.cursor, strict)?;
            }
            self.frame.clear();
            self.frame.extend_from_slice(bytes);
        }
        Ok(&self.frame[(pos - self.start) as usize..])
    }
}

fn check_tail(data: &[u8], used: usize, strict: bool) -> io::Result<()> {
    let tail = data
        .get(used..)
        .ok_or_else(|| invalid("truncated raw XCTD group"))?;
    if strict && tail.iter().any(|&byte| byte != 0) {
        return Err(invalid("nonzero padding after XCTD group"));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
