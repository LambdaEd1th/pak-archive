# pak-archive

`pak-archive` is a pure Rust, byte-preserving reader and canonical writer for
PopCap `.pak` resource archives. It is independent from the Toolkit GUI and is
designed for both small conversions and indexed access to large archives.

## Installation

```toml
[dependencies]
pak-archive = { git = "https://github.com/LambdaEd1th/pak-archive" }
```

## Supported containers

- PC flat archives XOR-obfuscated byte-for-byte with `0xF7`;
- canonical unobfuscated PopCap/Twinning flat archives;
- Xbox 360 flat archives and standalone PvZ PAKs with an XCTD/LZX wrapper;
- PS3 Plants vs. Zombies archives with raw and zlib files in the same PAK;
- uncompressed and zlib-compressed flat payloads;
- Twinning's canonical `stored_size`, `original_size`, `time` directory order;
- read compatibility with the former Toolkit writer's reversed zlib sizes.

Paths are stored as [`PakPath`](src/path.rs) bytes, so
unusual archives remain round-trippable. `PakPath::to_safe_relative_path`
performs the validation required before extracting to the host filesystem.

## Owned convenience API

```rust
use pak_archive::{from_bytes, to_bytes};

let source = std::fs::read("main.pak")?;
let mut archive = from_bytes(&source)?;
if let Some(index) = archive.find_entry("properties\\example.rton") {
    archive.set_entry_data(index, b"replacement".to_vec())?;
}
std::fs::write("main-edited.pak", to_bytes(&archive)?)?;

# Ok::<(), Box<dyn std::error::Error>>(())
```

Select a format when creating an archive.

```rust
use pak_archive::{
    EncodeOptions, PakArchive, PakCompression, PakEntry, PakFormat,
    PathSeparator, to_bytes,
};

let archive = PakArchive::new(
    EncodeOptions {
        format: PakFormat::pc(PakCompression::Zlib),
        path_separator: PathSeparator::Backslash,
        ..EncodeOptions::default()
    },
    vec![PakEntry::new("properties/example.rton", b"example")],
)?;
let bytes = to_bytes(&archive)?;

# Ok::<(), pak_archive::PakError>(())
```

## Indexed and streaming access

`PakReader` requires `Read + Seek`. It checks the directory, alignment and
stream headers while indexing. Reading alignment in XCTD may decompress
several groups. For a complete archive, `from_bytes` and `from_seekable_reader`
read XCTD in a single pass.

```rust
use std::fs::File;
use std::io::{BufReader, Read};
use pak_archive::PakReader;

let mut pak = PakReader::new(BufReader::new(File::open("main.pak")?))?;
let index = pak.find_entry("images\\icon.ptx").expect("entry exists");
let info = pak.entry_info(index).unwrap();
println!("{}: {} bytes", info.path(), info.original_size());

let mut stream = pak.open_entry(index)?;
let mut data = Vec::new();
stream.read_to_end(&mut data)?;

# Ok::<(), Box<dyn std::error::Error>>(())
```

For a fully streaming input and output path, build a `PakWriter` from independent
readers. Declared source lengths are checked exactly, and progress observers can
cancel between chunks:

```rust
use std::fs::File;
use pak_archive::{EncodeOptions, PakWriteEntry, PakWriter};

let input = File::open("large.bin")?;
let length = input.metadata()?.len();
let mut pak = PakWriter::new(EncodeOptions::default());
pak.push_entry(PakWriteEntry::new("large.bin", length, input))?;
let mut output = File::create("output.pak")?;
let report = pak.write_seekable(&mut output)?;
println!("wrote {} bytes", report.bytes_written);

# Ok::<(), pak_archive::PakError>(())
```

Owned archives can use `to_seekable_writer`; it avoids a second complete output
copy and returns a write report:

```rust
use std::fs::File;
use pak_archive::{PakArchive, to_seekable_writer};

# fn write(archive: &PakArchive) -> Result<(), pak_archive::PakError> {
let mut output = File::create("output.pak")?;
let report = to_seekable_writer(archive, &mut output)?;
# assert_eq!(report.entries_written, archive.len());
# Ok(())
# }
```

## Detection and compatibility

PAK version 0 has no archive-wide compression flag. Automatic mode validates the
directory, predicted payload boundaries, zlib headers, and platform alignment.
Applications that already know the profile should provide an exact hint:

```rust
use pak_archive::{
    DecodeOptions, PakCompression, PakFormat, PakFormatHint, PakReader,
};

# let file = std::fs::File::open("main.pak")?;
let options = DecodeOptions {
    format_hint: PakFormatHint::Exact(PakFormat::pc(PakCompression::Zlib)),
    ..DecodeOptions::default()
};
let reader = PakReader::with_options(file, options)?;

# Ok::<(), pak_archive::PakError>(())
```

Use `CompatibilityMode::CanonicalOnly` to reject historical reversed-size
archives. Compatible decoding records the observed layout through
`PakArchive::source_info()`; every flat writer still emits canonical Twinning
order and reports that normalization in `WriteReport::warnings`.

## Xbox 360 Plants vs. Zombies

Open standalone PAKs with the regular reader. Xbox 360 PvZ uses either
`PakFormat::xbox360(PakCompression::None)` or `PakFormat::xbox360_xctd()`.
This crate does not mount LIVE packages. An empty unwrapped PAK has no
platform marker and auto-detects as plain. Use an exact hint if necessary.

The inner directory stores one size per entry. Writers align raw `.ptx`
payloads to 4 KiB and other files to 8 bytes. Readers also accept older
8-byte-aligned textures. Use `PathSeparator::Backslash` when creating a
game archive. The separate Xbox 360 zlib format is unchanged.

XCTD uses a 32-bit group length table, 128 KiB physical groups, and a
128 KiB LZX window. The reader caches one group and one decoded frame.
`DecodeLimits::max_archive_bytes` applies to both physical and expanded
lengths. The writer streams the inner PAK, rebuilds the table and preserves
the source's opaque header fields. Recompression can change the file size.
`CompressionLevel::Fast` uses literal-only LZX. Default and Best use the
optimal parser. Both modes can store incompressible groups raw.

```rust
use pak_archive::{PakCompression, PakFormat, from_bytes, to_bytes};

let mut pak = from_bytes(&std::fs::read("main.pak")?)?;
pak.set_format(PakFormat::xbox360(PakCompression::None));
let unpacked = to_bytes(&pak)?;
pak.set_format(PakFormat::xbox360_xctd());
let wrapped = to_bytes(&pak)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

## PS3 Plants vs. Zombies

PS3 uses a little-endian header and eight-byte payload alignment.
Each directory entry contains the stored size followed by the decoded size
or zero for a raw file. The reader counts raw files at their full length
when applying limits. Only the high bit ends the PS3 directory. The writer
normalizes the flags to `00` and the terminator to `80`.
Every indexed entry exposes its storage method through
`PakEntryInfo::flat_compression()`. For an edited archive, use
`PakArchive::entry_flat_compression(index)` to check the output method.

```rust
use pak_archive::{EncodeOptions, PakArchive, PakCompression, PakEntry, PakFormat, to_bytes};

let mut archive = PakArchive::new(
    EncodeOptions {
        format: PakFormat::ps3(PakCompression::Zlib),
        ..Default::default()
    },
    vec![
        PakEntry::new("data\\level.xml", b"<level/>"),
        PakEntry::new("sounds\\clip.bin", [1, 2, 3]).with_ps3_compression(PakCompression::None),
    ],
)?;
archive.replace_entry_data(1, [4, 5, 6])?;
let bytes = to_bytes(&archive)?;
# Ok::<(), pak_archive::PakError>(())
```

Renaming or replacing a decoded PS3 file keeps its storage method. Use
`set_entry_ps3_compression(index, Some(method))` to change it or pass `None`
to inherit the archive default. `PakWriteEntry` also supports
`with_ps3_compression`. Empty PS3 files always use raw storage.

Auto detection uses a raw default for all-raw PS3 archives and zlib for
mixed archives. Fully compressed PS3 files have the same layout as Xbox
360 zlib, so auto detection keeps the Xbox result. An encoded empty Xbox
stream is also indistinguishable from those same bytes stored raw on PS3.
For known PS3 input, use
`PakFormatHint::Exact(PakFormat::ps3(PakCompression::Zlib))` to select PS3
semantics even in these cases. The hint sets the default for new files
without changing the storage method of any existing file.

## Editing and ranges

`PakArchive` supports insertion, removal, renaming, payload replacement and
timestamp edits. Every entry represents a file. Directory names are part of
the file path. Use `set_format(format)` or `set_options(options)` to change
the output settings while keeping existing paths, timestamps and PS3 overrides.

Clones share immutable file bytes. Use `set_entry_data` to discard the old
payload or `replace_entry_data` to retrieve it. `remove_entries` checks all
positions before removing duplicates and retaining surviving files in order.
Use `validate_entry_for_write` before a batch edit and `validate_for_write`
before publishing a draft. The wire path limit is 255 bytes.

`PakReader::from_range` reads a PAK embedded inside a larger seekable source.
`PakReader::index_snapshot` produces a detached index that can be attached to
independent handles for parallel extraction without reparsing the directory.
`PakEntryReader::finish` drains and validates a partially consumed payload.

`to_path_atomic` writes through a sibling temporary file so failure or
cancellation does not replace the destination.

## Incremental saving

Use `to_bytes_reusing` or `to_path_atomic_reusing` when the original bytes
are available. The library compares decoded contents before copying zlib
streams or XCTD groups. It stages changed XCTD slots until all groups fit.
Changing output settings, an incompatible layout, a group larger than
16 MiB expanded, or insufficient slot space triggers a full rebuild.
The archive itself retains no copy of the encoded input.

```rust
use pak_archive::{from_bytes, to_path_atomic_reusing};

let original = std::fs::read("main.pak")?;
let mut archive = from_bytes(&original)?;
if let Some(index) = archive.find_entry("notes.txt") {
    archive.set_entry_data(index, b"new text")?;
}
let report = to_path_atomic_reusing(&archive, &original, "edited.pak")?;
println!("{:?}", report.reuse);
# Ok::<(), pak_archive::PakError>(())
```

`to_path_atomic_reusing_with_progress` also accepts a cancellation callback.
Use the regular writers when a fresh canonical encoding is required.

## Resource limits and features

All decoders enforce archive, directory, aggregate path, entry, and total
decompression limits.
`DecodeLimits::web()` provides a conservative browser profile.

Disable the default `serde` feature if you only need binary PAK I/O.

```toml
[dependencies]
pak-archive = {
    git = "https://github.com/LambdaEd1th/pak-archive",
    default-features = false,
}
```

The `fuzz/` package contains a `cargo-fuzz` decode/round-trip target. The test
suite also covers fixed canonical bytes, legacy fields, malformed bounds,
non-UTF-8 paths, strict alignment, lazy reads, and a byte-exact
real PvZ `main.pak` when the local corpus is available.

Run `cargo bench --bench indexing` for synthetic benchmarks. Set
`PAK_BENCH_FILE` to a local PAK to include file-backed reads and a single
in-memory edit. The benchmark never writes to the supplied file.

## License

AGPL-3.0-or-later. See [LICENSE](LICENSE).
