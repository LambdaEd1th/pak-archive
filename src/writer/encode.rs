//! Sequential inner PAK encoding. Only unknown zlib lengths require patching.

use super::{EntrySource, PakWriteEntry, PakWriter, Progress, WritePlan, WriteProgress};
use crate::wire::{PAK_MAGIC, PAK_VERSION, WireWriter};
use crate::{PakCompression, PakDirectoryLayout, PakError, PakTimestamp, Result};
use flate2::{Compression, write::ZlibEncoder};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;

pub(super) fn write_flat<W: Write, F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>>(
    writer: &mut PakWriter<'_>,
    plan: &mut WritePlan,
    sink: &mut W,
    progress: &mut Progress<F>,
    mut original: Option<&mut super::reuse::ZlibSource<'_>>,
) -> Result<u64> {
    let (profile, _) = writer.options.format.flat_layout();
    let mut output = WireWriter::new(sink, profile.xor_key());
    write_directory(writer, plan, &mut output)?;
    let mut buffer = [0; 64 * 1024];
    for (i, (entry, item)) in writer.entries.iter_mut().zip(&mut plan.entries).enumerate() {
        if let Some(alignment) = item.alignment {
            write_alignment(&mut output, alignment)?;
        }
        let start = output.position();
        match item.method {
            PakCompression::None => copy_entry(i, entry, &mut output, progress, &mut buffer)?,
            PakCompression::Zlib => {
                let stored = match original.as_deref_mut() {
                    Some(source) => source.matching(i, entry, &mut buffer, progress)?,
                    None => None,
                };
                if let Some(bytes) = stored {
                    output.copy_encoded(bytes)?;
                    progress.entry(i, entry, entry.original_size)?;
                } else {
                    let level = Compression::new(writer.options.compression_level.zlib_level());
                    let mut encoder = ZlibEncoder::new(&mut output, level);
                    copy_entry(i, entry, &mut encoder, progress, &mut buffer)?;
                    encoder.finish()?;
                }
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

fn write_directory<W: Write>(
    writer: &PakWriter<'_>,
    plan: &WritePlan,
    output: &mut WireWriter<'_, W>,
) -> Result<()> {
    let (profile, default) = writer.options.format.flat_layout();
    let extended = profile.directory_layout(default) != PakDirectoryLayout::Uncompressed;
    output.write_u32(PAK_MAGIC)?;
    output.write_u32(PAK_VERSION)?;
    for (entry, item) in writer.entries.iter().zip(&plan.entries) {
        let path = entry.path.normalized(writer.options.path_separator);
        output.write_all(&[0, path.len() as u8])?;
        output.write_all(&path)?;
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
    Ok(())
}

pub(super) fn patch_sizes<W: Write + Seek>(
    writer: &mut W,
    base: u64,
    length: u64,
    plan: &WritePlan,
    source: &PakWriter<'_>,
) -> Result<()> {
    if plan
        .entries
        .iter()
        .any(|item| item.method == PakCompression::Zlib)
    {
        // Rewrite the now-complete directory sequentially instead of seeking
        // back and forth for each four-byte field.
        let end = base.checked_add(length).ok_or(PakError::IntegerOverflow {
            context: "absolute output position",
        })?;
        writer.seek(SeekFrom::Start(base))?;
        let key = source.options.format.flat_layout().0.xor_key();
        write_directory(source, plan, &mut WireWriter::new(writer, key))?;
        writer.seek(SeekFrom::Start(end))?;
    }
    Ok(())
}

fn copy_entry<W: Write, F: FnMut(&WriteProgress<'_>) -> ControlFlow<()>>(
    index: usize,
    entry: &mut PakWriteEntry<'_>,
    output: &mut W,
    progress: &mut Progress<F>,
    buffer: &mut [u8],
) -> Result<()> {
    let mut consumed = 0;
    progress.entry(index, entry, 0)?;
    if let EntrySource::Bytes(bytes) = &entry.source {
        for chunk in bytes.chunks(buffer.len()) {
            output.write_all(chunk)?;
            consumed += chunk.len() as u64;
            progress.entry(index, entry, consumed)?;
        }
        return Ok(());
    }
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

fn read_source(source: &mut EntrySource<'_>, buf: &mut [u8]) -> io::Result<usize> {
    let source: &mut dyn Read = match source {
        EntrySource::Bytes(bytes) => bytes,
        EntrySource::Stream(reader) => reader.as_mut(),
    };
    loop {
        match source.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

pub(super) fn padding(position: u64, alignment: u16) -> u64 {
    let alignment = u64::from(alignment);
    alignment - ((position % alignment + 2) % alignment)
}

fn write_alignment<W: Write>(output: &mut WireWriter<'_, W>, alignment: u16) -> Result<()> {
    let padding = padding(output.position(), alignment);
    output.write_u16(padding as u16)?;
    output.write_all(&[0u8; 4096][..padding as usize])?;
    debug_assert_eq!(output.position() % u64::from(alignment), 0);
    Ok(())
}
