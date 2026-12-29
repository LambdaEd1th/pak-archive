use std::io::Cursor;

use pak_archive::{
    CompatibilityMode, DecodeLimits, DecodeOptions, EncodeOptions, MetadataConversion, PakArchive,
    PakCompression::{None as Raw, Zlib},
    PakDirectoryLayout, PakEntry, PakFormat, PakFormatHint, PakReader, PakTimestamp, PakWriteEntry,
    PakWriter, ValidationMode, from_bytes, from_bytes_with_options, to_bytes,
};

// Hand-built directory. The first file starts with a zlib header but is raw.
// The second expands to just "q". Its prefix ends on an eight-byte boundary.
#[rustfmt::skip]
const MIXED: &[u8] = &[
    0xc0, 0x4a, 0xc0, 0xba, 0, 0, 0, 0,
    0, 1, b'a', 6, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0,
    0, 1, b'b', 9, 0, 0, 0, 1, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0,
    0x80,
    7, 0, 0, 0, 0, 0, 0, 0, 0, 0x78, 0x9c, b'R', b'a', b'w', 1,
    8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x78, 0x9c, 0x2b, 4, 0, 0, 0x72, 0, 0x72,
];

fn options(format: PakFormat) -> EncodeOptions {
    EncodeOptions {
        format,
        ..Default::default()
    }
}

fn exact(format: PakFormat) -> DecodeOptions {
    DecodeOptions {
        format_hint: PakFormatHint::Exact(format),
        compatibility: CompatibilityMode::CanonicalOnly,
        ..Default::default()
    }
}

#[test]
fn index_and_owned_reads_use_the_second_length_not_the_header_or_size_order() {
    let mut reader = PakReader::new(Cursor::new(MIXED)).unwrap();
    assert_eq!(reader.source_info().format, PakFormat::ps3(Zlib));
    assert_eq!(
        reader.source_info().directory_layout,
        Some(PakDirectoryLayout::Ps3PerEntry)
    );
    let a = reader.entry_info(0).unwrap();
    assert_eq!(
        (a.stored_size(), a.original_size(), a.flat_compression()),
        (6, 6, Some(Raw))
    );
    let b = reader.entry_info(1).unwrap();
    assert_eq!(
        (b.stored_size(), b.original_size(), b.flat_compression()),
        (9, 1, Some(Zlib))
    );
    assert_eq!(reader.read_entry(1).unwrap(), b"q");
    let mut detached = reader.index_snapshot().attach(Cursor::new(MIXED)).unwrap();
    assert_eq!(detached.read_entry(0).unwrap(), &MIXED[56..62]);
    let archive = reader.into_archive().unwrap();
    assert_eq!(archive.entries()[0].timestamp(), PakTimestamp::PopCap(7));
    assert_eq!(archive.entries()[0].ps3_compression(), Some(Raw));
    assert_eq!(archive.entries()[1].ps3_compression(), Some(Zlib));
    let output = to_bytes(&archive).unwrap();
    assert_eq!(&output[..72], &MIXED[..72]);
    assert_eq!(from_bytes(&output).unwrap(), archive);
}

#[test]
fn ps3_uses_only_the_high_bit_to_end_the_directory() {
    let mut bytes = MIXED.to_vec();
    bytes[8] = 0x07;
    bytes[46] = 0xff;
    let archive = from_bytes(&bytes).unwrap();
    assert_eq!(archive.len(), 2);
    assert_eq!(archive.entries()[1].data(), b"q");
    assert!(from_bytes_with_options(&bytes, exact(PakFormat::xbox360(Zlib))).is_err());
}

#[test]
fn edits_preserve_overrides_and_normalize_empty_files_to_raw() {
    let mut pak = from_bytes(MIXED).unwrap();
    pak.rename_entry(0, "renamed").unwrap();
    pak.replace_entry_data(0, b"replacement").unwrap();
    pak.replace_entry_data(1, b"compressed").unwrap();
    pak.insert_entry(0, PakEntry::new("new", b"z")).unwrap();
    pak.push_entry(PakEntry::new("empty", [])).unwrap();
    pak.set_format(PakFormat::ps3(Raw), MetadataConversion::RejectLossy)
        .unwrap();
    assert_eq!(pak.entry_flat_compression(0), Some(Raw));
    assert_eq!(pak.entry_flat_compression(2), Some(Zlib));
    pak.set_entry_ps3_compression(0, Some(Zlib)).unwrap();
    let mut decoded = from_bytes(&to_bytes(&pak).unwrap()).unwrap();
    for (i, expected) in [Zlib, Raw, Zlib, Raw].into_iter().enumerate() {
        assert_eq!(decoded.entry_flat_compression(i), Some(expected));
        assert_eq!(decoded.entries()[i].data(), pak.entries()[i].data());
    }
    assert_eq!(
        decoded.entry("renamed").unwrap().timestamp(),
        PakTimestamp::PopCap(7)
    );
    decoded.replace_entry_data(2, []).unwrap();
    assert_eq!(decoded.entry_flat_compression(2), Some(Raw));
    decoded.remove_entry(0).unwrap();
    let raw = from_bytes(&to_bytes(&decoded).unwrap()).unwrap();
    assert_eq!(raw.options().format, PakFormat::ps3(Raw));
    assert!(
        raw.entries()
            .iter()
            .all(|e| e.ps3_compression() == Some(Raw))
    );
}

#[test]
fn streaming_writer_emits_the_extended_directory_even_for_raw_and_empty_files() {
    let mut writer = PakWriter::new(options(PakFormat::ps3(Zlib)));
    writer
        .push_entry(
            PakWriteEntry::new("a", 6, &MIXED[56..62])
                .with_popcap_time(7)
                .with_ps3_compression(Raw),
        )
        .unwrap();
    writer
        .push_entry(PakWriteEntry::new("b", 1, &b"q"[..]).with_popcap_time(8))
        .unwrap();
    let mut dst = Cursor::new(b"prefix".to_vec());
    dst.set_position(6);
    let report = writer.write_seekable(&mut dst).unwrap();
    assert_eq!(report.input_bytes, 7);
    assert_eq!(&dst.get_ref()[6..6 + 72], &MIXED[..72]);
    let mut pak = PakReader::from_range(dst, 6, report.bytes_written).unwrap();
    assert_eq!(pak.read_entry(1).unwrap(), b"q");

    let empty =
        PakArchive::new(options(PakFormat::ps3(Zlib)), vec![PakEntry::new("e", [])]).unwrap();
    let bytes = to_bytes(&empty).unwrap();
    assert_eq!(&bytes[11..19], &[0; 8]);
    assert_eq!(bytes.len(), 32);
    assert_eq!(
        from_bytes(&bytes).unwrap().entry_flat_compression(0),
        Some(Raw)
    );
}

#[test]
fn exact_hint_selects_ps3_for_wire_identical_xbox_zlib_archives() {
    let archive = PakArchive::new(
        options(PakFormat::ps3(Zlib)),
        vec![PakEntry::new("x", b"hello")],
    )
    .unwrap();
    let bytes = to_bytes(&archive).unwrap();
    let auto = from_bytes(&bytes).unwrap();
    assert_eq!(auto.options().format, PakFormat::xbox360(Zlib));
    let ps3 = from_bytes_with_options(&bytes, exact(PakFormat::ps3(Raw))).unwrap();
    assert_eq!(ps3.options().format, PakFormat::ps3(Raw));
    assert_eq!(ps3.entries()[0].ps3_compression(), Some(Zlib));
    assert_eq!(to_bytes(&ps3).unwrap(), bytes);
    let xbox = PakArchive::new(
        options(PakFormat::xbox360(Zlib)),
        vec![PakEntry::new("x", [])],
    )
    .unwrap();
    let bytes = to_bytes(&xbox).unwrap();
    assert_eq!(
        from_bytes(&bytes).unwrap().options().format,
        PakFormat::xbox360(Zlib)
    );
    assert_eq!(
        from_bytes_with_options(&bytes, exact(PakFormat::ps3(Raw)))
            .unwrap()
            .entries()[0]
            .data(),
        &bytes[32..]
    );
}

#[test]
fn nonempty_zlib_streams_and_short_headers_can_be_stored_verbatim() {
    for data in [&MIXED[72..], &MIXED[72..74], &MIXED[72..79]] {
        let pak =
            PakArchive::new(options(PakFormat::ps3(Raw)), vec![PakEntry::new("x", data)]).unwrap();
        let decoded = from_bytes(&to_bytes(&pak).unwrap()).unwrap();
        assert_eq!(decoded.options().format, PakFormat::ps3(Raw));
        assert_eq!(decoded.entries()[0].data(), data);
    }
}

#[test]
fn raw_sizes_count_towards_both_limits_and_bad_payloads_are_rejected() {
    for limits in [
        DecodeLimits {
            max_entry_uncompressed_bytes: 5,
            ..Default::default()
        },
        DecodeLimits {
            max_total_uncompressed_bytes: 6,
            ..Default::default()
        },
    ] {
        let options = DecodeOptions {
            limits,
            ..Default::default()
        };
        assert!(PakReader::with_options(Cursor::new(MIXED), options).is_err());
    }
    for len in 0..MIXED.len() {
        assert!(from_bytes(&MIXED[..len]).is_err(), "accepted {len} bytes");
    }
    let mut missing_checksum = MIXED[..MIXED.len() - 1].to_vec();
    missing_checksum[30] -= 1;
    assert!(from_bytes(&missing_checksum).is_err());
    for (index, value) in [(30, 10), (34, 2), (47, 0), (62, 9), (72, 0), (80, 0)] {
        let mut bytes = MIXED.to_vec();
        bytes[index] = value;
        assert!(from_bytes(&bytes).is_err(), "accepted mutation at {index}");
    }
    let mut bytes = MIXED.to_vec();
    bytes[49] = 1;
    assert!(from_bytes(&bytes).is_err());
    assert!(
        from_bytes_with_options(
            &bytes,
            DecodeOptions {
                validation: ValidationMode::Permissive,
                ..Default::default()
            }
        )
        .is_ok()
    );
}

#[test]
fn converting_away_uses_uniform_flat_compression_without_losing_ps3_settings() {
    let mut pak = from_bytes(MIXED).unwrap();
    for format in [
        PakFormat::xbox360(Raw),
        PakFormat::pc(Zlib),
        PakFormat::plain(Raw),
    ] {
        pak.set_format(format, MetadataConversion::RejectLossy)
            .unwrap();
        assert!(pak.set_entry_ps3_compression(1, Some(Raw)).is_err());
        let other = from_bytes(&to_bytes(&pak).unwrap()).unwrap();
        assert_eq!(other.options().format, format);
        assert_eq!(other.entries()[0].data(), &MIXED[56..62]);
        assert_eq!(other.entries()[1].data(), b"q");
    }
    pak.set_format(PakFormat::ps3(Zlib), MetadataConversion::RejectLossy)
        .unwrap();
    assert_eq!(pak.entry_flat_compression(0), Some(Raw));
    assert_eq!(pak.entry_flat_compression(1), Some(Zlib));
}

#[cfg(feature = "serde")]
#[test]
fn serde_retains_ps3_entry_settings() {
    let archive = from_bytes(MIXED).unwrap();
    let json = serde_json::to_vec(&archive).unwrap();
    let received: PakArchive = serde_json::from_slice(&json).unwrap();
    assert_eq!(received, archive);
    assert_eq!(to_bytes(&received).unwrap(), to_bytes(&archive).unwrap());
}
