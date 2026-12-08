use std::io;

use pw_core::{BlockDevice, u16_at, u32_at};

use crate::{FsInfo, FsKind, serial_32};

const FAT32_CHUNK_ENTRIES: u64 = 1024 * 1024;
const MAX_ROOT_CLUSTERS: usize = 4096;

struct Fat {
    kind: FsKind,
    cluster_bytes: u64,
    fat_start: u64,
    root_start: u64,
    root_bytes: u64,
    data_start: u64,
    clusters: u64,
    root_cluster: u32,
}

pub(crate) fn probe(dev: &dyn BlockDevice, bs: &[u8]) -> Option<FsInfo> {
    if bs[510] != 0x55 || bs[511] != 0xAA || !matches!(bs[0], 0xEB | 0xE9) {
        return None;
    }
    let bps = u16_at(bs, 11) as u64;
    let spc = bs[13] as u64;
    let reserved = u16_at(bs, 14) as u64;
    let fats = bs[16] as u64;
    let root_entries = u16_at(bs, 17) as u64;
    let fat_sectors = match u16_at(bs, 22) {
        0 => u32_at(bs, 36) as u64,
        n => n as u64,
    };
    let total_sectors = match u16_at(bs, 19) {
        0 => u32_at(bs, 32) as u64,
        n => n as u64,
    };
    let valid = matches!(bps, 512 | 1024 | 2048 | 4096)
        && spc.is_power_of_two()
        && reserved > 0
        && (1..=4).contains(&fats)
        && fat_sectors > 0;
    if !valid {
        return None;
    }

    let root_sectors = (root_entries * 32).div_ceil(bps);
    let meta_sectors = reserved + fats * fat_sectors + root_sectors;
    if total_sectors <= meta_sectors {
        return None;
    }
    let clusters = (total_sectors - meta_sectors) / spc;
    let kind = match clusters {
        0..4085 => FsKind::Fat12,
        4085..65525 => FsKind::Fat16,
        _ => FsKind::Fat32,
    };

    let fat = Fat {
        kind,
        cluster_bytes: bps * spc,
        fat_start: reserved * bps,
        root_start: (reserved + fats * fat_sectors) * bps,
        root_bytes: root_sectors * bps,
        data_start: meta_sectors * bps,
        clusters,
        root_cluster: u32_at(bs, 44),
    };

    let ext_at = if kind == FsKind::Fat32 { 64 } else { 36 };
    let has_ext_bpb = bs[ext_at + 2] == 0x29;
    let serial = has_ext_bpb.then(|| serial_32(u32_at(bs, ext_at + 3)));
    let bpb_label =
        has_ext_bpb.then(|| short_name(&bs[ext_at + 7..ext_at + 18])).filter(|l| !l.is_empty() && l != "NO NAME");

    Some(FsInfo {
        kind,
        label: fat.root_label(dev).ok().flatten().or(bpb_label),
        serial,
        cluster_size: Some(fat.cluster_bytes as u32),
        total_bytes: Some(clusters * fat.cluster_bytes),
        used_bytes: fat.used_clusters(dev).ok().map(|n| n * fat.cluster_bytes),
    })
}

fn short_name(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect::<String>().trim_end().to_string()
}

enum Scan {
    Found(String),
    End,
    More,
}

fn scan_for_label(entries: &[u8]) -> Scan {
    for e in entries.chunks_exact(32) {
        match (e[0], e[11]) {
            (0x00, _) => return Scan::End,
            (0xE5, _) | (_, 0x0F) => {}
            (_, attr) if attr & 0x08 != 0 => return Scan::Found(short_name(&e[..11])),
            _ => {}
        }
    }
    Scan::More
}

impl Fat {
    fn entry(&self, fat: &[u8], n: u64) -> u32 {
        let n = n as usize;
        match self.kind {
            FsKind::Fat12 => {
                let v = u16_at(fat, n + n / 2) as u32;
                if n & 1 == 1 { v >> 4 } else { v & 0xFFF }
            }
            FsKind::Fat16 => u16_at(fat, n * 2) as u32,
            _ => u32_at(fat, n * 4) & 0x0FFF_FFFF,
        }
    }

    fn used_clusters(&self, dev: &dyn BlockDevice) -> io::Result<u64> {
        let entries = self.clusters + 2;
        if self.kind != FsKind::Fat32 {
            let bytes = match self.kind {
                FsKind::Fat12 => (entries * 3).div_ceil(2) + 1,
                _ => entries * 2,
            };
            let fat = dev.read_vec(self.fat_start, bytes as usize)?;
            return Ok((2..entries).filter(|&n| self.entry(&fat, n) != 0).count() as u64);
        }

        let mut used = 0;
        let mut first = 0;
        while first < entries {
            let count = (entries - first).min(FAT32_CHUNK_ENTRIES);
            let chunk = dev.read_vec(self.fat_start + first * 4, count as usize * 4)?;
            used +=
                chunk.chunks_exact(4).zip(first..).filter(|(e, n)| *n >= 2 && u32_at(e, 0) & 0x0FFF_FFFF != 0).count()
                    as u64;
            first += count;
        }
        Ok(used)
    }

    fn root_label(&self, dev: &dyn BlockDevice) -> io::Result<Option<String>> {
        if self.kind != FsKind::Fat32 {
            let root = dev.read_vec(self.root_start, self.root_bytes as usize)?;
            return Ok(match scan_for_label(&root) {
                Scan::Found(label) => Some(label),
                _ => None,
            });
        }

        let mut cluster = self.root_cluster as u64;
        for _ in 0..MAX_ROOT_CLUSTERS {
            if cluster < 2 || cluster >= self.clusters + 2 {
                break;
            }
            let at = self.data_start + (cluster - 2) * self.cluster_bytes;
            match scan_for_label(&dev.read_vec(at, self.cluster_bytes as usize)?) {
                Scan::Found(label) => return Ok(Some(label)),
                Scan::End => break,
                Scan::More => {}
            }
            cluster = (u32_at(&dev.read_vec(self.fat_start + cluster * 4, 4)?, 0) & 0x0FFF_FFFF) as u64;
        }
        Ok(None)
    }
}
