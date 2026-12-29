//! Resolve layout ambiguities before retaining an owned index.

use std::io::{Read, Seek};

use crate::wire::{PAK_MAGIC, PC_MAGIC, WireCursor};
use crate::{
    CompatibilityMode, DecodeOptions, FlatProfile, FormatAttempt, PakCompression,
    PakDirectoryLayout, PakError, PakFormat, PakFormatHint, Result,
};

use super::{Candidate, FlatIndex, directory, parse_candidate, payload};

pub(crate) fn index<R: Read + Seek>(
    reader: &mut R,
    archive_len: u64,
    raw_magic: u32,
    options: DecodeOptions,
) -> Result<FlatIndex> {
    let candidates = candidates(raw_magic, options)?;
    if let [candidate] = candidates.as_slice() {
        return parse_candidate(reader, archive_len, *candidate, options).map_err(|error| {
            PakError::NoMatchingFormat {
                attempts: vec![FormatAttempt {
                    candidate: candidate.source(),
                    reason: error.to_string(),
                }],
            }
        });
    }
    let mut successes: Vec<(Candidate, usize)> = Vec::new();
    let mut failures = Vec::new();
    for candidate in candidates {
        // A PS3 archive containing only zlib streams has the exact same wire
        // layout as canonical Xbox 360 zlib. Preserve the existing auto result
        // and avoid a second scan. An exact PS3 hint has only one candidate.
        if candidate.profile == FlatProfile::Ps3
            && successes.iter().any(|(c, _)| {
                c.profile == FlatProfile::Xbox360 && c.layout == PakDirectoryLayout::CanonicalZlib
            })
        {
            continue;
        }
        match probe_candidate(reader, archive_len, candidate, options) {
            Ok(entry_count) => successes.push((candidate, entry_count)),
            Err(error) => failures.push((candidate, error)),
        }
    }

    if successes.is_empty() {
        // Keep structured errors until detection has actually failed. A valid
        // archive usually rejects several candidates before finding a match.
        let attempts = failures
            .into_iter()
            .map(|(candidate, error)| FormatAttempt {
                candidate: candidate.source(),
                reason: error.to_string(),
            })
            .collect();
        return Err(PakError::NoMatchingFormat { attempts });
    }

    // Empty archives have no payload from which compression or alignment can
    // be inferred. Auto mode intentionally resolves them to the simplest form.
    if matches!(options.format_hint, PakFormatHint::Auto)
        && successes.len() > 1
        && successes.iter().all(|(_, entry_count)| *entry_count == 0)
    {
        successes.retain(|(candidate, _)| {
            matches!(
                candidate.format(),
                PakFormat::Flat {
                    compression: PakCompression::None,
                    ..
                }
            )
        });
        if successes.len() > 1 {
            successes.retain(|(candidate, _)| {
                matches!(
                    candidate.format(),
                    PakFormat::Flat {
                        profile: FlatProfile::Plain,
                        ..
                    }
                )
            });
        }
    }

    // When both size orders are indistinguishable (for example equal sizes),
    // canonical Twinning order is the stable choice.
    let canonical_formats = successes
        .iter()
        .filter(|(candidate, _)| candidate.layout == PakDirectoryLayout::CanonicalZlib)
        .map(|(candidate, _)| candidate.format())
        .collect::<Vec<_>>();
    successes.retain(|(candidate, _)| {
        candidate.layout != PakDirectoryLayout::LegacyToolkitZlib
            || !canonical_formats.contains(&candidate.format())
    });

    if successes.len() != 1 {
        return Err(PakError::AmbiguousFormat {
            candidates: successes
                .iter()
                .map(|(candidate, _)| candidate.source())
                .collect(),
        });
    }
    parse_candidate(reader, archive_len, successes.remove(0).0, options)
}

fn probe_candidate<R: Read + Seek>(
    reader: &mut R,
    archive_len: u64,
    candidate: Candidate,
    options: DecodeOptions,
) -> Result<usize> {
    let mut cursor = WireCursor::new(reader, archive_len, candidate.profile.xor_key());
    let sizes = directory::scan(&mut cursor, candidate, options.limits, |path, size, _| {
        Ok((size, candidate.profile.alignment(size.compression, path)))
    })?;
    for (size, alignment) in &sizes {
        let offset = cursor.skip_payload(
            *alignment,
            options.validation,
            size.stored as u64,
            size.compression,
        )?;
        if candidate.profile == FlatProfile::Xbox360
            && candidate.layout == PakDirectoryLayout::CanonicalZlib
            && size.logical == 0
            && options.format_hint == PakFormatHint::Auto
        {
            // A raw PS3 file can itself begin with a valid zlib header.
            // Only a genuinely empty stream can be an Xbox file of size zero.
            payload::check_empty_stream(&mut cursor, offset, size.stored as u64)?;
        }
    }
    cursor.check_end()?;
    Ok(sizes.len())
}

fn candidates(raw_magic: u32, options: DecodeOptions) -> Result<Vec<Candidate>> {
    let mut output = Vec::new();
    match options.format_hint {
        PakFormatHint::Exact(PakFormat::Xbox360Xctd) => {
            return Err(PakError::InvalidMagic {
                found: raw_magic.to_le_bytes(),
            });
        }
        PakFormatHint::Exact(PakFormat::Flat {
            profile,
            compression,
        }) => {
            let expected = profile.magic();
            if raw_magic != expected {
                return Err(PakError::InvalidMagic {
                    found: raw_magic.to_le_bytes(),
                });
            }
            append_layouts(&mut output, profile, compression, options.compatibility);
        }
        PakFormatHint::Auto => {
            let profiles: &[FlatProfile] = if raw_magic == PC_MAGIC {
                &[FlatProfile::PcXor]
            } else if raw_magic == PAK_MAGIC {
                &[FlatProfile::Plain, FlatProfile::Xbox360]
            } else {
                return Err(PakError::InvalidMagic {
                    found: raw_magic.to_le_bytes(),
                });
            };
            for profile in profiles {
                append_layouts(
                    &mut output,
                    *profile,
                    PakCompression::None,
                    options.compatibility,
                );
                append_layouts(
                    &mut output,
                    *profile,
                    PakCompression::Zlib,
                    options.compatibility,
                );
            }
            if raw_magic == PAK_MAGIC {
                append_layouts(
                    &mut output,
                    FlatProfile::Ps3,
                    PakCompression::Zlib,
                    options.compatibility,
                );
            }
        }
    }
    Ok(output)
}

fn append_layouts(
    output: &mut Vec<Candidate>,
    profile: FlatProfile,
    compression: PakCompression,
    compatibility: CompatibilityMode,
) {
    let layout = profile.directory_layout(compression);
    output.push(Candidate {
        profile,
        compression,
        layout,
    });
    if layout == PakDirectoryLayout::CanonicalZlib
        && compatibility == CompatibilityMode::LegacyToolkit
    {
        output.push(Candidate {
            profile,
            compression,
            layout: PakDirectoryLayout::LegacyToolkitZlib,
        });
    }
}
