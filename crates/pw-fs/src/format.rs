use std::io;

use pw_core::{BlockDevice, GIB, MIB, u16_at};

use crate::{FsKind, probe};

const FAT_FORBIDDEN: &[char] = &['"', '*', '+', ',', '.', '/', ':', ';', '<', '=', '>', '?', '[', '\\', ']', '|'];
const NAME_FORBIDDEN: &[char] = &['"', '*', '/', ':', '<', '>', '?', '\\', '|'];
/// `int 18h` (tell the BIOS this is not bootable), then spin. Placed where the boot jump lands.
const NOT_BOOTABLE: [u8; 4] = [0xCD, 0x18, 0xEB, 0xFE];
const FAT16_ROOT_ENTRIES: u64 = 512;
const FAT32_RESERVED: u64 = 32;
const FAT32_BACKUP_BOOT: u64 = 6;
const MAX_FAT_CLUSTER: u64 = 64 * 1024;
pub(crate) const EXFAT_BOOT_REGION: u64 = 12;

#[derive(Clone, Debug, Default)]
pub struct FormatOptions {
    pub label: String,
    /// `None` picks a size suited to the volume.
    pub cluster_size: Option<u32>,
    pub serial: u32,
    /// The partition's first sector on the disk, recorded in the boot sector.
    pub partition_offset_sectors: u64,
}

fn invalid_input(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

pub(crate) fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

pub(crate) fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

pub(crate) fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// Checks a label for `kind` and returns it as it will be stored (FAT labels are upper-cased).
pub fn validate_label(kind: FsKind, label: &str) -> Result<String, String> {
    let label = label.trim_end();
    match kind {
        FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 => {
            let upper = label.to_ascii_uppercase();
            if upper.len() > 11 {
                return Err("FAT labels have at most 11 characters.".into());
            }
            if !upper.chars().all(|c| c == ' ' || c.is_ascii_graphic()) || upper.contains(FAT_FORBIDDEN) {
                return Err("FAT labels may only use letters, digits, spaces and simple punctuation.".into());
            }
            Ok(upper)
        }
        FsKind::ExFat | FsKind::Ntfs => {
            let max = if kind == FsKind::ExFat { 11 } else { 32 };
            if label.encode_utf16().count() > max {
                return Err(format!("{} labels have at most {max} characters.", kind.name()));
            }
            if label.chars().any(char::is_control) || label.contains(NAME_FORBIDDEN) {
                return Err("Labels cannot contain \" * / : < > ? \\ |".into());
            }
            Ok(label.to_string())
        }
        _ => Err(format!("{} volumes cannot be labelled here.", kind.name())),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FatPlan {
    kind: FsKind,
    sectors_per_cluster: u64,
    reserved: u64,
    fat_sectors: u64,
    root_sectors: u64,
    clusters: u64,
}

/// Sizes the FATs for `bits`-wide entries and pads the reserved area so the data region starts on a cluster
/// boundary. Both depend on the cluster count, so this repeats until nothing changes.
fn fat_layout(total: u64, bps: u64, spc: u64, bits: u64) -> Option<FatPlan> {
    let root_sectors = if bits == 32 { 0 } else { (FAT16_ROOT_ENTRIES * 32).div_ceil(bps) };
    let mut reserved = if bits == 32 { FAT32_RESERVED } else { 1 };
    let mut fat_sectors = 1;
    loop {
        let meta = reserved + 2 * fat_sectors + root_sectors;
        if meta >= total {
            return None;
        }
        let clusters = (total - meta) / spc;
        let needed = ((clusters + 2) * bits).div_ceil(8).div_ceil(bps);
        if needed > fat_sectors {
            fat_sectors = needed;
            continue;
        }
        let pad = (spc - meta % spc) % spc;
        if pad != 0 {
            reserved += pad;
            continue;
        }
        let kind = match bits {
            12 => FsKind::Fat12,
            16 => FsKind::Fat16,
            _ => FsKind::Fat32,
        };
        return Some(FatPlan { kind, sectors_per_cluster: spc, reserved, fat_sectors, root_sectors, clusters });
    }
}

fn default_fat_cluster(size: u64, fat32: bool) -> u64 {
    if !fat32 {
        return (size / 65_000).next_power_of_two().clamp(512, MAX_FAT_CLUSTER);
    }
    match size {
        s if s <= 64 * MIB => 512,
        s if s <= 128 * MIB => 1024,
        s if s <= 256 * MIB => 2048,
        s if s <= 8 * GIB => 4096,
        s if s <= 16 * GIB => 8192,
        s if s <= 32 * GIB => 16384,
        _ => 32768,
    }
}

/// Cluster sizes to try: the requested one only, or the default first and then its neighbours.
fn cluster_candidates(bps: u64, preferred: u64, requested: Option<u32>) -> Vec<u64> {
    if let Some(c) = requested {
        return vec![c as u64];
    }
    let all: Vec<u64> = (9..=16).map(|s| 1u64 << s).filter(|&c| c >= bps).collect();
    let mut ordered: Vec<u64> = all.iter().copied().filter(|&c| c <= preferred).rev().collect();
    ordered.extend(all.iter().copied().filter(|&c| c > preferred));
    ordered
}

fn plan_fat(size: u64, bps: u64, fat32: bool, cluster: Option<u32>) -> Result<FatPlan, String> {
    let total = size / bps;
    if total > u32::MAX as u64 {
        return Err("FAT cannot use a partition this large.".into());
    }
    if let Some(c) = cluster {
        let c = c as u64;
        if !c.is_power_of_two() || c < bps || c > MAX_FAT_CLUSTER {
            return Err(format!("FAT clusters must be a power of two from {bps} bytes to 64 KB."));
        }
    }
    let fits = |bytes: u64| -> Option<FatPlan> {
        let spc = bytes / bps;
        if fat32 {
            return fat_layout(total, bps, spc, 32).filter(|p| (65_525..=0x0FFF_FFF5).contains(&p.clusters));
        }
        let fat16 = fat_layout(total, bps, spc, 16)?;
        match fat16.clusters {
            65_525.. => None,
            4085.. => Some(fat16),
            _ => fat_layout(total, bps, spc, 12).filter(|p| p.clusters < 4085),
        }
    };
    cluster_candidates(bps, default_fat_cluster(size, fat32), cluster).into_iter().find_map(fits).ok_or_else(|| match (
        fat32,
        cluster.is_some(),
    ) {
        (_, true) => "That cluster size does not fit this partition size.".into(),
        (true, false) => "The partition is too small for FAT32. Use FAT instead.".into(),
        (false, false) => "The partition is too large for FAT. Use FAT32 or exFAT instead.".into(),
    })
}

fn label_entry(label: &str) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[..11].fill(b' ');
    e[..label.len()].copy_from_slice(label.as_bytes());
    e[11] = 0x08;
    e
}

/// Writes an empty FAT12/16 (`fat32 == false`) or FAT32 file system over the whole of `dev`.
pub fn format_fat(dev: &dyn BlockDevice, fat32: bool, opts: &FormatOptions) -> io::Result<FsKind> {
    let bps = dev.sector_size() as u64;
    let kind_for_label = if fat32 { FsKind::Fat32 } else { FsKind::Fat16 };
    let label = validate_label(kind_for_label, &opts.label).map_err(invalid_input)?;
    let plan = plan_fat(dev.size(), bps, fat32, opts.cluster_size).map_err(invalid_input)?;
    let total = dev.size() / bps;
    let fat_start = plan.reserved * bps;
    let root_start = (plan.reserved + 2 * plan.fat_sectors) * bps;
    let data_start = root_start + plan.root_sectors * bps;
    let cluster_bytes = plan.sectors_per_cluster * bps;

    dev.fill(0, data_start, 0)?;
    if fat32 {
        dev.fill(data_start, cluster_bytes, 0)?;
    }

    let mut bs = vec![0u8; bps as usize];
    bs[..3].copy_from_slice(if fat32 { &[0xEB, 0x58, 0x90] } else { &[0xEB, 0x3C, 0x90] });
    bs[3..11].copy_from_slice(b"MSWIN4.1");
    put16(&mut bs, 11, bps as u16);
    bs[13] = plan.sectors_per_cluster as u8;
    put16(&mut bs, 14, plan.reserved as u16);
    bs[16] = 2;
    put16(&mut bs, 17, if fat32 { 0 } else { FAT16_ROOT_ENTRIES as u16 });
    if total < 0x10000 && !fat32 {
        put16(&mut bs, 19, total as u16);
    } else {
        put32(&mut bs, 32, total as u32);
    }
    bs[21] = 0xF8;
    put16(&mut bs, 24, 63);
    put16(&mut bs, 26, 255);
    put32(&mut bs, 28, opts.partition_offset_sectors.min(u32::MAX as u64) as u32);
    let ext = if fat32 {
        put32(&mut bs, 36, plan.fat_sectors as u32);
        put32(&mut bs, 44, 2);
        put16(&mut bs, 48, 1);
        put16(&mut bs, 50, FAT32_BACKUP_BOOT as u16);
        64
    } else {
        put16(&mut bs, 22, plan.fat_sectors as u16);
        36
    };
    bs[ext] = 0x80;
    bs[ext + 2] = 0x29;
    put32(&mut bs, ext + 3, opts.serial);
    let bpb_label = if label.is_empty() { "NO NAME" } else { &label };
    bs[ext + 7..ext + 18].copy_from_slice(&label_entry(bpb_label)[..11]);
    let fs_type: &[u8; 8] = match plan.kind {
        FsKind::Fat12 => b"FAT12   ",
        FsKind::Fat16 => b"FAT16   ",
        _ => b"FAT32   ",
    };
    bs[ext + 18..ext + 26].copy_from_slice(fs_type);
    bs[ext + 26..ext + 30].copy_from_slice(&NOT_BOOTABLE);
    bs[510] = 0x55;
    bs[511] = 0xAA;
    dev.write_at(0, &bs)?;

    let first_entries: Vec<u8> = match plan.kind {
        FsKind::Fat12 => vec![0xF8, 0xFF, 0xFF],
        FsKind::Fat16 => vec![0xF8, 0xFF, 0xFF, 0xFF],
        _ => [0x0FFF_FFF8u32, 0x0FFF_FFFF, 0x0FFF_FFFF].iter().flat_map(|v| v.to_le_bytes()).collect(),
    };
    for copy in 0..2 {
        dev.write_at(fat_start + copy * plan.fat_sectors * bps, &first_entries)?;
    }

    if fat32 {
        let mut info = vec![0u8; bps as usize];
        put32(&mut info, 0, 0x4161_5252);
        put32(&mut info, 484, 0x6141_7272);
        put32(&mut info, 488, (plan.clusters - 1) as u32);
        put32(&mut info, 492, 3);
        put32(&mut info, 508, 0xAA55_0000);
        dev.write_at(bps, &info)?;
        dev.write_at(FAT32_BACKUP_BOOT * bps, &bs)?;
        dev.write_at((FAT32_BACKUP_BOOT + 1) * bps, &info)?;
    }

    if !label.is_empty() {
        dev.write_at(if fat32 { data_start } else { root_start }, &label_entry(&label))?;
    }
    Ok(plan.kind)
}

pub(crate) fn exfat_checksum(bytes: &[u8], skip: &[usize]) -> u32 {
    bytes
        .iter()
        .enumerate()
        .filter(|(i, _)| !skip.contains(i))
        .fold(0u32, |sum, (_, &b)| sum.rotate_right(1).wrapping_add(b as u32))
}

/// Writes the 12-sector boot region (and its backup) whose first sector is `boot`.
fn write_exfat_boot_regions(dev: &dyn BlockDevice, boot: &[u8]) -> io::Result<()> {
    let bps = boot.len();
    let mut region = vec![0u8; EXFAT_BOOT_REGION as usize * bps];
    region[..bps].copy_from_slice(boot);
    for sector in 1..=8 {
        put32(&mut region, (sector + 1) * bps - 4, 0xAA55_0000);
    }
    let checksum = exfat_checksum(&region[..11 * bps], &[106, 107, 112]);
    for at in (11 * bps..12 * bps).step_by(4) {
        put32(&mut region, at, checksum);
    }
    dev.write_at(0, &region)?;
    dev.write_at(EXFAT_BOOT_REGION * bps as u64, &region)
}

/// The up-case table: identity runs are stored as `0xFFFF, length`, every other code point as its upper case.
fn upcase_table() -> Vec<u8> {
    let upper = |c: u32| -> u32 {
        char::from_u32(c)
            .and_then(|ch| {
                let mut up = ch.to_uppercase();
                let first = up.next()?;
                (up.next().is_none() && (first as u32) <= 0xFFFF).then_some(first as u32)
            })
            .unwrap_or(c)
    };
    let mut words = Vec::new();
    let mut c = 0u32;
    while c <= 0xFFFF {
        if upper(c) != c {
            words.push(upper(c) as u16);
            c += 1;
            continue;
        }
        let start = c;
        while c <= 0xFFFF && upper(c) == c && c - start < 0xFFFF {
            c += 1;
        }
        words.extend([0xFFFF, (c - start) as u16]);
    }
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn default_exfat_cluster(size: u64) -> u64 {
    match size {
        s if s <= 256 * MIB => 4096,
        s if s <= 32 * GIB => 32 * 1024,
        _ => 128 * 1024,
    }
}

/// Writes an empty exFAT file system over the whole of `dev`.
struct ExfatPlan {
    cluster_bytes: u64,
    fat_offset: u64,
    fat_length: u64,
    heap_offset: u64,
    clusters: u64,
    bitmap_clusters: u64,
    upcase_clusters: u64,
}

fn plan_exfat(size: u64, bps: u64, cluster: Option<u32>, upcase_len: u64) -> Result<ExfatPlan, String> {
    let cluster_bytes = cluster.map_or_else(|| default_exfat_cluster(size), u64::from);
    if !cluster_bytes.is_power_of_two() || cluster_bytes < bps || cluster_bytes > 32 * MIB {
        return Err(format!("exFAT clusters must be a power of two from {bps} bytes to 32 MB."));
    }
    let spc = cluster_bytes / bps;
    let volume_sectors = size / bps;
    let fat_offset = (2 * EXFAT_BOOT_REGION).next_multiple_of(spc.min(2048));
    let mut fat_length = 1;
    let (heap_offset, clusters) = loop {
        let heap_offset = (fat_offset + fat_length).next_multiple_of(spc);
        let clusters = volume_sectors.saturating_sub(heap_offset) / spc;
        let needed = ((clusters + 2) * 4).div_ceil(bps);
        if needed <= fat_length {
            break (heap_offset, clusters);
        }
        fat_length = needed;
    };
    let bitmap_clusters = clusters.div_ceil(8).div_ceil(cluster_bytes);
    let upcase_clusters = upcase_len.div_ceil(cluster_bytes);
    if clusters < bitmap_clusters + upcase_clusters + 2 || clusters > 0xFFFF_FFF5 {
        return Err("This partition size does not suit exFAT with that cluster size.".into());
    }
    Ok(ExfatPlan { cluster_bytes, fat_offset, fat_length, heap_offset, clusters, bitmap_clusters, upcase_clusters })
}

/// Checks that a file system of `kind` fits a partition of `size` bytes, without writing anything. Returns the
/// FAT variant that would be used, or `kind` itself.
pub fn check_format(kind: FsKind, size: u64, sector_size: u32, cluster: Option<u32>) -> Result<FsKind, String> {
    let bps = sector_size as u64;
    match kind {
        FsKind::Fat12 | FsKind::Fat16 => plan_fat(size, bps, false, cluster).map(|p| p.kind),
        FsKind::Fat32 => plan_fat(size, bps, true, cluster).map(|p| p.kind),
        FsKind::ExFat => plan_exfat(size, bps, cluster, upcase_table().len() as u64).map(|_| kind),
        FsKind::Ntfs => {
            if size < 8 * MIB {
                return Err("NTFS needs at least 8 MB.".into());
            }
            match cluster {
                Some(c) if !c.is_power_of_two() || (c as u64) < bps || c > 2 * 1024 * 1024 => {
                    Err(format!("NTFS clusters must be a power of two from {bps} bytes to 2 MB."))
                }
                _ => Ok(kind),
            }
        }
        other => Err(format!("Partition Witch cannot create {} file systems.", other.name())),
    }
}

/// Writes an empty exFAT file system over the whole of `dev`.
pub fn format_exfat(dev: &dyn BlockDevice, opts: &FormatOptions) -> io::Result<()> {
    let label = validate_label(FsKind::ExFat, &opts.label).map_err(invalid_input)?;
    let bps = dev.sector_size() as u64;
    let upcase = upcase_table();
    let plan = plan_exfat(dev.size(), bps, opts.cluster_size, upcase.len() as u64).map_err(invalid_input)?;
    let ExfatPlan { cluster_bytes, fat_offset, fat_length, heap_offset, clusters, bitmap_clusters, upcase_clusters } =
        plan;
    let spc = cluster_bytes / bps;
    let volume_sectors = dev.size() / bps;
    let used = bitmap_clusters + upcase_clusters + 1;
    let bitmap_first = 2u64;
    let upcase_first = bitmap_first + bitmap_clusters;
    let root_first = upcase_first + upcase_clusters;
    let cluster_at = |c: u64| (heap_offset + (c - 2) * spc) * bps;

    dev.fill(0, heap_offset * bps, 0)?;
    dev.fill(cluster_at(2), used * cluster_bytes, 0)?;

    let mut fat = vec![0u8; ((root_first + 1) * 4) as usize];
    put32(&mut fat, 0, 0xFFFF_FFF8);
    put32(&mut fat, 4, 0xFFFF_FFFF);
    for (first, count) in [(bitmap_first, bitmap_clusters), (upcase_first, upcase_clusters), (root_first, 1)] {
        for c in first..first + count {
            let next = if c + 1 == first + count { 0xFFFF_FFFF } else { c as u32 + 1 };
            put32(&mut fat, c as usize * 4, next);
        }
    }
    dev.write_at(fat_offset * bps, &fat)?;

    let mut bitmap = vec![0u8; used.div_ceil(8) as usize];
    for bit in 0..used {
        bitmap[(bit / 8) as usize] |= 1 << (bit % 8);
    }
    dev.write_at(cluster_at(bitmap_first), &bitmap)?;
    dev.write_at(cluster_at(upcase_first), &upcase)?;

    let mut root = vec![0u8; 96];
    if label.is_empty() {
        root[0] = 0x03;
    } else {
        root[0] = 0x83;
        root[1] = label.encode_utf16().count() as u8;
        for (i, unit) in label.encode_utf16().enumerate() {
            put16(&mut root, 2 + i * 2, unit);
        }
    }
    root[32] = 0x81;
    put32(&mut root, 32 + 20, bitmap_first as u32);
    put64(&mut root, 32 + 24, clusters.div_ceil(8));
    root[64] = 0x82;
    put32(&mut root, 64 + 4, exfat_checksum(&upcase, &[]));
    put32(&mut root, 64 + 20, upcase_first as u32);
    put64(&mut root, 64 + 24, upcase.len() as u64);
    dev.write_at(cluster_at(root_first), &root)?;

    let mut boot = vec![0u8; bps as usize];
    boot[..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
    boot[3..11].copy_from_slice(b"EXFAT   ");
    put64(&mut boot, 64, opts.partition_offset_sectors);
    put64(&mut boot, 72, volume_sectors);
    put32(&mut boot, 80, fat_offset as u32);
    put32(&mut boot, 84, fat_length as u32);
    put32(&mut boot, 88, heap_offset as u32);
    put32(&mut boot, 92, clusters as u32);
    put32(&mut boot, 96, root_first as u32);
    put32(&mut boot, 100, opts.serial);
    put16(&mut boot, 104, 0x0100);
    boot[108] = bps.trailing_zeros() as u8;
    boot[109] = spc.trailing_zeros() as u8;
    boot[110] = 1;
    boot[111] = 0x80;
    boot[112] = (used * 100 / clusters) as u8;
    boot[120..124].copy_from_slice(&NOT_BOOTABLE);
    boot[510] = 0x55;
    boot[511] = 0xAA;
    write_exfat_boot_regions(dev, &boot)
}

/// Writes `value` at byte `at` of the boot sector of a FAT, exFAT or NTFS file system of `kind`, and of its backup.
fn patch_boot(dev: &dyn BlockDevice, kind: FsKind, at: usize, value: &[u8]) -> io::Result<()> {
    let bps = dev.sector_size() as u64;
    let mut boot = dev.read_vec(0, bps as usize)?;
    boot[at..at + value.len()].copy_from_slice(value);
    match kind {
        FsKind::ExFat => write_exfat_boot_regions(dev, &boot),
        FsKind::Fat32 => {
            dev.write_at(0, &boot)?;
            let backup = u16_at(&boot, 50) as u64;
            if backup != 0 && backup != 0xFFFF {
                dev.write_at(backup * bps + at as u64, value)?;
            }
            Ok(())
        }
        FsKind::Ntfs => {
            dev.write_at(0, &boot)?;
            let backup = dev.size() / bps * bps - bps;
            if dev.read_vec(backup + 3, 8)? == b"NTFS    " {
                dev.write_at(backup + at as u64, value)?;
            }
            Ok(())
        }
        _ => dev.write_at(0, &boot),
    }
}

/// Changes the volume serial number of a FAT, exFAT or NTFS file system, including its backup boot sector.
pub fn set_serial(dev: &dyn BlockDevice, serial: u32) -> io::Result<()> {
    let kind = probe(dev)?.kind;
    let at = match kind {
        FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 => {
            let at = if kind == FsKind::Fat32 { 67 } else { 39 };
            if dev.read_vec(at as u64 - 1, 1)?[0] != 0x29 {
                return Err(invalid_input("This FAT volume has no serial number field."));
            }
            at
        }
        FsKind::ExFat => 100,
        FsKind::Ntfs => 72,
        other => return Err(invalid_input(format!("{} volumes have no serial number to change.", other.name()))),
    };
    patch_boot(dev, kind, at, &serial.to_le_bytes())
}

/// Records in the boot sector of a FAT, exFAT or NTFS file system where its partition now starts, as boot code
/// expects. Other file systems keep no such field and are left alone.
pub fn set_partition_offset(dev: &dyn BlockDevice, sectors: u64) -> io::Result<()> {
    match probe(dev)?.kind {
        kind @ (FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 | FsKind::Ntfs) => {
            patch_boot(dev, kind, 28, &(sectors.min(u32::MAX as u64) as u32).to_le_bytes())
        }
        FsKind::ExFat => patch_boot(dev, FsKind::ExFat, 64, &sectors.to_le_bytes()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use pw_core::MemDisk;

    use super::*;

    fn disk(mib: u64) -> MemDisk {
        MemDisk::new(vec![0xA5; (mib * MIB) as usize], 512)
    }

    fn exfat_upcase_lookup(table: &[u8], c: u16) -> u16 {
        let words: Vec<u16> = table.chunks_exact(2).map(|w| u16::from_le_bytes([w[0], w[1]])).collect();
        let mut code = 0u32;
        let mut i = 0;
        while i < words.len() {
            if words[i] == 0xFFFF {
                let run = words[i + 1] as u32;
                if (code..code + run).contains(&(c as u32)) {
                    return c;
                }
                code += run;
                i += 2;
            } else {
                if code == c as u32 {
                    return words[i];
                }
                code += 1;
                i += 1;
            }
        }
        c
    }

    fn opts(label: &str) -> FormatOptions {
        FormatOptions { label: label.into(), cluster_size: None, serial: 0x1234_5678, partition_offset_sectors: 2048 }
    }

    #[test]
    fn fat_sizes_pick_the_right_variant() {
        let d = disk(1);
        assert_eq!(format_fat(&d, false, &opts("tiny")).unwrap(), FsKind::Fat12);
        let info = probe(&d).unwrap();
        assert_eq!((info.kind, info.label.as_deref(), info.used_bytes), (FsKind::Fat12, Some("TINY"), Some(0)));
        assert_eq!(info.serial.as_deref(), Some("1234-5678"));

        let d = disk(64);
        assert_eq!(format_fat(&d, false, &opts("")).unwrap(), FsKind::Fat16);
        let info = probe(&d).unwrap();
        assert_eq!((info.kind, info.label, info.used_bytes), (FsKind::Fat16, None, Some(0)));
    }

    #[test]
    fn fat32_has_a_root_cluster_label_and_backup() {
        let d = disk(64);
        format_fat(&d, true, &opts("Data 1")).unwrap();
        let info = probe(&d).unwrap();
        assert_eq!(info.kind, FsKind::Fat32);
        assert_eq!(info.label.as_deref(), Some("DATA 1"));
        assert_eq!(info.used_bytes, info.cluster_size.map(u64::from));
        assert_eq!(d.read_vec(0, 512).unwrap(), d.read_vec(6 * 512, 512).unwrap());
    }

    #[test]
    fn fat_size_limits() {
        assert!(format_fat(&disk(16), true, &opts("")).is_err(), "too small for FAT32");
        assert!(plan_fat(5 * GIB, 512, false, None).is_err(), "too large for FAT16");
        assert!(plan_fat(5 * GIB, 512, true, None).is_ok());
        assert!(plan_fat(64 * MIB, 512, true, Some(3000)).is_err());
        assert_eq!(check_format(FsKind::Fat16, MIB, 512, None), Ok(FsKind::Fat12));
        assert!(check_format(FsKind::ExFat, 64 * MIB, 512, Some(1 << 26)).is_err());
        assert!(check_format(FsKind::Ntfs, 4 * MIB, 512, None).is_err());
        let p = plan_fat(40 * GIB, 512, true, None).unwrap();
        assert_eq!(p.sectors_per_cluster, 64);
        assert_eq!((p.reserved + 2 * p.fat_sectors) % 64, 0, "data region is cluster-aligned");
    }

    #[test]
    fn exfat_formats_and_reads_back() {
        let d = disk(64);
        format_exfat(&d, &opts("Café")).unwrap();
        let info = probe(&d).unwrap();
        assert_eq!(info.kind, FsKind::ExFat);
        assert_eq!(info.label.as_deref(), Some("Café"));
        assert_eq!(info.cluster_size, Some(4096));
        assert_eq!(info.serial.as_deref(), Some("1234-5678"));
        let upcase_clusters = (upcase_table().len() as u64).div_ceil(4096);
        assert_eq!(info.used_bytes, Some((1 + upcase_clusters + 1) * 4096));

        let region = d.read_vec(0, 12 * 512).unwrap();
        let checksum = exfat_checksum(&region[..11 * 512], &[106, 107, 112]);
        assert_eq!(u32::from_le_bytes(region[11 * 512..11 * 512 + 4].try_into().unwrap()), checksum);
        assert_eq!(region, d.read_vec(12 * 512, 12 * 512).unwrap());
    }

    #[test]
    fn upcase_table_maps_letters() {
        let t = upcase_table();
        assert_eq!(exfat_upcase_lookup(&t, 'a' as u16), 'A' as u16);
        assert_eq!(exfat_upcase_lookup(&t, 'é' as u16), 'É' as u16);
        assert_eq!(exfat_upcase_lookup(&t, 'Z' as u16), 'Z' as u16);
        assert_eq!(exfat_upcase_lookup(&t, 0xFFFF), 0xFFFF);
    }

    #[test]
    fn serial_numbers_change_everywhere() {
        let fat = disk(64);
        format_fat(&fat, true, &opts("")).unwrap();
        set_serial(&fat, 0xCAFE_BABE).unwrap();
        assert_eq!(probe(&fat).unwrap().serial.as_deref(), Some("CAFE-BABE"));
        assert_eq!(fat.read_vec(6 * 512 + 67, 4).unwrap(), 0xCAFE_BABEu32.to_le_bytes());

        let ex = disk(64);
        format_exfat(&ex, &opts("")).unwrap();
        set_serial(&ex, 7).unwrap();
        assert_eq!(probe(&ex).unwrap().serial.as_deref(), Some("0000-0007"));
        let region = ex.read_vec(0, 12 * 512).unwrap();
        let checksum = exfat_checksum(&region[..11 * 512], &[106, 107, 112]);
        assert_eq!(u32::from_le_bytes(region[11 * 512..11 * 512 + 4].try_into().unwrap()), checksum);

        let blank = disk(1);
        assert!(set_serial(&blank, 1).is_err());
    }

    #[test]
    fn partition_offsets_change_everywhere() {
        let fat = disk(64);
        format_fat(&fat, true, &opts("")).unwrap();
        set_partition_offset(&fat, 4096).unwrap();
        for at in [28, 6 * 512 + 28] {
            assert_eq!(fat.read_vec(at, 4).unwrap(), 4096u32.to_le_bytes());
        }

        let ex = disk(64);
        format_exfat(&ex, &opts("")).unwrap();
        set_partition_offset(&ex, 1 << 33).unwrap();
        let region = ex.read_vec(0, 12 * 512).unwrap();
        assert_eq!(region[64..72], (1u64 << 33).to_le_bytes());
        let checksum = exfat_checksum(&region[..11 * 512], &[106, 107, 112]);
        assert_eq!(u32::from_le_bytes(region[11 * 512..11 * 512 + 4].try_into().unwrap()), checksum);
        assert_eq!(region, ex.read_vec(12 * 512, 12 * 512).unwrap());

        let blank = disk(1);
        set_partition_offset(&blank, 1).unwrap();
        assert!(blank.read_vec(0, 512).unwrap().iter().all(|&b| b == 0xA5), "unknown contents are left alone");
    }

    #[test]
    fn labels_are_checked() {
        assert_eq!(validate_label(FsKind::Fat32, "photos").unwrap(), "PHOTOS");
        assert!(validate_label(FsKind::Fat32, "way too long label").is_err());
        assert!(validate_label(FsKind::Fat32, "a.b").is_err());
        assert!(validate_label(FsKind::Ntfs, "Ünïcode is fine").is_ok());
        assert!(validate_label(FsKind::ExFat, "bad/name").is_err());
        assert!(validate_label(FsKind::Ext4, "x").is_err());
    }
}
