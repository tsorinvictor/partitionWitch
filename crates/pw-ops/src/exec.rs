use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

use pw_core::{BlockDevice, MIB, Slice, human_size};
use pw_fs::{FormatOptions, FsKind, format_exfat, format_fat, set_serial};
use pw_layout::{Geometry, Table, read_table};
use pw_win::{
    Disk, Partition, Volume, VolumeLock, WinDisk, disk_indices, disk_info, format_ntfs, lock_range, lock_volumes,
    resize_partition, scan_disk, set_label, set_letter, update_properties, volumes, wait_for_volume,
};
use uuid::Uuid;

use crate::{
    FormatSpec, FsChoice, Operation,
    mover::{self, Journal, MoveJob, Resume, disk_id},
    plan::apply,
    wipe::wipe,
};

const INTERRUPTED: &str = "A partition move was interrupted. Finish it before making other changes.";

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

/// Moves the data of `p` to `to` and records the move in a journal first, so that it can be finished after a crash.
/// `with` is the table that shows the partition in its new place.
fn move_partition(
    disk: &WinDisk,
    index: u32,
    p: &Partition,
    to: u64,
    with: &Table,
    report: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), String> {
    let geo = Geometry { sector_size: disk.sector_size(), total_sectors: disk.size() / disk.sector_size() as u64 };
    let ss = geo.sector_size as u64;
    let mut without = read_table(disk).map_err(text)?;
    let len = without
        .data_partitions()
        .iter()
        .find(|e| e.first_lba() * ss == p.offset)
        .map(|e| e.sectors() * ss)
        .ok_or("The partition is gone.")?;
    let planned = with.data_partitions().iter().find(|e| e.first_lba() * ss == to).map(|e| e.sectors() * ss);
    if planned != Some(len) {
        return Err(format!("The partition is {} now, which is not the size planned for its move.", human_size(len)));
    }
    without.remove(p.offset / ss).map_err(text)?;
    let job = MoveJob {
        disk_size: disk.size(),
        disk_id: disk_id(disk).ok_or("The disk has no partition table to identify it by.")?,
        from: p.offset,
        to,
        len,
        without: table_bytes(&without, geo),
        with: table_bytes(with, geo),
        mounted: p.volume.is_some(),
        letter: p.volume.as_ref().and_then(|v| v.letter()).and_then(|l| l.chars().next()),
    };
    let journal =
        Journal::create(&journal_path(), &job).map_err(|e| format!("The move journal cannot be created: {e}"))?;
    run_move(disk, index, journal, &job, Resume { done: 0, backup: Vec::new() }, report, cancel)
}

/// Takes the partition out of the table, copies what is left to copy, then puts it back in its new place.
fn run_move(
    disk: &WinDisk,
    index: u32,
    mut journal: Journal,
    job: &MoveJob,
    resume: Resume,
    report: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
) -> Result<(), String> {
    if !mover::finished(disk, job).map_err(text)? {
        // Held until the end, so nothing can mount the old volume again before its partition is gone.
        let locks = lock(index, job.from, job.len)?;
        for (offset, bytes) in &job.without {
            disk.write_at(*offset, bytes).map_err(text)?;
        }
        disk.flush().map_err(text)?;
        update_properties(disk).map_err(text)?;
        mover::copy(disk, &mut journal, job, resume, report, cancel)?;
        mover::finish(disk, job).map_err(text)?;
        drop(locks);
        update_properties(disk).map_err(text)?;
    }
    journal.remove().map_err(text)?;
    if job.mounted {
        let volume = mounted(index, job.to)?;
        if volume.letter().and_then(|l| l.chars().next()) != job.letter {
            set_letter(&volume, job.letter).map_err(text)?;
        }
    }
    Ok(())
}

/// A description of the move that was interrupted, if there is one.
pub struct Interrupted {
    pub description: String,
    /// Whether the move can be finished now. If not, its disk is not connected or its journal cannot be read.
    pub resumable: bool,
}

/// The current number of the disk a move was interrupted on, if it is connected.
fn find_disk(job: &MoveJob) -> Option<u32> {
    disk_indices()
        .into_iter()
        .find(|&i| WinDisk::open(i).is_ok_and(|d| d.size() == job.disk_size && disk_id(&d) == Some(job.disk_id)))
}

/// The move that was interrupted, if there is one.
pub fn interrupted_move() -> Option<Interrupted> {
    let (job, resume) = match Journal::open(&journal_path()) {
        Ok(None) => return None,
        Ok(Some((_, job, resume))) => (job, resume),
        Err(e) => {
            let description = format!("A partition move was interrupted, but its journal cannot be read: {e}");
            return Some(Interrupted { description, resumable: false });
        }
    };
    let disk = find_disk(&job);
    let description = format!(
        "A {} partition was being moved from {} to {} on {}, and {}% of it was done.",
        human_size(job.len),
        human_size(job.from),
        human_size(job.to),
        disk.map_or("a disk that is not connected now".into(), |i| format!("disk {i}")),
        resume.done * 100 / job.len.max(1)
    );
    Some(Interrupted { description, resumable: disk.is_some() })
}

/// Deletes the journal of an interrupted move that cannot be finished. Its partition stays out of the table.
pub fn forget_move() -> Result<(), String> {
    std::fs::remove_file(journal_path()).map_err(text)
}

/// Finishes the move that was interrupted, on whichever disk number its disk has now.
pub fn resume_move(progress: &mut dyn FnMut(Progress), cancel: &AtomicBool) -> Result<(), String> {
    let (journal, job, resume) =
        Journal::open(&journal_path()).map_err(text)?.ok_or("No partition move was interrupted.")?;
    let index =
        find_disk(&job).ok_or("The disk of the interrupted move is not connected. Connect it, then try again.")?;
    let disk = WinDisk::open_writable(index).map_err(text)?;
    let description = format!("Finish moving the partition to {} on disk {index}", human_size(job.to));
    let mut report =
        |fraction: f32| progress(Progress { step: 0, steps: 1, fraction, description: description.clone() });
    report(resume.done as f32 / job.len.max(1) as f32);
    run_move(&disk, index, journal, &job, resume, &mut report, cancel)
}

fn run(op: &Operation, report: &mut dyn FnMut(f32), cancel: &AtomicBool) -> Result<(), String> {
    let index = op.disk();
    let fresh = scan_disk(disk_info(index).map_err(text)?, &volumes());
    let mut planned = vec![fresh.clone()];
    apply(&mut planned, op)?;
    let planned: Disk = planned.pop().unwrap();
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
            let ntfs = matches!(&p.fs, Ok(f) if f.kind == FsKind::Ntfs);
            if ntfs && *new_size < p.size {
                resize_partition(index, p.offset, *new_size).map_err(text)?;
            }
            // Windows grows NTFS itself once the partition is in place; anything else takes its new size in the table.
            let size = if ntfs { p.size.min(*new_size) } else { *new_size };
            let ss = geo.sector_size as u64;
            let mut staged = table.clone();
            staged.resize(new_offset / ss, new_offset / ss, size / ss, geo).map_err(text)?;
            if new_offset != offset {
                move_partition(&disk, index, p, *new_offset, &staged, report, cancel)?;
            } else if read_table(&disk).map_err(text)? != staged {
                let _locks = lock(index, p.offset, p.size)?;
                write_table(&disk, &staged, geo)?;
            }
            if *new_size > size {
                mounted(index, *new_offset)?;
                resize_partition(index, *new_offset, *new_size).map_err(text)?;
            }
            Ok(())
        }
    }
}
