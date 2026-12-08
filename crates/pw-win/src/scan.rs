use pw_core::{BlockDevice, Slice};
use pw_fs::FsInfo;
use pw_layout::{
    GptPartition, MbrPartition, Table,
    types::{gpt_type_name, is_extended, mbr_type_name},
};

use crate::{
    device::{DiskInfo, WinDisk, disk_indices, disk_info},
    volumes::{Volume, volumes},
};

#[derive(Clone, Debug)]
pub enum PartitionEntry {
    Mbr(MbrPartition),
    Gpt(GptPartition),
}

#[derive(Clone, Debug)]
pub struct Partition {
    pub offset: u64,
    pub size: u64,
    pub entry: PartitionEntry,
    pub fs: Result<FsInfo, String>,
    pub volume: Option<Volume>,
}

impl Partition {
    pub fn type_name(&self) -> &'static str {
        match &self.entry {
            PartitionEntry::Mbr(p) if p.is_logical() => "Logical",
            PartitionEntry::Mbr(p) => mbr_type_name(p.type_id),
            PartitionEntry::Gpt(p) => gpt_type_name(&p.type_guid),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Disk {
    pub info: DiskInfo,
    pub table: Result<Table, String>,
    pub partitions: Vec<Partition>,
}

impl Disk {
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
        Err(e) => return Disk { info, table: Err(e.to_string()), partitions: Vec::new() },
    };
    let table = match pw_layout::read_table(&disk) {
        Ok(t) => t,
        Err(e) => return Disk { info, table: Err(e.to_string()), partitions: Vec::new() },
    };

    let ss = disk.sector_size() as u64;
    let entries: Vec<(u64, u64, PartitionEntry)> = match &table {
        Table::Uninitialized => Vec::new(),
        Table::Mbr(mbr) => mbr
            .partitions
            .iter()
            .filter(|p| !is_extended(p.type_id))
            .map(|p| (p.first_lba, p.sectors, PartitionEntry::Mbr(p.clone())))
            .collect(),
        Table::Gpt(gpt) => {
            gpt.partitions.iter().map(|p| (p.first_lba, p.sectors(), PartitionEntry::Gpt(p.clone()))).collect()
        }
    };

    let partitions = entries
        .into_iter()
        .map(|(lba, sectors, entry)| {
            let (offset, size) = (lba * ss, sectors * ss);
            let fs = if offset + size <= disk.size() {
                pw_fs::probe(&Slice::new(&disk, offset, size)).map_err(|e| e.to_string())
            } else {
                Err("partition extends past the end of the disk".into())
            };
            let volume =
                volumes.iter().find(|v| v.extents.iter().any(|x| x.disk == info.index && x.offset == offset)).cloned();
            Partition { offset, size, entry, fs, volume }
        })
        .collect();

    Disk { info, table: Ok(table), partitions }
}
