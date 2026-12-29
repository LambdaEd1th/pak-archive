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
