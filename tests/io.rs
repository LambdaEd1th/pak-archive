//! Count operations instead of comparing wall-clock time on CI runners.

use std::io::{self, BufReader, Cursor, Read, Seek, SeekFrom, Write};

use pak_archive::{
    DecodeOptions, EncodeOptions, PakArchive, PakCompression, PakEntry, PakFormat, PakFormatHint,
    PakRange, PakReader, from_seekable_reader_with_options, to_seekable_writer,
};

#[derive(Default)]
struct Meter {
    data: Cursor<Vec<u8>>,
    reads: usize,
    bytes_read: usize,
    writes: usize,
    seeks: usize,
}

impl Read for Meter {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        let n = self.data.read(bytes)?;
        self.bytes_read += n;
        Ok(n)
    }
}

impl Write for Meter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.writes += 1;
        self.data.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for Meter {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.seeks += 1;
        self.data.seek(position)
    }
}

fn archive(format: PakFormat, count: usize) -> PakArchive {
    PakArchive::new(
        EncodeOptions {
            format,
            ..Default::default()
        },
        (0..count)
            .map(|i| PakEntry::new(format!("file-{i}").as_str(), [i as u8; 16]))
            .collect(),
    )
    .unwrap()
}

#[test]
fn contiguous_files_do_not_seek_or_flush_per_entry() {
    let original = archive(PakFormat::pc(PakCompression::None), 4096);
    let mut meter = Meter::default();
    let prefix = b"outer";
    meter.data.write_all(prefix).unwrap();
    let report = to_seekable_writer(&original, &mut meter).unwrap();
    assert!(meter.writes < 8);
    assert_eq!(&meter.data.get_ref()[..prefix.len()], prefix);
    let range = PakRange::new(&mut meter, prefix.len() as u64, report.bytes_written).unwrap();
    let decoded = from_seekable_reader_with_options(
        BufReader::new(range),
        DecodeOptions {
            format_hint: PakFormatHint::Exact(original.options().format),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(decoded.len(), 4096);
    assert_eq!(decoded.entries()[4095].data(), [255; 16]);
    assert!(meter.reads < 32, "reads: {}", meter.reads);
    assert!(meter.seeks < 16, "seeks: {}", meter.seeks);
    assert!(meter.bytes_read < report.bytes_written as usize + 32 * 1024);
}

#[test]
fn zlib_directory_is_patched_in_one_pass_relative_to_the_output_base() {
    let original = archive(PakFormat::ps3(PakCompression::Zlib), 128);
    let mut meter = Meter::default();
    meter.data.write_all(b"prefix").unwrap();
    let report = to_seekable_writer(&original, &mut meter).unwrap();
    assert_eq!(meter.data.position(), 6 + report.bytes_written);
    assert_eq!(&meter.data.get_ref()[..6], b"prefix");
    assert!(meter.writes < 8 && meter.seeks < 8);
    let range = PakRange::new(&mut meter, 6, report.bytes_written).unwrap();
    let mut reader = PakReader::new(BufReader::new(range)).unwrap();
    assert_eq!(reader.read_entry(112).unwrap(), [112; 16]);
    assert_eq!(reader.read_entry(2).unwrap(), [2; 16]);
    assert!(meter.seeks < 48, "seeks: {}", meter.seeks);
}

#[test]
fn whole_xctd_reads_each_physical_group_once_and_matches_the_index() {
    let mut seed = 17u32;
    let original = PakArchive::new(
        EncodeOptions {
            format: PakFormat::Xbox360Xctd,
            compression_level: pak_archive::CompressionLevel::Fast,
            ..Default::default()
        },
        (0..64)
            .map(|i| {
                let bytes = (0..8192)
                    .map(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        (seed >> 24) as u8
                    })
                    .collect::<Vec<_>>();
                PakEntry::new(if i % 2 == 0 { "image.ptx" } else { "sound" }, bytes)
            })
            .collect(),
    )
    .unwrap();
    let bytes = pak_archive::to_bytes(&original).unwrap();
    let length = bytes.len();
    assert!(length > 3 * 128 * 1024);
    let mut meter = Meter {
        data: Cursor::new(bytes),
        ..Default::default()
    };
    let decoded = pak_archive::from_seekable_reader(&mut meter).unwrap();
    // The initial four-byte format probe precedes the complete header.
    assert_eq!(meter.bytes_read, length + 4);
    let indexed = PakReader::new(&mut meter).unwrap().into_archive().unwrap();
    assert_eq!(decoded, indexed);
}
