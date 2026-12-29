use std::io::{Cursor, Read, Seek, SeekFrom};

use pak_archive::{
    CompressionLevel, DecodeLimits, DecodeOptions, EncodeOptions, MetadataConversion, PakArchive,
    PakCompression::{None as Raw, Zlib},
    PakDirectoryLayout, PakEntry, PakFormat, PakFormatHint, PakRange, PakReader, PakWriteEntry,
    PakWriter, ValidationMode, from_bytes, from_bytes_with_options, to_bytes, to_seekable_writer,
};

const GROUP: usize = 128 * 1024;
const FRAME: usize = 32 * 1024;
const XCTD: PakFormat = PakFormat::xbox360_xctd();
const XBOX: PakFormat = PakFormat::xbox360(Raw);

fn options(format: PakFormat) -> EncodeOptions {
    EncodeOptions {
        format,
        compression_level: CompressionLevel::Fast,
        ..Default::default()
    }
}

fn exact(format: PakFormat) -> DecodeOptions {
    DecodeOptions {
        format_hint: PakFormatHint::Exact(format),
        ..Default::default()
    }
}

fn one(format: PakFormat, path: &str, data: impl Into<Vec<u8>>) -> Vec<u8> {
    to_bytes(&PakArchive::new(options(format), vec![PakEntry::new(path, data)]).unwrap()).unwrap()
}

// Hand-built single-group XCTD header. The opaque metadata must survive edits.
fn header(size: usize) -> Vec<u8> {
    let mut bytes = vec![
        0x0f, 0xf5, 0x12, 0xed, 1, 0, 0, 0, 1, 2, 3, 4, 0x70, 0x40, 0, 0x62,
    ];
    bytes.extend_from_slice(&(size as u32).to_be_bytes());
    bytes
}

fn raw_group(pak: &[u8]) -> Vec<u8> {
    let mut bytes = header(pak.len());
    bytes.extend_from_slice(&[0, 0]);
    bytes.extend_from_slice(pak);
    bytes
}

#[test]
fn only_raw_xbox_textures_use_page_alignment() {
    let mut bytes = one(XBOX, "a.PtX", [11, 22]);
    let prefix = 8 + 14 + 5 + 1;
    assert_eq!(&bytes[prefix..prefix + 2], &4066_u16.to_le_bytes());
    assert!(bytes[prefix + 2..4096].iter().all(|&b| b == 0));
    assert_eq!(&bytes[4096..], &[11, 22]);
    assert_eq!(from_bytes(&bytes).unwrap().options().format, XBOX);
    for format in [
        PakFormat::ps3(Raw),
        PakFormat::xbox360(Zlib),
        PakFormat::plain(Raw),
    ] {
        assert!(one(format, "a.ptx", [11, 22]).len() < 64);
    }
    let mut legacy = one(XBOX, "a.bin", [11, 22]);
    legacy[10..15].copy_from_slice(b"a.ptx");
    assert_eq!(&legacy[32..], &[11, 22]);
    assert_eq!(from_bytes(&legacy).unwrap().options().format, XBOX);

    bytes[prefix + 2] = 1;
    assert!(from_bytes(&bytes).is_err());
    bytes[prefix + 2] = 0;
    bytes[10..15].copy_from_slice(b"a.bin");
    assert!(from_bytes(&bytes).is_err());
    bytes[10..15].copy_from_slice(b"a.ptx");
    for delta in [-8_i32, 4096] {
        let mut wrong = bytes.clone();
        wrong[prefix..prefix + 2].copy_from_slice(&((4066 + delta) as u16).to_le_bytes());
        wrong.truncate(prefix + 2);
        wrong.resize((4096 + delta) as usize, 0);
        wrong.extend_from_slice(&[11, 22]);
        assert!(from_bytes_with_options(&wrong, exact(XBOX)).is_err());
    }
}

#[test]
fn full_padding_is_written_when_a_prefix_ends_on_a_boundary() {
    // Directory ends at 43, first file starts at 48 and ends at 4094.
    let archive = PakArchive::new(
        options(XBOX),
        vec![
            PakEntry::new("x", vec![1; 4094 - 48]).with_popcap_time(9),
            PakEntry::new("a.ptx", [3]).with_popcap_time(10),
        ],
    )
    .unwrap();
    let bytes = to_bytes(&archive).unwrap();
    assert_eq!(&bytes[4094..4096], &4096_u16.to_le_bytes());
    assert_eq!(&bytes[8192..], &[3]);
    assert_eq!(from_bytes(&bytes).unwrap().entries(), archive.entries());
}

#[test]
fn raw_xctd_groups_keep_inner_metadata_and_support_format_conversion() {
    let mut flat = one(XBOX, "a.bin", [44]);
    flat[8] = 0x05;
    flat[27] = 0xfe;
    let bytes = raw_group(&flat);
    let mut pak = from_bytes_with_options(&bytes, exact(XCTD)).unwrap();
    let info = pak.source_info().unwrap();
    assert_eq!(info.format, XCTD);
    assert_eq!(
        info.directory_layout,
        Some(PakDirectoryLayout::Uncompressed)
    );
    assert_eq!(pak.entry_flat_compression(0), Some(Raw));
    pak.replace_entry_data(0, b"edited".to_vec()).unwrap();
    pak.rename_entry(0, "a.ptx").unwrap();
    let output = to_bytes(&pak).unwrap();
    assert_eq!(&output[..13], &bytes[..13]);
    assert_eq!(from_bytes(&output).unwrap(), pak);
    pak.set_format(XBOX, MetadataConversion::RejectLossy)
        .unwrap();
    assert_eq!(&to_bytes(&pak).unwrap()[4096..], b"edited");
    assert!(from_bytes_with_options(&bytes, exact(XBOX)).is_err());
    assert!(from_bytes_with_options(&flat, exact(XCTD)).is_err());
    assert!(from_bytes_with_options(&bytes, exact(PakFormat::default())).is_err());
    let empty = PakArchive::empty(options(XCTD));
    assert_eq!(
        from_bytes(&to_bytes(&empty).unwrap())
            .unwrap()
            .options()
            .format,
        XCTD
    );
}

#[test]
fn odd_raw_lzx_subblock_at_frame_boundary_omits_the_alignment_byte() {
    let data = vec![42; FRAME + 51];
    let flat = one(XBOX, "x", data.clone());
    let mut bytes = header(flat.len());
    // A frame ending with an odd raw LZX sub-block, like the Japanese PAK.
    let mut enc =
        lzxc::Encoder::new(lzxc::WindowSize::KB128).with_strategy(lzxc::Strategy::Uncompressed);
    let mut frame = enc.encode_chunk(&flat[..1]);
    frame.extend(enc.encode_chunk(&flat[1..FRAME]));
    assert_eq!(frame.pop(), Some(0));
    for chunk in [frame, enc.encode_chunk(&flat[FRAME..])] {
        bytes.extend_from_slice(&(chunk.len() as u16).to_be_bytes());
        bytes.extend(chunk);
    }
    assert_eq!(from_bytes(&bytes).unwrap().entries()[0].data(), data);
}

#[test]
fn compressed_and_raw_groups_cross_entries_and_survive_random_access() {
    let mut seed = 31_u32;
    let noise = (0..GROUP * 3 + 213)
        .map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        })
        .collect::<Vec<_>>();
    let mut archive = PakArchive::new(
        options(XCTD),
        vec![
            PakEntry::new("a.bin", vec![0; GROUP + 10]).with_popcap_time(57),
            PakEntry::new("b.ptx", noise).with_popcap_time(58),
            PakEntry::new("c", vec![5; FRAME + 10]).with_popcap_time(59),
        ],
    )
    .unwrap();
    let mut output = Cursor::new(vec![7; 19]);
    output.seek(SeekFrom::End(0)).unwrap();
    let report = to_seekable_writer(&archive, &mut output).unwrap();
    let bytes = output.into_inner();
    assert_eq!(&bytes[..19], &[7; 19]);
    assert_eq!(report.bytes_written, bytes.len() as u64 - 19);
    let pak = &bytes[19..];
    let count = pak.len().div_ceil(GROUP);
    assert!(count > 2);
    assert_ne!(&pak[16 + count * 4..18 + count * 4], &[0, 0]);
    assert!(
        pak.chunks(GROUP)
            .skip(1)
            .any(|chunk| chunk.starts_with(&[0, 0]))
    );
    let range = PakRange::new(Cursor::new(&bytes), 19, report.bytes_written).unwrap();
    let mut reader = PakReader::new(range).unwrap();
    let mut attached = reader.index_snapshot().attach(Cursor::new(pak)).unwrap();
    assert!(
        reader
            .index_snapshot()
            .attach(Cursor::new(vec![0; pak.len()]))
            .is_err()
    );
    for i in [2, 0, 1, 2, 0] {
        assert_eq!(reader.read_entry(i).unwrap(), archive.entries()[i].data());
        assert_eq!(attached.read_entry(i).unwrap(), archive.entries()[i].data());
    }
    let mut entry = reader.open_entry(1).unwrap();
    entry.read_exact(&mut [0; 13]).unwrap();
    entry.finish().unwrap();
    assert_eq!(reader.into_archive().unwrap().entries(), archive.entries());
    archive
        .set_format(XBOX, MetadataConversion::RejectLossy)
        .unwrap();
    assert_eq!(
        from_bytes(&to_bytes(&archive).unwrap()).unwrap().entries(),
        archive.entries()
    );
}

#[test]
fn rejects_bad_wrapper_index_frames_padding_and_excessive_expansion() {
    let flat = one(XBOX, "file", [9]);
    let raw = raw_group(&flat);
    for i in [0, 4, 12, 16, 17, 19, 20, 21, raw.len() - 1] {
        assert!(from_bytes(&raw[..i]).is_err());
    }
    for (i, byte) in [
        (4, 2),
        (13, 0),
        (14, 1),
        (15, 0x22),
        (15, 0x61),
        (19, 0),
        (20, 0xff),
        (22, 0x80),
    ] {
        let mut bad = raw.clone();
        bad[i] = byte;
        assert!(from_bytes(&bad).is_err(), "{i}");
    }
    let mut padded = raw.clone();
    padded.push(5);
    assert!(from_bytes(&padded).is_err());
    assert!(
        from_bytes_with_options(
            &padded,
            DecodeOptions {
                validation: ValidationMode::Permissive,
                ..Default::default()
            }
        )
        .is_ok()
    );
    let mut packed = one(XCTD, "a", vec![8; 2 * FRAME]);
    assert!(packed.len() < FRAME);
    let limited = DecodeOptions {
        limits: DecodeLimits {
            max_archive_bytes: FRAME as u64,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(from_bytes_with_options(&packed, limited).is_err());
    packed.pop();
    assert!(from_bytes(&packed).is_err());
}

#[test]
fn streaming_writer_checks_declared_source_lengths_and_preserves_progress() {
    let mut writer = PakWriter::new(options(XCTD));
    writer
        .push_entry(PakWriteEntry::new("short", 3, Cursor::new([0, 1])))
        .unwrap();
    assert!(writer.write_seekable(&mut Cursor::new(vec![])).is_err());
    let mut writer = PakWriter::new(options(XCTD));
    writer
        .push_entry(PakWriteEntry::new("a.ptx", 6, Cursor::new([5; 6])))
        .unwrap();
    let mut output = Cursor::new(vec![]);
    let stats = writer.write_seekable(&mut output).unwrap();
    assert_eq!(stats.input_bytes, 6);
    assert_eq!(
        from_bytes(output.get_ref()).unwrap().entries()[0].data(),
        &[5; 6]
    );
}
