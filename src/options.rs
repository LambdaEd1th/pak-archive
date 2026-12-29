//! Wire-format profiles and codec options.

use crate::limits::DecodeLimits;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// Physical layout used by a flat PopCap PAK.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum FlatProfile {
    /// The complete stream is XOR-obfuscated with `0xF7`.
    #[default]
    PcXor,
    /// Canonical, unobfuscated PopCap/Twinning stream.
    Plain,
    /// Aligned stream. PvZ stores raw PTX payloads on 4 KiB boundaries.
    Xbox360,
    /// PvZ on PlayStation 3. Aligned payloads with a per-file compression marker.
    Ps3,
}

impl FlatProfile {
    pub(crate) fn alignment(self, compression: PakCompression, path: &[u8]) -> Option<u16> {
        match self {
            Self::Xbox360
                if compression == PakCompression::None
                    && path
                        .last_chunk::<4>()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case(b".ptx")) =>
            {
                Some(4096)
            }
            Self::Xbox360 | Self::Ps3 => Some(8),
            Self::PcXor | Self::Plain => None,
        }
    }

    pub(crate) fn entry_compression(
        self,
        default: PakCompression,
        per_file: Option<PakCompression>,
        size: u64,
    ) -> PakCompression {
        match self {
            // A zero logical size is the on-disk marker for uncompressed data.
            Self::Ps3 if size == 0 => PakCompression::None,
            Self::Ps3 => per_file.unwrap_or(default),
            _ => default,
        }
    }
}

/// Payload encoding used by flat PAK entries.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum PakCompression {
    #[default]
    None,
    Zlib,
}

/// Compression method used when creating a TV ZIP container.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum ZipCompression {
    Stored,
    #[default]
    Deflated,
}

/// Complete, valid PAK wire format.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", serde(tag = "container", rename_all = "snake_case"))]
pub enum PakFormat {
    Flat {
        profile: FlatProfile,
        compression: PakCompression,
    },
    /// Xbox 360 PvZ PAK wrapped in independently seekable XCTD/LZX groups.
    /// Entries in the inner directory are always stored raw.
    Xbox360Xctd,
    TvZip {
        compression: ZipCompression,
    },
}

impl PakFormat {
    pub const fn pc(compression: PakCompression) -> Self {
        Self::Flat {
            profile: FlatProfile::PcXor,
            compression,
        }
    }

    pub const fn plain(compression: PakCompression) -> Self {
        Self::Flat {
            profile: FlatProfile::Plain,
            compression,
        }
    }

    pub const fn xbox360(compression: PakCompression) -> Self {
        Self::Flat {
            profile: FlatProfile::Xbox360,
            compression,
        }
    }

    pub const fn xbox360_xctd() -> Self {
        Self::Xbox360Xctd
    }

    pub(crate) const fn flat_layout(self) -> Option<(FlatProfile, PakCompression)> {
        match self {
            Self::Flat {
                profile,
                compression,
            } => Some((profile, compression)),
            Self::Xbox360Xctd => Some((FlatProfile::Xbox360, PakCompression::None)),
            Self::TvZip { .. } => None,
        }
    }

    /// PS3 PvZ always stores both lengths. This default applies to entries
    /// without a per-file setting. Existing files keep their storage method.
    pub const fn ps3(default_compression: PakCompression) -> Self {
        Self::Flat {
            profile: FlatProfile::Ps3,
            compression: default_compression,
        }
    }
}

impl Default for PakFormat {
    fn default() -> Self {
        Self::pc(PakCompression::None)
    }
}

/// Path separator policy applied while encoding.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum PathSeparator {
    #[default]
    Preserve,
    ForwardSlash,
    Backslash,
}

/// Compression effort for zlib, ZIP-deflate and Xbox 360 XCTD writers.
/// XCTD uses literal-only LZX for Fast and optimal parsing otherwise.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum CompressionLevel {
    Fast,
    #[default]
    Default,
    Best,
}

impl CompressionLevel {
    pub(crate) const fn zlib_level(self) -> u32 {
        match self {
            Self::Fast => 1,
            Self::Default => 6,
            Self::Best => 9,
        }
    }
}

/// Encoding policy for a newly written archive.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeOptions {
    pub format: PakFormat,
    pub path_separator: PathSeparator,
    pub compression_level: CompressionLevel,
    /// Preserve per-entry ZIP compression and timestamps when available.
    pub preserve_zip_metadata: bool,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            format: PakFormat::default(),
            path_separator: PathSeparator::Preserve,
            compression_level: CompressionLevel::Default,
            preserve_zip_metadata: true,
        }
    }
}

/// Directory-field layout observed in a flat archive.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum PakDirectoryLayout {
    Uncompressed,
    CanonicalZlib,
    LegacyToolkitZlib,
    /// Stored size followed by the uncompressed size, or zero for raw data.
    Ps3PerEntry,
}

/// Opaque header fields retained when rewriting an Xbox 360 XCTD source.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct XctdMetadata {
    pub header_word: [u8; 4],
    pub config_high: u8,
}

/// Wire properties detected while decoding.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PakSourceInfo {
    pub format: PakFormat,
    pub path_separator: PathSeparator,
    pub directory_layout: Option<PakDirectoryLayout>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub xctd: Option<XctdMetadata>,
}

/// Optional caller knowledge used to avoid heuristic format detection.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum PakFormatHint {
    #[default]
    Auto,
    Exact(PakFormat),
}

/// Whether files emitted by the historical Toolkit writer are accepted.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum CompatibilityMode {
    CanonicalOnly,
    #[default]
    LegacyToolkit,
}

/// Structural strictness applied to padding and container metadata.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum ValidationMode {
    #[default]
    Strict,
    Permissive,
}

/// Full decoder configuration.
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeOptions {
    pub limits: DecodeLimits,
    pub format_hint: PakFormatHint,
    pub compatibility: CompatibilityMode,
    pub validation: ValidationMode,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self {
            limits: DecodeLimits::default(),
            format_hint: PakFormatHint::Auto,
            compatibility: CompatibilityMode::LegacyToolkit,
            validation: ValidationMode::Strict,
        }
    }
}
