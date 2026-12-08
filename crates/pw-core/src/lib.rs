use std::{io, sync::Mutex};

pub const MIB: u64 = 1024 * 1024;
pub const GIB: u64 = 1024 * MIB;

/// Byte-addressed view of a disk or part of one. Offsets need no alignment.
pub trait BlockDevice: Send + Sync {
    fn size(&self) -> u64;
    fn sector_size(&self) -> u32;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()>;

    /// Returns once everything written so far is stored on the device itself, past any cache.
    fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    fn read_vec(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut buf = vec![0; len];
        self.read_at(offset, &mut buf)?;
        Ok(buf)
    }

    /// Writes `len` bytes of `byte` in chunks, so large ranges need little memory.
    fn fill(&self, offset: u64, len: u64, byte: u8) -> io::Result<()> {
        let chunk = vec![byte; len.min(4 * MIB) as usize];
        let mut done = 0;
        while done < len {
            let n = (len - done).min(chunk.len() as u64) as usize;
            self.write_at(offset + done, &chunk[..n])?;
            done += n as u64;
        }
        Ok(())
    }
}

fn check_range(offset: u64, len: usize, size: u64) -> io::Result<()> {
    match offset.checked_add(len as u64) {
        Some(end) if end <= size => Ok(()),
        _ => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "access past end of device")),
    }
}

pub struct MemDisk {
    data: Mutex<Vec<u8>>,
    sector_size: u32,
}

impl MemDisk {
    pub fn new(data: Vec<u8>, sector_size: u32) -> Self {
        Self { data: Mutex::new(data), sector_size }
    }

    pub fn data_mut(&mut self) -> &mut [u8] {
        self.data.get_mut().unwrap()
    }
}

impl BlockDevice for MemDisk {
    fn size(&self) -> u64 {
        self.data.lock().unwrap().len() as u64
    }

    fn sector_size(&self) -> u32 {
        self.sector_size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let data = self.data.lock().unwrap();
        check_range(offset, buf.len(), data.len() as u64)?;
        let start = offset as usize;
        buf.copy_from_slice(&data[start..start + buf.len()]);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let mut data = self.data.lock().unwrap();
        check_range(offset, buf.len(), data.len() as u64)?;
        let start = offset as usize;
        data[start..start + buf.len()].copy_from_slice(buf);
        Ok(())
    }
}

/// A window onto `size` bytes of `dev` starting at `offset`, e.g. one partition.
pub struct Slice<'a> {
    dev: &'a dyn BlockDevice,
    offset: u64,
    size: u64,
}

impl<'a> Slice<'a> {
    pub fn new(dev: &'a dyn BlockDevice, offset: u64, size: u64) -> Self {
        Self { dev, offset, size }
    }
}

impl BlockDevice for Slice<'_> {
    fn size(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        self.dev.sector_size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.size)?;
        self.dev.read_at(self.offset + offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        check_range(offset, buf.len(), self.size)?;
        self.dev.write_at(self.offset + offset, buf)
    }

    fn flush(&self) -> io::Result<()> {
        self.dev.flush()
    }
}

/// Unallocated `(offset, size)` ranges between `used` ranges inside `[start, end)`, ignoring gaps under `min`.
pub fn free_gaps(used: &[(u64, u64)], start: u64, end: u64, min: u64) -> Vec<(u64, u64)> {
    let mut sorted = used.to_vec();
    sorted.sort_unstable();
    let mut gaps = Vec::new();
    let mut cursor = start;
    for (offset, size) in sorted {
        if offset > cursor && offset - cursor >= min {
            gaps.push((cursor, offset - cursor));
        }
        cursor = cursor.max(offset + size);
    }
    if end > cursor && end - cursor >= min {
        gaps.push((cursor, end - cursor));
    }
    gaps
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.2} {}", UNITS[unit]) }
}

pub fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

pub fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

pub fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

pub fn utf16_at(b: &[u8], at: usize, bytes: usize) -> String {
    let units: Vec<u16> =
        b[at..at + bytes].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
    String::from_utf16_lossy(&units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gaps_between_and_after_partitions() {
        let used = [(10 * MIB, 5 * MIB), (MIB, 4 * MIB)];
        let gaps = free_gaps(&used, 0, 30 * MIB, MIB);
        assert_eq!(gaps, vec![(0, MIB), (5 * MIB, 5 * MIB), (15 * MIB, 15 * MIB)]);
    }

    #[test]
    fn small_gaps_are_ignored() {
        assert!(free_gaps(&[(512, 1000)], 0, 2048, MIB).is_empty());
    }

    #[test]
    fn slice_bounds_are_enforced() {
        let disk = MemDisk::new((0..=255u8).cycle().take(4096).collect(), 512);
        let slice = Slice::new(&disk, 1024, 512);
        assert_eq!(slice.read_vec(0, 2).unwrap(), vec![0, 1]);
        assert!(slice.read_vec(511, 2).is_err());
        slice.write_at(510, &[7, 7]).unwrap();
        assert_eq!(disk.read_vec(1534, 2).unwrap(), vec![7, 7]);
        assert!(slice.write_at(511, &[0, 0]).is_err());
    }

    #[test]
    fn fill_covers_exactly_the_range() {
        let disk = MemDisk::new(vec![1; 10 * MIB as usize], 512);
        disk.fill(10, 5 * MIB, 0).unwrap();
        assert_eq!(disk.read_vec(9, 1).unwrap(), vec![1]);
        assert_eq!(disk.read_vec(10 + 5 * MIB - 1, 2).unwrap(), vec![0, 1]);
    }

    #[test]
    fn sizes_are_human_readable() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.50 KB");
        assert_eq!(human_size(500 * 1024 * MIB), "500.00 GB");
    }
}
