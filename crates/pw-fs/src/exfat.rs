use std::io;

use pw_core::{BlockDevice, u32_at, u64_at, utf16_at};

use crate::{FsInfo, FsKind, Runs, count_set_bits, serial_32};

const MAX_DIR_CLUSTERS: usize = 256;

struct ExFat {
    cluster_bytes: u64,
    fat_start: u64,
    heap_start: u64,
    clusters: u64,
}

fn parse(bs: &[u8]) -> Option<ExFat> {
    let (bps_shift, spc_shift) = (bs[108] as u32, bs[109] as u32);
    if !(9..=12).contains(&bps_shift) || bps_shift + spc_shift > 25 {
        return None;
    }
    let bps = 1u64 << bps_shift;
    Some(ExFat {
        cluster_bytes: bps << spc_shift,
        fat_start: u32_at(bs, 80) as u64 * bps,
        heap_start: u32_at(bs, 88) as u64 * bps,
        clusters: u32_at(bs, 92) as u64,
    })
}

pub(crate) fn probe(dev: &dyn BlockDevice, bs: &[u8]) -> FsInfo {
    let Some(fs) = parse(bs) else { return FsInfo::kind_only(FsKind::ExFat) };
    let root = fs.read_chain(dev, u32_at(bs, 96), MAX_DIR_CLUSTERS);
    let (label, bitmap) = match &root {
        Ok(entries) => scan_root(entries),
        Err(_) => (None, None),
    };
    let used = bitmap
        .and_then(|(first, len)| count_set_bits(dev, &fs.bitmap_extents(dev, first, len).ok()?, fs.clusters).ok());

    FsInfo {
        kind: FsKind::ExFat,
        label,
        serial: Some(serial_32(u32_at(bs, 100))),
        cluster_size: Some(fs.cluster_bytes as u32),
        total_bytes: Some(fs.clusters * fs.cluster_bytes),
        used_bytes: used.map(|n| n * fs.cluster_bytes),
    }
}

/// Adds everything before the cluster heap, then the clusters the allocation bitmap marks as in use. Returns where
/// the clusters end.
pub(crate) fn used_ranges(dev: &dyn BlockDevice, bs: &[u8], runs: &mut Runs) -> io::Result<u64> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "The exFAT allocation bitmap cannot be found.");
    let fs = parse(bs).ok_or_else(bad)?;
    let (_, bitmap) = scan_root(&fs.read_chain(dev, u32_at(bs, 96), MAX_DIR_CLUSTERS)?);
    let (first, len) = bitmap.ok_or_else(bad)?;
    runs.add(0, fs.heap_start);
    runs.add_bitmap(dev, &fs.bitmap_extents(dev, first, len)?, fs.clusters, fs.heap_start, fs.cluster_bytes)?;
    Ok(fs.heap_start + fs.clusters * fs.cluster_bytes)
}

/// Volume label and the first allocation bitmap's `(first cluster, byte length)`.
fn scan_root(entries: &[u8]) -> (Option<String>, Option<(u32, u64)>) {
    let mut label = None;
    let mut bitmap = None;
    for e in entries.chunks_exact(32) {
        match e[0] {
            0x00 => break,
            0x81 if bitmap.is_none() && e[1] & 1 == 0 => bitmap = Some((u32_at(e, 20), u64_at(e, 24))),
            0x83 => label = Some(utf16_at(e, 2, e[1].min(11) as usize * 2)),
            _ => {}
        }
    }
    (label, bitmap)
}

impl ExFat {
    fn cluster_offset(&self, cluster: u32) -> u64 {
        self.heap_start + (cluster as u64 - 2) * self.cluster_bytes
    }

    fn chain(&self, dev: &dyn BlockDevice, first: u32, max: usize) -> io::Result<Vec<u32>> {
        let mut clusters = Vec::new();
        let mut cluster = first;
        while clusters.len() < max && cluster >= 2 && (cluster as u64) < self.clusters + 2 {
            clusters.push(cluster);
            cluster = u32_at(&dev.read_vec(self.fat_start + cluster as u64 * 4, 4)?, 0);
        }
        Ok(clusters)
    }

    fn read_chain(&self, dev: &dyn BlockDevice, first: u32, max: usize) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        for cluster in self.chain(dev, first, max)? {
            data.extend(dev.read_vec(self.cluster_offset(cluster), self.cluster_bytes as usize)?);
        }
        Ok(data)
    }

    /// Where the allocation bitmap starting at cluster `first`, `len` bytes long, lies on the disk.
    fn bitmap_extents(&self, dev: &dyn BlockDevice, first: u32, len: u64) -> io::Result<Vec<(Option<u64>, u64)>> {
        if first < 2 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad bitmap cluster"));
        }
        let count = len.div_ceil(self.cluster_bytes) as usize;
        let chain = self.chain(dev, first, count)?;
        Ok(if chain.len() == count {
            chain.into_iter().map(|c| (Some(self.cluster_offset(c)), self.cluster_bytes)).collect()
        } else {
            vec![(Some(self.cluster_offset(first)), len)]
        })
    }
}
