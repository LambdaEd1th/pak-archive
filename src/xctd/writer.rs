use std::io::{self, Seek, SeekFrom, Write};

use lzxc::{Encoder, Strategy, WindowSize};

use super::{CONFIG, FRAME, GROUP, HEADER, MAGIC, VERSION};
use crate::options::{CompressionLevel, XctdMetadata};

// Leave two bytes for a raw marker and at least one byte of data in group 0.
const MAX_GROUPS: usize = (GROUP - HEADER - 3) / 4;

/// Stream the inner PAK into fixed physical groups. Only group 0 must wait
/// for the final length table. A group can end in the middle of any entry.
pub(crate) struct XctdWriter<'a, W> {
    output: &'a mut W,
    base: u64,
    position: u64,
    lengths: Vec<u32>,
    first: Vec<u8>,
    capacity: usize,
    level: CompressionLevel,
    encoder: Encoder,
    frame: Vec<u8>,
    packed: Vec<u8>,
    raw: Vec<u8>,
    decoded: usize,
}

impl<'a, W: Write + Seek> XctdWriter<'a, W> {
    pub(crate) fn new(
        output: &'a mut W,
        size_bound: u64,
        level: CompressionLevel,
    ) -> io::Result<Self> {
        // Every subsequent non-final group consumes at least GROUP - 2
        // bytes, using a raw group whenever LZX would consume less.
        let count_bound = (1 + size_bound.div_ceil((GROUP - 2) as u64)).min(MAX_GROUPS as u64);
        Ok(Self {
            base: output.stream_position()?,
            output,
            position: 0,
            lengths: Vec::new(),
            first: Vec::new(),
            capacity: GROUP - HEADER - 4 * count_bound as usize,
            level,
            encoder: encoder(level),
            frame: Vec::with_capacity(FRAME),
            packed: Vec::with_capacity(GROUP),
            raw: Vec::with_capacity(GROUP),
            decoded: 0,
        })
    }

    fn encode_frame(&mut self, finishing: bool) -> io::Result<()> {
        let bytes = self.encoder.encode_chunk(&self.frame);
        if bytes.len() > u16::MAX as usize || self.packed.len() + 2 + bytes.len() > self.capacity {
            // If a raw group holds more, use it and carry the unused frame
            // suffix forward. Otherwise retry the frame in a new LZX stream.
            let raw = self.decoded < self.capacity - 2;
            if raw {
                let take = (self.capacity - 2 - self.decoded).min(self.frame.len());
                self.raw.extend_from_slice(&self.frame[..take]);
                self.frame.drain(..take);
                self.decoded += take;
            }
            self.emit_group(finishing && self.frame.is_empty(), raw)?;
        } else {
            self.packed
                .extend_from_slice(&(bytes.len() as u16).to_be_bytes());
            self.packed.extend_from_slice(&bytes);
            self.decoded += self.frame.len();
            if self.decoded <= self.capacity - 2 {
                self.raw.extend_from_slice(&self.frame);
            }
            self.frame.clear();
        }
        Ok(())
    }

    fn emit_group(&mut self, last: bool, raw: bool) -> io::Result<()> {
        if self.lengths.len() >= MAX_GROUPS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "XCTD group table is full",
            ));
        }
        if raw {
            self.packed.clear();
            self.packed.extend_from_slice(&[0, 0]);
            self.packed.extend_from_slice(&self.raw);
        }
        if self.lengths.is_empty() {
            self.first = std::mem::take(&mut self.packed);
            if !last {
                self.output.seek(SeekFrom::Start(
                    self.base
                        .checked_add(GROUP as u64)
                        .ok_or(io::ErrorKind::InvalidInput)?,
                ))?;
            }
        } else {
            if !last {
                self.packed.resize(GROUP, 0);
            }
            self.output.write_all(&self.packed)?;
        }
        self.lengths.push(self.decoded as u32);
        self.decoded = 0;
        self.packed.clear();
        self.raw.clear();
        self.capacity = GROUP;
        if !last {
            self.encoder = encoder(self.level);
        }
        Ok(())
    }

    pub(crate) fn finish(mut self, metadata: XctdMetadata) -> io::Result<()> {
        while !self.frame.is_empty() {
            self.encode_frame(true)?;
        }
        if self.decoded != 0 {
            self.emit_group(true, self.decoded + 2 <= self.packed.len())?;
        }
        let end = self.output.stream_position()?;
        let count = self.lengths.len();
        let first_capacity = GROUP - HEADER - 4 * count;
        if self.first.len() > first_capacity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "XCTD directory exceeds reserved space",
            ));
        }
        let config = CONFIG | ((count as u32) << 6) | (u32::from(metadata.config_high) << 24);
        self.output.seek(SeekFrom::Start(self.base))?;
        self.output.write_all(&MAGIC)?;
        self.output.write_all(&VERSION)?;
        self.output.write_all(&metadata.header_word)?;
        self.output.write_all(&config.to_be_bytes())?;
        for length in self.lengths {
            self.output.write_all(&length.to_be_bytes())?;
        }
        if count > 1 {
            self.first.resize(first_capacity, 0);
        }
        self.output.write_all(&self.first)?;
        if count > 1 {
            self.output.seek(SeekFrom::Start(end))?;
        }
        self.output.flush()
    }
}

fn encoder(level: CompressionLevel) -> Encoder {
    let strategy = match level {
        CompressionLevel::Fast => Strategy::LiteralOnly,
        CompressionLevel::Default | CompressionLevel::Best => Strategy::Optimal,
    };
    Encoder::new(WindowSize::KB128).with_strategy(strategy)
}

impl<W: Write + Seek> Write for XctdWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.frame.len() == FRAME {
            self.encode_frame(false)?;
        }
        let take = (FRAME - self.frame.len()).min(buf.len());
        self.frame.extend_from_slice(&buf[..take]);
        self.position += take as u64;
        Ok(take)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

// Raw directory sizes are known up front. The flat writer only needs the
// current *logical* position for alignment, never a backwards seek.
impl<W> Seek for XctdWriter<'_, W> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        match from {
            SeekFrom::Current(0) => Ok(self.position),
            _ => Err(io::ErrorKind::Unsupported.into()),
        }
    }
}
