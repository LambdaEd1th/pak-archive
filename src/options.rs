//! Caller-selected decode and encode policies.

use crate::{DecodeLimits, PakFormat, PathSeparator};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// Compression effort for zlib and Xbox 360 XCTD writers.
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncodeOptions {
    pub format: PakFormat,
    pub path_separator: PathSeparator,
    pub compression_level: CompressionLevel,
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
