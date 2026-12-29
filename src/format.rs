//! Container identities and the rules shared by directory readers and writers.

use crate::PathSeparator;
use crate::wire::{PAK_MAGIC, PC_MAGIC, PC_XOR_KEY};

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
    pub(crate) const fn xor_key(self) -> Option<u8> {
        match self {
            Self::PcXor => Some(PC_XOR_KEY),
            Self::Plain | Self::Xbox360 | Self::Ps3 => None,
        }
    }

    pub(crate) const fn magic(self) -> u32 {
        match self {
            Self::PcXor => PC_MAGIC,
            Self::Plain | Self::Xbox360 | Self::Ps3 => PAK_MAGIC,
        }
    }

    /// Console directories use the high bit as their only end marker.
    pub(crate) const fn has_flag_markers(self) -> bool {
        matches!(self, Self::Xbox360 | Self::Ps3)
    }

    pub(crate) const fn directory_layout(self, method: PakCompression) -> PakDirectoryLayout {
        match (self, method) {
            (Self::Ps3, _) => PakDirectoryLayout::Ps3PerEntry,
            (_, PakCompression::None) => PakDirectoryLayout::Uncompressed,
            (_, PakCompression::Zlib) => PakDirectoryLayout::CanonicalZlib,
        }
    }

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
}

impl PakFormat {
    /// Default storage for added files when the format supports per-entry overrides.
    pub const fn ps3_default(self) -> Option<PakCompression> {
        match self {
            Self::Flat {
                profile: FlatProfile::Ps3,
                compression,
            } => Some(compression),
            _ => None,
        }
    }

    /// Console games compare paths without distinguishing ASCII case or separator.
    /// Archive lookup itself always compares the original path bytes.
    pub const fn uses_console_paths(self) -> bool {
        matches!(
            self.flat_layout().0,
            FlatProfile::Ps3 | FlatProfile::Xbox360
        )
    }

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

    pub(crate) const fn flat_layout(self) -> (FlatProfile, PakCompression) {
        match self {
            Self::Flat {
                profile,
                compression,
            } => (profile, compression),
            Self::Xbox360Xctd => (FlatProfile::Xbox360, PakCompression::None),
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
    pub directory_layout: PakDirectoryLayout,
    #[cfg_attr(feature = "serde", serde(default))]
    pub xctd: Option<XctdMetadata>,
}
