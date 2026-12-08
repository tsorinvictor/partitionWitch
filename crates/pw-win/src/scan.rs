use pw_core::{BlockDevice, Slice};
use pw_fs::FsInfo;
use pw_layout::{
    Geometry, Ldm, PartitionEntry, Table,
    types::{GPT_EFI_SYSTEM, gpt_type_name, mbr_type_name},
};

use crate::{
    device::{DiskInfo, WinDisk, disk_indices, disk_info},
    manage::system_volume,
    volumes::{Volume, volumes},
};

#[derive(Clone, Debug)]
pub struct Partition {
    pub offset: u64,
    pub size: u64,
    pub entry: PartitionEntry,
    pub fs: Result<FsInfo, String>,
    pub volume: Option<Volume>,
    /// Holds the running Windows installation.
    pub is_system: bool,
}

impl Partition {
    pub fn type_name(&self) -> &'static str {
        match &self.entry {
            PartitionEntry::Mbr(p) => mbr_type_name(p.type_id),
            PartitionEntry::Gpt(p) => gpt_type_name(&p.type_guid),
        }
    }

    pub fn is_efi_system(&self) -> bool {
        match &self.entry {
            PartitionEntry::Mbr(p) => p.type_id == 0xEF,
            PartitionEntry::Gpt(p) => p.type_guid == GPT_EFI_SYSTEM,
        }
    }
}

/// A dynamic disk's volumes, with what each holds.
#[derive(Clone, Debug)]
pub struct Dynamic {
    pub ldm: Ldm,
    /// The file system and Windows volume of each of `ldm.volumes`, in the same order, read from its first part.
    pub contents: Vec<(Result<FsInfo, String>, Option<Volume>)>,
}

#[derive(Clone, Debug)]
pub struct Disk {
    pub info: DiskInfo,
    pub table: Result<Table, String>,
    pub partitions: Vec<Partition>,
    /// Set for a dynamic disk.
    pub dynamic: Option<Result<Dynamic, String>>,
}

impl Disk {
    pub fn geometry(&self) -> Geometry {
        Geometry { sector_size: self.info.sector_size, total_sectors: self.info.size / self.info.sector_size as u64 }
    }

    pub fn has_system(&self) -> bool {
        self.partitions.iter().any(|p| p.is_system)
    }

    pub fn style(&self) -> &'static str {
        match &self.table {
            Ok(Table::Mbr(_)) => "MBR",
            Ok(Table::Gpt(_)) => "GPT",
            Ok(Table::Uninitialized) => "Not initialized",
            Err(_) => "Unreadable",
        }
    }
}

pub fn scan_disks() -> Vec<Disk> {
    let volumes = volumes();
    disk_indices().into_iter().filter_map(|i| disk_info(i).ok()).map(|info| scan_disk(info, &volumes)).collect()
}

pub fn scan_disk(info: DiskInfo, volumes: &[Volume]) -> Disk {
    let disk = match WinDisk::open(info.index) {
        Ok(d) => d,
        Err(e) => return Disk { info, table: Err(e.to_string()), partitions: Vec::new(), dynamic: None },
    };
    let table = match pw_layout::read_table(&disk) {
        Ok(t) => t,
        Err(e) => return Disk { info, table: Err(e.to_string()), partitions: Vec::new(), dynamic: None },
    };

    let ss = disk.sector_size() as u64;
    let probe = |offset: u64, size: u64| {
        if offset + size <= disk.size() {
            pw_fs::probe(&Slice::new(&disk, offset, size)).map_err(|e| e.to_string())
        } else {
            Err("partition extends past the end of the disk".into())
        }
    };
    let system = system_volume().and_then(|path| volumes.iter().find(|v| v.guid_path == path));
    let partitions = table
        .data_partitions()
        .into_iter()
        .map(|entry| {
            let (offset, size) = (entry.first_lba() * ss, entry.sectors() * ss);
            let is_system = system.is_some_and(|v| {
                v.extents.iter().any(|x| x.disk == info.index && (offset..offset + size).contains(&x.offset))
            });
            Partition {
                offset,
                size,
                entry,
                fs: probe(offset, size),
                volume: volume_at(volumes, info.index, offset),
                is_system,
            }
        })
        .collect();
    let dynamic = pw_layout::read_ldm(&disk, &table).transpose().map(|ldm| {
        let ldm = ldm.map_err(|e| e.to_string())?;
        let contents = ldm
            .volumes
            .iter()
            .map(|v| {
                let (offset, size) = (v.extents[0].0 * ss, v.extents[0].1 * ss);
                (probe(offset, size), volume_at(volumes, info.index, offset))
            })
            .collect();
        Ok(Dynamic { ldm, contents })
    });

    Disk { info, table: Ok(table), partitions, dynamic }
}

pub fn volume_at(volumes: &[Volume], disk: u32, offset: u64) -> Option<Volume> {
    volumes.iter().find(|v| v.extents.iter().any(|x| x.disk == disk && x.offset == offset)).cloned()
}
