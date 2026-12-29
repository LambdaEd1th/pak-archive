use std::io::{Cursor, Read};
use std::ops::ControlFlow;
use std::time::{SystemTime, UNIX_EPOCH};

use pak_archive::{
    DecodeLimits, DecodeOptions, EncodeOptions, PakArchive, PakCompression, PakEntry, PakFormat,
    PakReader, PakTimestamp, PakWriteEntry, PakWriter, WritePhase, from_bytes, to_bytes,
    to_path_atomic,
};

fn flat_archive() -> PakArchive {
    PakArchive::new(
        EncodeOptions {
            format: PakFormat::pc(PakCompression::Zlib),
            ..EncodeOptions::default()
        },
        vec![
            PakEntry::new("a.bin", b"alpha alpha alpha").with_popcap_time(7),
            PakEntry::new("nested/b.bin", b"beta"),
        ],
    )
    .unwrap()
}

#[test]
fn source_writer_streams_entries_and_reports_progress() {
    let data = vec![0xA5; 256 * 1024];
    let mut plan = PakWriter::new(EncodeOptions {
        format: PakFormat::plain(PakCompression::Zlib),
        ..EncodeOptions::default()
    });
    plan.push_entry(
        PakWriteEntry::new("large.bin", data.len() as u64, Cursor::new(&data)).with_popcap_time(19),
    )
    .unwrap();
    let mut progress_samples = 0;
    let mut output = Cursor::new(Vec::new());
    let report = plan
        .write_seekable_with_progress(&mut output, |progress| {
            if progress.phase == WritePhase::Entry {
                progress_samples += 1;
            }
            ControlFlow::Continue(())
        })
        .unwrap();

    assert!(progress_samples >= 2);
    assert_eq!(report.entries_written, 1);
    assert_eq!(report.input_bytes, data.len() as u64);
    assert_eq!(report.bytes_written, output.get_ref().len() as u64);
    let decoded = from_bytes(output.get_ref()).unwrap();
    assert_eq!(decoded.entries()[0].data(), data);
}

#[test]
fn source_writer_rejects_short_and_long_readers() {
    for (declared, source) in [(4, b"abc".as_slice()), (2, b"abc".as_slice())] {
        let mut plan = PakWriter::new(EncodeOptions::default());
        plan.push_entry(PakWriteEntry::new("x", declared, Cursor::new(source)))
            .unwrap();
        assert!(plan.write_seekable(&mut Cursor::new(Vec::new())).is_err());
    }
}

#[test]
fn progress_callback_can_cancel_before_output_is_mutated() {
    let mut plan = PakWriter::new(EncodeOptions::default());
    plan.push_entry(PakWriteEntry::new("x", 3, Cursor::new(b"abc")))
        .unwrap();
    let mut output = Cursor::new(Vec::new());
    let result = plan.write_seekable_with_progress(&mut output, |_| ControlFlow::Break(()));
    assert!(result.is_err());
    assert!(output.get_ref().is_empty());
}

#[test]
fn partial_entry_reads_can_be_explicitly_finished_and_verified() {
    let bytes = to_bytes(&flat_archive()).unwrap();
    let mut reader = PakReader::new(Cursor::new(bytes)).unwrap();
    let mut entry = reader.open_entry(0).unwrap();
    let mut prefix = [0_u8; 2];
    entry.read_exact(&mut prefix).unwrap();
    assert!(!entry.is_verified());
    entry.finish().unwrap();
}

#[test]
fn bounded_range_reader_supports_embedded_archives() {
    let bytes = to_bytes(&flat_archive()).unwrap();
    let mut container = b"PREFIX".to_vec();
    container.extend_from_slice(&bytes);
    container.extend_from_slice(b"SUFFIX");
    let mut reader = PakReader::from_range(Cursor::new(container), 6, bytes.len() as u64).unwrap();
    assert_eq!(reader.read_entry(1).unwrap(), b"beta");
}

#[test]
fn detached_index_can_be_attached_to_an_independent_handle() {
    let bytes = to_bytes(&flat_archive()).unwrap();
    let reader = PakReader::new(Cursor::new(bytes.clone())).unwrap();
    let index = reader.index_snapshot();
    assert_eq!(index.find_entry("nested/b.bin"), Some(1));
    let mut second = index.attach(Cursor::new(bytes)).unwrap();
    assert_eq!(second.read_entry(0).unwrap(), b"alpha alpha alpha");
}

#[test]
fn archive_edits_keep_indexes_and_metadata_invariants_consistent() {
    let mut archive = flat_archive();
    assert_eq!(archive.find_entry("a.bin"), Some(0));
    archive.rename_entry(0, "renamed.bin").unwrap();
    assert_eq!(archive.find_entry("a.bin"), None);
    assert_eq!(archive.find_entry("renamed.bin"), Some(0));
    assert!(archive.rename_entry(0, "").is_err());
    assert_eq!(archive.find_entry("renamed.bin"), Some(0));
    archive.set_format(PakFormat::plain(PakCompression::None));
    assert_eq!(archive.entries()[0].timestamp(), PakTimestamp::PopCap(7));
    archive
        .set_entry_timestamp(0, PakTimestamp::PopCap(99))
        .unwrap();
    let reopened = from_bytes(&to_bytes(&archive).unwrap()).unwrap();
    assert_eq!(
        reopened.entry("renamed.bin").unwrap().timestamp(),
        PakTimestamp::PopCap(99)
    );
    archive.validate().unwrap();
}

#[test]
fn directory_and_path_byte_limits_are_enforced_during_detection() {
    let bytes = to_bytes(&flat_archive()).unwrap();
    for limits in [
        DecodeLimits {
            max_directory_bytes: 1,
            ..DecodeLimits::default()
        },
        DecodeLimits {
            max_total_path_bytes: 2,
            ..DecodeLimits::default()
        },
    ] {
        let options = DecodeOptions {
            limits,
            ..DecodeOptions::default()
        };
        assert!(PakReader::with_options(Cursor::new(&bytes), options).is_err());
    }
}

#[test]
fn empty_and_large_pak_directories_reopen() {
    let options = EncodeOptions::default();
    let empty = PakArchive::empty(options);
    assert!(from_bytes(&to_bytes(&empty).unwrap()).unwrap().is_empty());

    let entries = (0..=u16::MAX)
        .map(|index| PakEntry::new(format!("f/{index}"), Vec::new()))
        .collect();
    let archive = PakArchive::new(options, entries).unwrap();
    let bytes = to_bytes(&archive).unwrap();
    let reader = PakReader::new(Cursor::new(bytes)).unwrap();
    assert_eq!(reader.entries().len(), u16::MAX as usize + 1);
    assert_eq!(reader.find_entry("f/65535"), Some(u16::MAX as usize));
}

#[test]
fn atomic_path_write_replaces_only_after_success() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "pak-archive-atomic-{}-{unique}.pak",
        std::process::id()
    ));
    let report = to_path_atomic(&flat_archive(), &path).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(report.bytes_written, bytes.len() as u64);
    assert_eq!(from_bytes(&bytes).unwrap().len(), 2);
    std::fs::remove_file(path).unwrap();
}

#[cfg(feature = "serde")]
#[test]
fn serde_rebuilds_the_archive_index_lazily_and_writer_revalidates_state() {
    let archive = flat_archive();
    let json = serde_json::to_string(&archive).unwrap();
    let decoded: PakArchive = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.find_entry("nested/b.bin"), Some(1));
    decoded.validate().unwrap();
}

#[test]
fn preflight_matches_the_writer_without_rejecting_intermediate_edits() {
    let mut archive = flat_archive();
    archive.rename_entry(0, "箱".repeat(85)).unwrap();
    archive.validate_for_write().unwrap();
    PakWriter::from_archive(&archive).validate().unwrap();
    archive.rename_entry(0, "箱".repeat(86)).unwrap();
    archive.validate().unwrap();
    let error = archive.validate_for_write().unwrap_err().to_string();
    assert_eq!(
        error,
        PakWriter::from_archive(&archive)
            .validate()
            .unwrap_err()
            .to_string()
    );
    let mut sink = Cursor::new(Vec::new());
    let err = pak_archive::to_seekable_writer(&archive, &mut sink).unwrap_err();
    assert_eq!(error, err.to_string());
    assert!(sink.into_inner().is_empty());
}

#[test]
fn duplicate_lookup_agrees_across_snapshots_readers_and_edited_archives() {
    let mut archive = flat_archive();
    let path = [0xfe, b'k'];
    archive.rename_entry(0, path.to_vec()).unwrap();
    archive
        .push_entry(PakEntry::new(path.to_vec(), [42]))
        .unwrap();
    let data = to_bytes(&archive).unwrap();
    let reader = PakReader::new(Cursor::new(&data)).unwrap();
    let snapshot = reader.index_snapshot();
    assert_eq!(
        snapshot
            .entries_by_path(&path)
            .map(|(i, _)| i)
            .collect::<Vec<_>>(),
        [0, 2]
    );
    assert_eq!(reader.find_entry(path), Some(0));
    assert_eq!(archive.find_entry(path), Some(0));
    archive.remove_entry(0).unwrap();
    assert_eq!(archive.find_entry(path), Some(1));
    assert_eq!(snapshot.find_entry(path), Some(0));
    assert_eq!(
        snapshot
            .attach(Cursor::new(&data))
            .unwrap()
            .read_entry(2)
            .unwrap(),
        [42]
    );
}

#[test]
fn atomic_cancellation_after_writing_payload_does_not_replace_the_destination() {
    let dir = std::env::temp_dir().join(format!(
        "pak-cancel-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("original.pak");
    std::fs::write(&path, b"old").unwrap();
    let result = pak_archive::to_path_atomic_with_progress(&flat_archive(), &path, |p| {
        if p.total_input_bytes > 0 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    assert!(matches!(result, Err(pak_archive::PakError::Cancelled)));
    assert_eq!(std::fs::read(&path).unwrap(), b"old");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn archive_clones_share_unchanged_payloads_and_detach_paths() {
    let original = flat_archive();
    let mut edited = original.clone();
    for (left, right) in original.entries().iter().zip(edited.entries()) {
        assert!(std::ptr::eq(left.data(), right.data()));
    }
    edited.rename_entry(0, "renamed").unwrap();
    assert_eq!(original.find_entry("a.bin"), Some(0));
    assert_eq!(edited.find_entry("a.bin"), None);
    assert_eq!(edited.find_entry("renamed"), Some(0));
    edited.set_entry_data(0, b"new").unwrap();
    assert_eq!(original.entries()[0].data(), b"alpha alpha alpha");
    assert_eq!(edited.entries()[0].data(), b"new");
    assert!(std::ptr::eq(
        original.entries()[1].data(),
        edited.entries()[1].data()
    ));
    assert_eq!(edited.replace_entry_data(1, b"changed").unwrap(), b"beta");
    assert_eq!(original.entries()[1].clone().into_data(), b"beta");
    assert!(edited.set_entry_data(99, b"missing").is_err());
}

#[test]
fn reader_snapshots_share_metadata_with_independent_positions() {
    let bytes = to_bytes(&flat_archive()).unwrap();
    let mut reader = PakReader::new(Cursor::new(&bytes)).unwrap();
    let snapshot = reader.index_snapshot();
    let mut other = snapshot.attach(Cursor::new(&bytes)).unwrap();
    assert!(std::ptr::eq(
        reader.entry_info(0).unwrap(),
        other.entry_info(0).unwrap()
    ));
    assert_eq!(other.find_entry("a.bin"), Some(0));
    assert_eq!(reader.read_entry(1).unwrap(), b"beta");
    assert_eq!(other.read_entry(0).unwrap(), b"alpha alpha alpha");
}

#[test]
fn batch_delete_validates_all_original_positions_then_keeps_directory_order() {
    let mut archive = PakArchive::new(
        EncodeOptions::default(),
        (0..10)
            .map(|i| PakEntry::new(if i % 2 == 0 { "even" } else { "odd" }, [i]))
            .collect(),
    )
    .unwrap();
    assert_eq!(archive.find_entry("even"), Some(0));
    let original = archive.clone();
    assert_eq!(archive.remove_entries([]).unwrap(), 0);
    assert!(archive.remove_entries([1, 2, usize::MAX, 8]).is_err());
    assert_eq!(archive, original);
    assert_eq!(archive.remove_entries([0, 4, 1, 4, 9, 2]).unwrap(), 5);
    assert_eq!(
        archive
            .entries()
            .iter()
            .map(|entry| entry.data()[0])
            .collect::<Vec<_>>(),
        [3, 5, 6, 7, 8]
    );
    assert_eq!(archive.find_entry("even"), Some(2));
    assert_eq!(original.find_entry("even"), Some(0));
    assert_eq!(archive.remove_entries([4, 3, 2, 1, 0]).unwrap(), 5);
    assert!(archive.is_empty());
    assert_eq!(archive.find_entry("even"), None);
}

#[test]
fn single_file_preflight_accepts_raw_paths_and_checks_field_widths() {
    use pak_archive::validate_entry_for_write;
    assert!(validate_entry_for_write(0, [0xff; 255], u32::MAX.into()).is_ok());
    assert!(validate_entry_for_write(0, [], 1).is_err());
    assert!(validate_entry_for_write(0, "箱".repeat(86), 1).is_err());
    assert!(validate_entry_for_write(0, b"ok", u64::from(u32::MAX) + 1).is_err());
}
