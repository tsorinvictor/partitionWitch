use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use pw_core::{BlockDevice, MIB, Slice, human_size};
use pw_fs::{
    FormatOptions, FsKind, Patch, apply_patches, format_exfat, format_fat, plan_resize, set_partition_offset,
    set_serial, used_ranges,
};
use pw_layout::{Geometry, PartitionEntry, Table, read_table};
use pw_win::{
    Disk, Partition, Snapshot, Volume, VolumeLock, WinDisk, disk_indices, disk_info, format_ntfs, free_letters,
    lock_range, lock_volumes, make_bootable, resize_partition, retarget_mounted_devices, scan_disk, set_label,
    set_letter, update_properties, volumes, wait_for_volume,
};
use uuid::Uuid;

use crate::{
    FormatSpec, FsChoice, Operation,
    mover::{self, Journal, MoveJob, Resume, disk_id},
    plan::{Migrated, Role, apply, copy_disk_ops, merge_ops, migrate_plan, split_ops},
    wipe::wipe,
};

const INTERRUPTED: &str = "A partition move or resize was interrupted. Finish it before making other changes.";

#[derive(Clone, Debug)]
pub struct Progress {
    pub step: usize,
    pub steps: usize,
    /// How far the current step has got, from 0 to 1.
    pub fraction: f32,
    pub description: String,
}

/// Runs `ops` against the real disks in order. Each step re-reads its disk and is checked again before anything
/// is written. Stops at the first failure; the steps before it stay done.
pub fn execute(ops: &[Operation], progress: &mut dyn FnMut(Progress), cancel: &AtomicBool) -> Result<(), String> {
    if journal_path().exists() {
        return Err(INTERRUPTED.into());
    }
    for (step, op) in ops.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(format!("Stopped before step {} of {}. The steps before it are done.", step + 1, ops.len()));
        }
        let description = op.describe();
        let mut report =
            |fraction: f32| progress(Progress { step, steps: ops.len(), fraction, description: description.clone() });
        report(0.0);
        run(op, &mut report, cancel)
            .map_err(|e| format!("Step {} of {} failed: {description}.\n\n{e}", step + 1, ops.len()))?;
        report(1.0);
    }
    Ok(())
}

fn text(e: impl ToString) -> String {
    e.to_string()
}

fn write_table(disk: &WinDisk, table: &Table, geo: Geometry) -> Result<(), String> {
    for (lba, bytes) in table.to_sectors(geo) {
        disk.write_at(lba * geo.sector_size as u64, &bytes).map_err(text)?;
    }
    update_properties(disk).map_err(text)
}

fn lock(disk: u32, offset: u64, len: u64) -> Result<Vec<VolumeLock>, String> {
    lock_range(disk, offset, len).map_err(text)
}

fn mounted(disk: u32, offset: u64) -> Result<Volume, String> {
    wait_for_volume(disk, offset).ok_or_else(|| "Windows did not mount the partition, so this step cannot run.".into())
}

fn format(disk: &WinDisk, index: u32, offset: u64, size: u64, spec: &FormatSpec) -> Result<(), String> {
    if spec.fs == FsChoice::Ntfs {
        return format_ntfs(&mounted(index, offset)?, &spec.label, spec.cluster_size).map_err(text);
    }
    let opts = FormatOptions {
        label: spec.label.clone(),
        cluster_size: spec.cluster_size,
        serial: Uuid::new_v4().as_u128() as u32,
        partition_offset_sectors: offset / disk.sector_size() as u64,
    };
    let _locks = lock(index, offset, size)?;
    let dev = Slice::new(disk, offset, size);
    match spec.fs {
        FsChoice::Fat => format_fat(&dev, false, &opts).map(drop),
        FsChoice::Fat32 => format_fat(&dev, true, &opts).map(drop),
        _ => format_exfat(&dev, &opts),
    }
    .map_err(text)
}

/// Structures of the old layout that the new table does not overwrite, as `(first_lba, sectors)`. Left behind,
/// they could make other tools take the disk for what it was.
fn leftovers(fresh: &Disk, op: &Operation) -> Vec<(u64, u64)> {
    match (op, &fresh.table, &fresh.dynamic) {
        (Operation::ToBasic { .. }, _, Some(Ok(d))) => d.ldm.metadata.clone(),
        (Operation::ConvertStyle { .. }, Ok(Table::Gpt(g)), _) => {
            let total = fresh.geometry().total_sectors;
            vec![(1, g.first_usable.saturating_sub(1)), (g.last_usable + 1, total.saturating_sub(g.last_usable + 1))]
        }
        _ => Vec::new(),
    }
}

/// Zeroes `ranges` of sectors, after making sure none of them reaches into a partition of the new layout.
fn erase(disk: &WinDisk, planned: &Disk, ranges: &[(u64, u64)]) -> Result<(), String> {
    let ss = disk.sector_size() as u64;
    let bytes: Vec<(u64, u64)> = ranges.iter().map(|&(lba, sectors)| (lba * ss, sectors * ss)).collect();
    if bytes
        .iter()
        .any(|&(start, len)| planned.partitions.iter().any(|p| p.offset < start + len && start < p.offset + p.size))
    {
        return Err("The old partition table overlaps a partition, so nothing was changed.".into());
    }
    for (start, len) in bytes {
        disk.fill(start, len, 0).map_err(text)?;
    }
    Ok(())
}

/// Windows sees the partitions as new volumes once the table changed, so each gets back the drive letter it had.
fn restore_letters(index: u32, planned: &Disk) -> Result<(), String> {
    for p in &planned.partitions {
        let Some(old) = &p.volume else { continue };
        let volume = match old.letter() {
            Some(_) => mounted(index, p.offset)?,
            None => match wait_for_volume(index, p.offset) {
                Some(v) => v,
                None => continue,
            },
        };
        if volume.letter() != old.letter() {
            set_letter(&volume, old.letter().and_then(|l| l.chars().next())).map_err(text)?;
        }
    }
    Ok(())
}

/// Kept on the system drive, which a move never touches, so it outlives a crash of the disk being changed.
fn journal_path() -> PathBuf {
    let data = std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
    data.join("Partition Witch").join("move.journal")
}

fn table_bytes(table: &Table, geo: Geometry) -> Vec<(u64, Vec<u8>)> {
    table.to_sectors(geo).into_iter().map(|(lba, bytes)| (lba * geo.sector_size as u64, bytes)).collect()
}

/// Changes the partition at `old` into the one at `new`, both `(offset, size)`, under a journal: takes it out of the
/// table, moves `copy` as `(from, to, len)` on the disk, writes `patches` to it, and puts it back in its new place.
/// `locks` keep the partition unmounted until then.
#[allow(clippy::too_many_arguments)]
fn start_job(
    disk: &WinDisk,
    index: u32,
    old: (u64, u64),
    new: (u64, u64),
    copy: (u64, u64, u64),
    patches: Vec<Patch>,
    volume: Option<&Volume>,
    locks: Vec<VolumeLock>,
    report: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), String> {
    let geo = Geometry { sector_size: disk.sector_size(), total_sectors: disk.size() / disk.sector_size() as u64 };
    let ss = geo.sector_size as u64;
    let before = read_table(disk).map_err(text)?;
    if !before.data_partitions().iter().any(|e| (e.first_lba() * ss, e.sectors() * ss) == old) {
        return Err("The partition is no longer where this change expects it.".into());
    }
    let mut without = before.clone();
    without.remove(old.0 / ss).map_err(text)?;
    let mut with = before.clone();
    with.resize(old.0 / ss, new.0 / ss, new.1 / ss, geo).map_err(text)?;
    let (from, to, len) = copy;
    let job = MoveJob {
        disk_size: disk.size(),
        disk_id: disk_id(disk).ok_or("The disk has no partition table to identify it by.")?,
        old,
        new,
        from,
        to,
        len,
        patches,
        before: table_bytes(&before, geo),
        without: table_bytes(&without, geo),
        with: table_bytes(&with, geo),
        mounted: volume.is_some(),
        letter: volume.and_then(|v| v.letter()).and_then(|l| l.chars().next()),
    };
    let mut journal =
        Journal::create(&journal_path(), &job).map_err(|e| format!("The journal cannot be created: {e}"))?;
    write_sectors(disk, &job.without)?;
    journal.start().map_err(text)?;
    finish_job(disk, index, journal, &job, Resume { done: 0, backup: Vec::new(), started: true }, locks, report, cancel)
}

fn write_sectors(disk: &WinDisk, sectors: &[(u64, Vec<u8>)]) -> Result<(), String> {
    for (offset, bytes) in sectors {
        disk.write_at(*offset, bytes).map_err(text)?;
    }
    disk.flush().map_err(text)?;
    update_properties(disk).map_err(text)
}

/// Copies what is left to copy, writes the patches and the new table, then gives the volume back its letter.
#[allow(clippy::too_many_arguments)]
fn finish_job(
    disk: &WinDisk,
    index: u32,
    mut journal: Journal,
    job: &MoveJob,
    resume: Resume,
    locks: Vec<VolumeLock>,
    report: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), String> {
    if !mover::finished(disk, job).map_err(text)? {
        // Written again on a resume, in case the table was half way to its new state.
        write_sectors(disk, &job.without)?;
        mover::copy(disk, &mut journal, job, resume, report, cancel)?;
        mover::finish(disk, job).map_err(text)?;
    }
    drop(locks);
    update_properties(disk).map_err(text)?;
    journal.remove().map_err(text)?;
    if job.mounted {
        let volume = mounted(index, job.new.0)?;
        if volume.letter().and_then(|l| l.chars().next()) != job.letter {
            set_letter(&volume, job.letter).map_err(text)?;
        }
    }
    Ok(())
}

/// Moves the partition at `old` to `to`, keeping its size.
fn move_partition(
    disk: &WinDisk,
    index: u32,
    old: (u64, u64),
    to: u64,
    volume: Option<&Volume>,
    report: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), String> {
    // Held until the end, so nothing can mount the old volume again before its partition is gone.
    let locks = lock(index, old.0, old.1)?;
    start_job(disk, index, old, (to, old.1), (old.0, to, old.1), Vec::new(), volume, locks, report, cancel)
}

/// Copies clusters into free space inside the partition at `base`, before a resize starts using them.
fn relocate(
    disk: &WinDisk,
    base: u64,
    runs: &[(u64, u64, u64)],
    report: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), String> {
    let total = runs.iter().map(|r| r.2).sum::<u64>().max(1);
    let mut done = 0;
    for &(from, to, len) in runs {
        if cancel.load(Ordering::Relaxed) {
            return Err("Stopped before the file system was resized. Nothing was changed.".into());
        }
        disk.write_at(base + to, &disk.read_vec(base + from, len as usize).map_err(text)?).map_err(text)?;
        done += len;
        report(done as f32 / total as f32);
    }
    disk.flush().map_err(text)
}

/// Gives the partition at `old` and its file system of `kind` a size of `new_size`, where it is.
#[allow(clippy::too_many_arguments)]
fn resize_in_place(
    disk: &WinDisk,
    index: u32,
    old: (u64, u64),
    new_size: u64,
    kind: FsKind,
    volume: Option<&Volume>,
    report: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), String> {
    match kind {
        FsKind::Ntfs => {
            if new_size > old.1 {
                mounted(index, old.0)?;
            }
            resize_partition(index, old.0, new_size).map_err(text)
        }
        FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 | FsKind::ExFat => {
            // Locked first, so Windows has written everything out and the plan reads the file system as it stays.
            let locks = lock(index, old.0, old.1)?;
            let plan = plan_resize(&Slice::new(disk, old.0, old.1), new_size).map_err(text)?;
            relocate(disk, old.0, &plan.relocate, report, cancel)?;
            let copy = plan.shift.map_or((old.0, old.0, 0), |(from, to, len)| (old.0 + from, old.0 + to, len));
            start_job(disk, index, old, (old.0, new_size), copy, plan.patches, volume, locks, report, cancel)
        }
        _ => {
            let geo =
                Geometry { sector_size: disk.sector_size(), total_sectors: disk.size() / disk.sector_size() as u64 };
            let ss = geo.sector_size as u64;
            let _locks = lock(index, old.0, old.1)?;
            let mut table = read_table(disk).map_err(text)?;
            table.resize(old.0 / ss, old.0 / ss, new_size / ss, geo).map_err(text)?;
            write_table(disk, &table, geo)
        }
    }
}

/// Copies `len` bytes from `from` to `to` on `dev`, in the order that never overwrites what is still to be copied.
fn copy_within(dev: &dyn BlockDevice, from: u64, to: u64, len: u64) -> io::Result<()> {
    let mut done = 0;
    while done < len {
        let n = (len - done).min(4 * MIB);
        let at = if to > from { len - done - n } else { done };
        dev.write_at(to + at, &dev.read_vec(from + at, n as usize)?)?;
        done += n;
    }
    Ok(())
}

/// Copies `from`, the bytes of a partition holding a file system of `kind`, into the place `new` has on `disk`, then
/// grows a FAT or exFAT file system to fill it and records where it starts. Nothing refers to that space until the
/// table is written, so a copy cut short changes nothing.
fn copy_data(
    disk: &WinDisk,
    from: &dyn BlockDevice,
    kind: FsKind,
    new: &Partition,
    every_sector: bool,
    report: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), String> {
    let to = Slice::new(disk, new.offset, new.size);
    let used = if every_sector { None } else { used_ranges(from).map_err(text)? };
    let ranges = used.unwrap_or_else(|| vec![(0, from.size())]);
    let total = ranges.iter().map(|r| r.1).sum::<u64>().max(1);
    let mut done = 0;
    for (at, len) in ranges {
        let mut copied = 0;
        while copied < len {
            if cancel.load(Ordering::Relaxed) {
                return Err("Stopped before the copy was finished, so it was not added to the disk.".into());
            }
            let n = (len - copied).min(4 * MIB);
            to.write_at(at + copied, &from.read_vec(at + copied, n as usize).map_err(text)?).map_err(text)?;
            copied += n;
            done += n;
            report(done as f32 / total as f32);
        }
    }
    if new.size > from.size() && matches!(kind, FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 | FsKind::ExFat) {
        let plan = plan_resize(&Slice::new(disk, new.offset, from.size()), new.size).map_err(text)?;
        relocate(disk, new.offset, &plan.relocate, report, cancel)?;
        if let Some((from, to_at, len)) = plan.shift {
            copy_within(&to, from, to_at, len).map_err(text)?;
        }
        apply_patches(&to, &plan.patches).map_err(text)?;
    }
    set_partition_offset(&to, new.offset / disk.sector_size() as u64).map_err(text)?;
    disk.flush().map_err(text)
}

fn kind_of(p: &Partition) -> FsKind {
    p.fs.as_ref().map_or(FsKind::Unknown, |f| f.kind)
}

/// Writes the table of `planned`, but with the NTFS partitions in `grow`, as `(offset, size now, size planned)`, at
/// their size now, then lets Windows grow them and their file systems.
fn write_and_grow(disk: &WinDisk, index: u32, planned: &Disk, grow: &[(u64, u64, u64)]) -> Result<(), String> {
    let geo = planned.geometry();
    let ss = geo.sector_size as u64;
    let mut table = planned.table.clone()?;
    for &(offset, size, _) in grow {
        table.resize(offset / ss, offset / ss, size / ss, geo).map_err(text)?;
    }
    write_table(disk, &table, geo)?;
    for &(offset, _, size) in grow {
        mounted(index, offset)?;
        resize_partition(index, offset, size).map_err(text)?;
    }
    Ok(())
}

/// Locks every volume on `disk`, erases the start and end of it, the GPT backup included, so nothing takes the disk
/// for what it was, and writes `table`.
fn start_afresh(disk: &WinDisk, index: u32, table: &Table, geo: Geometry) -> Result<(), String> {
    let _locks = lock(index, 0, disk.size())?;
    disk.fill(0, MIB.min(disk.size()), 0).map_err(text)?;
    disk.fill(disk.size().saturating_sub(MIB), MIB.min(disk.size()), 0).map_err(text)?;
    write_table(disk, table, geo)
}

/// The identity Windows' MountedDevices registry key gives the partition `entry` at `offset` of a disk with `table`.
fn mounted_identity(table: &Table, entry: &PartitionEntry, offset: u64) -> Option<Vec<u8>> {
    match (table, entry) {
        (Table::Gpt(_), PartitionEntry::Gpt(g)) => {
            Some([b"DMIO:ID:".as_slice(), &g.unique_guid.to_bytes_le()].concat())
        }
        (Table::Mbr(m), PartitionEntry::Mbr(_)) => {
            Some([m.disk_signature.to_le_bytes().as_slice(), &offset.to_le_bytes()].concat())
        }
        _ => None,
    }
}

/// Deletes a file, if it is there, even when it is read-only.
fn remove_if_there(path: &str) -> io::Result<()> {
    let Ok(meta) = fs::metadata(path) else { return Ok(()) };
    let mut permissions = meta.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)?;
    fs::remove_file(path)
}

/// Gives the copied Windows on `disk` its new place: its registry records which volume is its C: drive, and the
/// boot configuration, built by bcdboot, which partition to start. Drive letters lent to the copies for this are
/// taken back afterwards.
fn make_it_start(index: u32, planned: &Disk, from: &Disk, parts: &[Migrated]) -> Result<(), String> {
    let windows = parts.iter().find(|m| m.source.is_system).ok_or("Windows' own partition is not in the plan.")?;
    let system = parts
        .iter()
        .find(|m| m.role == Role::Efi || matches!(&m.source.entry, PartitionEntry::Mbr(e) if e.bootable))
        .unwrap_or(windows);
    let new_entry =
        &planned.partitions.iter().find(|p| p.offset == windows.offset).ok_or("The plan lost a partition.")?.entry;
    let (from_table, planned_table) = (from.table.clone()?, planned.table.clone()?);
    let (Some(old), Some(new)) = (
        mounted_identity(&from_table, &windows.source.entry, windows.source.offset),
        mounted_identity(&planned_table, new_entry, windows.offset),
    ) else {
        return Err("The two disks do not have the same partition style.".into());
    };
    let letters = free_letters();
    let [s, w] = letters[letters.len().saturating_sub(2)..] else {
        return Err("Two free drive letters are needed for a moment, and there are not enough.".into());
    };
    let s = if system.offset == windows.offset { w } else { s };
    let result = (|| {
        set_letter(&mounted(index, windows.offset)?, Some(w)).map_err(text)?;
        if s != w {
            set_letter(&mounted(index, system.offset)?, Some(s)).map_err(text)?;
        }
        let changed = retarget_mounted_devices(&format!("{w}:\\"), &old, &new).map_err(text)?;
        if changed == 0 {
            return Err("The copied Windows does not record which volume is its C: drive, so it cannot be pointed at \
                        the new disk."
                .to_string());
        }
        // The copied boot configuration names the old disk; bcdboot builds a new one.
        for name in ["BCD", "BCD.LOG", "BCD.LOG1", "BCD.LOG2"] {
            remove_if_there(&format!("{s}:\\Boot\\{name}")).map_err(text)?;
        }
        make_bootable(&format!("{w}:\\Windows"), s, matches!(planned_table, Table::Gpt(_))).map_err(text)
    })();
    for offset in [windows.offset, system.offset] {
        if let Some(v) = wait_for_volume(index, offset) {
            set_letter(&v, None).ok();
        }
    }
    result
}

/// Copies the partitions Windows needs onto `disk`, whose table is already empty, as `planned` shows them: Windows'
/// own and the active partition from snapshots, the others locked, and a new EFI system partition. Then makes the
/// copy start.
fn migrate(
    disk: &WinDisk,
    index: u32,
    planned: &Disk,
    from: &Disk,
    parts: &[Migrated],
    report: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), String> {
    let src = WinDisk::open(from.info.index).map_err(text)?;
    let ss = disk.sector_size() as u64;
    for (i, m) in parts.iter().enumerate() {
        let new = planned.partitions.iter().find(|p| p.offset == m.offset).ok_or("The plan lost a partition.")?;
        let mut step = |f: f32| report((i as f32 + f) / (parts.len() + 1) as f32);
        let kind = kind_of(&m.source);
        match m.role {
            Role::Efi => {
                let opts = FormatOptions {
                    label: String::new(),
                    cluster_size: None,
                    serial: Uuid::new_v4().as_u128() as u32,
                    partition_offset_sectors: new.offset / ss,
                };
                format_fat(&Slice::new(disk, new.offset, new.size), true, &opts).map_err(text)?;
            }
            Role::Reserved => disk.fill(new.offset, new.size.min(MIB), 0).map_err(text)?,
            Role::Live => {
                let volume = m.source.volume.as_ref().ok_or("Windows has not mounted a partition it needs.")?;
                let snapshot = Snapshot::create(volume).map_err(text)?;
                let device = snapshot.open(disk.sector_size()).map_err(text)?;
                let bytes = Slice::new(&device, 0, m.source.size.min(device.size()));
                copy_data(disk, &bytes, kind, new, false, &mut step, cancel)?;
            }
            Role::Copy => {
                let _locks = lock(from.info.index, m.source.offset, m.source.size)?;
                let bytes = Slice::new(&src, m.source.offset, m.source.size);
                copy_data(disk, &bytes, kind, new, false, &mut step, cancel)?;
            }
        }
    }
    let grow: Vec<_> = parts
        .iter()
        .filter(|m| kind_of(&m.source) == FsKind::Ntfs && m.size > m.source.size)
        .map(|m| (m.offset, m.source.size, m.size))
        .collect();
    write_and_grow(disk, index, planned, &grow)?;
    make_it_start(index, planned, from, parts)
}

/// Copies the partition at `from_offset` on `src` into the new partition of `planned`, and adds it to the table. An
/// NTFS copy is added at its old size first, and Windows grows it.
#[allow(clippy::too_many_arguments)]
fn copy_partition(
    disk: &WinDisk,
    index: u32,
    fresh: &Disk,
    planned: &Disk,
    src: (&dyn BlockDevice, &Disk),
    from_offset: u64,
    letter: Option<char>,
    every_sector: bool,
    report: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), String> {
    let (src, from) = src;
    let source = from.partitions.iter().find(|p| p.offset == from_offset).ok_or("The partition is gone.")?;
    let new = planned
        .partitions
        .iter()
        .find(|p| fresh.partitions.iter().all(|f| f.offset != p.offset))
        .ok_or("The copy is missing from the plan.")?;
    let kind = kind_of(source);
    {
        // Held while the data is read, so Windows has written everything out and nothing changes it meanwhile.
        let _locks = lock(from.info.index, source.offset, source.size)?;
        let bytes = Slice::new(src, source.offset, source.size);
        copy_data(disk, &bytes, kind, new, every_sector, report, cancel)?;
    }
    let grow: Vec<_> = (kind == FsKind::Ntfs && new.size > source.size)
        .then_some((new.offset, source.size, new.size))
        .into_iter()
        .collect();
    write_and_grow(disk, index, planned, &grow)?;
    match letter {
        Some(_) => set_letter(&mounted(index, new.offset)?, letter).map_err(text),
        None => wait_for_volume(index, new.offset).map_or(Ok(()), |v| set_letter(&v, None).map_err(text)),
    }
}

/// Copies the files and folders in `from` into a new folder `to`, calling `copied` with the bytes of each file.
/// At the top, Windows' own folders are left out.
fn copy_tree(from: &Path, to: &Path, top: bool, copied: &mut dyn FnMut(u64), cancel: &AtomicBool) -> io::Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if top && ["System Volume Information", "$RECYCLE.BIN"].iter().any(|s| name.eq_ignore_ascii_case(s)) {
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("Stopped while copying."));
        }
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_symlink() {
            return Err(io::Error::other(format!("{} is a link, which cannot be copied.", path.display())));
        }
        if kind.is_dir() {
            copy_tree(&path, &to.join(&name), false, copied, cancel)?;
        } else {
            copied(fs::copy(&path, to.join(&name))?);
        }
    }
    Ok(())
}

/// A description of the move or resize that was interrupted, if there is one.
pub struct Interrupted {
    pub description: String,
    /// Whether it can be finished now. If not, its disk is not connected or its journal cannot be read.
    pub resumable: bool,
}

/// The current number of the disk a move was interrupted on, if it is connected.
fn find_disk(job: &MoveJob) -> Option<u32> {
    disk_indices()
        .into_iter()
        .find(|&i| WinDisk::open(i).is_ok_and(|d| d.size() == job.disk_size && disk_id(&d) == Some(job.disk_id)))
}

/// The move or resize that was interrupted, if there is one.
pub fn interrupted_move() -> Option<Interrupted> {
    let (job, resume) = match Journal::open(&journal_path()) {
        Ok(None) => return None,
        Ok(Some((_, job, resume))) => (job, resume),
        Err(e) => {
            let description = format!("A partition change was interrupted, but its journal cannot be read: {e}");
            return Some(Interrupted { description, resumable: false });
        }
    };
    let disk = find_disk(&job);
    let on = disk.map_or("a disk that is not connected now".into(), |i| format!("disk {i}"));
    let what = if job.old.0 == job.new.0 {
        format!(
            "The partition at {} on {on} was being resized from {} to {}",
            human_size(job.old.0),
            human_size(job.old.1),
            human_size(job.new.1)
        )
    } else {
        format!(
            "A {} partition was being moved from {} to {} on {on}",
            human_size(job.old.1),
            human_size(job.old.0),
            human_size(job.new.0)
        )
    };
    let description = match (resume.started, job.len) {
        (true, len) if len > 0 => format!("{what}, and {}% of its data had moved.", resume.done * 100 / len),
        _ => format!("{what}."),
    };
    Some(Interrupted { description, resumable: disk.is_some() })
}

/// Deletes the journal of an interrupted change that cannot be finished. Its partition stays out of the table.
pub fn forget_move() -> Result<(), String> {
    std::fs::remove_file(journal_path()).map_err(text)
}

/// Finishes the move or resize that was interrupted, on whichever disk number its disk has now. One that stopped
/// before its partition left the table is undone instead, since Windows may have changed the partition since.
pub fn resume_move(progress: &mut dyn FnMut(Progress), cancel: &AtomicBool) -> Result<(), String> {
    let (journal, job, resume) =
        Journal::open(&journal_path()).map_err(text)?.ok_or("No partition change was interrupted.")?;
    let index =
        find_disk(&job).ok_or("The disk of the interrupted change is not connected. Connect it, then try again.")?;
    let disk = WinDisk::open_writable(index).map_err(text)?;
    if !resume.started && !mover::finished(&disk, &job).map_err(text)? {
        write_sectors(&disk, &job.before)?;
        journal.remove().map_err(text)?;
        return Err("The change stopped before it had started, so the partition was left as it was. \
                    Queue the change again if you still want it."
            .into());
    }
    let description = format!("Finish changing the partition at {} on disk {index}", human_size(job.new.0));
    let mut report =
        |fraction: f32| progress(Progress { step: 0, steps: 1, fraction, description: description.clone() });
    report(resume.done as f32 / job.len.max(1) as f32);
    let locks = lock(index, job.old.0, job.old.1)?;
    finish_job(&disk, index, journal, &job, resume, locks, &mut report, cancel)
}

fn run(op: &Operation, report: &mut dyn FnMut(f32), cancel: &AtomicBool) -> Result<(), String> {
    let index = op.disk();
    let all_volumes = volumes();
    let fresh = scan_disk(disk_info(index).map_err(text)?, &all_volumes);
    let mut disks = vec![fresh.clone()];
    if let Operation::Copy { from_disk, .. }
    | Operation::CopyDisk { from_disk, .. }
    | Operation::MigrateOs { from_disk, .. } = op
        && *from_disk != index
    {
        disks.push(scan_disk(disk_info(*from_disk).map_err(text)?, &all_volumes));
    }
    let mut planned_disks = disks.clone();
    apply(&mut planned_disks, op)?;
    let planned: Disk = planned_disks.swap_remove(0);
    let table = planned.table.clone()?;
    let geo = fresh.geometry();
    let disk = WinDisk::open_writable(index).map_err(text)?;
    let target = |offset: u64| fresh.partitions.iter().find(|p| p.offset == offset).ok_or("The partition is gone.");

    match op {
        Operation::Initialize { .. } | Operation::SetActive { .. } => write_table(&disk, &table, geo),
        Operation::Delete { offset, .. }
        | Operation::SetHidden { offset, .. }
        | Operation::SetMbrType { offset, .. }
        | Operation::SetGptType { offset, .. }
        | Operation::ToLogical { offset, .. }
        | Operation::ToPrimary { offset, .. } => {
            let p = target(*offset)?;
            let _locks = lock(index, p.offset, p.size)?;
            write_table(&disk, &table, geo)
        }
        Operation::DeleteAll { .. } => {
            let _locks = lock(index, 0, fresh.info.size)?;
            write_table(&disk, &table, geo)
        }
        Operation::Create { letter, format: spec, .. } => {
            let new = planned
                .partitions
                .iter()
                .find(|p| fresh.partitions.iter().all(|f| f.offset != p.offset))
                .ok_or("The new partition is missing from the plan.")?;
            disk.fill(new.offset, new.size.min(MIB), 0).map_err(text)?;
            write_table(&disk, &table, geo)?;
            wait_for_volume(index, new.offset);
            if let Some(spec) = spec {
                format(&disk, index, new.offset, new.size, spec)?;
            }
            match letter {
                Some(_) => set_letter(&mounted(index, new.offset)?, *letter).map_err(text),
                None => wait_for_volume(index, new.offset).map_or(Ok(()), |v| set_letter(&v, None).map_err(text)),
            }
        }
        Operation::Format { offset, spec, .. } => {
            let p = target(*offset)?;
            if planned.table != fresh.table {
                let _locks = lock(index, p.offset, p.size)?;
                write_table(&disk, &table, geo)?;
            }
            format(&disk, index, p.offset, p.size, spec)
        }
        Operation::SetLabel { offset, label, .. } => set_label(&mounted(index, *offset)?, label).map_err(text),
        Operation::SetLetter { offset, letter, .. } => set_letter(&mounted(index, *offset)?, *letter).map_err(text),
        Operation::SetSerial { offset, serial, .. } => {
            let p = target(*offset)?;
            let _locks = lock(index, p.offset, p.size)?;
            set_serial(&Slice::new(&disk, p.offset, p.size), *serial).map_err(text)
        }
        Operation::WipePartition { offset, method, .. } => {
            let p = target(*offset)?;
            let _locks = lock(index, p.offset, p.size)?;
            wipe(&Slice::new(&disk, p.offset, p.size), 0, p.size, *method, report, cancel).map_err(text)
        }
        Operation::WipeDisk { method, .. } => {
            let _locks = lock(index, 0, fresh.info.size)?;
            wipe(&disk, 0, disk.size(), *method, report, cancel).map_err(text)?;
            update_properties(&disk).map_err(text)
        }
        Operation::ConvertStyle { .. } | Operation::ToBasic { .. } => {
            let locks = match op {
                Operation::ToBasic { .. } => lock_volumes(index).map_err(text)?,
                _ => lock(index, 0, fresh.info.size)?,
            };
            erase(&disk, &planned, &leftovers(&fresh, op))?;
            write_table(&disk, &table, geo)?;
            drop(locks);
            restore_letters(index, &planned)
        }
        Operation::RepairGpt { .. } => write_table(&disk, &table, geo),
        Operation::Resize { offset, new_offset, new_size, .. } => {
            let p = target(*offset)?;
            let kind = p.fs.as_ref().map_or(FsKind::Unknown, |f| f.kind);
            let volume = p.volume.as_ref();
            // Shrink before moving and grow after, so each step stays inside the space the plan gave it.
            let mut size = p.size;
            if *new_size < size {
                resize_in_place(&disk, index, (p.offset, size), *new_size, kind, volume, report, cancel)?;
                size = *new_size;
            }
            if new_offset != offset {
                move_partition(&disk, index, (p.offset, size), *new_offset, volume, report, cancel)?;
            }
            if *new_size > size {
                resize_in_place(&disk, index, (*new_offset, size), *new_size, kind, volume, report, cancel)?;
            }
            Ok(())
        }
        Operation::Split { offset, size, format, letter, .. } => {
            drop(disk);
            for sub in split_ops(&fresh, *offset, *size, format.clone(), *letter)? {
                run(&sub, report, cancel)?;
            }
            Ok(())
        }
        Operation::Copy { from_disk, from_offset, letter, every_sector, .. } => {
            let source_disk = disks.iter().find(|d| d.info.index == *from_disk).unwrap();
            let other = (*from_disk != index).then(|| WinDisk::open(*from_disk)).transpose().map_err(text)?;
            let src: &dyn BlockDevice = match &other {
                Some(d) => d,
                None => &disk,
            };
            copy_partition(
                &disk,
                index,
                &fresh,
                &planned,
                (src, source_disk),
                *from_offset,
                *letter,
                *every_sector,
                report,
                cancel,
            )
        }
        Operation::CopyDisk { from_disk, fit, every_sector, .. } => {
            let (table, copies) = copy_disk_ops(&disks, *from_disk, index, *fit, *every_sector)?;
            start_afresh(&disk, index, &table, geo)?;
            drop(disk);
            let steps = copies.len();
            for (i, sub) in copies.iter().enumerate() {
                let mut sub_report = |f: f32| report((i as f32 + f) / steps as f32);
                run(sub, &mut sub_report, cancel).map_err(|e| {
                    format!("Disk {index} was emptied and holds only the partitions copied before this one.\n\n{e}")
                })?;
            }
            Ok(())
        }
        Operation::MigrateOs { from_disk, fit, .. } => {
            let from = disks.iter().find(|d| d.info.index == *from_disk).unwrap();
            let (table, parts) = migrate_plan(&disks, *from_disk, index, *fit)?;
            start_afresh(&disk, index, &table, geo)?;
            migrate(&disk, index, &planned, from, &parts, report, cancel)
                .map_err(|e| format!("Windows was not migrated completely, so disk {index} cannot start it.\n\n{e}"))
        }
        Operation::Merge { offset, other, folder, .. } => {
            drop(disk);
            let ops = merge_ops(&fresh, *offset, *other, folder)?;
            let kept = mounted(index, *offset)?;
            let source = mounted(index, *other)?;
            let total =
                fresh.partitions.iter().find(|p| p.offset == *other).and_then(|p| p.fs.as_ref().ok()?.used_bytes);
            let mut done = 0;
            let mut copied = |n: u64| {
                done += n;
                report(done as f32 / total.unwrap_or(u64::MAX).max(1) as f32);
            };
            copy_tree(
                Path::new(&source.guid_path),
                &Path::new(&kept.guid_path).join(folder),
                true,
                &mut copied,
                cancel,
            )
            .map_err(|e| {
                format!(
                    "The files could not all be copied, so neither partition was changed. What was copied is \
                         in the folder \"{folder}\".\n\n{e}"
                )
            })?;
            for sub in ops {
                run(&sub, report, cancel)?;
            }
            Ok(())
        }
    }
}
