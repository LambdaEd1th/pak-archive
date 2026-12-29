//! Sequential inner PAK encoding. Only unknown zlib lengths require patching.

use super::{PakWriteEntry, PakWriter, Progress, WritePlan, WriteProgress};
use crate::wire::{PAK_MAGIC, PAK_VERSION, WireWriter};
use crate::{PakCompression, PakDirectoryLayout, PakError, PakFormat, PakTimestamp, Result};
use flate2::{Compression, write::ZlibEncoder};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;

pub(super) fn write_flat<W: Write, F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>>(
    writer: &mut PakWriter<'_>,
    plan: &mut WritePlan,
    sink: &mut W,
    progress: &mut Progress<F>,
) -> Result<u64> {
    let (profile, default) = writer.options.format.flat_layout();
    let mut output = WireWriter::new(sink, profile.xor_key());
    let extended = profile.directory_layout(default) != PakDirectoryLayout::Uncompressed;
    output.write_u32(PAK_MAGIC)?;
    output.write_u32(PAK_VERSION)?;
    for (entry, item) in writer.entries.iter().zip(&mut plan.entries) {
        let path = entry.path.normalized(writer.options.path_separator);
        output.write_all(&[0, path.len() as u8])?;
        output.write_all(&path)?;
        item.size_offset = output.position();
        output.write_u32(item.stored)?;
        if extended {
            output.write_u32(if item.method == PakCompression::Zlib {
                entry.original_size as u32
            } else {
                0
            })?;
        }
        output.write_u64(match entry.timestamp {
            PakTimestamp::None => 0,
            PakTimestamp::PopCap(t) => t,
        })?;
    }
    output.write_all(&[0x80])?;
    for (i, (entry, item)) in writer.entries.iter_mut().zip(&mut plan.entries).enumerate() {
        if let Some(alignment) = item.alignment {
            write_alignment(&mut output, alignment)?;
        }
        let start = output.position();
        match item.method {
            PakCompression::None => copy_entry(i, entry, &mut output, progress)?,
            PakCompression::Zlib => {
                let level = Compression::new(writer.options.compression_level.zlib_level());
                let mut encoder = ZlibEncoder::new(&mut output, level);
                copy_entry(i, entry, &mut encoder, progress)?;
                encoder.finish()?;
                let stored = output.position() - start;
                item.stored = u32::try_from(stored).map_err(|_| PakError::LimitExceeded {
                    resource: "stored entry bytes",
                    requested: stored,
                    limit: u32::MAX as u64,
                })?;
            }
        }
    }
    Ok(output.position())
}

pub(super) fn patch_sizes<W: Write + Seek>(
    writer: &mut W,
    base: u64,
    length: u64,
    plan: &WritePlan,
    format: PakFormat,
) -> Result<()> {
    let absolute = |offset| {
        base.checked_add(offset).ok_or(PakError::IntegerOverflow {
            context: "absolute output position",
        })
    };
    let mut patched = false;
    for item in plan
        .entries
        .iter()
        .filter(|i| i.method == PakCompression::Zlib)
    {
        writer.seek(SeekFrom::Start(absolute(item.size_offset)?))?;
        WireWriter::new(writer, format.flat_layout().0.xor_key()).write_u32(item.stored)?;
        patched = true;
    }
    if patched {
        writer.seek(SeekFrom::Start(absolute(length)?))?;
    }
    Ok(())
}

fn copy_entry<W: Write, F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>>(
    index: usize,
    entry: &mut PakWriteEntry<'_>,
    output: &mut W,
    progress: &mut Progress<F>,
) -> Result<()> {
    let mut consumed = 0;
    let mut buffer = [0u8; 64 * 1024];
    progress.entry(index, entry, 0)?;
    while consumed < entry.original_size {
        let remaining = usize::try_from(entry.original_size - consumed).unwrap_or(usize::MAX);
        let capacity = buffer.len().min(remaining);
        let n = read_source(&mut entry.source, &mut buffer[..capacity])?;
        if n == 0 {
            return Err(PakError::SourceLengthMismatch {
                entry: index,
                declared: entry.original_size,
                consumed,
            });
        }
        output.write_all(&buffer[..n])?;
        consumed += n as u64;
        progress.entry(index, entry, consumed)?;
    }
    if read_source(&mut entry.source, &mut [0])? != 0 {
        return Err(PakError::SourceLengthMismatch {
            entry: index,
            declared: entry.original_size,
            consumed: consumed + 1,
        });
    }
    Ok(())
}

fn read_source(source: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match source.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

fn write_alignment<W: Write>(output: &mut WireWriter<'_, W>, alignment: u16) -> Result<()> {
    let alignment = u64::from(alignment);
    let padding = alignment - ((output.position() % alignment + 2) % alignment);
    output.write_u16(padding as u16)?;
    output.write_all(&[0u8; 4096][..padding as usize])?;
    debug_assert_eq!(output.position() % alignment, 0);
    Ok(())
}
