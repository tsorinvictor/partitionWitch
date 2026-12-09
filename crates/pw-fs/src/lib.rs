mod exfat;
mod ext;
mod fat;
mod format;
mod ntfs;
mod resize;

use std::io;

use pw_core::{BlockDevice, MIB};

pub use format::{
    FormatOptions, check_format, format_exfat, format_fat, set_partition_offset, set_serial, validate_label,
};
pub use resize::{Patch, ResizePlan, apply_patches, check_resize, plan_resize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsKind {
    Fat12,
    Fat16,
    Fat32,
    ExFat,
    Ntfs,
    ReFs,
    Ext2,
    Ext3,
    Ext4,
    LinuxSwap,
    BitLocker,
    Unknown,
}

impl FsKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Fat12 => "FAT12",
            Self::Fat16 => "FAT16",
            Self::Fat32 => "FAT32",
            Self::ExFat => "exFAT",
            Self::Ntfs => "NTFS",
            Self::ReFs => "ReFS",
            Self::Ext2 => "ext2",
            Self::Ext3 => "ext3",
            Self::Ext4 => "ext4",
            Self::LinuxSwap => "Linux swap",
            Self::BitLocker => "BitLocker",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsInfo {
    pub kind: FsKind,
    pub label: Option<String>,
    pub serial: Option<String>,
    pub cluster_size: Option<u32>,
    pub total_bytes: Option<u64>,
    pub used_bytes: Option<u64>,
}

impl FsInfo {
    fn kind_only(kind: FsKind) -> Self {
        Self { kind, label: None, serial: None, cluster_size: None, total_bytes: None, used_bytes: None }
    }
}

/// Identifies the file system on `dev` (one partition) and reads its label, serial and space usage.
pub fn probe(dev: &dyn BlockDevice) -> io::Result<FsInfo> {
    let mut info = detect(dev)?;
    info.label = info.label.filter(|l| !l.is_empty());
    Ok(info)
}

fn detect(dev: &dyn BlockDevice) -> io::Result<FsInfo> {
    let head_len = dev.size().min(4096) as usize;
    if head_len < 512 {
        return Ok(FsInfo::kind_only(FsKind::Unknown));
    }
    let head = dev.read_vec(0, head_len)?;
    match &head[3..11] {
        b"-FVE-FS-" => return Ok(FsInfo::kind_only(FsKind::BitLocker)),
        b"NTFS    " => return Ok(ntfs::probe(dev, &head)),
        b"EXFAT   " => return Ok(exfat::probe(dev, &head)),
        _ => {}
    }
    if &head[3..7] == b"ReFS" {
        return Ok(FsInfo::kind_only(FsKind::ReFs));
    }
    if let Some(info) = fat::probe(dev, &head) {
        return Ok(info);
    }
    if head_len >= 2048
        && let Some(info) = ext::probe(&head[1024..2048])
    {
        return Ok(info);
    }
    if head_len == 4096 && &head[4086..] == b"SWAPSPACE2" {
        return Ok(FsInfo::kind_only(FsKind::LinuxSwap));
    }
    Ok(FsInfo::kind_only(FsKind::Unknown))
}

fn serial_32(serial: u32) -> String {
    format!("{:04X}-{:04X}", serial >> 16, serial & 0xFFFF)
}

/// Counts set bits in the first `bits` bits of a bitmap stored in `(offset, len)` byte extents; `None` offsets are sparse zeros.
fn count_set_bits(dev: &dyn BlockDevice, extents: &[(Option<u64>, u64)], bits: u64) -> io::Result<u64> {
    let mut remaining = bits.div_ceil(8);
    let mut set = 0;
    let mut last_byte = 0u8;
    for &(offset, len) in extents {
        let mut done = 0;
        while done < len && remaining > 0 {
            let n = (len - done).min(4 * MIB).min(remaining);
            let buf = match offset {
                Some(o) => dev.read_vec(o + done, n as usize)?,
                None => vec![0; n as usize],
            };
            set += buf.iter().map(|b| b.count_ones() as u64).sum::<u64>();
            last_byte = *buf.last().unwrap();
            done += n;
            remaining -= n;
        }
    }
    if remaining > 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "bitmap is shorter than the volume"));
    }
    if !bits.is_multiple_of(8) {
        set -= (last_byte >> (bits % 8)).count_ones() as u64;
    }
    Ok(set)
}

#[cfg(test)]
mod tests;
