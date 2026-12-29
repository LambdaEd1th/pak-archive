//! The PvZ Xbox 360 wrapper is outside the PAK. The first physical group
//! includes the big-endian directory. Each subsequent group starts a new
//! LZX stream, independently of PAK entry boundaries.

mod reader;
mod reuse;
pub(crate) use reuse::GroupEdits;
mod writer;

pub(crate) use reader::XctdReader;
pub(crate) use writer::XctdWriter;

pub(crate) const MAGIC: [u8; 4] = [0x0f, 0xf5, 0x12, 0xed];
const VERSION: [u8; 4] = [1, 0, 0, 0];
const HEADER: usize = 16;
const GROUP: usize = 128 * 1024;
const FRAME: usize = 32 * 1024;
// 32-bit group lengths, 128 KiB physical groups and a 128 KiB LZX window.
const CONFIG: u32 = (1 << 22) | (2 << 4) | 2;
const COUNT_MASK: u32 = 0xffff << 6;
