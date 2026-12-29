use std::fs::File;
use std::hint::black_box;
use std::io::{BufReader, Cursor};
use std::time::Instant;

use pak_archive::{
    CompressionLevel, EncodeOptions, PakArchive, PakCompression, PakEntry, PakFormat, PakReader,
    from_seekable_reader, to_bytes, to_bytes_reusing,
};

const ENTRIES: usize = 10_000;

fn measure<T>(label: &str, count: u32, mut run: impl FnMut() -> T) {
    let start = Instant::now();
    for _ in 0..count {
        black_box(run());
    }
    println!(
        "{label}: {:?} average over {count} iterations",
        start.elapsed() / count
    );
}

fn main() {
    let entries = (0..ENTRIES)
        .map(|index| {
            PakEntry::new(
                format!("resources/{index:05}.bin"),
                (index as u64).to_le_bytes(),
            )
        })
        .collect();
    let mut archive = PakArchive::new(
        EncodeOptions {
            format: PakFormat::plain(PakCompression::None),
            ..EncodeOptions::default()
        },
        entries,
    )
    .unwrap();
    let bytes = to_bytes(&archive).unwrap();
    measure("index and first lookup (10k)", 20, || {
        let reader = PakReader::new(Cursor::new(black_box(bytes.as_slice()))).unwrap();
        reader.find_entry(b"resources/09999.bin")
    });
    let reader = PakReader::new(Cursor::new(&bytes)).unwrap();
    measure("detached index", 1000, || reader.index_snapshot());
    measure("archive clone (10k)", 20, || archive.clone());
    measure("clone and delete alternating entries", 20, || {
        let mut edited = archive.clone();
        edited
            .remove_entries((0..ENTRIES).step_by(2).collect::<Vec<_>>())
            .unwrap();
        edited
    });
    measure("flat save (10k)", 10, || to_bytes(&archive).unwrap());
    archive.set_options(EncodeOptions {
        format: PakFormat::Xbox360Xctd,
        compression_level: CompressionLevel::Fast,
        ..Default::default()
    });
    let packed = to_bytes(&archive).unwrap();
    measure("full XCTD open", 5, || {
        from_seekable_reader(Cursor::new(&packed)).unwrap()
    });
    let mut decoded = pak_archive::from_bytes(&packed).unwrap();
    decoded.set_entry_data(ENTRIES / 2, [42; 8]).unwrap();
    measure("XCTD save after one edit", 3, || {
        to_bytes_reusing(&decoded, &packed).unwrap()
    });

    if let Some(path) = std::env::var_os("PAK_BENCH_FILE") {
        let open = || BufReader::new(File::open(&path).unwrap());
        measure("file index", 5, || PakReader::new(open()).unwrap());
        measure("full file open", 5, || {
            from_seekable_reader(open()).unwrap()
        });
        let original = std::fs::read(&path).unwrap();
        let mut edited = pak_archive::from_bytes(&original).unwrap();
        if let Some(i) =
            (edited.len() / 2..edited.len()).find(|&i| !edited.entries()[i].data().is_empty())
        {
            let mut data = edited.entries()[i].data().to_vec();
            data[0] ^= 1;
            edited.set_entry_data(i, data).unwrap();
            measure("in-memory repack after one edit", 3, || {
                to_bytes_reusing(&edited, &original).unwrap()
            });
        }
    }
}
