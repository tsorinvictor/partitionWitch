mod edit;
mod gpt;
mod ldm;
mod mbr;
pub mod types;

use pw_core::BlockDevice;

pub use edit::{Geometry, NewPartition, Style};
pub use gpt::{Gpt, GptPartition};
pub use ldm::{Ldm, LdmKind, LdmVolume, read_ldm};
pub use mbr::{Mbr, MbrPartition};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupt partition table: {0}")]
    Corrupt(String),
    #[error("{0}")]
    Invalid(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Table {
    Uninitialized,
    Mbr(Mbr),
    Gpt(Gpt),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartitionEntry {
    Mbr(MbrPartition),
    Gpt(GptPartition),
}

impl PartitionEntry {
    pub fn first_lba(&self) -> u64 {
        match self {
            Self::Mbr(p) => p.first_lba,
            Self::Gpt(p) => p.first_lba,
        }
    }

    pub fn sectors(&self) -> u64 {
        match self {
            Self::Mbr(p) => p.sectors,
            Self::Gpt(p) => p.sectors(),
        }
    }
}

impl Table {
    /// Every partition that can hold a file system: MBR extended containers are left out.
    pub fn data_partitions(&self) -> Vec<PartitionEntry> {
        match self {
            Self::Uninitialized => Vec::new(),
            Self::Mbr(mbr) => mbr
                .partitions
                .iter()
                .filter(|p| !types::is_extended(p.type_id))
                .map(|p| PartitionEntry::Mbr(p.clone()))
                .collect(),
            Self::Gpt(gpt) => gpt.partitions.iter().map(|p| PartitionEntry::Gpt(p.clone())).collect(),
        }
    }
}

pub fn read_table(dev: &dyn BlockDevice) -> Result<Table, Error> {
    let sector0 = dev.read_vec(0, dev.sector_size() as usize)?;
    if !mbr::has_signature(&sector0) {
        return Ok(Table::Uninitialized);
    }
    let mbr = Mbr::parse(&sector0, dev)?;
    if mbr.partitions.iter().any(|p| p.type_id == 0xEE) {
        return Ok(Table::Gpt(Gpt::parse(dev)?));
    }
    Ok(Table::Mbr(mbr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw_core::MemDisk;
    use uuid::Uuid;

    fn image(total_sectors: u64, ss: u32, sectors: Vec<(u64, Vec<u8>)>) -> MemDisk {
        let mut disk = MemDisk::new(vec![0; (total_sectors * ss as u64) as usize], ss);
        for (lba, bytes) in sectors {
            let at = (lba * ss as u64) as usize;
            disk.data_mut()[at..at + bytes.len()].copy_from_slice(&bytes);
        }
        disk
    }

    fn primary(type_id: u8, first_lba: u64, sectors: u64) -> MbrPartition {
        MbrPartition { bootable: false, type_id, first_lba, sectors, ebr_lba: None }
    }

    fn sample_mbr() -> Mbr {
        let mut boot = primary(0x07, 2048, 4096);
        boot.bootable = true;
        Mbr {
            disk_signature: 0xDEADBEEF,
            boot_code: (0..440).map(|i| i as u8).collect(),
            partitions: vec![
                boot,
                primary(0x0C, 6144, 2048),
                primary(0x0F, 8192, 8192),
                MbrPartition { bootable: false, type_id: 0x83, first_lba: 10240, sectors: 2048, ebr_lba: Some(8192) },
                MbrPartition { bootable: false, type_id: 0x07, first_lba: 14336, sectors: 2048, ebr_lba: Some(12288) },
            ],
        }
    }

    fn sample_gpt(total_sectors: u64, ss: u32) -> Gpt {
        let entry_sectors = 128 * 128 / ss as u64;
        Gpt {
            disk_guid: Uuid::from_u128(0x1234),
            first_usable: 2 + entry_sectors,
            last_usable: total_sectors - 2 - entry_sectors,
            entry_count: 128,
            entry_size: 128,
            partitions: vec![
                GptPartition {
                    slot: 0,
                    type_guid: types::GPT_EFI_SYSTEM,
                    unique_guid: Uuid::from_u128(1),
                    first_lba: 256,
                    last_lba: 511,
                    attributes: 1,
                    name: "EFI system partition".into(),
                },
                GptPartition {
                    slot: 3,
                    type_guid: types::GPT_BASIC_DATA,
                    unique_guid: Uuid::from_u128(2),
                    first_lba: 512,
                    last_lba: 1023,
                    attributes: 1 << 63,
                    name: "Données".into(),
                },
            ],
            primary_ok: true,
            backup_ok: true,
        }
    }

    #[test]
    fn blank_disk_is_uninitialized() {
        let disk = MemDisk::new(vec![0; 4096], 512);
        assert_eq!(read_table(&disk).unwrap(), Table::Uninitialized);
    }

    #[test]
    fn mbr_with_logical_partitions_round_trips() {
        let mbr = sample_mbr();
        let disk = image(20000, 512, mbr.to_sectors(512));
        assert_eq!(read_table(&disk).unwrap(), Table::Mbr(mbr));
    }

    #[test]
    fn ebr_loop_is_rejected() {
        let mut disk = image(20000, 512, sample_mbr().to_sectors(512));
        let last_ebr = 12288 * 512;
        mbr::write_entry(&mut disk.data_mut()[last_ebr..last_ebr + 512], 1, false, 0x05, 0, 100);
        assert!(matches!(read_table(&disk), Err(Error::Corrupt(_))));
    }

    #[test]
    fn gpt_round_trips_on_512_and_4k_sectors() {
        for ss in [512u32, 4096] {
            let total = 4096;
            let gpt = sample_gpt(total, ss);
            let disk = image(total, ss, gpt.to_sectors(total, ss));
            assert_eq!(read_table(&disk).unwrap(), Table::Gpt(gpt));
        }
    }

    #[test]
    fn damaged_primary_gpt_falls_back_to_backup() {
        let total = 4096;
        let gpt = sample_gpt(total, 512);
        let mut disk = image(total, 512, gpt.to_sectors(total, 512));
        disk.data_mut()[512 + 60] ^= 0xFF;
        let Table::Gpt(read) = read_table(&disk).unwrap() else { panic!("expected GPT") };
        assert!(!read.primary_ok && read.backup_ok);
        assert_eq!(read.partitions, gpt.partitions);
    }

    #[test]
    fn gpt_with_both_headers_damaged_is_corrupt() {
        let total = 4096;
        let mut disk = image(total, 512, sample_gpt(total, 512).to_sectors(total, 512));
        disk.data_mut()[512] = 0;
        let last = (total as usize - 1) * 512;
        disk.data_mut()[last] = 0;
        assert!(matches!(read_table(&disk), Err(Error::Corrupt(_))));
    }
}
