use std::io;

use pw_core::{BlockDevice, MemDisk, u16_at, u32_at, u64_at, utf16_at};

use crate::{FsInfo, FsKind, Runs, count_set_bits, serial_32};

const RECORD_VOLUME: u64 = 3;
const RECORD_BITMAP: u64 = 6;
const ATTR_VOLUME_NAME: u32 = 0x60;
const ATTR_DATA: u32 = 0x80;
const ATTR_END: u32 = 0xFFFF_FFFF;
const FIXUP_STRIDE: usize = 512;

/// Byte `(offset, len)` extents of a bitmap; `None` offsets are sparse.
type Extents = Vec<(Option<u64>, u64)>;

struct Ntfs {
    cluster_bytes: u64,
    record_bytes: u64,
    mft_start: u64,
    clusters: u64,
}

fn parse(bs: &[u8]) -> Option<Ntfs> {
    let bps = u16_at(bs, 11) as u64;
    let spc = match bs[13] {
        raw if raw > 0x80 => 1u64 << (256 - raw as u32).min(31),
        raw => raw as u64,
    };
    if !matches!(bps, 512 | 1024 | 2048 | 4096) || spc == 0 {
        return None;
    }
    let cluster_bytes = bps * spc;
    let record_bytes = match bs[64] as i8 {
        n if n < 0 => 1u64 << (-n as u32).min(31),
        n => n as u64 * cluster_bytes,
    };
    Some(Ntfs {
        cluster_bytes,
        record_bytes,
        mft_start: u64_at(bs, 48).saturating_mul(cluster_bytes),
        clusters: u64_at(bs, 40) / spc,
    })
}

pub(crate) fn probe(dev: &dyn BlockDevice, bs: &[u8]) -> FsInfo {
    let Some(fs) = parse(bs) else { return FsInfo::kind_only(FsKind::Ntfs) };
    FsInfo {
        kind: FsKind::Ntfs,
        label: fs.label(dev).ok().flatten(),
        serial: Some(serial_32(u32_at(bs, 72))),
        cluster_size: Some(fs.cluster_bytes as u32),
        total_bytes: Some(fs.clusters * fs.cluster_bytes),
        used_bytes: fs
            .bitmap(dev)
            .and_then(|(copy, extents)| count_set_bits(copy.as_ref().map_or(dev, |c| c), &extents, fs.clusters))
            .ok()
            .map(|n| n * fs.cluster_bytes),
    }
}

/// Adds the clusters `$Bitmap` marks as in use, the boot sector among them. Returns where the clusters end.
pub(crate) fn used_ranges(dev: &dyn BlockDevice, bs: &[u8], runs: &mut Runs) -> io::Result<u64> {
    let fs = parse(bs).ok_or_else(|| invalid("bad NTFS boot sector"))?;
    let (copy, extents) = fs.bitmap(dev)?;
    runs.add_bitmap(copy.as_ref().map_or(dev, |c| c), &extents, fs.clusters, 0, fs.cluster_bytes)?;
    Ok(fs.clusters * fs.cluster_bytes)
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

fn apply_fixups(rec: &mut [u8]) -> io::Result<()> {
    let array_at = u16_at(rec, 4) as usize;
    let count = u16_at(rec, 6) as usize;
    if count == 0 || array_at + count * 2 > rec.len() || (count - 1) * FIXUP_STRIDE > rec.len() {
        return Err(invalid("bad update sequence array"));
    }
    let usn = [rec[array_at], rec[array_at + 1]];
    for i in 1..count {
        let end = i * FIXUP_STRIDE;
        if rec[end - 2..end] != usn {
            return Err(invalid("torn MFT record"));
        }
        let saved = array_at + i * 2;
        rec.copy_within(saved..saved + 2, end - 2);
    }
    Ok(())
}

/// The first unnamed attribute of `kind` in an MFT record, from its header to its end.
fn find_attribute(rec: &[u8], kind: u32) -> Option<&[u8]> {
    let mut at = u16_at(rec, 20) as usize;
    while at + 16 <= rec.len() {
        let attr_kind = u32_at(rec, at);
        let len = u32_at(rec, at + 4) as usize;
        if attr_kind == ATTR_END || len < 16 || at + len > rec.len() {
            return None;
        }
        if attr_kind == kind && rec[at + 9] == 0 {
            return Some(&rec[at..at + len]);
        }
        at += len;
    }
    None
}

fn resident_value(attr: &[u8]) -> Option<&[u8]> {
    let len = u32_at(attr, 16) as usize;
    let at = u16_at(attr, 20) as usize;
    attr.get(at..at + len)
}

/// Decodes a non-resident attribute's mapping pairs into `(lcn, clusters)`; `None` lcn means sparse.
fn data_runs(attr: &[u8]) -> io::Result<Vec<(Option<u64>, u64)>> {
    let mut at = u16_at(attr, 32) as usize;
    let mut lcn: i64 = 0;
    let mut runs = Vec::new();
    while at < attr.len() && attr[at] != 0 {
        let len_size = (attr[at] & 0x0F) as usize;
        let off_size = (attr[at] >> 4) as usize;
        at += 1;
        if len_size == 0 || len_size > 8 || off_size > 8 || at + len_size + off_size > attr.len() {
            return Err(invalid("bad data run"));
        }
        let mut len_bytes = [0u8; 8];
        len_bytes[..len_size].copy_from_slice(&attr[at..at + len_size]);
        let clusters = u64::from_le_bytes(len_bytes);
        at += len_size;
        if off_size == 0 {
            runs.push((None, clusters));
            continue;
        }
        let sign_fill = if attr[at + off_size - 1] & 0x80 != 0 { 0xFF } else { 0 };
        let mut off_bytes = [sign_fill; 8];
        off_bytes[..off_size].copy_from_slice(&attr[at..at + off_size]);
        lcn += i64::from_le_bytes(off_bytes);
        at += off_size;
        if lcn < 0 {
            return Err(invalid("data run before volume start"));
        }
        runs.push((Some(lcn as u64), clusters));
    }
    Ok(runs)
}

impl Ntfs {
    fn record(&self, dev: &dyn BlockDevice, number: u64) -> io::Result<Vec<u8>> {
        let mut rec = dev.read_vec(self.mft_start + number * self.record_bytes, self.record_bytes as usize)?;
        if &rec[..4] != b"FILE" {
            return Err(invalid("missing FILE signature"));
        }
        apply_fixups(&mut rec)?;
        Ok(rec)
    }

    fn label(&self, dev: &dyn BlockDevice) -> io::Result<Option<String>> {
        let rec = self.record(dev, RECORD_VOLUME)?;
        Ok(find_attribute(&rec, ATTR_VOLUME_NAME).and_then(resident_value).map(|v| utf16_at(v, 0, v.len() & !1)))
    }

    /// Where `$Bitmap` lies: on `dev`, or, when it is resident in its MFT record, in the copy returned with it.
    fn bitmap(&self, dev: &dyn BlockDevice) -> io::Result<(Option<MemDisk>, Extents)> {
        let rec = self.record(dev, RECORD_BITMAP)?;
        let data = find_attribute(&rec, ATTR_DATA).ok_or_else(|| invalid("$Bitmap has no data"))?;
        if data[8] == 0 {
            let bitmap = resident_value(data).ok_or_else(|| invalid("bad resident $Bitmap"))?.to_vec();
            let len = bitmap.len() as u64;
            return Ok((Some(MemDisk::new(bitmap, 512)), vec![(Some(0), len)]));
        }
        let extents = data_runs(data)?
            .into_iter()
            .map(|(lcn, n)| (lcn.map(|l| l * self.cluster_bytes), n * self.cluster_bytes))
            .collect();
        Ok((None, extents))
    }
}
