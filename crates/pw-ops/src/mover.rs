//! Moves a partition's data across its disk in chunks, and resizes file systems. A journal records how far the job
//! got, so a job cut short by a crash, a power cut or an unplugged cable can be finished later from where it stopped.

use std::{
    fs::{self, File, OpenOptions},
    io,
    os::windows::fs::FileExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use pw_core::{BlockDevice, GIB, MIB, Slice, u64_at};
use pw_fs::{Patch, apply_patches, set_partition_offset};
use pw_layout::{Table, read_table};

const CHUNK: u64 = 4 * MIB;
const MAGIC: &[u8; 8] = b"PWMOVE02";
const SLOT_HEADER: u64 = 32;
const MAX_JOB_BYTES: u64 = GIB;
pub(crate) const STOPPED: &str = "Stopped in the middle of moving a partition's data. Its data is safe, and the change continues when you resume it.";

/// Moving a partition from `old` to `new`, both `(offset, size)` on one disk: `len` bytes of data go from `from` to
/// `to`, then `patches` are written to the partition in its new place, and the partition tables around it all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MoveJob {
    pub disk_size: u64,
    /// The MBR disk signature or GPT disk GUID: disk numbers can change after a restart.
    pub disk_id: u128,
    pub old: (u64, u64),
    pub new: (u64, u64),
    pub from: u64,
    pub to: u64,
    pub len: u64,
    pub patches: Vec<Patch>,
    /// The table as it was, to put back if the job stops before it started.
    pub before: Vec<(u64, Vec<u8>)>,
    /// The table without the partition, on disk while the job runs, so that nothing mounts it half done.
    pub without: Vec<(u64, Vec<u8>)>,
    /// The table with the partition in its new place, as `(byte offset, bytes)`.
    pub with: Vec<(u64, Vec<u8>)>,
    /// Whether Windows had a volume for the partition, and the drive letter it had.
    pub mounted: bool,
    pub letter: Option<char>,
}

pub(crate) fn disk_id(dev: &dyn BlockDevice) -> Option<u128> {
    match read_table(dev) {
        Ok(Table::Mbr(m)) => Some(m.disk_signature as u128),
        Ok(Table::Gpt(g)) => Some(g.disk_guid.as_u128()),
        _ => None,
    }
}

fn damaged() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "The journal of the interrupted move is damaged.")
}

fn read_at(file: &File, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    let mut buf = vec![0; len as usize];
    let mut done = 0;
    while done < buf.len() {
        match file.seek_read(&mut buf[done..], offset + done as u64)? {
            0 => return Err(damaged()),
            n => done += n,
        }
    }
    Ok(buf)
}

fn write_at(file: &File, offset: u64, bytes: &[u8]) -> io::Result<()> {
    let mut done = 0;
    while done < bytes.len() {
        done += file.seek_write(&bytes[done..], offset + done as u64)?;
    }
    Ok(())
}

fn encode(job: &MoveJob) -> Vec<u8> {
    let mut b = Vec::new();
    for v in [job.disk_size, job.old.0, job.old.1, job.new.0, job.new.1, job.from, job.to, job.len] {
        b.extend(v.to_le_bytes());
    }
    b.extend(job.disk_id.to_le_bytes());
    b.push(job.mounted as u8);
    b.extend(job.letter.map_or(0, u32::from).to_le_bytes());
    for sectors in [&job.before, &job.without, &job.with] {
        b.extend((sectors.len() as u64).to_le_bytes());
        for (offset, bytes) in sectors {
            b.extend(offset.to_le_bytes());
            b.extend((bytes.len() as u64).to_le_bytes());
            b.extend(bytes);
        }
    }
    b.extend((job.patches.len() as u64).to_le_bytes());
    for patch in &job.patches {
        match patch {
            Patch::Write { at, bytes } => {
                b.push(0);
                b.extend(at.to_le_bytes());
                b.extend((bytes.len() as u64).to_le_bytes());
                b.extend(bytes);
            }
            Patch::Zero { at, len } => {
                b.push(1);
                b.extend(at.to_le_bytes());
                b.extend(len.to_le_bytes());
            }
            Patch::Copy { from, to, len } => {
                b.push(2);
                for v in [from, to, len] {
                    b.extend(v.to_le_bytes());
                }
            }
        }
    }
    b
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: u64) -> io::Result<&'a [u8]> {
        let end = self.at.checked_add(n as usize).filter(|&e| e <= self.bytes.len()).ok_or_else(damaged)?;
        let taken = &self.bytes[self.at..end];
        self.at = end;
        Ok(taken)
    }

    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64_at(self.take(8)?, 0))
    }

    fn patch(&mut self) -> io::Result<Patch> {
        Ok(match self.take(1)?[0] {
            0 => {
                let at = self.u64()?;
                let len = self.u64()?;
                Patch::Write { at, bytes: self.take(len)?.to_vec() }
            }
            1 => Patch::Zero { at: self.u64()?, len: self.u64()? },
            2 => Patch::Copy { from: self.u64()?, to: self.u64()?, len: self.u64()? },
            _ => return Err(damaged()),
        })
    }

    fn sectors(&mut self) -> io::Result<Vec<(u64, Vec<u8>)>> {
        (0..self.u64()?)
            .map(|_| {
                let offset = self.u64()?;
                let len = self.u64()?;
                Ok((offset, self.take(len)?.to_vec()))
            })
            .collect()
    }
}

fn decode(bytes: &[u8]) -> io::Result<MoveJob> {
    let mut r = Reader { bytes, at: 0 };
    let disk_size = r.u64()?;
    let (old, new) = ((r.u64()?, r.u64()?), (r.u64()?, r.u64()?));
    let (from, to, len) = (r.u64()?, r.u64()?, r.u64()?);
    let disk_id = u128::from_le_bytes(r.take(16)?.try_into().unwrap());
    let mounted = r.take(1)?[0] != 0;
    let letter = char::from_u32(u32::from_le_bytes(r.take(4)?.try_into().unwrap())).filter(|&c| c != '\0');
    let (before, without, with) = (r.sectors()?, r.sectors()?, r.sectors()?);
    let patches = (0..r.u64()?).map(|_| r.patch()).collect::<io::Result<_>>()?;
    Ok(MoveJob { disk_size, disk_id, old, new, from, to, len, patches, before, without, with, mounted, letter })
}

/// Where an interrupted job had got to: `done` bytes are copied, and `backup` holds the chunk being written then,
/// if writing it overwrote its own source. Until `started`, the disk may still show the partition as it was.
pub(crate) struct Resume {
    pub done: u64,
    pub backup: Vec<u8>,
    pub started: bool,
}

/// A file holding the job, then two slots that take turns recording progress, so a write cut short in one slot
/// leaves the other intact.
pub(crate) struct Journal {
    file: File,
    path: PathBuf,
    slots_at: u64,
    seq: u64,
    started: bool,
}

impl Journal {
    pub fn create(path: &Path, job: &MoveJob) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().read(true).write(true).create_new(true).open(path)?;
        let body = encode(job);
        let mut head = MAGIC.to_vec();
        head.extend((body.len() as u64).to_le_bytes());
        head.extend(&body);
        head.extend(crc32fast::hash(&body).to_le_bytes());
        write_at(&file, 0, &head)?;
        let slots_at = (head.len() as u64).next_multiple_of(4096);
        let mut journal = Self { file, path: path.to_path_buf(), slots_at, seq: 0, started: false };
        journal.save(0, &[])?;
        Ok(journal)
    }

    pub fn open(path: &Path) -> io::Result<Option<(Self, MoveJob, Resume)>> {
        let file = match OpenOptions::new().read(true).write(true).open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let head = read_at(&file, 0, 16)?;
        let len = u64_at(&head, 8);
        if head[..8] != MAGIC[..] || len > MAX_JOB_BYTES {
            return Err(damaged());
        }
        let body = read_at(&file, 16, len + 4)?;
        let (body, crc) = body.split_at(len as usize);
        if crc32fast::hash(body).to_le_bytes() != crc {
            return Err(damaged());
        }
        let job = decode(body)?;
        let slots_at = (16 + len + 4).next_multiple_of(4096);
        let (seq, resume) = (0..2)
            .filter_map(|k| read_slot(&file, slots_at + k * (SLOT_HEADER + CHUNK)))
            .max_by_key(|(seq, _)| *seq)
            .ok_or_else(damaged)?;
        let started = resume.started;
        Ok(Some((Self { file, path: path.to_path_buf(), slots_at, seq, started }, job, resume)))
    }

    /// Records that the table without the partition is on the disk, so the job has to be finished from now on.
    pub fn start(&mut self) -> io::Result<()> {
        self.started = true;
        self.save(0, &[])
    }

    pub fn save(&mut self, done: u64, backup: &[u8]) -> io::Result<()> {
        self.seq += 1;
        let mut slot = Vec::with_capacity(SLOT_HEADER as usize + backup.len());
        for v in [self.seq, done, backup.len() as u64] {
            slot.extend(v.to_le_bytes());
        }
        slot.push(self.started as u8);
        let mut crc = crc32fast::Hasher::new();
        crc.update(&slot);
        crc.update(backup);
        slot.resize(28, 0);
        slot.extend(crc.finalize().to_le_bytes());
        slot.extend(backup);
        write_at(&self.file, self.slots_at + (self.seq % 2) * (SLOT_HEADER + CHUNK), &slot)?;
        self.file.sync_all()
    }

    pub fn remove(self) -> io::Result<()> {
        drop(self.file);
        fs::remove_file(&self.path)
    }
}

fn read_slot(file: &File, at: u64) -> Option<(u64, Resume)> {
    let header = read_at(file, at, SLOT_HEADER).ok()?;
    let (seq, done, len) = (u64_at(&header, 0), u64_at(&header, 8), u64_at(&header, 16));
    if len > CHUNK {
        return None;
    }
    let backup = read_at(file, at + SLOT_HEADER, len).ok()?;
    let mut crc = crc32fast::Hasher::new();
    crc.update(&header[..25]);
    crc.update(&backup);
    let started = header[24] != 0;
    (crc.finalize().to_le_bytes() == header[28..32]).then_some((seq, Resume { done, backup, started }))
}

/// Copies what is left of the move. Chunks go in the order that never overwrites data still to be copied, and each
/// is recorded in the journal before it is written and stored on the disk before the next one starts.
pub(crate) fn copy(
    dev: &dyn BlockDevice,
    journal: &mut Journal,
    job: &MoveJob,
    resume: Resume,
    report: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), String> {
    let text = |e: io::Error| e.to_string();
    let forward = job.to < job.from;
    let shift = job.from.abs_diff(job.to);
    let mut done = resume.done;
    let mut backup = Some(resume.backup).filter(|b| !b.is_empty());
    while done < job.len {
        if cancel.load(Ordering::Relaxed) {
            return Err(STOPPED.into());
        }
        let n = (job.len - done).min(CHUNK);
        let at = if forward { done } else { job.len - done - n };
        let data = match backup.take() {
            Some(b) if b.len() as u64 == n => b,
            Some(_) => return Err(damaged().to_string()),
            None => dev.read_vec(job.from + at, n as usize).map_err(text)?,
        };
        // A chunk moved by less than its own length overwrites its source, so the journal keeps a copy of it.
        journal.save(done, if shift < n { &data } else { &[] }).map_err(text)?;
        dev.write_at(job.to + at, &data).map_err(text)?;
        dev.flush().map_err(text)?;
        done += n;
        report(done as f32 / job.len as f32);
    }
    journal.save(done, &[]).map_err(text)
}

/// Whether the table with the partition in its new place is already on the disk.
pub(crate) fn finished(dev: &dyn BlockDevice, job: &MoveJob) -> io::Result<bool> {
    for (offset, bytes) in &job.with {
        if dev.read_vec(*offset, bytes.len())? != *bytes {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Writes the patches, tells the file system where its partition now starts, then writes the table that shows it
/// there.
pub(crate) fn finish(dev: &dyn BlockDevice, job: &MoveJob) -> io::Result<()> {
    let part = Slice::new(dev, job.new.0, job.new.1);
    apply_patches(&part, &job.patches)?;
    set_partition_offset(&part, job.new.0 / dev.sector_size() as u64)?;
    for (offset, bytes) in &job.with {
        dev.write_at(*offset, bytes)?;
    }
    dev.flush()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use pw_core::MemDisk;

    use super::*;

    /// Lets `writes` writes through, then cuts the power halfway through the next one.
    struct PowerCut<'a> {
        dev: &'a MemDisk,
        writes: AtomicUsize,
    }

    impl BlockDevice for PowerCut<'_> {
        fn size(&self) -> u64 {
            self.dev.size()
        }

        fn sector_size(&self) -> u32 {
            self.dev.sector_size()
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            self.dev.read_at(offset, buf)
        }

        fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
            if self.writes.load(Ordering::Relaxed) == 0 {
                self.dev.write_at(offset, &buf[..buf.len() / 2])?;
                return Err(io::Error::other("power cut"));
            }
            self.writes.fetch_sub(1, Ordering::Relaxed);
            self.dev.write_at(offset, buf)
        }
    }

    fn journal_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("pw-move-{}-{name}.journal", std::process::id()))
    }

    fn job(from: u64, to: u64, len: u64) -> MoveJob {
        MoveJob {
            disk_size: from.max(to) + len,
            disk_id: 0x1234,
            old: (from, len),
            new: (to, len),
            from,
            to,
            len,
            patches: vec![
                Patch::Write { at: 0, bytes: vec![9; 3] },
                Patch::Zero { at: 512, len: 1024 },
                Patch::Copy { from: 0, to: 2048, len: 512 },
            ],
            before: vec![(0, vec![4; 512])],
            without: vec![(0, vec![1; 512])],
            with: vec![(0, vec![2; 512]), (512, vec![3; 512])],
            mounted: true,
            letter: Some('Q'),
        }
    }

    fn pattern(len: u64) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8 ^ (i >> 12) as u8).collect()
    }

    /// Cuts the power at every write of the move in turn, resumes it, and checks the data arrived intact.
    fn survives_power_cuts(name: &str, from: u64, to: u64, len: u64) {
        let data = pattern(len);
        for cut in 0..=len.div_ceil(CHUNK) {
            let job = job(from, to, len);
            let disk = MemDisk::new(vec![0; job.disk_size as usize], 512);
            disk.write_at(from, &data).unwrap();
            let path = journal_path(&format!("{name}-{cut}"));
            let mut journal = Journal::create(&path, &job).unwrap();
            let flaky = PowerCut { dev: &disk, writes: AtomicUsize::new(cut as usize) };
            let cut_short = copy(
                &flaky,
                &mut journal,
                &job,
                Resume { done: 0, backup: Vec::new(), started: true },
                &mut |_| {},
                &AtomicBool::new(false),
            );
            drop(journal);

            let (mut journal, read, resume) = Journal::open(&path).unwrap().unwrap();
            assert_eq!(read, job);
            copy(&disk, &mut journal, &read, resume, &mut |_| {}, &AtomicBool::new(false)).unwrap();
            journal.remove().unwrap();
            assert!(cut_short.is_err() || cut == len.div_ceil(CHUNK), "cut {cut}");
            assert!(
                disk.read_vec(to, len as usize).unwrap() == data,
                "{name}: data damaged by a power cut at write {cut}"
            );
        }
    }

    #[test]
    fn overlapping_moves_survive_power_cuts() {
        survives_power_cuts("left", 3 * MIB, 2 * MIB, 10 * MIB + 512);
        survives_power_cuts("right", MIB, MIB + 512, 10 * MIB);
    }

    #[test]
    fn distant_moves_survive_power_cuts() {
        survives_power_cuts("far-left", 20 * MIB, MIB, 9 * MIB);
        survives_power_cuts("far-right", MIB, 20 * MIB, 9 * MIB);
    }

    #[test]
    fn a_damaged_slot_falls_back_to_the_other() {
        let path = journal_path("slots");
        let mut journal = Journal::create(&path, &job(0, MIB, MIB)).unwrap();
        assert!(!Journal::open(&path).unwrap().unwrap().2.started);
        journal.start().unwrap();
        journal.save(100, &[7; 16]).unwrap();
        journal.save(200, &[]).unwrap();
        let newest = journal.slots_at + (journal.seq % 2) * (SLOT_HEADER + CHUNK);
        write_at(&journal.file, newest + 8, &[0xFF]).unwrap();
        drop(journal);

        let (journal, read, resume) = Journal::open(&path).unwrap().unwrap();
        assert_eq!((resume.done, resume.backup, resume.started), (100, vec![7; 16], true));
        assert_eq!(read, job(0, MIB, MIB), "the job, patches included, reads back as written");
        journal.remove().unwrap();
        assert!(Journal::open(&path).unwrap().is_none());
    }

    #[test]
    fn finishing_writes_the_new_table() {
        let job = job(MIB, 2 * MIB, MIB);
        let disk = MemDisk::new(vec![0; job.disk_size as usize], 512);
        assert!(!finished(&disk, &job).unwrap());
        disk.fill(2 * MIB, MIB, 0xAA).unwrap();
        finish(&disk, &job).unwrap();
        assert!(finished(&disk, &job).unwrap());
        let part = disk.read_vec(2 * MIB, 4096).unwrap();
        assert_eq!(&part[..4], &[9, 9, 9, 0xAA], "patches go to the partition in its new place");
        assert!(part[512..1536].iter().all(|&b| b == 0));
        assert_eq!(part[2048..2560], part[..512]);
    }
}
