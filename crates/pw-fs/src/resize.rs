//! Resizes FAT12, FAT16, FAT32 and exFAT file systems. Planning only reads: the plan lists what to copy and write,
//! and the caller applies it under a journal, so that a resize cut short can be finished later.

use std::io;

use pw_core::{BlockDevice, MIB, human_size, u16_at, u32_at, u64_at};

use crate::{
    FsInfo, FsKind,
    format::{EXFAT_BOOT_REGION, exfat_checksum, put16, put32, put64},
    probe,
};

const ERRORS: &str = "The file system has errors. Check it with \"Check file system\", then try again.";
const DIRTY: &str = "The file system was not closed cleanly. Check it with \"Check file system\", then try again.";
const NO_ROOM: &str = "The file system does not have enough free space to become this small.";

/// One write of a resize, at a byte offset from the start of the partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Patch {
    Write {
        at: u64,
        bytes: Vec<u8>,
    },
    Zero {
        at: u64,
        len: u64,
    },
    /// Copies `len` bytes from `from` to `to`. The two ranges never overlap.
    Copy {
        from: u64,
        to: u64,
        len: u64,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResizePlan {
    /// Clusters to copy into free space first, as `(from, to, len)`. Nothing refers to the copies until the patches
    /// are written, so stopping before then leaves the file system as it was.
    pub relocate: Vec<(u64, u64, u64)>,
    /// When the FAT grows into the data area, the data area moves further on: `len` bytes from `from` to `to`.
    pub shift: Option<(u64, u64, u64)>,
    /// Writes that switch the file system to its new size, in order. Writing them twice does no harm.
    pub patches: Vec<Patch>,
}

fn refuse(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn errors() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, ERRORS)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flavor {
    Fat12,
    Fat16,
    Fat32,
    ExFat,
}

impl Flavor {
    fn of(kind: FsKind) -> Option<Self> {
        match kind {
            FsKind::Fat12 => Some(Self::Fat12),
            FsKind::Fat16 => Some(Self::Fat16),
            FsKind::Fat32 => Some(Self::Fat32),
            FsKind::ExFat => Some(Self::ExFat),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Fat12 => "FAT12",
            Self::Fat16 => "FAT16",
            Self::Fat32 => "FAT32",
            Self::ExFat => "exFAT",
        }
    }

    fn eoc(self) -> u32 {
        match self {
            Self::Fat12 => 0xFFF,
            Self::Fat16 => 0xFFFF,
            Self::Fat32 => 0x0FFF_FFFF,
            Self::ExFat => 0xFFFF_FFFF,
        }
    }

    /// The value marking a bad cluster; the values above it end a chain.
    fn bad(self) -> u32 {
        self.eoc() - 8
    }

    /// The cluster counts this FAT variant is defined for.
    fn clusters(self) -> (u64, u64) {
        match self {
            Self::Fat12 => (1, 4084),
            Self::Fat16 => (4085, 65_524),
            Self::Fat32 => (65_525, 0x0FFF_FFF5),
            Self::ExFat => (1, 0xFFFF_FFF5),
        }
    }

    fn check_clusters(self, clusters: u64, cluster: u64) -> io::Result<()> {
        let (min, max) = self.clusters();
        let size = |n: u64| human_size(n * cluster);
        if clusters > max {
            return Err(refuse(format!(
                "A {} file system with {} clusters holds at most {}, so the partition cannot be this large.",
                self.name(),
                human_size(cluster),
                size(max)
            )));
        }
        if clusters < min {
            return Err(refuse(format!(
                "A {} file system with {} clusters needs at least {}, so the partition cannot be this small.",
                self.name(),
                human_size(cluster),
                size(min)
            )));
        }
        Ok(())
    }
}

/// Checks, from what `probe` found, whether a FAT or exFAT file system can fill a partition of `new_size` bytes,
/// and returns its new capacity. The exact check reads the disk when the change runs; this one errs on the safe side.
pub fn check_resize(info: &FsInfo, old_size: u64, new_size: u64) -> Result<u64, String> {
    let flavor = Flavor::of(info.kind)
        .ok_or_else(|| format!("Partition Witch cannot resize {} file systems.", info.kind.name()))?;
    let (Some(cluster), Some(total), Some(used)) = (info.cluster_size, info.total_bytes, info.used_bytes) else {
        return Err("The file system's layout is not known yet. Apply the pending changes first.".into());
    };
    let cluster = cluster as u64;
    // A shrink keeps the FAT, so this is exact or one cluster short; a grow can only lose clusters to a larger FAT.
    let clusters = new_size.saturating_sub(old_size.saturating_sub(total)) / cluster;
    if clusters * cluster < used {
        return Err(format!("The file system holds {}, so the partition must be larger.", human_size(used)));
    }
    flavor.check_clusters(clusters, cluster).map_err(|e| e.to_string())?;
    Ok(clusters * cluster)
}

/// Plans giving the FAT or exFAT file system on `dev` (one partition) a partition of `new_size` bytes. When growing,
/// the plan writes past the end of `dev`, into the space the partition is about to gain.
pub fn plan_resize(dev: &dyn BlockDevice, new_size: u64) -> io::Result<ResizePlan> {
    let kind = probe(dev)?.kind;
    match Flavor::of(kind) {
        Some(Flavor::ExFat) => plan_exfat(dev, new_size),
        Some(_) => plan_fat(dev, new_size),
        None => Err(refuse(format!("Partition Witch cannot resize {} file systems.", kind.name()))),
    }
}

/// Writes the patches of a plan.
pub fn apply_patches(dev: &dyn BlockDevice, patches: &[Patch]) -> io::Result<()> {
    for patch in patches {
        match patch {
            Patch::Write { at, bytes } => dev.write_at(*at, bytes)?,
            Patch::Zero { at, len } => dev.fill(*at, *len, 0)?,
            Patch::Copy { from, to, len } => {
                let mut done = 0;
                while done < *len {
                    let n = (len - done).min(4 * MIB);
                    dev.write_at(to + done, &dev.read_vec(from + done, n as usize)?)?;
                    done += n;
                }
            }
        }
    }
    Ok(())
}

struct Bits(Vec<u64>);

impl Bits {
    fn new(len: u64) -> Self {
        Self(vec![0; len.div_ceil(64) as usize])
    }

    fn get(&self, i: u32) -> bool {
        self.0.get(i as usize / 64).is_some_and(|w| w & (1 << (i % 64)) != 0)
    }

    fn set(&mut self, i: u32, on: bool) {
        let w = &mut self.0[i as usize / 64];
        if on {
            *w |= 1 << (i % 64);
        } else {
            *w &= !(1 << (i % 64));
        }
    }
}

struct FatTable {
    flavor: Flavor,
    bytes: Vec<u8>,
}

impl FatTable {
    fn get(&self, n: u32) -> u32 {
        let n = n as usize;
        match self.flavor {
            Flavor::Fat12 => {
                let v = u16_at(&self.bytes, n + n / 2) as u32;
                if n & 1 == 1 { v >> 4 } else { v & 0xFFF }
            }
            Flavor::Fat16 => u16_at(&self.bytes, n * 2) as u32,
            Flavor::Fat32 => u32_at(&self.bytes, n * 4) & 0x0FFF_FFFF,
            Flavor::ExFat => u32_at(&self.bytes, n * 4),
        }
    }

    fn set(&mut self, n: u32, v: u32) {
        let (n, b) = (n as usize, &mut self.bytes);
        match self.flavor {
            Flavor::Fat12 => {
                let i = n + n / 2;
                if n & 1 == 1 {
                    b[i] = (b[i] & 0x0F) | ((v as u8 & 0x0F) << 4);
                    b[i + 1] = (v >> 4) as u8;
                } else {
                    b[i] = v as u8;
                    b[i + 1] = (b[i + 1] & 0xF0) | ((v >> 8) as u8 & 0x0F);
                }
            }
            Flavor::Fat16 => put16(b, n * 2, v as u16),
            // The top four bits are reserved and must be kept.
            Flavor::Fat32 => {
                let reserved = u32_at(b, n * 4) & 0xF000_0000;
                put32(b, n * 4, reserved | (v & 0x0FFF_FFFF));
            }
            Flavor::ExFat => put32(b, n * 4, v),
        }
    }
}

/// Something on disk that holds the first cluster of an allocation.
enum Ref {
    /// A FAT directory entry at byte `at` of directory `dir`.
    Fat { dir: usize, at: usize },
    /// An exFAT entry whose first cluster is at `at + 20`. `set` starts its entry set when the set has a checksum;
    /// `flags` is the byte holding its NoFatChain flag, if it has one.
    ExFat { dir: usize, at: usize, set: Option<usize>, flags: Option<usize> },
    /// The root directory's cluster in the boot sector.
    Boot,
}

/// The clusters of one file, directory or system file, in order.
struct Alloc {
    old: Vec<u32>,
    new: Vec<u32>,
    /// exFAT's NoFatChain: the clusters are consecutive and the FAT does not list them.
    was_contiguous: bool,
    contiguous: bool,
    refs: Vec<Ref>,
}

impl Alloc {
    fn changed(&self) -> bool {
        self.new != self.old || self.contiguous != self.was_contiguous
    }
}

enum Place {
    /// The fixed root directory of FAT12 and FAT16, between the FATs and the data area.
    Root,
    Alloc(usize),
}

struct Dir {
    place: Place,
    old: Vec<u8>,
    bytes: Vec<u8>,
}

struct Model {
    flavor: Flavor,
    bps: u64,
    cluster: u64,
    /// The cluster count before the resize.
    clusters: u32,
    /// Byte offset of cluster 2 before the resize.
    data_start: u64,
    fat: FatTable,
    allocs: Vec<Alloc>,
    dirs: Vec<Dir>,
    owned: Bits,
}

impl Model {
    fn new(flavor: Flavor, bps: u64, cluster: u64, clusters: u32, data_start: u64, fat: Vec<u8>) -> Self {
        Self {
            flavor,
            bps,
            cluster,
            clusters,
            data_start,
            fat: FatTable { flavor, bytes: fat },
            allocs: Vec::new(),
            dirs: Vec::new(),
            owned: Bits::new(clusters as u64 + 2),
        }
    }

    fn valid(&self, c: u32) -> bool {
        c >= 2 && (c as u64) < self.clusters as u64 + 2
    }

    /// Follows the FAT from `first`, for `count` clusters or to the end of the chain.
    fn chain(&self, first: u32, count: Option<u64>) -> io::Result<Vec<u32>> {
        let mut out = Vec::new();
        let mut c = first;
        loop {
            if !self.valid(c) || out.len() > self.clusters as usize {
                return Err(errors());
            }
            out.push(c);
            if count.is_some_and(|n| out.len() as u64 >= n) {
                return Ok(out);
            }
            c = self.fat.get(c);
            if c > self.flavor.bad() {
                return match count {
                    Some(_) => Err(errors()),
                    None => Ok(out),
                };
            }
        }
    }

    /// Records an allocation, refusing clusters that another one already uses.
    fn add(&mut self, old: Vec<u32>, contiguous: bool, refs: Vec<Ref>) -> io::Result<usize> {
        for &c in &old {
            if self.owned.get(c) {
                return Err(errors());
            }
            self.owned.set(c, true);
        }
        let new = old.clone();
        self.allocs.push(Alloc { old, new, was_contiguous: contiguous, contiguous, refs });
        Ok(self.allocs.len() - 1)
    }

    fn read(&self, dev: &dyn BlockDevice, clusters: &[u32]) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(clusters.len() * self.cluster as usize);
        let mut i = 0;
        while i < clusters.len() {
            let mut run = 1;
            while i + run < clusters.len() && clusters[i + run] == clusters[i] + run as u32 && run < 64 {
                run += 1;
            }
            let at = self.data_start + (clusters[i] as u64 - 2) * self.cluster;
            out.extend(dev.read_vec(at, run * self.cluster as usize)?);
            i += run;
        }
        Ok(out)
    }

    /// Gives every allocation with a cluster at or past `limit` free clusters below it instead, and returns the
    /// clusters to copy as `(old, new)`.
    fn relocate(&mut self, limit: u32, pool: &mut Pool) -> io::Result<Vec<(u32, u32)>> {
        let mut moves = Vec::new();
        for a in &mut self.allocs {
            for i in 0..a.old.len() {
                if a.old[i] >= limit {
                    a.new[i] = pool.take()?;
                    moves.push((a.old[i], a.new[i]));
                }
            }
            a.contiguous = a.was_contiguous && a.new.windows(2).all(|w| w[1] == w[0] + 1);
        }
        Ok(moves)
    }

    fn write_chains(&mut self) {
        let eoc = self.flavor.eoc();
        for a in self.allocs.iter().filter(|a| a.changed()) {
            for &c in &a.old {
                self.fat.set(c, 0);
            }
            if !a.contiguous {
                for w in a.new.windows(2) {
                    self.fat.set(w[0], w[1]);
                }
                self.fat.set(*a.new.last().unwrap(), eoc);
            }
        }
    }

    /// Points everything that refers to a changed allocation at its new first cluster, and returns the root
    /// directory's new cluster if it moved.
    fn update_refs(&mut self) -> Option<u32> {
        let Self { allocs, dirs, flavor, .. } = self;
        let mut root = None;
        let mut sets = Vec::new();
        for a in allocs.iter().filter(|a| a.changed()) {
            let first = a.new[0];
            for r in &a.refs {
                match *r {
                    Ref::Fat { dir, at } => {
                        let b = &mut dirs[dir].bytes;
                        put16(b, at + 26, first as u16);
                        if *flavor == Flavor::Fat32 {
                            put16(b, at + 20, (first >> 16) as u16);
                        }
                    }
                    Ref::ExFat { dir, at, set, flags } => {
                        let b = &mut dirs[dir].bytes;
                        put32(b, at + 20, first);
                        if let Some(f) = flags {
                            b[f] = if a.contiguous { b[f] | 2 } else { b[f] & !2 };
                        }
                        sets.extend(set.map(|s| (dir, s)));
                    }
                    Ref::Boot => root = Some(first),
                }
            }
        }
        for (dir, s) in sets {
            let b = &mut dirs[dir].bytes;
            let len = 32 * (b[s + 1] as usize + 1);
            let sum = set_checksum(&b[s..s + len]);
            put16(b, s + 2, sum);
        }
        root
    }

    /// Writes for the directories that changed, with clusters at `data_start` and a FAT12/16 root at `root_at`.
    fn dir_patches(&self, data_start: u64, root_at: u64) -> Vec<Patch> {
        let mut out = Vec::new();
        for d in self.dirs.iter().filter(|d| d.bytes != d.old) {
            match d.place {
                Place::Root => out.extend(diff_writes(root_at, &d.old, &d.bytes, self.bps)),
                Place::Alloc(a) => {
                    let unit = self.cluster as usize;
                    for (k, (old, new)) in d.old.chunks(unit).zip(d.bytes.chunks(unit)).enumerate() {
                        if old != new {
                            let at = data_start + (self.allocs[a].new[k] as u64 - 2) * self.cluster;
                            out.push(Patch::Write { at, bytes: new.to_vec() });
                        }
                    }
                }
            }
        }
        out
    }

    /// Copies for the moved clusters, merged into runs.
    fn copies(&self, moves: &[(u32, u32)], data_start: u64) -> Vec<(u64, u64, u64)> {
        let at = |start: u64, c: u32| start + (c as u64 - 2) * self.cluster;
        let mut out: Vec<(u64, u64, u64)> = Vec::new();
        for &(old, new) in moves {
            let (from, to) = (at(self.data_start, old), at(data_start, new));
            match out.last_mut() {
                Some((f, t, len)) if *f + *len == from && *t + *len == to && *len < 4 * MIB => *len += self.cluster,
                _ => out.push((from, to, self.cluster)),
            }
        }
        out
    }
}

/// Free clusters below the new end, handed out from the lowest.
struct Pool {
    free: Bits,
    limit: u32,
    next: u32,
}

impl Pool {
    fn new(limit: u32, free: impl Fn(u32) -> bool) -> Self {
        let mut bits = Bits::new(limit as u64);
        for c in 2..limit {
            if free(c) {
                bits.set(c, true);
            }
        }
        Self { free: bits, limit, next: 2 }
    }

    fn take(&mut self) -> io::Result<u32> {
        while self.next < self.limit {
            let c = self.next;
            self.next += 1;
            if self.free.get(c) {
                self.free.set(c, false);
                return Ok(c);
            }
        }
        Err(refuse(NO_ROOM))
    }
}

fn set_checksum(entries: &[u8]) -> u16 {
    entries
        .iter()
        .enumerate()
        .filter(|(i, _)| !matches!(i, 2 | 3))
        .fold(0u16, |sum, (_, &b)| sum.rotate_right(1).wrapping_add(b as u16))
}

/// Writes for the `unit`-sized pieces of `new` that differ from `old`, merging neighbours.
fn diff_writes(at: u64, old: &[u8], new: &[u8], unit: u64) -> Vec<Patch> {
    let mut out: Vec<Patch> = Vec::new();
    for (i, (a, b)) in old.chunks(unit as usize).zip(new.chunks(unit as usize)).enumerate() {
        if a == b {
            continue;
        }
        let offset = at + i as u64 * unit;
        match out.last_mut() {
            Some(Patch::Write { at, bytes }) if *at + bytes.len() as u64 == offset => bytes.extend_from_slice(b),
            _ => out.push(Patch::Write { at: offset, bytes: b.to_vec() }),
        }
    }
    out
}

/// The number of clusters from cluster 2 up to and including the last one `used`.
fn used_extent(clusters: u32, used: impl Fn(u32) -> bool) -> u64 {
    (2..clusters + 2).rev().find(|&c| used(c)).map_or(0, |c| c as u64 - 1)
}

fn plan_fat(dev: &dyn BlockDevice, new_size: u64) -> io::Result<ResizePlan> {
    let head = dev.read_vec(0, 512)?;
    let bps = u16_at(&head, 11) as u64;
    let bs = dev.read_vec(0, bps as usize)?;
    let spc = bs[13] as u64;
    let reserved = u16_at(&bs, 14) as u64;
    let nf = bs[16] as u64;
    let root_sectors = (u16_at(&bs, 17) as u64 * 32).div_ceil(bps);
    let f = match u16_at(&bs, 22) {
        0 => u32_at(&bs, 36) as u64,
        n => n as u64,
    };
    let total = match u16_at(&bs, 19) {
        0 => u32_at(&bs, 32) as u64,
        n => n as u64,
    };
    let n = (total - (reserved + nf * f + root_sectors)) / spc;
    let flavor = match n {
        0..4085 => Flavor::Fat12,
        4085..65_525 => Flavor::Fat16,
        _ => Flavor::Fat32,
    };
    let fat32 = flavor == Flavor::Fat32;
    if fat32 && u16_at(&bs, 40) & 0x80 != 0 {
        return Err(refuse("This FAT32 volume does not keep its FATs identical, so it cannot be resized."));
    }
    if bs[if fat32 { 65 } else { 37 }] & 1 != 0 {
        return Err(refuse(DIRTY));
    }
    let cluster = bps * spc;
    let new_total = new_size / bps;
    if new_total > u32::MAX as u64 {
        return Err(refuse("FAT cannot use a partition this large."));
    }

    // A larger FAT pushes the data area along by whole clusters, so the data area stays aligned as it was.
    let bits = match flavor {
        Flavor::Fat12 => 12,
        Flavor::Fat16 => 16,
        _ => 32,
    };
    let mut f2 = f;
    let n2 = loop {
        let meta = reserved + nf * f2 + root_sectors;
        if meta >= new_total {
            return Err(refuse("The partition would be too small to hold the file system's own structures."));
        }
        let n2 = (new_total - meta) / spc;
        let need = ((n2 + 2) * bits).div_ceil(8).div_ceil(bps);
        if need <= f2 {
            break n2;
        }
        f2 = need;
        while !(nf * (f2 - f)).is_multiple_of(spc) {
            f2 += 1;
        }
    };
    flavor.check_clusters(n2, cluster)?;

    let fat_start = reserved * bps;
    let old_fat = dev.read_vec(fat_start, (f * bps) as usize)?;
    let mut m = Model::new(flavor, bps, cluster, n as u32, (reserved + nf * f + root_sectors) * bps, old_fat.clone());
    let clean = match flavor {
        Flavor::Fat16 => m.fat.get(1) & 0xC000 == 0xC000,
        Flavor::Fat32 => m.fat.get(1) & 0x0C00_0000 == 0x0C00_0000,
        _ => true,
    };
    if !clean {
        return Err(refuse(DIRTY));
    }
    let root_at = fat_start + nf * f * bps;
    walk_fat(&mut m, dev, root_at, root_sectors * bps, u32_at(&bs, 44))?;

    let (n, n2) = (n as u32, n2 as u32);
    let limit = n2 + 2;
    let used = |c: u32| m.fat.get(c) != 0;
    if (limit..n + 2).any(|c| used(c) && m.fat.get(c) != flavor.bad() && !m.owned.get(c)) {
        return Err(errors());
    }
    let extent = used_extent(n, used);
    let mut pool = Pool::new(limit, |c| c >= n + 2 || !used(c));
    let moves = m.relocate(limit, &mut pool)?;
    m.fat.bytes.resize((f2 * bps) as usize, 0);
    m.write_chains();
    for c in n2.min(n) + 2..n2.max(n) + 2 {
        m.fat.set(c, 0);
    }
    let root = m.update_refs();

    let mut boot = bs.clone();
    if f2 != f {
        if u16_at(&bs, 22) != 0 {
            put16(&mut boot, 22, f2 as u16);
        } else {
            put32(&mut boot, 36, f2 as u32);
        }
    }
    if u16_at(&bs, 19) != 0 && new_total < 0x10000 {
        put16(&mut boot, 19, new_total as u16);
    } else {
        put16(&mut boot, 19, 0);
        put32(&mut boot, 32, new_total as u32);
    }
    if let Some(root) = root {
        put32(&mut boot, 44, root);
    }
    let mut patches = vec![Patch::Write { at: 0, bytes: boot.clone() }];
    let backup = u16_at(&bs, 50) as u64;
    let has_backup = fat32 && backup != 0 && backup < reserved;
    if has_backup {
        patches.push(Patch::Write { at: backup * bps, bytes: boot });
    }
    let info_sector = u16_at(&bs, 48) as u64;
    if fat32 && info_sector != 0 && info_sector < reserved {
        let mut info = dev.read_vec(info_sector * bps, bps as usize)?;
        if u32_at(&info, 0) == 0x4161_5252 && u32_at(&info, 484) == 0x6141_7272 {
            put32(&mut info, 488, (2..limit).filter(|&c| m.fat.get(c) == 0).count() as u32);
            put32(&mut info, 492, 0xFFFF_FFFF);
            patches.push(Patch::Write { at: info_sector * bps, bytes: info.clone() });
            if has_backup && backup + info_sector < reserved {
                patches.push(Patch::Write { at: (backup + info_sector) * bps, bytes: info });
            }
        }
    }

    let (len, len2) = (f * bps, f2 * bps);
    if len2 > len {
        patches.push(Patch::Zero { at: fat_start + len, len: len2 - len });
    }
    let mut baseline = old_fat;
    baseline.resize(len2 as usize, 0);
    let diffs = diff_writes(fat_start, &baseline, &m.fat.bytes, bps);
    patches.extend(diffs.iter().cloned());
    for k in 1..nf {
        if len2 == len {
            patches.extend(diffs.iter().map(|p| match p {
                Patch::Write { at, bytes } => Patch::Write { at: at + k * len, bytes: bytes.clone() },
                other => other.clone(),
            }));
        } else {
            patches.push(Patch::Copy { from: fat_start, to: fat_start + k * len2, len: len2 });
        }
    }
    let data2 = (reserved + nf * f2 + root_sectors) * bps;
    patches.extend(m.dir_patches(data2, fat_start + nf * len2));

    let shift = (f2 > f).then(|| (root_at, fat_start + nf * len2, root_sectors * bps + extent * cluster));
    Ok(ResizePlan { relocate: m.copies(&moves, data2), shift, patches })
}

fn walk_fat(m: &mut Model, dev: &dyn BlockDevice, root_at: u64, root_len: u64, root_cluster: u32) -> io::Result<()> {
    let fat32 = m.flavor == Flavor::Fat32;
    // Each directory to read, with its own allocation and its parent's, which its "." and ".." entries name.
    let mut queue = Vec::new();
    if fat32 {
        let chain = m.chain(root_cluster, None)?;
        let bytes = m.read(dev, &chain)?;
        let a = m.add(chain, false, vec![Ref::Boot])?;
        m.dirs.push(Dir { place: Place::Alloc(a), old: bytes.clone(), bytes });
        queue.push((0, Some(a), None));
    } else {
        let bytes = dev.read_vec(root_at, root_len as usize)?;
        m.dirs.push(Dir { place: Place::Root, old: bytes.clone(), bytes });
        queue.push((0, None, None));
    }
    while let Some((d, me, parent)) = queue.pop() {
        for at in (0..m.dirs[d].bytes.len()).step_by(32) {
            let e = &m.dirs[d].bytes[at..at + 32];
            let attr = e[11];
            match e[0] {
                0x00 => break,
                0xE5 => continue,
                _ if attr & 0x3F == 0x0F || attr & 0x08 != 0 => continue,
                _ => {}
            }
            let cluster = u16_at(e, 26) as u32 | if fat32 { (u16_at(e, 20) as u32) << 16 } else { 0 };
            if e[0] == b'.' && (&e[1..11] == b"          " || &e[1..11] == b".         ") {
                let named = if e[1] == b'.' { parent } else { me };
                if let Some(a) = named
                    && m.allocs[a].old[0] == cluster
                {
                    m.allocs[a].refs.push(Ref::Fat { dir: d, at });
                }
                continue;
            }
            if cluster == 0 {
                continue;
            }
            let chain = m.chain(cluster, None)?;
            let bytes = if attr & 0x10 != 0 { Some(m.read(dev, &chain)?) } else { None };
            let a = m.add(chain, false, vec![Ref::Fat { dir: d, at }])?;
            if let Some(bytes) = bytes {
                m.dirs.push(Dir { place: Place::Alloc(a), old: bytes.clone(), bytes });
                queue.push((m.dirs.len() - 1, Some(a), me));
            }
        }
    }
    Ok(())
}

fn plan_exfat(dev: &dyn BlockDevice, new_size: u64) -> io::Result<ResizePlan> {
    let head = dev.read_vec(0, 512)?;
    let bps = 1u64 << head[108];
    let spc = 1u64 << head[109];
    let cluster = bps * spc;
    let region_len = EXFAT_BOOT_REGION * bps;
    let mut region = dev.read_vec(0, region_len as usize)?;
    let bs = region[..bps as usize].to_vec();
    let fat_offset = u32_at(&bs, 80) as u64;
    let fat_length = u32_at(&bs, 84) as u64;
    let heap = u32_at(&bs, 88) as u64;
    let n = u32_at(&bs, 92);
    if bs[110] != 1 {
        return Err(refuse("This exFAT volume keeps two FATs, so it cannot be resized."));
    }
    if u16_at(&bs, 106) & 0b110 != 0 {
        return Err(refuse(DIRTY));
    }
    let new_sectors = new_size / bps;

    // A larger FAT that no longer fits before the cluster heap pushes the heap along by whole clusters.
    let (mut fat_len2, mut heap2) = (fat_length, heap);
    let n2 = loop {
        if heap2 >= new_sectors {
            return Err(refuse("The partition would be too small to hold the file system's own structures."));
        }
        let n2 = (new_sectors - heap2) / spc;
        let need = ((n2 + 2) * 4).div_ceil(bps);
        if need <= fat_len2 {
            break n2;
        }
        fat_len2 = need;
        if fat_offset + fat_len2 > heap2 {
            heap2 = heap + (fat_offset + fat_len2 - heap).div_ceil(spc) * spc;
        }
    };
    Flavor::ExFat.check_clusters(n2, cluster)?;
    let n2 = n2 as u32;

    let fat_at = fat_offset * bps;
    let old_fat = dev.read_vec(fat_at, (n as usize + 2) * 4)?;
    let mut m = Model::new(Flavor::ExFat, bps, cluster, n, heap * bps, old_fat.clone());
    let (bitmap, bitmap_dir, bitmap_at) = walk_exfat(&mut m, dev, u32_at(&bs, 96))?;
    let map = m.read(dev, &m.allocs[bitmap].old)?;
    if (map.len() as u64) < (n as u64).div_ceil(8) {
        return Err(errors());
    }
    let used = |c: u32| map[(c - 2) as usize / 8] & (1 << ((c - 2) % 8)) != 0;

    let limit = n2 + 2;
    if (limit..n + 2).any(|c| used(c) && !m.owned.get(c)) {
        return Err(errors());
    }
    let extent = used_extent(n, used);
    let mut pool = Pool::new(limit, |c| c >= n + 2 || !used(c));
    let moves = m.relocate(limit, &mut pool)?;

    let map_len = (n2 as u64).div_ceil(8);
    let map_clusters = map_len.div_ceil(cluster) as usize;
    let a = &mut m.allocs[bitmap];
    a.new.truncate(map_clusters);
    while a.new.len() < map_clusters {
        a.new.push(pool.take()?);
    }
    put64(&mut m.dirs[bitmap_dir].bytes, bitmap_at + 24, map_len);

    let mut in_use = Bits::new(limit as u64);
    for c in (2..limit.min(n + 2)).filter(|&c| used(c)) {
        in_use.set(c, true);
    }
    for a in m.allocs.iter().filter(|a| a.changed()) {
        for &c in a.old.iter().filter(|&&c| c < limit) {
            in_use.set(c, false);
        }
        for &c in &a.new {
            in_use.set(c, true);
        }
    }
    let mut new_map = vec![0u8; map_clusters * cluster as usize];
    let mut count = 0u64;
    for c in (2..limit).filter(|&c| in_use.get(c)) {
        new_map[(c - 2) as usize / 8] |= 1 << ((c - 2) % 8);
        count += 1;
    }

    m.fat.bytes.resize((n.max(n2) as usize + 2) * 4, 0);
    m.write_chains();
    let root = m.update_refs();

    let boot = &mut region[..bps as usize];
    put64(boot, 72, new_sectors);
    put32(boot, 84, fat_len2 as u32);
    put32(boot, 88, heap2 as u32);
    put32(boot, 92, n2);
    if let Some(root) = root {
        put32(boot, 96, root);
    }
    boot[112] = (count * 100 / n2 as u64) as u8;
    let checksum = exfat_checksum(&region[..11 * bps as usize], &[106, 107, 112]);
    for at in (11 * bps as usize..region.len()).step_by(4) {
        put32(&mut region, at, checksum);
    }
    let mut patches =
        vec![Patch::Write { at: 0, bytes: region.clone() }, Patch::Write { at: region_len, bytes: region }];

    if n2 > n {
        let from = (n as u64 + 2) * 4;
        patches.push(Patch::Zero { at: fat_at + from, len: fat_len2 * bps - from });
    }
    let mut baseline = old_fat;
    baseline.resize(m.fat.bytes.len(), 0);
    patches.extend(diff_writes(fat_at, &baseline, &m.fat.bytes, bps));
    let data2 = heap2 * bps;
    patches.extend(m.dir_patches(data2, 0));
    for (k, piece) in new_map.chunks(cluster as usize).enumerate() {
        let at = data2 + (m.allocs[bitmap].new[k] as u64 - 2) * cluster;
        patches.push(Patch::Write { at, bytes: piece.to_vec() });
    }

    let shift = (heap2 > heap).then(|| (heap * bps, data2, extent * cluster));
    Ok(ResizePlan { relocate: m.copies(&moves, data2), shift, patches })
}

/// Reads every directory from the root, and returns the allocation of the allocation bitmap, the directory holding
/// its entry and the entry's offset there.
fn walk_exfat(m: &mut Model, dev: &dyn BlockDevice, root: u32) -> io::Result<(usize, usize, usize)> {
    let chain = m.chain(root, None)?;
    let bytes = m.read(dev, &chain)?;
    let a = m.add(chain, false, vec![Ref::Boot])?;
    m.dirs.push(Dir { place: Place::Alloc(a), old: bytes.clone(), bytes });
    let mut bitmap = None;
    let mut queue = vec![0];
    while let Some(d) = queue.pop() {
        let len = m.dirs[d].bytes.len();
        let mut at = 0;
        while at < len {
            let b = &m.dirs[d].bytes;
            let t = b[at];
            if t == 0x00 {
                break;
            }
            if t & 0x80 == 0 || t & 0x40 != 0 || t == 0x83 {
                at += 32;
                continue;
            }
            if matches!(t, 0x81 | 0x82) {
                let (first, size) = (u32_at(b, at + 20), u64_at(b, at + 24));
                let refs = vec![Ref::ExFat { dir: d, at, set: None, flags: None }];
                let found = alloc_exfat(m, first, size, false, refs)?;
                if t == 0x81 && d == 0 && bitmap.is_none() {
                    bitmap = Some((found.ok_or_else(errors)?, d, at));
                }
                at += 32;
                continue;
            }
            // Other critical primary entries are unknown to this version of exFAT, so the volume is left alone.
            if t != 0x85 && t & 0x20 == 0 {
                return Err(refuse(
                    "This exFAT volume uses features Partition Witch does not know, so it cannot be resized.",
                ));
            }
            let end = at + 32 * (b[at + 1] as usize + 1);
            if end > len {
                return Err(errors());
            }
            let is_dir = t == 0x85 && u16_at(b, at + 4) & 0x10 != 0;
            if t != 0x85 && b[at + 4] & 1 != 0 {
                let (first, size, nofat) = (u32_at(b, at + 20), u64_at(b, at + 24), b[at + 4] & 2 != 0);
                let refs = vec![Ref::ExFat { dir: d, at, set: Some(at), flags: Some(at + 4) }];
                alloc_exfat(m, first, size, nofat, refs)?;
            }
            for s in (at + 32..end).step_by(32) {
                let b = &m.dirs[d].bytes;
                let (st, flags) = (b[s], b[s + 1]);
                if st & 0xC0 != 0xC0 || flags & 1 == 0 {
                    continue;
                }
                let (first, size) = (u32_at(b, s + 20), u64_at(b, s + 24));
                let refs = vec![Ref::ExFat { dir: d, at: s, set: Some(at), flags: Some(s + 1) }];
                let found = alloc_exfat(m, first, size, flags & 2 != 0, refs)?;
                if let (true, 0xC0, Some(a)) = (is_dir && s == at + 32, st, found) {
                    let bytes = m.read(dev, &m.allocs[a].old)?;
                    m.dirs.push(Dir { place: Place::Alloc(a), old: bytes.clone(), bytes });
                    queue.push(m.dirs.len() - 1);
                }
            }
            at = end;
        }
    }
    bitmap.ok_or_else(errors)
}

fn alloc_exfat(m: &mut Model, first: u32, size: u64, nofat: bool, refs: Vec<Ref>) -> io::Result<Option<usize>> {
    let count = size.div_ceil(m.cluster);
    if first == 0 || count == 0 {
        return Ok(None);
    }
    let clusters = if nofat {
        let last = first as u64 + count - 1;
        if !m.valid(first) || last >= m.clusters as u64 + 2 {
            return Err(errors());
        }
        (first..=last as u32).collect()
    } else {
        m.chain(first, Some(count))?
    };
    m.add(clusters, nofat, refs).map(Some)
}

#[cfg(test)]
mod tests;
