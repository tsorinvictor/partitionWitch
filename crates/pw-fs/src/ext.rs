use pw_core::{u16_at, u32_at};
use uuid::Uuid;

use crate::{FsInfo, FsKind};

const MAGIC: u16 = 0xEF53;
const COMPAT_HAS_JOURNAL: u32 = 0x4;
const INCOMPAT_EXTENTS: u32 = 0x40;
const INCOMPAT_64BIT: u32 = 0x80;
const INCOMPAT_FLEX_BG: u32 = 0x200;
const RO_COMPAT_EXT4_ONLY: u32 = 0x8 | 0x10 | 0x20 | 0x40 | 0x400;

/// `sb` is the 1024-byte superblock found 1024 bytes into the partition.
pub(crate) fn probe(sb: &[u8]) -> Option<FsInfo> {
    let log_block = u32_at(sb, 0x18);
    if u16_at(sb, 0x38) != MAGIC || log_block > 6 {
        return None;
    }
    let block = 1024u64 << log_block;
    let compat = u32_at(sb, 0x5C);
    let incompat = u32_at(sb, 0x60);
    let ro_compat = u32_at(sb, 0x64);

    let wide = incompat & INCOMPAT_64BIT != 0;
    let hi = |at: usize| if wide { (u32_at(sb, at) as u64) << 32 } else { 0 };
    let blocks = u32_at(sb, 0x04) as u64 | hi(0x150);
    let free = u32_at(sb, 0x0C) as u64 | hi(0x158);

    let kind = if incompat & (INCOMPAT_EXTENTS | INCOMPAT_64BIT | INCOMPAT_FLEX_BG) != 0
        || ro_compat & RO_COMPAT_EXT4_ONLY != 0
    {
        FsKind::Ext4
    } else if compat & COMPAT_HAS_JOURNAL != 0 {
        FsKind::Ext3
    } else {
        FsKind::Ext2
    };

    let name = &sb[0x78..0x88];
    let name_len = name.iter().position(|&b| b == 0).unwrap_or(name.len());

    Some(FsInfo {
        kind,
        label: Some(String::from_utf8_lossy(&name[..name_len]).into_owned()),
        serial: Some(Uuid::from_bytes(sb[0x68..0x78].try_into().unwrap()).to_string()),
        cluster_size: Some(block as u32),
        total_bytes: Some(blocks * block),
        used_bytes: Some(blocks.saturating_sub(free) * block),
    })
}
