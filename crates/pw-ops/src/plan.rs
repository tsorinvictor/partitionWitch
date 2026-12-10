use pw_core::{MIB, human_size};
use pw_fs::{FsInfo, FsKind, check_format, check_resize as check_fs_resize, validate_label};
use pw_layout::{
    Geometry, NewPartition, PartitionEntry, Style, Table,
    types::{
        GPT_BASIC_DATA, GPT_EFI_SYSTEM, GPT_MS_RESERVED, GPT_WINDOWS_RECOVERY, gpt_type_for_mbr, is_hidden,
        mbr_type_for_gpt,
    },
};
use pw_win::{Disk, Partition, Volume, free_letters};

use crate::{FormatSpec, Operation};

const PROTECTED: &str = "Windows runs or starts from this partition, so it cannot be changed while Windows is running.";
const SYSTEM_DISK: &str = "Windows runs from this disk. Converting it would stop Windows from starting.";
const LIVE: &str = "Windows runs or starts from this partition, so it cannot be copied while Windows is running.";

/// The partition Windows runs from, and the EFI system partition it boots from.
pub fn is_protected(disk: &Disk, p: &Partition) -> bool {
    p.is_system || (p.is_efi_system() && disk.has_system())
}

fn partition_at(disk: &Disk, offset: u64) -> Result<usize, String> {
    disk.partitions
        .iter()
        .position(|p| p.offset == offset)
        .ok_or_else(|| format!("Disk {} has no partition at byte {offset}.", disk.info.index))
}

fn changeable(disk: &Disk, offset: u64) -> Result<usize, String> {
    let i = partition_at(disk, offset)?;
    if is_protected(disk, &disk.partitions[i]) { Err(PROTECTED.into()) } else { Ok(i) }
}

fn table_of(disk: &Disk) -> Result<Table, String> {
    disk.table.clone().map_err(|e| format!("Disk {} cannot be read: {e}", disk.info.index))
}

fn unformatted() -> FsInfo {
    FsInfo { kind: FsKind::Unknown, label: None, serial: None, cluster_size: None, total_bytes: None, used_bytes: None }
}

/// Re-derives the partition list from `table`, keeping what is known about partitions that did not move.
fn rebuild(disk: &mut Disk, table: Table) {
    let ss = disk.info.sector_size as u64;
    let old = std::mem::take(&mut disk.partitions);
    disk.partitions = table
        .data_partitions()
        .into_iter()
        .map(|entry| {
            let (offset, size) = (entry.first_lba() * ss, entry.sectors() * ss);
            match old.iter().find(|p| p.offset == offset) {
                Some(p) => Partition { entry, size, ..p.clone() },
                None => Partition { offset, size, entry, fs: Ok(unformatted()), volume: None, is_system: false },
            }
        })
        .collect();
    disk.table = Ok(table);
}

fn check_spec(spec: &FormatSpec, size: u64, sector_size: u32) -> Result<(FsKind, String), String> {
    let kind = check_format(spec.fs.kind(), size, sector_size, spec.cluster_size)?;
    Ok((kind, validate_label(kind, &spec.label)?))
}

fn planned_fs(kind: FsKind, label: String, spec: &FormatSpec, size: u64) -> FsInfo {
    FsInfo {
        kind,
        label: Some(label).filter(|l| !l.is_empty()),
        serial: None,
        cluster_size: spec.cluster_size,
        total_bytes: Some(size),
        used_bytes: Some(0),
    }
}

/// The MBR type Windows expects for `kind`, kept hidden if `current` was a hidden type.
fn mbr_type_for(kind: FsKind, current: u8) -> u8 {
    let visible = match kind {
        FsKind::Fat12 => 0x01,
        FsKind::Fat16 => 0x0E,
        FsKind::Fat32 => 0x0C,
        _ => 0x07,
    };
    if is_hidden(current) && current != 0x27 { visible | 0x10 } else { visible }
}

/// Gives FAT partitions the MBR type Windows expects for them: a converted table starts them all as 0x07.
fn match_fs_types(disk: &mut Disk) -> Result<(), String> {
    let mut table = table_of(disk)?;
    if !matches!(table, Table::Mbr(_)) {
        return Ok(());
    }
    for p in &disk.partitions {
        if let (PartitionEntry::Mbr(m), Ok(fs)) = (&p.entry, &p.fs)
            && matches!(m.type_id, 0x07 | 0x17)
        {
            table.set_mbr_type(m.first_lba, mbr_type_for(fs.kind, m.type_id)).map_err(|e| e.to_string())?;
        }
    }
    rebuild(disk, table);
    Ok(())
}

/// Whether the file system in `old` can take a partition of `new_size`, updating `info` to match.
fn check_resize(info: &mut FsInfo, old: &Partition, new_size: u64) -> Result<(), String> {
    match info.kind {
        FsKind::Ntfs if old.volume.is_none() => {
            Err("Windows has not mounted this partition, so it cannot resize its file system.".into())
        }
        FsKind::Ntfs => {
            let used = info.used_bytes.unwrap_or(0);
            if new_size <= used {
                return Err(format!("The file system holds {}, so the partition must be larger.", human_size(used)));
            }
            info.total_bytes = info.total_bytes.map(|t| (t + new_size).saturating_sub(old.size));
            Ok(())
        }
        FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 | FsKind::ExFat => {
            info.total_bytes = Some(check_fs_resize(info, old.size, new_size)?);
            Ok(())
        }
        FsKind::Unknown if new_size > old.size => Ok(()),
        FsKind::Unknown => {
            Err("Partition Witch cannot tell what this partition holds, so it can make it larger but not smaller."
                .into())
        }
        kind => Err(format!("Partition Witch cannot resize {} file systems yet. It can move them.", kind.name())),
    }
}

fn mounted_volume(p: &Partition) -> Option<&Volume> {
    p.volume.as_ref().filter(|v| !v.guid_path.is_empty())
}

/// The two steps of a split: shrinking the partition at `offset` to `size`, then creating a partition after it.
pub(crate) fn split_ops(
    disk: &Disk,
    offset: u64,
    size: u64,
    format: Option<FormatSpec>,
    letter: Option<char>,
) -> Result<[Operation; 2], String> {
    let p = &disk.partitions[changeable(disk, offset)?];
    if size == 0 || size >= p.size {
        return Err("The first part must be smaller than the partition.".into());
    }
    let logical = matches!(&p.entry, PartitionEntry::Mbr(m) if m.is_logical());
    let index = disk.info.index;
    Ok([
        Operation::Resize { disk: index, offset, new_offset: offset, new_size: size },
        Operation::Create { disk: index, offset: offset + size, size: p.size - size, logical, format, letter },
    ])
}

/// The steps of a merge once the files are copied: deleting the partition at `other`, then growing the partition at
/// `offset` over both. Checks that the files can be copied first.
pub(crate) fn merge_ops(disk: &Disk, offset: u64, other: u64, folder: &str) -> Result<[Operation; 2], String> {
    let kept = &disk.partitions[changeable(disk, offset)?];
    let gone = &disk.partitions[changeable(disk, other)?];
    if offset == other {
        return Err("Choose another partition to merge.".into());
    }
    let folder = folder.trim();
    if folder.is_empty()
        || folder.len() > 200
        || folder.chars().any(char::is_control)
        || folder.contains(['"', '*', '/', ':', '<', '>', '?', '\\', '|'])
        || folder.ends_with('.')
    {
        return Err("Choose a folder name without \" * / : < > ? \\ | and not ending in a dot.".into());
    }
    if mounted_volume(kept).is_none() || mounted_volume(gone).is_none() {
        return Err(
            "Windows must have both partitions mounted to copy the files. Apply the pending changes first.".into()
        );
    }
    let (start, end) = (kept.offset.min(gone.offset), (kept.offset + kept.size).max(gone.offset + gone.size));
    if disk
        .partitions
        .iter()
        .any(|p| p.offset > start && p.offset + p.size < end && ![offset, other].contains(&p.offset))
    {
        return Err("Only neighbouring partitions can be merged.".into());
    }
    let (Ok(kept_fs), Ok(gone_fs)) = (&kept.fs, &gone.fs) else {
        return Err("The file systems cannot be read.".into());
    };
    let free = kept_fs.total_bytes.zip(kept_fs.used_bytes).map(|(t, u)| t.saturating_sub(u));
    match (free, gone_fs.used_bytes) {
        (Some(free), Some(used)) if free > used => {}
        (Some(free), Some(used)) => {
            return Err(format!(
                "The partition to merge holds {}, but the other has only {} free.",
                human_size(used),
                human_size(free)
            ));
        }
        _ => return Err("Partition Witch cannot tell how much space the files need.".into()),
    }
    let index = disk.info.index;
    Ok([
        Operation::Delete { disk: index, offset: other },
        Operation::Resize { disk: index, offset, new_offset: start, new_size: end - start },
    ])
}

fn disk_of(disks: &[Disk], index: u32) -> Result<&Disk, String> {
    disks.iter().find(|d| d.info.index == index).ok_or_else(|| format!("Disk {index} was not found."))
}

/// Adds a partition of the same type as `source` in the free region `(first_lba, sectors)`, with its attributes and
/// name on GPT, and returns its first sector.
pub(crate) fn add_like(
    table: &mut Table,
    source: &Partition,
    first_lba: u64,
    sectors: u64,
    logical: bool,
    geo: Geometry,
) -> Result<u64, String> {
    let kind = source.fs.as_ref().map_or(FsKind::Unknown, |f| f.kind);
    let (mbr_type, gpt_type, attributes, name) = match &source.entry {
        PartitionEntry::Mbr(m) => {
            let (guid, attributes) = gpt_type_for_mbr(m.type_id).unwrap_or((GPT_BASIC_DATA, 0));
            (m.type_id, guid, attributes, "Basic data partition".to_string())
        }
        PartitionEntry::Gpt(g) => (
            mbr_type_for_gpt(&g.type_guid, g.attributes).unwrap_or_else(|| mbr_type_for(kind, 0)),
            g.type_guid,
            g.attributes,
            g.name.clone(),
        ),
    };
    let new = NewPartition { first_lba, sectors, logical, mbr_type, gpt_type, name };
    let first_lba = table.add(new, geo).map_err(|e| e.to_string())?;
    if let Table::Gpt(gpt) = table
        && let Some(p) = gpt.partitions.iter_mut().find(|p| p.first_lba == first_lba)
    {
        p.attributes = attributes;
    }
    Ok(first_lba)
}

/// The partition a copy is made from, checked that it can be copied onto a disk with sectors of `sector_size`.
fn copy_source(disks: &[Disk], from_disk: u32, from_offset: u64, sector_size: u32) -> Result<Partition, String> {
    let from = disk_of(disks, from_disk)?;
    let p = &from.partitions[partition_at(from, from_offset)?];
    if is_protected(from, p) {
        return Err(LIVE.into());
    }
    if from.info.sector_size != sector_size {
        return Err(format!(
            "Disk {from_disk} has sectors of {} bytes and the other disk {sector_size}, and a file system cannot be \
             copied between them.",
            from.info.sector_size
        ));
    }
    Ok(p.clone())
}

/// The table `disk` starts from when `from` is copied onto it: empty, of the same style, with the same MBR boot code.
fn blank_like(from: &Disk, disk: &Disk) -> Result<Table, String> {
    let style = match &from.table {
        Ok(Table::Mbr(_)) => Style::Mbr,
        Ok(Table::Gpt(_)) => Style::Gpt,
        _ => return Err(format!("Disk {} has no partitions to copy.", from.info.index)),
    };
    let mut table = Table::new(style, disk.geometry()).map_err(|e| e.to_string())?;
    if let (Table::Mbr(new), Ok(Table::Mbr(old))) = (&mut table, &from.table) {
        new.boot_code.clone_from(&old.boot_code);
    }
    Ok(table)
}

/// Whether a disk copy grows `p` when it fills the disk: data partitions whose file system can grow.
fn grows(p: &Partition) -> bool {
    let data = match &p.entry {
        PartitionEntry::Mbr(m) => matches!(m.type_id, 0x01 | 0x04 | 0x06 | 0x07 | 0x0B | 0x0C | 0x0E),
        PartitionEntry::Gpt(g) => g.type_guid == GPT_BASIC_DATA,
    };
    let kind = p.fs.as_ref().map_or(FsKind::Unknown, |f| f.kind);
    data && match kind {
        FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 | FsKind::ExFat => true,
        // Windows grows NTFS, and only on a volume it mounts.
        FsKind::Ntfs => p.volume.is_some(),
        _ => false,
    }
}

/// The copies of `parts`, in order along the disk, each `growth` larger, and where the last one ends. The gap before
/// each partition stays as it was, but a logical partition needs 1 MiB before it for its EBR.
fn lay_out(
    parts: &[&Partition],
    growth: &dyn Fn(&Partition) -> u64,
    from_disk: u32,
    disk: u32,
    every_sector: bool,
) -> (Vec<Operation>, u64) {
    let mut ops = Vec::new();
    let (mut source_end, mut cursor) = (0, 0);
    for &p in parts {
        let logical = matches!(&p.entry, PartitionEntry::Mbr(m) if m.is_logical());
        let ebr = if logical { MIB } else { 0 };
        let size = p.size + growth(p);
        let region = (cursor + p.offset.saturating_sub(source_end)).saturating_sub(ebr).max(cursor);
        ops.push(Operation::Copy {
            from_disk,
            from_offset: p.offset,
            disk,
            offset: region,
            size: ebr + size,
            logical,
            letter: None,
            every_sector,
        });
        if matches!(&p.entry, PartitionEntry::Mbr(m) if m.bootable) {
            ops.push(Operation::SetActive { disk, offset: region + ebr, active: true });
        }
        (source_end, cursor) = (p.offset + p.size, region + ebr + size);
    }
    (ops, cursor)
}

/// The empty table `disk` gets when `from_disk` is copied onto it, and the copies to make on it in order.
pub(crate) fn copy_disk_ops(
    disks: &[Disk],
    from_disk: u32,
    disk: u32,
    fit: bool,
    every_sector: bool,
) -> Result<(Table, Vec<Operation>), String> {
    if from_disk == disk {
        return Err("Choose another disk to copy onto.".into());
    }
    let (from, to) = (disk_of(disks, from_disk)?, disk_of(disks, disk)?);
    if to.partitions.iter().any(|p| is_protected(to, p)) {
        return Err(PROTECTED.replace("this partition", "this disk"));
    }
    if from.dynamic.is_some() {
        return Err("Dynamic disks cannot be copied.".into());
    }
    let table = blank_like(from, to)?;
    let mut parts: Vec<&Partition> = from.partitions.iter().collect();
    if parts.is_empty() {
        return Err(format!("Disk {from_disk} has no partitions to copy."));
    }
    parts.sort_by_key(|p| p.offset);

    let ss = to.info.sector_size as u64;
    let end = table.usable(to.geometry()).1 * ss;
    // Laid out at their own sizes first: copying can move logical partitions on, to make room for their EBRs, so
    // only the end of that layout tells how much space is left to grow into.
    let (_, packed_end) = lay_out(&parts, &|_| 0, from_disk, disk, every_sector);
    let extra = end.saturating_sub(packed_end);
    let growing: u128 = parts.iter().filter(|p| grows(p)).map(|p| p.size as u128).sum();
    let growth = |p: &Partition| match fit && grows(p) {
        true => (extra as u128 * p.size as u128 / growing) as u64 / MIB * MIB,
        false => 0,
    };
    let (ops, cursor) = lay_out(&parts, &growth, from_disk, disk, every_sector);
    if cursor > end {
        return Err(format!(
            "Disk {disk} is too small: the partitions of disk {from_disk} need {}.",
            human_size(cursor + (to.info.size - end))
        ));
    }
    Ok((table, ops))
}

/// What a migration does with a partition of the Windows disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// The EFI system partition: made afresh, and filled by bcdboot.
    Efi,
    /// The Microsoft Reserved partition, which holds nothing: only its place is kept.
    Reserved,
    /// In use while Windows runs, so copied from a Volume Shadow Copy snapshot.
    Live,
    /// Copied like any other partition.
    Copy,
}

/// A partition a migration takes along, and the place and size its copy gets.
pub(crate) struct Migrated {
    pub source: Partition,
    pub role: Role,
    pub offset: u64,
    pub size: u64,
}

fn is_ntfs_volume(p: &Partition) -> bool {
    p.volume.is_some() && p.fs.as_ref().is_ok_and(|f| f.kind == FsKind::Ntfs)
}

/// The partitions Windows needs to start, along the disk: on GPT the EFI system, Microsoft Reserved, Windows and
/// recovery partitions; on MBR the active partition, Windows' own and recovery partitions.
fn os_partitions(disk: &Disk) -> Vec<(&Partition, Role)> {
    let mut parts: Vec<_> = disk
        .partitions
        .iter()
        .filter_map(|p| {
            let role = match &p.entry {
                _ if p.is_system => Role::Live,
                PartitionEntry::Gpt(g) if g.type_guid == GPT_EFI_SYSTEM => Role::Efi,
                PartitionEntry::Gpt(g) if g.type_guid == GPT_MS_RESERVED => Role::Reserved,
                PartitionEntry::Gpt(g) if g.type_guid == GPT_WINDOWS_RECOVERY => Role::Copy,
                // Windows keeps the boot configuration open on the active partition, so it cannot be locked.
                PartitionEntry::Mbr(m) if m.bootable && is_ntfs_volume(p) => Role::Live,
                PartitionEntry::Mbr(m) if m.bootable || m.type_id == 0x27 => Role::Copy,
                _ => return None,
            };
            Some((p, role))
        })
        .collect();
    parts.sort_by_key(|(p, _)| p.offset);
    parts
}

/// The empty table `disk` starts from when Windows migrates onto it from `from_disk`, and the partitions it takes,
/// packed from the first 1 MiB on.
pub(crate) fn migrate_plan(
    disks: &[Disk],
    from_disk: u32,
    disk: u32,
    fit: bool,
) -> Result<(Table, Vec<Migrated>), String> {
    if from_disk == disk {
        return Err("Choose another disk to migrate Windows to.".into());
    }
    let (from, to) = (disk_of(disks, from_disk)?, disk_of(disks, disk)?);
    if !from.has_system() {
        return Err(format!("Windows does not run from disk {from_disk}."));
    }
    if from.dynamic.is_some() {
        return Err("Windows runs from a dynamic disk, which Partition Witch cannot migrate.".into());
    }
    if from.info.sector_size != to.info.sector_size {
        return Err(format!(
            "Disk {from_disk} has sectors of {} bytes and disk {disk} {}, and a file system cannot be copied between \
             them.",
            from.info.sector_size, to.info.sector_size
        ));
    }
    let parts = os_partitions(from);
    if parts.iter().any(|(p, _)| p.fs.as_ref().is_ok_and(|f| f.kind == FsKind::BitLocker)) {
        return Err("A partition Windows needs is encrypted with BitLocker. Its copy would not be encrypted, so \
                    Partition Witch does not migrate it."
            .into());
    }
    let table = blank_like(from, to)?;
    let end = table.usable(to.geometry()).1 * to.info.sector_size as u64;
    let lay_out = |extra: u64| {
        let mut cursor = MIB;
        let placed: Vec<Migrated> = parts
            .iter()
            .map(|&(p, role)| {
                let grow = if p.is_system { extra } else { 0 };
                let m = Migrated { source: p.clone(), role, offset: cursor.next_multiple_of(MIB), size: p.size + grow };
                cursor = m.offset + m.size;
                m
            })
            .collect();
        (placed, cursor)
    };
    let (placed, packed_end) = lay_out(0);
    if packed_end > end {
        return Err(format!(
            "Disk {disk} is too small: Windows' partitions need {}.",
            human_size(packed_end + (to.info.size - end))
        ));
    }
    if !fit {
        return Ok((table, placed));
    }
    Ok((table, lay_out((end - packed_end) / MIB * MIB).0))
}

fn letters_in(disks: &[Disk]) -> Vec<char> {
    disks.iter().flat_map(|d| &d.partitions).filter_map(|p| p.volume.as_ref()?.letter()?.chars().next()).collect()
}

/// Letters a partition can be given: free on the system once the queued changes are taken into account.
pub fn available_letters(real: &[Disk], planned: &[Disk]) -> Vec<char> {
    let free = free_letters();
    let on_disks = letters_in(real);
    let taken = letters_in(planned);
    ('C'..='Z').filter(|c| (free.contains(c) || on_disks.contains(c)) && !taken.contains(c)).collect()
}

fn with_letter(volume: Option<&Volume>, letter: Option<char>) -> Option<Volume> {
    let mut v =
        volume.cloned().unwrap_or(Volume { guid_path: String::new(), mount_points: Vec::new(), extents: Vec::new() });
    v.mount_points.retain(|m| !(m.len() == 3 && m.ends_with(":\\")));
    if let Some(l) = letter {
        v.mount_points.insert(0, format!("{l}:\\"));
    }
    (volume.is_some() || letter.is_some()).then_some(v)
}

/// Applies `op` to the in-memory disks, or explains why it cannot be done.
pub fn apply(disks: &mut [Disk], op: &Operation) -> Result<(), String> {
    if let Operation::Create { letter: Some(l), .. }
    | Operation::SetLetter { letter: Some(l), .. }
    | Operation::Copy { letter: Some(l), .. } = op
        && letters_in(disks).contains(l)
    {
        return Err(format!("The letter {l}: is already in use."));
    }
    let source = match op {
        Operation::Copy { from_disk, from_offset, .. } => {
            Some(copy_source(disks, *from_disk, *from_offset, disk_of(disks, op.disk())?.info.sector_size)?)
        }
        Operation::MigrateOs { from_disk, disk, fit } => {
            let (mut table, parts) = migrate_plan(disks, *from_disk, *disk, *fit)?;
            let target = disks.iter_mut().find(|d| d.info.index == *disk).unwrap();
            let geo = target.geometry();
            let ss = geo.sector_size as u64;
            for m in &parts {
                let first_lba = add_like(&mut table, &m.source, m.offset / ss, m.size / ss, false, geo)?;
                if matches!(&m.source.entry, PartitionEntry::Mbr(e) if e.bootable) {
                    table.set_active(first_lba, true).map_err(|e| e.to_string())?;
                }
            }
            target.dynamic = None;
            rebuild(target, table);
            for m in parts {
                let fs = match m.role {
                    Role::Efi => {
                        let kind = check_format(FsKind::Fat32, m.size, geo.sector_size, None)?;
                        Ok(FsInfo { kind, total_bytes: Some(m.size), used_bytes: Some(0), ..unformatted() })
                    }
                    Role::Reserved => Ok(unformatted()),
                    Role::Live | Role::Copy => {
                        let mut fs = m.source.fs.clone();
                        if m.size > m.source.size {
                            let info = fs.as_mut().map_err(|_| "Windows' file system cannot be read.".to_string())?;
                            check_resize(info, &m.source, m.size)?;
                        }
                        fs
                    }
                };
                let p = target.partitions.iter_mut().find(|p| p.offset == m.offset).unwrap();
                (p.fs, p.volume) = (fs, None);
            }
            return Ok(());
        }
        Operation::CopyDisk { from_disk, disk, fit, every_sector } => {
            let (table, copies) = copy_disk_ops(disks, *from_disk, *disk, *fit, *every_sector)?;
            let target = disks.iter_mut().find(|d| d.info.index == *disk).unwrap();
            target.dynamic = None;
            rebuild(target, table);
            for sub in copies {
                apply(disks, &sub)?;
            }
            return Ok(());
        }
        _ => None,
    };
    let disk = disks
        .iter_mut()
        .find(|d| d.info.index == op.disk())
        .ok_or_else(|| format!("Disk {} was not found.", op.disk()))?;
    match op {
        Operation::Split { offset, size, format, letter, .. } => {
            for sub in split_ops(disk, *offset, *size, format.clone(), *letter)? {
                apply(disks, &sub)?;
            }
            return Ok(());
        }
        Operation::Merge { offset, other, folder, .. } => {
            let moved = disk.partitions[partition_at(disk, *other)?].fs.as_ref().ok().and_then(|f| f.used_bytes);
            let new_offset = (*offset).min(*other);
            for sub in merge_ops(disk, *offset, *other, folder)? {
                apply(disks, &sub)?;
            }
            let disk = disks.iter_mut().find(|d| d.info.index == op.disk()).unwrap();
            let i = partition_at(disk, new_offset)?;
            if let Ok(fs) = &mut disk.partitions[i].fs {
                fs.used_bytes = fs.used_bytes.zip(moved).map(|(a, b)| a + b);
            }
            return Ok(());
        }
        _ => {}
    }
    let geo = disk.geometry();
    let ss = geo.sector_size as u64;

    match op {
        Operation::Initialize { style, .. } => {
            if !matches!(disk.table, Ok(Table::Uninitialized)) {
                return Err(format!("Disk {} is already initialized.", disk.info.index));
            }
            rebuild(disk, Table::new(*style, geo).map_err(|e| e.to_string())?);
        }
        Operation::Create { offset, size, logical, format, letter, .. } => {
            if offset % ss != 0 || size % ss != 0 {
                return Err("The partition must start and end on a sector boundary.".into());
            }
            let mut table = table_of(disk)?;
            let new = NewPartition {
                first_lba: offset / ss,
                sectors: size / ss,
                logical: *logical,
                mbr_type: 0x07,
                gpt_type: GPT_BASIC_DATA,
                name: "Basic data partition".into(),
            };
            let first_lba = table.add(new, geo).map_err(|e| e.to_string())?;
            let part_size = table.data_partitions().iter().find(|p| p.first_lba() == first_lba).unwrap().sectors() * ss;
            let fs = match format {
                Some(spec) => {
                    let (kind, label) = check_spec(spec, part_size, geo.sector_size)?;
                    if matches!(table, Table::Mbr(_)) {
                        table.set_mbr_type(first_lba, mbr_type_for(kind, 0)).map_err(|e| e.to_string())?;
                    }
                    planned_fs(kind, label, spec, part_size)
                }
                None => unformatted(),
            };
            rebuild(disk, table);
            let p = disk.partitions.iter_mut().find(|p| p.offset == first_lba * ss).unwrap();
            p.fs = Ok(fs);
            p.volume = with_letter(None, *letter);
        }
        Operation::Delete { offset, .. } => {
            changeable(disk, *offset)?;
            let mut table = table_of(disk)?;
            table.remove(offset / ss).map_err(|e| e.to_string())?;
            rebuild(disk, table);
        }
        Operation::DeleteAll { .. } | Operation::WipeDisk { .. } => {
            if disk.partitions.iter().any(|p| is_protected(disk, p)) {
                return Err(PROTECTED.replace("this partition", "this disk"));
            }
            match op {
                Operation::WipeDisk { .. } => {
                    disk.table = Ok(Table::Uninitialized);
                    disk.partitions.clear();
                }
                _ => {
                    let mut table = table_of(disk)?;
                    table.clear();
                    rebuild(disk, table);
                }
            }
        }
        Operation::Format { offset, spec, .. } => {
            let i = changeable(disk, *offset)?;
            let (kind, label) = check_spec(spec, disk.partitions[i].size, geo.sector_size)?;
            let mut table = table_of(disk)?;
            let lba = offset / ss;
            match &disk.partitions[i].entry {
                PartitionEntry::Mbr(m) => table.set_mbr_type(lba, mbr_type_for(kind, m.type_id)),
                PartitionEntry::Gpt(g)
                    if ![GPT_BASIC_DATA, GPT_EFI_SYSTEM, GPT_WINDOWS_RECOVERY].contains(&g.type_guid) =>
                {
                    table.set_gpt_type(lba, GPT_BASIC_DATA)
                }
                PartitionEntry::Gpt(_) => Ok(()),
            }
            .map_err(|e| e.to_string())?;
            rebuild(disk, table);
            let i = partition_at(disk, *offset)?;
            let p = &mut disk.partitions[i];
            p.fs = Ok(planned_fs(kind, label, spec, p.size));
        }
        Operation::SetLabel { offset, label, .. } => {
            let i = partition_at(disk, *offset)?;
            let fs = disk.partitions[i].fs.as_mut().map_err(|_| "The file system cannot be read.".to_string())?;
            fs.label = Some(validate_label(fs.kind, label)?).filter(|l| !l.is_empty());
        }
        Operation::SetLetter { offset, letter, .. } => {
            let i = changeable(disk, *offset)?;
            let p = &mut disk.partitions[i];
            p.volume = with_letter(p.volume.as_ref(), *letter);
        }
        Operation::SetActive { offset, active, .. } => {
            changeable(disk, *offset)?;
            if disk.has_system() {
                return Err(
                    "Changing the active partition on the disk Windows runs from could stop it from starting.".into()
                );
            }
            let mut table = table_of(disk)?;
            table.set_active(offset / ss, *active).map_err(|e| e.to_string())?;
            rebuild(disk, table);
        }
        Operation::SetHidden { offset, hidden, .. } => {
            changeable(disk, *offset)?;
            let mut table = table_of(disk)?;
            table.set_hidden(offset / ss, *hidden).map_err(|e| e.to_string())?;
            rebuild(disk, table);
            if *hidden {
                let i = partition_at(disk, *offset)?;
                disk.partitions[i].volume = None;
            }
        }
        Operation::SetMbrType { offset, type_id, .. } => {
            changeable(disk, *offset)?;
            let mut table = table_of(disk)?;
            table.set_mbr_type(offset / ss, *type_id).map_err(|e| e.to_string())?;
            rebuild(disk, table);
        }
        Operation::SetGptType { offset, type_guid, .. } => {
            changeable(disk, *offset)?;
            let mut table = table_of(disk)?;
            table.set_gpt_type(offset / ss, *type_guid).map_err(|e| e.to_string())?;
            rebuild(disk, table);
        }
        Operation::SetSerial { offset, serial, .. } => {
            let i = changeable(disk, *offset)?;
            let fs = disk.partitions[i].fs.as_mut().map_err(|_| "The file system cannot be read.".to_string())?;
            if !matches!(fs.kind, FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 | FsKind::ExFat | FsKind::Ntfs) {
                return Err(format!("{} volumes have no serial number to change.", fs.kind.name()));
            }
            fs.serial = Some(format!("{:04X}-{:04X}", serial >> 16, serial & 0xFFFF));
        }
        Operation::ToLogical { offset, .. } | Operation::ToPrimary { offset, .. } => {
            changeable(disk, *offset)?;
            let mut table = table_of(disk)?;
            let result = match op {
                Operation::ToLogical { .. } => table.to_logical(offset / ss),
                _ => table.to_primary(offset / ss),
            };
            result.map_err(|e| e.to_string())?;
            rebuild(disk, table);
        }
        Operation::WipePartition { offset, .. } => {
            let i = changeable(disk, *offset)?;
            disk.partitions[i].fs = Ok(unformatted());
        }
        Operation::ConvertStyle { style, .. } => {
            if disk.has_system() {
                return Err(SYSTEM_DISK.into());
            }
            let table = table_of(disk)?.convert(*style, geo).map_err(|e| e.to_string())?;
            rebuild(disk, table);
            match_fs_types(disk)?;
        }
        Operation::ToBasic { .. } => {
            if disk.has_system() {
                return Err(SYSTEM_DISK.into());
            }
            let dynamic = match &disk.dynamic {
                Some(Ok(d)) => d.clone(),
                Some(Err(e)) => return Err(format!("The dynamic disk database cannot be read: {e}")),
                None => return Err("This is not a dynamic disk.".into()),
            };
            let table = table_of(disk)?.to_basic(&dynamic.ldm, geo).map_err(|e| e.to_string())?;
            rebuild(disk, table);
            for (v, (fs, volume)) in dynamic.ldm.volumes.iter().zip(dynamic.contents) {
                let i = partition_at(disk, v.extents[0].0 * ss)?;
                disk.partitions[i].fs = fs;
                disk.partitions[i].volume = volume;
            }
            disk.dynamic = None;
            match_fs_types(disk)?;
        }
        Operation::RepairGpt { .. } => {
            let table = table_of(disk)?.repair_gpt(geo).map_err(|e| e.to_string())?;
            rebuild(disk, table);
        }
        Operation::Split { .. }
        | Operation::Merge { .. }
        | Operation::CopyDisk { .. }
        | Operation::MigrateOs { .. } => {
            unreachable!("handled above")
        }
        Operation::Copy { offset, size, logical, letter, .. } => {
            let source = source.unwrap();
            if offset % ss != 0 || size % ss != 0 {
                return Err("The partition must start and end on a sector boundary.".into());
            }
            let mut table = table_of(disk)?;
            let first_lba = add_like(&mut table, &source, offset / ss, size / ss, *logical, geo)?;
            let new_size = table.data_partitions().iter().find(|p| p.first_lba() == first_lba).unwrap().sectors() * ss;
            if new_size < source.size {
                return Err(format!(
                    "The copy needs {} of free space.",
                    human_size(source.size + size.saturating_sub(new_size))
                ));
            }
            let mut fs = source.fs.clone();
            if new_size > source.size {
                let info = fs.as_mut().map_err(|_| {
                    "The file system cannot be read, so the copy must be the same size as the partition.".to_string()
                })?;
                check_resize(info, &source, new_size)?;
            }
            rebuild(disk, table);
            let p = disk.partitions.iter_mut().find(|p| p.offset == first_lba * ss).unwrap();
            p.fs = fs;
            p.volume = with_letter(None, *letter);
        }
        Operation::Resize { offset, new_offset, new_size, .. } => {
            let old = disk.partitions[changeable(disk, *offset)?].clone();
            if new_offset % ss != 0 || new_size % ss != 0 {
                return Err("The partition must start and end on a sector boundary.".into());
            }
            if (*new_offset, *new_size) == (old.offset, old.size) {
                return Err("The partition already has this place and size.".into());
            }
            let mut fs = old.fs.clone();
            if *new_size != old.size {
                let info =
                    fs.as_mut().map_err(|_| "The file system cannot be read, so it cannot be resized.".to_string())?;
                check_resize(info, &old, *new_size)?;
            }
            let mut table = table_of(disk)?;
            table.resize(offset / ss, new_offset / ss, new_size / ss, geo).map_err(|e| e.to_string())?;
            rebuild(disk, table);
            let i = partition_at(disk, *new_offset)?;
            disk.partitions[i].fs = fs;
            disk.partitions[i].volume = old.volume;
        }
    }
    Ok(())
}

/// The disks as they will be once `ops` have run, or the first step that cannot be done.
pub fn simulate(disks: &[Disk], ops: &[Operation]) -> Result<Vec<Disk>, String> {
    let mut planned = disks.to_vec();
    for (i, op) in ops.iter().enumerate() {
        apply(&mut planned, op).map_err(|e| format!("Step {}: {e}", i + 1))?;
    }
    Ok(planned)
}

#[cfg(test)]
mod tests {
    use pw_core::MIB;
    use pw_layout::{Ldm, LdmKind, LdmVolume, MbrPartition, Style};
    use pw_win::{DiskInfo, Dynamic};

    use super::*;
    use crate::{FsChoice, WipeMethod};

    fn disk(index: u32, mib: u64, table: Table) -> Disk {
        let info = DiskInfo {
            index,
            vendor: String::new(),
            model: "Test".into(),
            serial: String::new(),
            firmware: String::new(),
            bus: "Virtual",
            removable: false,
            ssd: None,
            size: mib * MIB,
            sector_size: 512,
            physical_sector_size: None,
        };
        Disk { info, table: Ok(table), partitions: Vec::new(), dynamic: None }
    }

    fn spec(fs: FsChoice, label: &str) -> FormatSpec {
        FormatSpec { fs, label: label.into(), cluster_size: None }
    }

    fn create(offset_mib: u64, size_mib: u64, format: Option<FormatSpec>) -> Operation {
        Operation::Create {
            disk: 1,
            offset: offset_mib * MIB,
            size: size_mib * MIB,
            logical: false,
            format,
            letter: None,
        }
    }

    fn system_disk() -> Vec<Disk> {
        let mut disks = simulate(
            &[disk(1, 500, Table::Uninitialized)],
            &[
                Operation::Initialize { disk: 1, style: Style::Gpt },
                create(1, 100, Some(spec(FsChoice::Fat32, "EFI"))),
                create(101, 300, Some(spec(FsChoice::Ntfs, "Windows"))),
            ],
        )
        .unwrap();
        disks[0].partitions[0].entry = match &disks[0].partitions[0].entry {
            PartitionEntry::Gpt(g) => {
                PartitionEntry::Gpt(pw_layout::GptPartition { type_guid: GPT_EFI_SYSTEM, ..g.clone() })
            }
            other => other.clone(),
        };
        disks[0].partitions[1].is_system = true;
        disks
    }

    #[test]
    fn initialize_then_create_and_format() {
        let disks = vec![disk(1, 500, Table::Uninitialized)];
        assert!(simulate(&disks, &[create(1, 100, None)]).is_err(), "not initialized yet");
        let ops = [
            Operation::Initialize { disk: 1, style: Style::Gpt },
            create(1, 100, Some(spec(FsChoice::Fat32, "photos"))),
            create(101, 50, None),
        ];
        let planned = simulate(&disks, &ops).unwrap();
        let parts = &planned[0].partitions;
        assert_eq!(parts.len(), 2);
        let fs = parts[0].fs.as_ref().unwrap();
        assert_eq!((fs.kind, fs.label.as_deref()), (FsKind::Fat32, Some("PHOTOS")));
        assert_eq!(parts[1].fs.as_ref().unwrap().kind, FsKind::Unknown);
        assert!(disks[0].partitions.is_empty(), "the real disks are untouched");
    }

    #[test]
    fn bad_formats_are_refused_up_front() {
        let disks = vec![disk(1, 500, Table::Uninitialized)];
        let init = Operation::Initialize { disk: 1, style: Style::Mbr };
        let err = simulate(&disks, &[init.clone(), create(1, 16, Some(spec(FsChoice::Fat32, "")))]).unwrap_err();
        assert!(err.starts_with("Step 2:"), "{err}");
        assert!(simulate(&disks, &[init, create(1, 100, Some(spec(FsChoice::Fat32, "a/b")))]).is_err());
    }

    #[test]
    fn mbr_types_follow_the_file_system() {
        let disks = vec![disk(1, 500, Table::Uninitialized)];
        let mut ops =
            vec![Operation::Initialize { disk: 1, style: Style::Mbr }, create(1, 100, Some(spec(FsChoice::Fat32, "")))];
        let planned = simulate(&disks, &ops).unwrap();
        assert!(matches!(&planned[0].partitions[0].entry, PartitionEntry::Mbr(m) if m.type_id == 0x0C));
        ops.push(Operation::SetHidden { disk: 1, offset: MIB, hidden: true });
        ops.push(Operation::Format { disk: 1, offset: MIB, spec: spec(FsChoice::Ntfs, "") });
        let planned = simulate(&disks, &ops).unwrap();
        assert!(matches!(&planned[0].partitions[0].entry, PartitionEntry::Mbr(m) if m.type_id == 0x17));
    }

    #[test]
    fn system_partitions_are_protected() {
        let disks = system_disk();
        let efi = MIB;
        let windows = 101 * MIB;
        for op in [
            Operation::Delete { disk: 1, offset: windows },
            Operation::Delete { disk: 1, offset: efi },
            Operation::Format { disk: 1, offset: windows, spec: spec(FsChoice::Ntfs, "") },
            Operation::SetLetter { disk: 1, offset: windows, letter: Some('Q') },
            Operation::WipePartition { disk: 1, offset: windows, method: WipeMethod::Zeros },
            Operation::DeleteAll { disk: 1 },
            Operation::WipeDisk { disk: 1, method: WipeMethod::Zeros },
            Operation::Resize { disk: 1, offset: windows, new_offset: windows, new_size: 200 * MIB },
        ] {
            assert!(simulate(&disks, std::slice::from_ref(&op)).is_err(), "{op:?} should be refused");
        }
        let renamed =
            simulate(&disks, &[Operation::SetLabel { disk: 1, offset: windows, label: "Main".into() }]).unwrap();
        assert_eq!(renamed[0].partitions[1].fs.as_ref().unwrap().label.as_deref(), Some("Main"));
        assert!(simulate(&disks, &[create(401, 50, None)]).is_ok(), "free space on the system disk is fine");
    }

    #[test]
    fn partitions_move_and_resize_as_far_as_their_file_system_allows() {
        let disks = vec![disk(1, 500, Table::Uninitialized)];
        let resize = |offset: u64, new_offset: u64, new_size: u64| Operation::Resize {
            disk: 1,
            offset: offset * MIB,
            new_offset: new_offset * MIB,
            new_size: new_size * MIB,
        };
        let with = |more: &[Operation]| {
            let mut ops = vec![
                Operation::Initialize { disk: 1, style: Style::Gpt },
                create(1, 100, Some(spec(FsChoice::Fat32, "MOVE ME"))),
                create(111, 50, None),
                Operation::Create {
                    disk: 1,
                    offset: 201 * MIB,
                    size: 100 * MIB,
                    logical: false,
                    format: Some(spec(FsChoice::Ntfs, "Big")),
                    letter: Some('Q'),
                },
            ];
            ops.extend_from_slice(more);
            simulate(&disks, &ops).map(|mut d| d.remove(0))
        };

        let moved = with(&[resize(1, 11, 100), Operation::SetLabel { disk: 1, offset: 11 * MIB, label: "x".into() }]);
        let fat = &moved.unwrap().partitions[0];
        assert_eq!((fat.offset, fat.fs.as_ref().unwrap().kind), (11 * MIB, FsKind::Fat32));
        assert!(with(&[resize(1, 105, 100)]).is_err(), "into the next partition");
        assert!(with(&[resize(1, 1, 90)]).is_err(), "a FAT made in the same queue has no known layout yet");
        assert!(with(&[resize(111, 111, 40)]).is_err(), "unknown contents cannot shrink");
        assert_eq!(with(&[resize(111, 111, 80)]).unwrap().partitions[1].size, 80 * MIB);

        let ntfs = with(&[resize(201, 201, 50)]).unwrap().partitions.remove(2);
        assert_eq!((ntfs.size, ntfs.volume.unwrap().letter()), (50 * MIB, Some("Q:\\")));
        assert!(with(&[resize(201, 201, 100)]).is_err(), "nothing to change");
    }

    /// A disk with two neighbouring mounted partitions, as Windows would show them after applying `fs`.
    fn two_volumes(first: (FsKind, u64, u64), second: (FsKind, u64, u64)) -> Vec<Disk> {
        let mut disks = simulate(
            &[disk(1, 500, Table::Uninitialized)],
            &[Operation::Initialize { disk: 1, style: Style::Gpt }, create(1, 100, None), create(101, 100, None)],
        )
        .unwrap();
        for (p, (kind, total, used)) in disks[0].partitions.iter_mut().zip([first, second]) {
            p.fs = Ok(FsInfo {
                kind,
                label: None,
                serial: None,
                cluster_size: Some(4096),
                total_bytes: Some(total * MIB),
                used_bytes: Some(used * MIB),
            });
            p.volume = Some(Volume {
                guid_path: format!(r"\\?\Volume{{{}}}\", p.offset),
                mount_points: Vec::new(),
                extents: Vec::new(),
            });
        }
        disks
    }

    #[test]
    fn fat_and_exfat_resize_within_their_limits() {
        let disks = two_volumes((FsKind::ExFat, 99, 60), (FsKind::Fat32, 99, 10));
        let resize = |offset: u64, size: u64| Operation::Resize {
            disk: 1,
            offset: offset * MIB,
            new_offset: offset * MIB,
            new_size: size * MIB,
        };
        let shrunk = simulate(&disks, &[resize(1, 80)]).unwrap().remove(0);
        assert_eq!(shrunk.partitions[0].fs.as_ref().unwrap().total_bytes, Some(79 * MIB));
        assert!(simulate(&disks, &[resize(1, 50)]).unwrap_err().contains("holds"));
        let err = simulate(&disks, &[resize(101, 200)]).unwrap_err();
        assert!(err.contains("at least"), "FAT32 needs 65525 clusters of 4 KB: {err}");
    }

    #[test]
    fn split_makes_a_second_partition_from_the_freed_space() {
        let disks = two_volumes((FsKind::ExFat, 99, 30), (FsKind::Fat32, 99, 10));
        let split = |size: u64, letter| Operation::Split {
            disk: 1,
            offset: MIB,
            size: size * MIB,
            format: Some(spec(FsChoice::ExFat, "second")),
            letter,
        };
        let planned = simulate(&disks, &[split(60, Some('Q'))]).unwrap().remove(0);
        let mut parts: Vec<_> = planned.partitions.iter().map(|p| (p.offset / MIB, p.size / MIB)).collect();
        parts.sort_unstable();
        assert_eq!(parts, vec![(1, 60), (61, 40), (101, 100)]);
        let second = planned.partitions.iter().position(|p| p.offset == 61 * MIB).unwrap();
        assert_eq!(planned.partitions[second].fs.as_ref().unwrap().label.as_deref(), Some("second"));
        assert_eq!(letter(&planned, second), Some("Q:\\"));
        assert!(simulate(&disks, &[split(20, None)]).is_err(), "the files need more room");
        assert!(simulate(&disks, &[split(100, None)]).is_err(), "nothing left to split off");
        let windows = Operation::Split { disk: 1, offset: 101 * MIB, size: 150 * MIB, format: None, letter: None };
        assert!(simulate(&system_disk(), &[windows]).is_err(), "Windows' own partition");
    }

    #[test]
    fn merge_copies_into_a_neighbour_and_takes_its_space() {
        let merge = |offset: u64, other: u64, folder: &str| Operation::Merge {
            disk: 1,
            offset: offset * MIB,
            other: other * MIB,
            folder: folder.into(),
        };
        let disks = two_volumes((FsKind::Ntfs, 99, 30), (FsKind::Fat32, 99, 10));
        let merged = simulate(&disks, &[merge(1, 101, "Old D")]).unwrap().remove(0);
        assert_eq!(merged.partitions.len(), 1);
        let p = &merged.partitions[0];
        assert_eq!((p.offset, p.size), (MIB, 200 * MIB));
        assert_eq!(p.fs.as_ref().unwrap().used_bytes, Some(40 * MIB));

        let leftwards = two_volumes((FsKind::Fat32, 99, 10), (FsKind::Ntfs, 99, 30));
        let merged = simulate(&leftwards, &[merge(101, 1, "x")]).unwrap().remove(0);
        assert_eq!((merged.partitions[0].offset, merged.partitions[0].size), (MIB, 200 * MIB));

        assert!(simulate(&disks, &[merge(1, 101, "a/b")]).is_err(), "folder name");
        assert!(simulate(&disks, &[merge(1, 1, "x")]).is_err(), "itself");
        let full = two_volumes((FsKind::Ntfs, 99, 95), (FsKind::Fat32, 99, 10));
        assert!(simulate(&full, &[merge(1, 101, "x")]).unwrap_err().contains("free"));
        let mut unmounted = disks.clone();
        unmounted[0].partitions[1].volume = None;
        assert!(simulate(&unmounted, &[merge(1, 101, "x")]).unwrap_err().contains("mounted"));
    }

    fn with_blank(mut disks: Vec<Disk>, index: u32, mib: u64) -> Vec<Disk> {
        disks.push(disk(index, mib, Table::Uninitialized));
        disks
    }

    fn copy(from_offset: u64, disk: u32, offset: u64, size: u64, letter: Option<char>) -> Operation {
        Operation::Copy {
            from_disk: 1,
            from_offset: from_offset * MIB,
            disk,
            offset: offset * MIB,
            size: size * MIB,
            logical: false,
            letter,
            every_sector: false,
        }
    }

    #[test]
    fn a_copy_takes_free_space_and_grows_to_fill_it() {
        let disks = with_blank(two_volumes((FsKind::ExFat, 99, 30), (FsKind::Ntfs, 99, 30)), 2, 500);
        let init = Operation::Initialize { disk: 2, style: Style::Mbr };
        let planned = simulate(&disks, &[init.clone(), copy(1, 2, 1, 150, Some('Q'))]).unwrap();
        let p = &planned[1].partitions[0];
        let fs = p.fs.as_ref().unwrap();
        assert_eq!((p.offset, p.size, fs.kind), (MIB, 150 * MIB, FsKind::ExFat));
        assert_eq!(fs.total_bytes, Some(149 * MIB), "the file system grows with the partition");
        assert_eq!(mbr_type(&planned[1], 0), 0x07, "a GPT basic data partition is 0x07 on MBR");
        assert_eq!(letter(&planned[1], 0), Some("Q:\\"));
        assert_eq!(planned[0].table, disks[0].table, "the source disk is untouched");

        let same_disk = simulate(&disks, &[copy(101, 1, 201, 100, None)]).unwrap().remove(0);
        assert_eq!(same_disk.partitions.len(), 3);
        assert_eq!(same_disk.partitions[2].fs.as_ref().unwrap().kind, FsKind::Ntfs);

        assert!(simulate(&disks, &[init.clone(), copy(1, 2, 1, 50, None)]).unwrap_err().contains("needs"));
        assert!(simulate(&disks, &[copy(1, 1, 150, 100, None)]).is_err(), "over another partition");
        let taken = [init, copy(1, 2, 1, 150, Some('Q')), copy(101, 2, 200, 150, Some('Q'))];
        assert!(simulate(&disks, &taken).unwrap_err().contains("in use"));
    }

    #[test]
    fn what_cannot_be_copied_is_refused() {
        let disks = with_blank(system_disk(), 2, 500);
        let init = Operation::Initialize { disk: 2, style: Style::Gpt };
        let err = simulate(&disks, &[init.clone(), copy(101, 2, 1, 400, None)]).unwrap_err();
        assert!(err.contains("while Windows is running"), "{err}");

        let mut disks = with_blank(two_volumes((FsKind::ExFat, 99, 30), (FsKind::Ntfs, 99, 30)), 2, 500);
        disks[1].info.sector_size = 4096;
        let err = simulate(&disks, &[init, copy(1, 2, 1, 150, None)]).unwrap_err();
        assert!(err.contains("sectors"), "{err}");
    }

    #[test]
    fn a_disk_copy_keeps_the_layout_or_fills_the_disk() {
        let disks = with_blank(two_volumes((FsKind::ExFat, 99, 30), (FsKind::Ntfs, 99, 30)), 2, 1000);
        let copy_disk = |fit| Operation::CopyDisk { from_disk: 1, disk: 2, fit, every_sector: false };
        let layout = |d: &Disk| d.partitions.iter().map(|p| (p.offset / MIB, p.size / MIB)).collect::<Vec<_>>();

        let kept = simulate(&disks, &[copy_disk(false)]).unwrap().remove(1);
        assert!(matches!(&kept.table, Ok(Table::Gpt(_))));
        assert_eq!(layout(&kept), vec![(1, 100), (101, 100)]);
        let filled = simulate(&disks, &[copy_disk(true)]).unwrap().remove(1);
        assert_eq!(layout(&filled), vec![(1, 499), (500, 499)]);
        assert_eq!(filled.partitions[1].fs.as_ref().unwrap().kind, FsKind::Ntfs);

        let small = with_blank(two_volumes((FsKind::ExFat, 99, 30), (FsKind::Ntfs, 99, 30)), 2, 150);
        assert!(simulate(&small, &[copy_disk(false)]).unwrap_err().contains("too small"));
        let onto_itself = Operation::CopyDisk { from_disk: 1, disk: 1, fit: false, every_sector: false };
        assert!(simulate(&disks, &[onto_itself]).is_err());
        let mut onto_system = system_disk();
        onto_system[0].info.index = 2;
        let onto_system = [two_volumes((FsKind::ExFat, 99, 30), (FsKind::Ntfs, 99, 30)), onto_system].concat();
        assert!(simulate(&onto_system, &[copy_disk(false)]).is_err());
    }

    #[test]
    fn a_disk_copy_keeps_logical_partitions_and_the_active_flag() {
        let ops = [
            Operation::Initialize { disk: 1, style: Style::Mbr },
            create(1, 100, None),
            Operation::SetActive { disk: 1, offset: MIB, active: true },
            Operation::Create {
                disk: 1,
                offset: 101 * MIB,
                size: 100 * MIB,
                logical: true,
                format: None,
                letter: None,
            },
        ];
        let disks = with_blank(simulate(&[disk(1, 500, Table::Uninitialized)], &ops).unwrap(), 2, 500);
        let copy_disk = Operation::CopyDisk { from_disk: 1, disk: 2, fit: true, every_sector: true };
        let copied = simulate(&disks, &[copy_disk]).unwrap().remove(1);
        let Ok(Table::Mbr(mbr)) = &copied.table else { panic!("expected MBR") };
        let source = disks[0].partitions.iter().map(|p| (p.offset, p.size)).collect::<Vec<_>>();
        assert_eq!(copied.partitions.iter().map(|p| (p.offset, p.size)).collect::<Vec<_>>(), source);
        assert!(mbr.partitions.iter().any(|p| p.bootable && p.first_lba == 2048));
        assert!(mbr.partitions.iter().any(|p| p.is_logical()));
    }

    #[test]
    fn a_disk_copy_fills_the_disk_when_logical_partitions_move_on() {
        // A logical partition 63 sectors after its EBR, of no whole number of MiB: the copy needs 1 MiB for the EBR,
        // so it moves on, and growing as if it had not would overrun the disk.
        let lba = |mib: u64| mib * 2048;
        let primary =
            |type_id, first_lba, sectors| MbrPartition { bootable: false, type_id, first_lba, sectors, ebr_lba: None };
        let logical = MbrPartition { ebr_lba: Some(lba(101)), ..primary(0x07, lba(101) + 63, lba(150) + 1000) };
        let mbr = pw_layout::Mbr {
            partitions: vec![primary(0x07, lba(1), lba(100)), primary(0x0F, lba(101), lba(150) + 1063), logical],
            ..pw_layout::Mbr::new(7)
        };
        let mut source = disk(1, 512, Table::Mbr(mbr.clone()));
        rebuild(&mut source, Table::Mbr(mbr));
        for (p, kind) in source.partitions.iter_mut().zip([FsKind::ExFat, FsKind::Ntfs]) {
            p.fs = Ok(FsInfo {
                kind,
                label: None,
                serial: None,
                cluster_size: Some(4096),
                total_bytes: Some(p.size - MIB),
                used_bytes: Some(10 * MIB),
            });
            p.volume = Some(Volume {
                guid_path: format!(r"\\?\Volume{{{}}}\", p.offset),
                mount_points: Vec::new(),
                extents: Vec::new(),
            });
        }
        let disks = with_blank(vec![source], 2, 512);
        let copy_disk = Operation::CopyDisk { from_disk: 1, disk: 2, fit: true, every_sector: false };
        let copied = simulate(&disks, &[copy_disk]).unwrap().remove(1);
        let end = copied.partitions.iter().map(|p| p.offset + p.size).max().unwrap();
        assert!(end <= 512 * MIB && end > 510 * MIB, "ends at {end}");
    }

    /// Windows' disk as Windows 11 lays it out, with a data partition between Windows and recovery.
    fn windows_disk() -> Vec<Disk> {
        let typed = |offset: u64, type_guid| Operation::SetGptType { disk: 1, offset: offset * MIB, type_guid };
        let mut disks = simulate(
            &[disk(1, 1000, Table::Uninitialized)],
            &[
                Operation::Initialize { disk: 1, style: Style::Gpt },
                create(1, 100, Some(spec(FsChoice::Fat32, ""))),
                typed(1, GPT_EFI_SYSTEM),
                create(101, 16, None),
                typed(101, GPT_MS_RESERVED),
                create(117, 300, Some(spec(FsChoice::Ntfs, "Windows"))),
                create(417, 200, Some(spec(FsChoice::Ntfs, "Data"))),
                create(617, 50, Some(spec(FsChoice::Ntfs, ""))),
                typed(617, GPT_WINDOWS_RECOVERY),
            ],
        )
        .unwrap();
        let windows = &mut disks[0].partitions[2];
        windows.is_system = true;
        windows.volume = Some(Volume {
            guid_path: r"\\?\Volume{1}\".into(),
            mount_points: vec![r"C:\".into()],
            extents: Vec::new(),
        });
        disks
    }

    #[test]
    fn windows_migrates_with_the_partitions_it_needs() {
        let disks = with_blank(windows_disk(), 2, 1000);
        let migrate = |fit| Operation::MigrateOs { from_disk: 1, disk: 2, fit };
        let layout = |d: &Disk| d.partitions.iter().map(|p| (p.offset / MIB, p.size / MIB)).collect::<Vec<_>>();

        let kept = simulate(&disks, &[migrate(false)]).unwrap().remove(1);
        assert_eq!(layout(&kept), vec![(1, 100), (101, 16), (117, 300), (417, 50)], "the data partition stays behind");
        let types: Vec<_> = kept
            .partitions
            .iter()
            .map(|p| match &p.entry {
                PartitionEntry::Gpt(g) => g.type_guid,
                PartitionEntry::Mbr(_) => panic!("expected GPT"),
            })
            .collect();
        assert_eq!(types, vec![GPT_EFI_SYSTEM, GPT_MS_RESERVED, GPT_BASIC_DATA, GPT_WINDOWS_RECOVERY]);
        let kinds: Vec<_> = kept.partitions.iter().map(|p| p.fs.as_ref().unwrap().kind).collect();
        assert_eq!(kinds, vec![FsKind::Fat32, FsKind::Unknown, FsKind::Ntfs, FsKind::Ntfs]);
        assert!(kept.partitions.iter().all(|p| p.volume.is_none()), "the copies get no drive letters");

        let filled = simulate(&disks, &[migrate(true)]).unwrap().remove(1);
        assert_eq!(layout(&filled), vec![(1, 100), (101, 16), (117, 832), (949, 50)], "only Windows grows");

        let small = with_blank(windows_disk(), 2, 400);
        assert!(simulate(&small, &[migrate(false)]).unwrap_err().contains("too small"));
        let backwards = Operation::MigrateOs { from_disk: 2, disk: 1, fit: false };
        assert!(simulate(&disks, &[backwards]).unwrap_err().contains("does not run from disk 2"));
        let mut locked = windows_disk();
        locked[0].partitions[2].fs.as_mut().unwrap().kind = FsKind::BitLocker;
        assert!(simulate(&with_blank(locked, 2, 1000), &[migrate(false)]).unwrap_err().contains("BitLocker"));
    }

    #[test]
    fn windows_migrates_from_mbr_with_its_active_partition() {
        let mut disks = simulate(
            &[disk(1, 1000, Table::Uninitialized)],
            &[
                Operation::Initialize { disk: 1, style: Style::Mbr },
                create(1, 50, Some(spec(FsChoice::Ntfs, "System Reserved"))),
                Operation::SetActive { disk: 1, offset: MIB, active: true },
                create(51, 300, Some(spec(FsChoice::Ntfs, "Windows"))),
                create(400, 100, Some(spec(FsChoice::Ntfs, "Data"))),
            ],
        )
        .unwrap();
        disks[0].partitions[1].is_system = true;
        let disks = with_blank(disks, 2, 1000);
        let migrated =
            simulate(&disks, &[Operation::MigrateOs { from_disk: 1, disk: 2, fit: false }]).unwrap().remove(1);
        let Ok(Table::Mbr(mbr)) = &migrated.table else { panic!("expected MBR") };
        let parts: Vec<_> = mbr.partitions.iter().map(|p| (p.first_lba / 2048, p.sectors / 2048, p.bootable)).collect();
        assert_eq!(parts, vec![(1, 50, true), (51, 300, false)]);
    }

    #[test]
    fn letters_cannot_be_shared() {
        let disks = vec![disk(1, 500, Table::Uninitialized)];
        let with = |offset: u64, letter| Operation::Create {
            disk: 1,
            offset: offset * MIB,
            size: 50 * MIB,
            logical: false,
            format: None,
            letter: Some(letter),
        };
        let init = Operation::Initialize { disk: 1, style: Style::Gpt };
        assert!(simulate(&disks, &[init.clone(), with(1, 'Q'), with(60, 'Q')]).is_err());
        let moved =
            [init, with(1, 'Q'), Operation::SetLetter { disk: 1, offset: MIB, letter: Some('R') }, with(60, 'Q')];
        let planned = simulate(&disks, &moved).unwrap();
        assert_eq!(letters_in(&planned), vec!['R', 'Q']);
    }

    #[test]
    fn delete_and_recreate_in_place() {
        let disks = vec![disk(1, 500, Table::Uninitialized)];
        let ops = [
            Operation::Initialize { disk: 1, style: Style::Mbr },
            create(1, 100, Some(spec(FsChoice::ExFat, "old"))),
            Operation::Delete { disk: 1, offset: MIB },
            create(1, 100, None),
        ];
        let planned = simulate(&disks, &ops).unwrap();
        assert_eq!(planned[0].partitions[0].fs.as_ref().unwrap().kind, FsKind::Unknown);
    }

    #[test]
    fn wiping_a_disk_leaves_it_uninitialized() {
        let disks = vec![disk(1, 500, Table::Uninitialized)];
        let ops = [
            Operation::Initialize { disk: 1, style: Style::Gpt },
            create(1, 100, None),
            Operation::WipeDisk { disk: 1, method: WipeMethod::Zeros },
            Operation::Initialize { disk: 1, style: Style::Mbr },
        ];
        let planned = simulate(&disks, &ops).unwrap();
        assert!(matches!(planned[0].table, Ok(Table::Mbr(_))));
        assert!(planned[0].partitions.is_empty());
    }

    fn mbr_type(disk: &Disk, i: usize) -> u8 {
        match &disk.partitions[i].entry {
            PartitionEntry::Mbr(m) => m.type_id,
            PartitionEntry::Gpt(_) => panic!("expected MBR"),
        }
    }

    fn letter(disk: &Disk, i: usize) -> Option<&str> {
        disk.partitions[i].volume.as_ref()?.letter()
    }

    #[test]
    fn style_conversion_keeps_partitions_file_systems_and_letters() {
        let disks = vec![disk(1, 500, Table::Uninitialized)];
        let mut ops = vec![
            Operation::Initialize { disk: 1, style: Style::Mbr },
            create(1, 100, Some(spec(FsChoice::Fat32, "photos"))),
            Operation::SetLetter { disk: 1, offset: MIB, letter: Some('Q') },
            create(101, 100, Some(spec(FsChoice::Ntfs, ""))),
            Operation::ConvertStyle { disk: 1, style: Style::Gpt },
        ];
        let gpt = simulate(&disks, &ops).unwrap().remove(0);
        assert!(matches!(gpt.table, Ok(Table::Gpt(_))));
        assert_eq!(gpt.partitions.iter().map(|p| p.offset).collect::<Vec<_>>(), vec![MIB, 101 * MIB]);
        assert_eq!(gpt.partitions[0].fs.as_ref().unwrap().kind, FsKind::Fat32);
        assert_eq!(letter(&gpt, 0), Some("Q:\\"));

        ops.push(Operation::ConvertStyle { disk: 1, style: Style::Mbr });
        let mbr = simulate(&disks, &ops).unwrap().remove(0);
        assert_eq!((mbr_type(&mbr, 0), mbr_type(&mbr, 1)), (0x0C, 0x07), "FAT32 gets its own type back");
        assert_eq!(letter(&mbr, 0), Some("Q:\\"));
    }

    #[test]
    fn the_system_disk_is_not_converted() {
        let disks = system_disk();
        let err = simulate(&disks, &[Operation::ConvertStyle { disk: 1, style: Style::Mbr }]).unwrap_err();
        assert!(err.contains("Windows runs from this disk"), "{err}");
    }

    fn dynamic_disk(volumes: Vec<LdmVolume>, contents: Vec<(FsInfo, Option<char>)>) -> Vec<Disk> {
        let container =
            MbrPartition { bootable: false, type_id: 0x42, first_lba: 2048, sectors: 400 * 2048, ebr_lba: None };
        let mut d = disk(1, 500, Table::Mbr(pw_layout::Mbr { partitions: vec![container], ..pw_layout::Mbr::new(7) }));
        let contents = contents
            .into_iter()
            .map(|(fs, letter)| {
                let volume = Volume {
                    guid_path: r"\\?\Volume{0}\".into(),
                    mount_points: letter.map(|l| format!("{l}:\\")).into_iter().collect(),
                    extents: Vec::new(),
                };
                (Ok(fs), Some(volume))
            })
            .collect();
        d.dynamic = Some(Ok(Dynamic { ldm: Ldm { disks: 1, volumes, metadata: Vec::new() }, contents }));
        let table = d.table.clone().unwrap();
        rebuild(&mut d, table);
        vec![d]
    }

    fn fs(kind: FsKind, label: &str) -> FsInfo {
        FsInfo { label: Some(label.into()), ..planned_fs(kind, String::new(), &spec(FsChoice::Ntfs, ""), MIB) }
    }

    fn simple(first_mib: u64, size_mib: u64) -> LdmVolume {
        LdmVolume { name: "Volume".into(), kind: LdmKind::Simple, extents: vec![(first_mib * 2048, size_mib * 2048)] }
    }

    #[test]
    fn dynamic_volumes_become_partitions_with_their_contents() {
        let disks = dynamic_disk(
            vec![simple(1, 100), simple(150, 50)],
            vec![(fs(FsKind::Ntfs, "DATA"), Some('R')), (fs(FsKind::Fat32, "SMALL"), None)],
        );
        let basic = simulate(&disks, &[Operation::ToBasic { disk: 1 }]).unwrap().remove(0);
        assert!(basic.dynamic.is_none());
        let found: Vec<_> = basic
            .partitions
            .iter()
            .map(|p| (p.offset, p.size, p.fs.as_ref().unwrap().label.clone().unwrap()))
            .collect();
        assert_eq!(found, vec![(MIB, 100 * MIB, "DATA".into()), (150 * MIB, 50 * MIB, "SMALL".into())]);
        assert_eq!((mbr_type(&basic, 0), mbr_type(&basic, 1)), (0x07, 0x0C));
        assert_eq!((letter(&basic, 0), letter(&basic, 1)), (Some("R:\\"), None));

        assert!(simulate(std::slice::from_ref(&basic), &[Operation::ToBasic { disk: 1 }]).is_err(), "already basic");
        let spanned = LdmVolume { kind: LdmKind::Spanned, ..simple(1, 100) };
        let disks = dynamic_disk(vec![spanned], vec![(fs(FsKind::Ntfs, "SPAN"), None)]);
        assert!(simulate(&disks, &[Operation::ToBasic { disk: 1 }]).is_err());
    }

    #[test]
    fn only_a_damaged_gpt_is_repaired() {
        let Table::Gpt(mut gpt) = Table::new(Style::Gpt, disk(1, 500, Table::Uninitialized).geometry()).unwrap() else {
            panic!()
        };
        let repair = [Operation::RepairGpt { disk: 1 }];
        assert!(simulate(&[disk(1, 500, Table::Gpt(gpt.clone()))], &repair).is_err());
        gpt.backup_ok = false;
        let fixed = simulate(&[disk(1, 500, Table::Gpt(gpt))], &repair).unwrap().remove(0);
        assert!(matches!(fixed.table, Ok(Table::Gpt(g)) if g.primary_ok && g.backup_ok));
    }
}
