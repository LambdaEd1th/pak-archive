use pak_archive::{
    CompressionLevel, EncodeOptions, PakArchive,
    PakCompression::{None as Raw, Zlib},
    PakEntry, PakError, PakFormat, PathSeparator, Reuse, WritePhase, from_bytes, to_bytes,
    to_bytes_reusing, to_path_atomic_reusing, to_path_atomic_reusing_with_progress,
};
use std::ops::ControlFlow;

fn source(format: PakFormat, entries: Vec<PakEntry>) -> (Vec<u8>, PakArchive) {
    let archive = PakArchive::new(
        EncodeOptions {
            format,
            compression_level: CompressionLevel::Fast,
            ..Default::default()
        },
        entries,
    )
    .unwrap();
    let input = to_bytes(&archive).unwrap();
    let decoded = from_bytes(&input).unwrap();
    (input, decoded)
}

fn noise(size: usize) -> Vec<u8> {
    let mut seed = 31_u32;
    (0..size)
        .map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        })
        .collect()
}

#[test]
fn reuse_checks_bytes_and_stream_end_even_for_identical_names_lengths_and_times() {
    for format in [
        PakFormat::pc(Zlib),
        PakFormat::plain(Zlib),
        PakFormat::xbox360(Zlib),
        PakFormat::ps3(Zlib),
    ] {
        let mut entries = vec![
            PakEntry::new("same", vec![4; 100_000]).with_popcap_time(8),
            PakEntry::new("same", vec![7; 100_000]).with_popcap_time(8),
        ];
        if format == PakFormat::ps3(Zlib) {
            entries.push(PakEntry::new("raw", [1]).with_ps3_compression(Raw));
        }
        let (input, mut archive) = source(format, entries);
        assert!(archive.can_reuse_compression());
        let (output, report) = to_bytes_reusing(&archive, &input).unwrap();
        assert_eq!(report.reuse, Reuse::Zlib { copied_entries: 2 });
        assert_eq!(input, output);
        let mut data = archive.entries()[1].data().to_vec();
        data[99_999] ^= 1;
        archive.set_entry_data(1, data).unwrap();
        let (output, report) = to_bytes_reusing(&archive, &input).unwrap();
        assert_eq!(report.reuse, Reuse::Zlib { copied_entries: 1 });
        assert_eq!(report.write.bytes_written, output.len() as u64);
        assert_eq!(from_bytes(&output).unwrap(), archive);
    }
}

#[test]
fn changing_per_entry_storage_or_shifting_positions_never_reuses_stale_bytes() {
    let (input, mut archive) = source(
        PakFormat::ps3(Zlib),
        vec![
            PakEntry::new("remove", [1, 2]).with_ps3_compression(Raw),
            PakEntry::new("moved", [8; 4096]),
            PakEntry::new("storage", [1; 1024]),
            PakEntry::new("empty", []),
        ],
    );
    archive.remove_entry(0).unwrap();
    archive.set_entry_ps3_compression(1, Some(Raw)).unwrap();
    let (out, report) = to_bytes_reusing(&archive, &input).unwrap();
    assert_eq!(report.reuse, Reuse::Zlib { copied_entries: 1 });
    assert_eq!(from_bytes(&out).unwrap(), archive);
}

#[test]
fn corrupt_zlib_checksum_is_never_copied() {
    let (mut original, archive) =
        source(PakFormat::plain(Zlib), vec![PakEntry::new("a", [2; 16384])]);
    *original.last_mut().unwrap() ^= 0x80;
    let (output, report) = to_bytes_reusing(&archive, &original).unwrap();
    assert_eq!(report.reuse, Reuse::FullRebuild);
    assert_eq!(from_bytes(&output).unwrap(), archive);
}

#[test]
fn metadata_and_explicit_compression_changes_request_a_full_rebuild() {
    let (input, mut archive) = source(PakFormat::pc(Zlib), vec![PakEntry::new("a/b", [7; 2048])]);
    let options = archive.options();
    for changed in [
        EncodeOptions {
            compression_level: CompressionLevel::Fast,
            ..options
        },
        EncodeOptions {
            compression_level: CompressionLevel::Best,
            ..options
        },
        EncodeOptions {
            path_separator: PathSeparator::Backslash,
            ..options
        },
        EncodeOptions {
            format: PakFormat::plain(Zlib),
            ..options
        },
    ] {
        archive.set_options(changed);
        assert!(!archive.can_reuse_compression());
        let (output, report) = to_bytes_reusing(&archive, &input).unwrap();
        assert_eq!(report.reuse, Reuse::FullRebuild);
        assert_eq!(output, to_bytes(&archive).unwrap());
    }
    archive.set_options(options);
    for missing in [b"".as_slice(), &input[..10]] {
        let (output, report) = to_bytes_reusing(&archive, missing).unwrap();
        assert_eq!(report.reuse, Reuse::FullRebuild);
        assert_eq!(output, to_bytes(&archive).unwrap());
    }
}

#[test]
fn xctd_compares_across_entry_boundaries_and_preserves_every_unchanged_slot() {
    const GROUP: usize = 128 * 1024;
    let (input, archive) = source(
        PakFormat::Xbox360Xctd,
        vec![
            PakEntry::new("image.ptx", noise(GROUP * 3 + 16384)),
            PakEntry::new("tail", [4; 5]),
        ],
    );
    let n = input.len().div_ceil(GROUP);
    assert!(n >= 4);
    let (out, report) = to_bytes_reusing(&archive, &input).unwrap();
    assert_eq!(out, input);
    assert_eq!(
        report.reuse,
        Reuse::Xctd {
            copied_groups: n,
            rewritten_groups: 0
        }
    );
    for index in [0, GROUP + 256, GROUP * 3 + 16383] {
        let mut edited = archive.clone();
        let mut payload = edited.entries()[0].data().to_vec();
        payload[index] ^= 1;
        edited.set_entry_data(0, payload).unwrap();
        let (out, report) = to_bytes_reusing(&edited, &input).unwrap();
        assert_eq!(
            report.reuse,
            Reuse::Xctd {
                copied_groups: n - 1,
                rewritten_groups: 1
            }
        );
        assert_eq!(out.len(), input.len());
        assert_eq!(
            out.chunks(GROUP)
                .zip(input.chunks(GROUP))
                .filter(|(a, b)| a != b)
                .count(),
            1
        );
        assert_eq!(from_bytes(&out).unwrap(), edited);
    }
}

#[test]
fn compressed_xctd_groups_use_original_slots_only_when_they_fit() {
    let (input, mut archive) = source(
        PakFormat::Xbox360Xctd,
        vec![
            PakEntry::new("first", vec![1; 80_000]),
            PakEntry::new("last", [2; 73]),
        ],
    );
    archive.set_entry_data(1, [3; 73]).unwrap();
    let (out, report) = to_bytes_reusing(&archive, &input).unwrap();
    assert_eq!(
        report.reuse,
        Reuse::Xctd {
            copied_groups: 0,
            rewritten_groups: 1
        }
    );
    assert_eq!(from_bytes(&out).unwrap(), archive);

    let mut bad_header = input.clone();
    bad_header[8] ^= 1;
    let mut bad_group = input.clone();
    bad_group[20..22].copy_from_slice(&[0xff, 0xff]);
    for source in [bad_header, bad_group] {
        let (out, report) = to_bytes_reusing(&archive, &source).unwrap();
        assert_eq!(report.reuse, Reuse::FullRebuild);
        assert_eq!(from_bytes(&out).unwrap(), archive);
    }
    archive.set_entry_data(1, [3; 74]).unwrap();
    let (out, report) = to_bytes_reusing(&archive, &input).unwrap();
    assert_eq!(report.reuse, Reuse::FullRebuild);
    assert_eq!(from_bytes(&out).unwrap(), archive);
}

#[test]
fn atomic_repack_cancels_cleanly_and_can_retry_after_slot_overflow() {
    let (input, mut archive) = source(
        PakFormat::Xbox360Xctd,
        vec![
            PakEntry::new("first", [4; 20_000]),
            PakEntry::new("last", vec![0; 90_000]),
        ],
    );
    let path = std::env::temp_dir().join(format!("pak-repack-{}.pak", std::process::id()));
    std::fs::write(&path, b"existing").unwrap();
    let result = to_path_atomic_reusing_with_progress(&archive, &input, &path, |progress| {
        if progress.phase == WritePhase::Finishing {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    assert!(matches!(result, Err(PakError::Cancelled)));
    assert_eq!(std::fs::read(&path).unwrap(), b"existing");
    let report = to_path_atomic_reusing(&archive, &input, &path).unwrap();
    assert!(matches!(
        report.reuse,
        Reuse::Xctd {
            rewritten_groups: 0,
            ..
        }
    ));
    assert_eq!(std::fs::read(&path).unwrap(), input);
    archive.set_entry_data(1, noise(90_000)).unwrap();
    let mut last = 0;
    let report = to_path_atomic_reusing_with_progress(&archive, &input, &path, |progress| {
        assert!(progress.total_input_bytes >= last);
        last = progress.total_input_bytes;
        ControlFlow::Continue(())
    })
    .unwrap();
    assert_eq!(report.reuse, Reuse::FullRebuild);
    assert_eq!(last, 110_000);
    let saved = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(saved, to_bytes(&archive).unwrap());
    assert_eq!(from_bytes(&saved).unwrap(), archive);
}

#[test]
fn comparing_a_large_zlib_stream_can_be_cancelled_before_it_is_copied() {
    let (input, archive) = source(
        PakFormat::pc(Zlib),
        vec![PakEntry::new("big", vec![3; 300_000])],
    );
    let path = std::env::temp_dir().join(format!("pak-zlib-cancel-{}.pak", std::process::id()));
    std::fs::write(&path, b"unchanged").unwrap();
    let result = to_path_atomic_reusing_with_progress(&archive, &input, &path, |progress| {
        if progress.entry_bytes > 0 && progress.entry_bytes < progress.entry_total {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    assert!(matches!(result, Err(PakError::Cancelled)));
    assert_eq!(std::fs::read(&path).unwrap(), b"unchanged");
    std::fs::remove_file(path).unwrap();
}
