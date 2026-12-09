//! Builds FAT and exFAT volumes with files in chosen clusters, resizes them, and checks the result with a reader
//! written separately from the resizer.

use std::collections::{BTreeMap, BTreeSet};

use pw_core::{MemDisk, Slice};

use super::*;
use crate::{FormatOptions, format_exfat, format_fat};

type Tree = BTreeMap<String, Vec<u8>>;

fn opts() -> FormatOptions {
    FormatOptions { label: String::new(), cluster_size: None, serial: 0x1234_5678, partition_offset_sectors: 2048 }
}

fn data(seed: u64, len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i as u64 * 31 + seed * 97) % 251) as u8).collect()
}

/// Runs a plan the way the journal does: copies, then the shift, then the patches.
fn apply(dev: &dyn BlockDevice, plan: &ResizePlan) {
    for &(from, to, len) in &plan.relocate {
        dev.write_at(to, &dev.read_vec(from, len as usize).unwrap()).unwrap();
    }
    if let Some((from, to, len)) = plan.shift {
        dev.write_at(to, &dev.read_vec(from, len as usize).unwrap()).unwrap();
    }
    apply_patches(dev, &plan.patches).unwrap();
}

/// Resizes the file system in the first `old` bytes of `disk` to `new` bytes, checks it, and returns its files.
fn resize(disk: &MemDisk, old: u64, new: u64) -> ResizePlan {
    let plan = plan_resize(&Slice::new(disk, 0, old), new).unwrap();
    apply(disk, &plan);
    plan
}

// ---- FAT ----

struct Fat {
    cluster: u64,
    fat_start: u64,
    fat_len: u64,
    nf: u64,
    root_at: u64,
    root_len: u64,
    data_start: u64,
    clusters: u32,
    bits: u32,
}

impl Fat {
    fn open(dev: &dyn BlockDevice) -> Self {
        let bs = dev.read_vec(0, 512).unwrap();
        let bps = u16_at(&bs, 11) as u64;
        let spc = bs[13] as u64;
        let reserved = u16_at(&bs, 14) as u64;
        let nf = bs[16] as u64;
        let root_len = (u16_at(&bs, 17) as u64 * 32).div_ceil(bps) * bps;
        let fat_len = match u16_at(&bs, 22) {
            0 => u32_at(&bs, 36) as u64,
            n => n as u64,
        } * bps;
        let total = match u16_at(&bs, 19) {
            0 => u32_at(&bs, 32) as u64,
            n => n as u64,
        } * bps;
        let fat_start = reserved * bps;
        let root_at = fat_start + nf * fat_len;
        let data_start = root_at + root_len;
        let clusters = ((total - data_start) / (bps * spc)) as u32;
        let bits = match clusters {
            0..4085 => 12,
            4085..65_525 => 16,
            _ => 32,
        };
        Self { cluster: bps * spc, fat_start, fat_len, nf, root_at, root_len, data_start, clusters, bits }
    }

    fn at(&self, c: u32) -> u64 {
        self.data_start + (c as u64 - 2) * self.cluster
    }

    fn get(&self, dev: &dyn BlockDevice, n: u32) -> u32 {
        let n = n as u64;
        match self.bits {
            12 => {
                let v = u16_at(&dev.read_vec(self.fat_start + n + n / 2, 2).unwrap(), 0) as u32;
                if n & 1 == 1 { v >> 4 } else { v & 0xFFF }
            }
            16 => u16_at(&dev.read_vec(self.fat_start + n * 2, 2).unwrap(), 0) as u32,
            _ => u32_at(&dev.read_vec(self.fat_start + n * 4, 4).unwrap(), 0) & 0x0FFF_FFFF,
        }
    }

    fn set(&self, dev: &dyn BlockDevice, n: u32, v: u32) {
        let n = n as u64;
        for k in 0..self.nf {
            let base = self.fat_start + k * self.fat_len;
            match self.bits {
                12 => {
                    let at = base + n + n / 2;
                    let mut b = dev.read_vec(at, 2).unwrap();
                    if n & 1 == 1 {
                        b[0] = (b[0] & 0x0F) | ((v as u8 & 0x0F) << 4);
                        b[1] = (v >> 4) as u8;
                    } else {
                        b[0] = v as u8;
                        b[1] = (b[1] & 0xF0) | ((v >> 8) as u8 & 0x0F);
                    }
                    dev.write_at(at, &b).unwrap();
                }
                16 => dev.write_at(base + n * 2, &(v as u16).to_le_bytes()).unwrap(),
                _ => dev.write_at(base + n * 4, &v.to_le_bytes()).unwrap(),
            }
        }
    }

    fn eoc(&self) -> u32 {
        match self.bits {
            12 => 0xFFF,
            16 => 0xFFFF,
            _ => 0x0FFF_FFFF,
        }
    }

    fn chain(&self, dev: &dyn BlockDevice, clusters: &[u32]) {
        for w in clusters.windows(2) {
            self.set(dev, w[0], w[1]);
        }
        self.set(dev, *clusters.last().unwrap(), self.eoc());
    }

    fn follow(&self, dev: &dyn BlockDevice, first: u32) -> Vec<u32> {
        let mut out = vec![first];
        loop {
            let next = self.get(dev, *out.last().unwrap());
            if next >= self.eoc() - 7 {
                return out;
            }
            assert!(next >= 2 && next < self.clusters + 2, "chain leaves the volume");
            out.push(next);
        }
    }

    /// The byte offsets of the entries of a directory: the fixed root when `dir` is empty.
    fn slots(&self, dir: &[u32]) -> Vec<u64> {
        if dir.is_empty() {
            return (0..self.root_len / 32).map(|i| self.root_at + i * 32).collect();
        }
        dir.iter().flat_map(|&c| (0..self.cluster / 32).map(move |i| self.at(c) + i * 32)).collect()
    }

    fn entry(&self, dev: &dyn BlockDevice, dir: &[u32], name: &str, attr: u8, first: u32, size: u32) {
        let slot = self.slots(dir).into_iter().find(|&s| dev.read_vec(s, 1).unwrap()[0] == 0).expect("a free slot");
        let mut e = [0u8; 32];
        e[..11].fill(b' ');
        match name.split_once('.') {
            Some((base, ext)) if !base.is_empty() => {
                e[..base.len()].copy_from_slice(base.as_bytes());
                e[8..8 + ext.len()].copy_from_slice(ext.as_bytes());
            }
            _ => e[..name.len()].copy_from_slice(name.as_bytes()),
        }
        e[11] = attr;
        e[20..22].copy_from_slice(&((first >> 16) as u16).to_le_bytes());
        e[26..28].copy_from_slice(&(first as u16).to_le_bytes());
        e[28..32].copy_from_slice(&size.to_le_bytes());
        dev.write_at(slot, &e).unwrap();
    }

    fn file(&self, dev: &dyn BlockDevice, dir: &[u32], name: &str, bytes: &[u8], clusters: &[u32]) {
        for (piece, &c) in bytes.chunks(self.cluster as usize).zip(clusters) {
            dev.write_at(self.at(c), piece).unwrap();
        }
        if !clusters.is_empty() {
            self.chain(dev, clusters);
        }
        self.entry(dev, dir, name, 0x20, clusters.first().copied().unwrap_or(0), bytes.len() as u32);
    }

    /// Makes a directory in `parent`, whose first cluster is `parent_first` (0 for the root).
    fn mkdir(&self, dev: &dyn BlockDevice, parent: &[u32], parent_first: u32, name: &str, clusters: &[u32]) {
        for &c in clusters {
            dev.fill(self.at(c), self.cluster, 0).unwrap();
        }
        self.chain(dev, clusters);
        self.entry(dev, clusters, ".", 0x10, clusters[0], 0);
        self.entry(dev, clusters, "..", 0x10, parent_first, 0);
        self.entry(dev, parent, name, 0x10, clusters[0], 0);
    }

    /// Every file and directory by path, and the clusters they use.
    fn tree(&self, dev: &dyn BlockDevice, root: &[u32]) -> (Tree, BTreeSet<u32>) {
        let mut tree = Tree::new();
        let mut used: BTreeSet<u32> = root.iter().copied().collect();
        let mut queue = vec![(String::new(), root.to_vec(), root.first().copied().unwrap_or(0), 0)];
        while let Some((path, dir, me, parent)) = queue.pop() {
            for slot in self.slots(&dir) {
                let e = dev.read_vec(slot, 32).unwrap();
                if e[0] == 0 {
                    break;
                }
                if e[0] == 0xE5 || e[11] & 0x08 != 0 {
                    continue;
                }
                let first = u16_at(&e, 26) as u32 | if self.bits == 32 { (u16_at(&e, 20) as u32) << 16 } else { 0 };
                let name = String::from_utf8_lossy(&e[..11]).replace(' ', "");
                match name.as_str() {
                    "." => assert_eq!(first, me, "\".\" in {path}"),
                    ".." => assert_eq!(first, parent, "\"..\" in {path}"),
                    _ if e[11] & 0x10 != 0 => {
                        let clusters = self.follow(dev, first);
                        used.extend(&clusters);
                        tree.insert(format!("{path}/{name}/"), Vec::new());
                        queue.push((format!("{path}/{name}"), clusters, first, if path.is_empty() { 0 } else { me }));
                    }
                    _ => {
                        let clusters = if first == 0 { Vec::new() } else { self.follow(dev, first) };
                        used.extend(&clusters);
                        let mut bytes: Vec<u8> = clusters
                            .iter()
                            .flat_map(|&c| dev.read_vec(self.at(c), self.cluster as usize).unwrap())
                            .collect();
                        bytes.truncate(u32_at(&e, 28) as usize);
                        tree.insert(format!("{path}/{name}"), bytes);
                    }
                }
            }
        }
        (tree, used)
    }

    fn root(&self, dev: &dyn BlockDevice) -> Vec<u32> {
        if self.bits == 32 { self.follow(dev, u32_at(&dev.read_vec(0, 512).unwrap(), 44)) } else { Vec::new() }
    }

    /// Reads all files and checks that the FAT marks exactly the clusters they use, and that its copies agree.
    fn check(dev: &dyn BlockDevice) -> Tree {
        let fat = Self::open(dev);
        let (tree, used) = fat.tree(dev, &fat.root(dev));
        let marked: BTreeSet<u32> = (2..fat.clusters + 2).filter(|&c| fat.get(dev, c) != 0).collect();
        assert_eq!(marked, used, "clusters the FAT marks and clusters the files use");
        let first = dev.read_vec(fat.fat_start, fat.fat_len as usize).unwrap();
        for k in 1..fat.nf {
            assert!(first == dev.read_vec(fat.fat_start + k * fat.fat_len, fat.fat_len as usize).unwrap());
        }
        let info = probe(dev).unwrap();
        assert_eq!(info.total_bytes, Some(fat.clusters as u64 * fat.cluster));
        assert_eq!(info.used_bytes, Some(used.len() as u64 * fat.cluster));
        tree
    }
}

/// A FAT volume in the first `mib` MiB of a `disk_mib` disk, with files where shrinking must move them: past
/// `high`, in a subdirectory past it, and in a root directory that runs on past it.
fn fat_volume(mib: u64, disk_mib: u64, fat32: bool, high: u32) -> MemDisk {
    let disk = MemDisk::new(vec![0; (disk_mib * MIB) as usize], 512);
    let dev = Slice::new(&disk, 0, mib * MIB);
    format_fat(&dev, fat32, &opts()).unwrap();
    let fat = Fat::open(&dev);
    let mut root = fat.root(&dev);
    fat.file(&dev, &root, "LOW.BIN", &data(1, 3000), &[3, 4, 5, 6, 7, 8]);
    fat.file(&dev, &root, "HIGH.BIN", &data(2, 2000), &[high, high + 1, 9, high + 5]);
    fat.file(&dev, &root, "EMPTY.TXT", &[], &[]);
    fat.mkdir(&dev, &root, 0, "SUB", &[high + 10, high + 11]);
    fat.file(&dev, &[high + 10, high + 11], "DEEP.BIN", &data(3, 700), &[high + 20, high + 21]);
    fat.mkdir(&dev, &[high + 10, high + 11], high + 10, "INNER", &[high + 30]);
    fat.file(&dev, &[high + 30], "LEAF.TXT", b"leaf", &[high + 31]);
    if fat32 {
        root.push(high + 40);
        dev.fill(fat.at(high + 40), fat.cluster, 0).unwrap();
        fat.chain(&dev, &root);
        for i in 0..fat.cluster / 32 {
            fat.file(&dev, &root, &format!("F{i}.TXT"), format!("file {i}").as_bytes(), &[high + 50 + i as u32]);
        }
    }
    disk
}

#[test]
fn fat32_shrinks_moving_files_directories_and_the_root() {
    let disk = fat_volume(64, 64, true, 110_000);
    let before = Fat::check(&Slice::new(&disk, 0, 64 * MIB));
    let plan = resize(&disk, 64 * MIB, 40 * MIB);
    assert!(plan.shift.is_none() && !plan.relocate.is_empty());
    let after = Fat::check(&Slice::new(&disk, 0, 40 * MIB));
    assert_eq!(after, before);
    let fat = Fat::open(&Slice::new(&disk, 0, 40 * MIB));
    assert!(fat.clusters < 110_000, "the volume ends before where the files were");
    assert_eq!(disk.read_vec(0, 512).unwrap(), disk.read_vec(6 * 512, 512).unwrap(), "backup boot sector");
}

#[test]
fn fat32_grows_with_a_larger_fat() {
    let disk = fat_volume(64, 160, true, 100_000);
    let before = Fat::check(&Slice::new(&disk, 0, 64 * MIB));
    let old = Fat::open(&Slice::new(&disk, 0, 64 * MIB));
    let plan = resize(&disk, 64 * MIB, 160 * MIB);
    assert!(plan.shift.is_some(), "the FAT needs more room");
    let dev = Slice::new(&disk, 0, 160 * MIB);
    assert_eq!(Fat::check(&dev), before);
    let new = Fat::open(&dev);
    assert!(new.fat_len > old.fat_len);
    assert_eq!((new.data_start - old.data_start) % new.cluster, 0, "the data area stays cluster-aligned");
    let info = dev.read_vec(512, 512).unwrap();
    let free = (2..new.clusters + 2).filter(|&c| new.get(&dev, c) == 0).count() as u32;
    assert_eq!((u32_at(&info, 488), u32_at(&info, 492)), (free, 0xFFFF_FFFF), "FSInfo");
}

#[test]
fn fat16_and_fat12_shrink_and_grow() {
    for (mib, high, small, large) in [(64, 25_000, 40, 100), (2, 3_000, 1, 2)] {
        let disk = fat_volume(mib, large, false, high);
        let before = Fat::check(&Slice::new(&disk, 0, mib * MIB));
        resize(&disk, mib * MIB, small * MIB);
        assert_eq!(Fat::check(&Slice::new(&disk, 0, small * MIB)), before, "{mib} MiB shrunk");
        resize(&disk, small * MIB, large * MIB);
        assert_eq!(Fat::check(&Slice::new(&disk, 0, large * MIB)), before, "{mib} MiB grown");
    }
}

#[test]
fn applying_the_patches_twice_changes_nothing() {
    let disk = fat_volume(64, 64, true, 110_000);
    let plan = resize(&disk, 64 * MIB, 40 * MIB);
    let once = disk.read_vec(0, 64 * MIB as usize).unwrap();
    apply_patches(&disk, &plan.patches).unwrap();
    assert!(disk.read_vec(0, 64 * MIB as usize).unwrap() == once);
}

#[test]
fn fat_refusals() {
    let disk = fat_volume(64, 64, true, 110_000);
    let dev = Slice::new(&disk, 0, 64 * MIB);
    let err = plan_resize(&dev, 33 * MIB).unwrap_err().to_string();
    assert!(err.contains("at least"), "too few clusters for FAT32: {err}");

    let fat = Fat::open(&dev);
    fat.set(&dev, 120_000, fat.eoc());
    assert!(plan_resize(&dev, 40 * MIB).unwrap_err().to_string().contains("errors"), "a lost cluster past the end");
    fat.set(&dev, 120_000, 0);

    fat.set(&dev, 1, 0x07FF_FFFF);
    assert!(plan_resize(&dev, 40 * MIB).unwrap_err().to_string().contains("not closed cleanly"));

    let full = MemDisk::new(vec![0; (16 * MIB) as usize], 512);
    format_fat(&full, false, &opts()).unwrap();
    let fat = Fat::open(&full);
    let clusters: Vec<u32> = (2..2 + (12 * MIB / fat.cluster) as u32).collect();
    fat.file(&full, &[], "BIG.BIN", &data(9, 12 * MIB as usize), &clusters);
    assert!(plan_resize(&full, 8 * MIB).unwrap_err().to_string().contains("free space"));
}

// ---- exFAT ----

struct Ex {
    cluster: u64,
    fat_at: u64,
    heap: u64,
    clusters: u32,
    root: u32,
}

fn name_hash(name: &str) -> u16 {
    name.to_uppercase()
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .fold(0u16, |h, b| h.rotate_right(1).wrapping_add(b as u16))
}

impl Ex {
    fn open(dev: &dyn BlockDevice) -> Self {
        let bs = dev.read_vec(0, 512).unwrap();
        let bps = 1u64 << bs[108];
        Self {
            cluster: bps << bs[109],
            fat_at: u32_at(&bs, 80) as u64 * bps,
            heap: u32_at(&bs, 88) as u64 * bps,
            clusters: u32_at(&bs, 92),
            root: u32_at(&bs, 96),
        }
    }

    fn at(&self, c: u32) -> u64 {
        self.heap + (c as u64 - 2) * self.cluster
    }

    fn get(&self, dev: &dyn BlockDevice, c: u32) -> u32 {
        u32_at(&dev.read_vec(self.fat_at + c as u64 * 4, 4).unwrap(), 0)
    }

    fn set(&self, dev: &dyn BlockDevice, c: u32, v: u32) {
        dev.write_at(self.fat_at + c as u64 * 4, &v.to_le_bytes()).unwrap();
    }

    fn follow(&self, dev: &dyn BlockDevice, first: u32, count: u64) -> Vec<u32> {
        let mut out = vec![first];
        while (out.len() as u64) < count {
            let next = self.get(dev, *out.last().unwrap());
            assert!(next >= 2 && next < self.clusters + 2, "chain leaves the volume");
            out.push(next);
        }
        out
    }

    /// The allocation bitmap's entry offset in the root, and its clusters.
    fn bitmap(&self, dev: &dyn BlockDevice) -> (u64, Vec<u32>) {
        let at = (0..self.cluster / 32)
            .map(|i| self.at(self.root) + i * 32)
            .find(|&at| dev.read_vec(at, 1).unwrap()[0] == 0x81)
            .unwrap();
        let e = dev.read_vec(at, 32).unwrap();
        (at, self.follow(dev, u32_at(&e, 20), u64_at(&e, 24).div_ceil(self.cluster)))
    }

    fn mark(&self, dev: &dyn BlockDevice, c: u32) {
        let (_, map) = self.bitmap(dev);
        let bit = (c - 2) as u64;
        let at = self.at(map[(bit / 8 / self.cluster) as usize]) + bit / 8 % self.cluster;
        let byte = dev.read_vec(at, 1).unwrap()[0] | 1 << (bit % 8);
        dev.write_at(at, &[byte]).unwrap();
    }

    /// Adds an entry set to the directory in `dir` for a file of `len` bytes, or a directory when `len` is `None`.
    fn entry(&self, dev: &dyn BlockDevice, dir: &[u32], name: &str, clusters: &[u32], len: Option<u64>, nofat: bool) {
        let attr: u16 = if len.is_some() { 0x20 } else { 0x10 };
        let len = len.unwrap_or(clusters.len() as u64 * self.cluster);
        let units: Vec<u16> = name.encode_utf16().collect();
        let names = units.len().div_ceil(15);
        let mut set = vec![0u8; 32 * (2 + names)];
        set[0] = 0x85;
        set[1] = 1 + names as u8;
        set[4..6].copy_from_slice(&attr.to_le_bytes());
        set[32] = 0xC0;
        set[33] = if clusters.is_empty() { 0 } else { 1 | (nofat as u8) << 1 };
        set[35] = units.len() as u8;
        set[36..38].copy_from_slice(&name_hash(name).to_le_bytes());
        set[40..48].copy_from_slice(&len.to_le_bytes());
        set[52..56].copy_from_slice(&clusters.first().copied().unwrap_or(0).to_le_bytes());
        set[56..64].copy_from_slice(&len.to_le_bytes());
        for (i, u) in units.iter().enumerate() {
            let at = 64 + (i / 15) * 32;
            set[at] = 0xC1;
            set[at + 2 + (i % 15) * 2..at + 4 + (i % 15) * 2].copy_from_slice(&u.to_le_bytes());
        }
        let sum = set_checksum(&set);
        set[2..4].copy_from_slice(&sum.to_le_bytes());

        let slots: Vec<u64> =
            dir.iter().flat_map(|&c| (0..self.cluster / 32).map(move |i| self.at(c) + i * 32)).collect();
        let first = slots.iter().position(|&s| dev.read_vec(s, 1).unwrap()[0] == 0).expect("a free slot");
        for (k, e) in set.chunks(32).enumerate() {
            dev.write_at(slots[first + k], e).unwrap();
        }
        for &c in clusters {
            self.mark(dev, c);
        }
        if !nofat && !clusters.is_empty() {
            for w in clusters.windows(2) {
                self.set(dev, w[0], w[1]);
            }
            self.set(dev, *clusters.last().unwrap(), 0xFFFF_FFFF);
        }
    }

    fn file(&self, dev: &dyn BlockDevice, dir: &[u32], name: &str, bytes: &[u8], clusters: &[u32], nofat: bool) {
        for (piece, &c) in bytes.chunks(self.cluster as usize).zip(clusters) {
            dev.write_at(self.at(c), piece).unwrap();
        }
        self.entry(dev, dir, name, clusters, Some(bytes.len() as u64), nofat);
    }

    fn mkdir(&self, dev: &dyn BlockDevice, dir: &[u32], name: &str, clusters: &[u32], nofat: bool) {
        for &c in clusters {
            dev.fill(self.at(c), self.cluster, 0).unwrap();
        }
        self.entry(dev, dir, name, clusters, None, nofat);
    }

    /// Reads all files, checks every entry set's checksum, and checks that the bitmap marks exactly the clusters in
    /// use and that the boot region's checksum and backup are right.
    fn check(dev: &dyn BlockDevice) -> Tree {
        let ex = Self::open(dev);
        let mut tree = Tree::new();
        let root: Vec<u32> = {
            let mut c = vec![ex.root];
            while ex.get(dev, *c.last().unwrap()) != 0xFFFF_FFFF {
                c.push(ex.get(dev, *c.last().unwrap()));
            }
            c
        };
        let mut used: BTreeSet<u32> = root.iter().copied().collect();
        let mut queue = vec![(String::new(), root)];
        while let Some((path, dir)) = queue.pop() {
            let bytes: Vec<u8> =
                dir.iter().flat_map(|&c| dev.read_vec(ex.at(c), ex.cluster as usize).unwrap()).collect();
            let mut at = 0;
            while at < bytes.len() && bytes[at] != 0 {
                let e = &bytes[at..at + 32];
                match e[0] {
                    0x81 | 0x82 => {
                        used.extend(ex.follow(dev, u32_at(e, 20), u64_at(e, 24).div_ceil(ex.cluster)));
                    }
                    0x85 => {
                        let end = at + 32 * (e[1] as usize + 1);
                        let set = &bytes[at..end];
                        assert_eq!(u16_at(set, 2), set_checksum(set), "checksum of the set at {at} in {path}");
                        let (flags, len, first) = (set[33], u64_at(set, 56), u32_at(set, 52));
                        let count = len.div_ceil(ex.cluster);
                        let clusters: Vec<u32> = match (flags & 1, flags & 2) {
                            (0, _) => Vec::new(),
                            (_, 2) => (first..first + count as u32).collect(),
                            _ => ex.follow(dev, first, count),
                        };
                        used.extend(&clusters);
                        let units: Vec<u16> = set[64..]
                            .chunks(32)
                            .flat_map(|n| n[2..32].chunks(2).map(|u| u16::from_le_bytes([u[0], u[1]])))
                            .take(set[35] as usize)
                            .collect();
                        let name = String::from_utf16(&units).unwrap();
                        let mut content: Vec<u8> = clusters
                            .iter()
                            .flat_map(|&c| dev.read_vec(ex.at(c), ex.cluster as usize).unwrap())
                            .collect();
                        content.truncate(len as usize);
                        if u16_at(set, 4) & 0x10 != 0 {
                            tree.insert(format!("{path}/{name}/"), Vec::new());
                            queue.push((format!("{path}/{name}"), clusters));
                        } else {
                            tree.insert(format!("{path}/{name}"), content);
                        }
                        at = end;
                        continue;
                    }
                    _ => {}
                }
                at += 32;
            }
        }
        assert!(used.iter().all(|&c| c < ex.clusters + 2));
        let (_, map) = ex.bitmap(dev);
        let map: Vec<u8> = map.iter().flat_map(|&c| dev.read_vec(ex.at(c), ex.cluster as usize).unwrap()).collect();
        let marked: BTreeSet<u32> =
            (2..ex.clusters + 2).filter(|&c| map[(c - 2) as usize / 8] & 1 << ((c - 2) % 8) != 0).collect();
        assert_eq!(marked, used, "clusters the bitmap marks and clusters in use");

        let region = dev.read_vec(0, 12 * 512).unwrap();
        let sum = exfat_checksum(&region[..11 * 512], &[106, 107, 112]);
        assert_eq!(u32_at(&region, 11 * 512), sum, "boot region checksum");
        assert!(region == dev.read_vec(12 * 512, 12 * 512).unwrap(), "backup boot region");
        let info = probe(dev).unwrap();
        assert_eq!(info.used_bytes, Some(used.len() as u64 * ex.cluster));
        tree
    }
}

/// An exFAT volume with files past cluster `high`, both chained and contiguous, and a contiguous subdirectory
/// past it.
fn exfat_volume(mib: u64, disk_mib: u64, high: u32) -> MemDisk {
    let disk = MemDisk::new(vec![0; (disk_mib * MIB) as usize], 512);
    let dev = Slice::new(&disk, 0, mib * MIB);
    format_exfat(&dev, &opts()).unwrap();
    let ex = Ex::open(&dev);
    let root = [ex.root];
    ex.file(&dev, &root, "low.bin", &data(1, 9000), &[20, 21, 22], false);
    ex.file(&dev, &root, "chained.bin", &data(2, 10_000), &[high + 3, 23, high + 1], false);
    ex.file(&dev, &root, "a file with a long name.dat", &data(3, 12_000), &[high + 10, high + 11, high + 12], true);
    ex.file(&dev, &root, "empty", &[], &[], false);
    ex.mkdir(&dev, &root, "Folder", &[high + 20, high + 21], true);
    ex.file(&dev, &[high + 20, high + 21], "inside.txt", b"inside", &[high + 30], false);
    ex.mkdir(&dev, &[high + 20, high + 21], "Nested", &[24], false);
    ex.file(&dev, &[24], "deep.bin", &data(4, 5000), &[high + 40, high + 41], true);
    disk
}

#[test]
fn exfat_shrinks_moving_chained_and_contiguous_files() {
    let disk = exfat_volume(64, 64, 15_000);
    let before = Ex::check(&Slice::new(&disk, 0, 64 * MIB));
    assert_eq!(before.len(), 8);
    let plan = resize(&disk, 64 * MIB, 32 * MIB);
    assert!(plan.shift.is_none());
    assert_eq!(Ex::check(&Slice::new(&disk, 0, 32 * MIB)), before);
    assert!(Ex::open(&Slice::new(&disk, 0, 32 * MIB)).clusters < 15_000);
}

#[test]
fn exfat_grows_moving_its_heap_and_growing_its_bitmap() {
    let disk = exfat_volume(64, 200, 15_000);
    let before = Ex::check(&Slice::new(&disk, 0, 64 * MIB));
    let plan = resize(&disk, 64 * MIB, 200 * MIB);
    assert!(plan.shift.is_some(), "the FAT no longer fits before the heap");
    let dev = Slice::new(&disk, 0, 200 * MIB);
    assert_eq!(Ex::check(&dev), before);
    let ex = Ex::open(&dev);
    assert!(ex.clusters as u64 * ex.cluster > 190 * MIB);
    assert!(ex.bitmap(&dev).1.len() > 1, "a larger bitmap");
}

#[test]
fn exfat_refuses_a_dirty_volume() {
    let disk = exfat_volume(64, 64, 15_000);
    let dev = Slice::new(&disk, 0, 64 * MIB);
    let mut boot = dev.read_vec(0, 512).unwrap();
    boot[106] |= 2;
    dev.write_at(0, &boot).unwrap();
    assert!(plan_resize(&dev, 32 * MIB).unwrap_err().to_string().contains("not closed cleanly"));
}

#[test]
fn the_planner_check_is_conservative() {
    let disk = fat_volume(64, 64, true, 110_000);
    let info = probe(&Slice::new(&disk, 0, 64 * MIB)).unwrap();
    assert!(check_resize(&info, 64 * MIB, 40 * MIB).is_ok());
    assert!(check_resize(&info, 64 * MIB, 33 * MIB).is_err(), "too few clusters for FAT32");
    let full = FsInfo { kind: FsKind::Fat16, total_bytes: Some(10 * MIB), used_bytes: Some(8 * MIB), ..info.clone() };
    assert!(check_resize(&full, 10 * MIB, 6 * MIB).unwrap_err().contains("holds"));
    let ntfs = FsInfo { kind: FsKind::Ntfs, ..info };
    assert!(check_resize(&ntfs, 64 * MIB, 40 * MIB).is_err());
}
