use pw_core::{BlockDevice, u32_at};

use crate::{Error, types::is_extended};

const MAX_LOGICAL: usize = 256;
const ENTRY_TABLE: usize = 446;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MbrPartition {
    pub bootable: bool,
    pub type_id: u8,
    pub first_lba: u64,
    pub sectors: u64,
    /// Set for logical partitions: the sector holding the EBR that describes them.
    pub ebr_lba: Option<u64>,
}

impl MbrPartition {
    pub fn is_logical(&self) -> bool {
        self.ebr_lba.is_some()
    }
}

/// Primaries in slot order (the extended container included), then logicals in chain order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mbr {
    pub disk_signature: u32,
    pub partitions: Vec<MbrPartition>,
}

struct RawEntry {
    bootable: bool,
    type_id: u8,
    lba: u64,
    sectors: u64,
}

fn entry(sector: &[u8], index: usize) -> Option<RawEntry> {
    let at = ENTRY_TABLE + index * 16;
    let e = RawEntry {
        bootable: sector[at] == 0x80,
        type_id: sector[at + 4],
        lba: u32_at(sector, at + 8) as u64,
        sectors: u32_at(sector, at + 12) as u64,
    };
    (e.type_id != 0 && e.sectors != 0).then_some(e)
}

pub fn has_signature(sector: &[u8]) -> bool {
    sector.len() >= 512 && sector[510] == 0x55 && sector[511] == 0xAA
}

impl Mbr {
    pub fn parse(sector0: &[u8], dev: &dyn BlockDevice) -> Result<Self, Error> {
        let ss = dev.sector_size() as u64;
        let mut partitions = Vec::new();
        let mut extended = None;
        for e in (0..4).filter_map(|i| entry(sector0, i)) {
            if is_extended(e.type_id) {
                extended = Some(e.lba);
            }
            partitions.push(MbrPartition {
                bootable: e.bootable,
                type_id: e.type_id,
                first_lba: e.lba,
                sectors: e.sectors,
                ebr_lba: None,
            });
        }

        if let Some(ext_start) = extended {
            let mut ebr = ext_start;
            for _ in 0..MAX_LOGICAL {
                let sector = dev.read_vec(ebr * ss, ss as usize)?;
                if !has_signature(&sector) {
                    break;
                }
                if let Some(e) = entry(&sector, 0) {
                    partitions.push(MbrPartition {
                        bootable: e.bootable,
                        type_id: e.type_id,
                        first_lba: ebr + e.lba,
                        sectors: e.sectors,
                        ebr_lba: Some(ebr),
                    });
                }
                let Some(next) = entry(&sector, 1) else { break };
                let next_ebr = ext_start + next.lba;
                if next_ebr <= ebr {
                    return Err(Error::Corrupt("EBR chain points backwards".into()));
                }
                ebr = next_ebr;
            }
        }

        Ok(Self { disk_signature: u32_at(sector0, 440), partitions })
    }

    /// A fresh MBR (no boot code) plus one EBR per logical partition, as `(lba, sector)` pairs.
    pub fn to_sectors(&self, sector_size: u32) -> Vec<(u64, Vec<u8>)> {
        let blank = || {
            let mut s = vec![0u8; sector_size as usize];
            s[510] = 0x55;
            s[511] = 0xAA;
            s
        };
        let mut mbr = blank();
        mbr[440..444].copy_from_slice(&self.disk_signature.to_le_bytes());

        let (primaries, logicals): (Vec<_>, Vec<_>) = self.partitions.iter().partition(|p| !p.is_logical());
        let ext_start = primaries.iter().find(|p| is_extended(p.type_id)).map(|p| p.first_lba);
        for (i, p) in primaries.iter().take(4).enumerate() {
            write_entry(&mut mbr, i, p.bootable, p.type_id, p.first_lba, p.sectors);
        }

        let mut sectors = vec![(0, mbr)];
        let Some(ext_start) = ext_start else { return sectors };
        for (i, p) in logicals.iter().enumerate() {
            let ebr_lba = p.ebr_lba.unwrap();
            let mut ebr = blank();
            write_entry(&mut ebr, 0, p.bootable, p.type_id, p.first_lba - ebr_lba, p.sectors);
            if let Some(next) = logicals.get(i + 1) {
                let next_ebr = next.ebr_lba.unwrap();
                let span = next.first_lba + next.sectors - next_ebr;
                write_entry(&mut ebr, 1, false, 0x05, next_ebr - ext_start, span);
            }
            sectors.push((ebr_lba, ebr));
        }
        sectors
    }
}

pub(crate) fn write_entry(sector: &mut [u8], index: usize, bootable: bool, type_id: u8, lba: u64, sectors: u64) {
    let at = ENTRY_TABLE + index * 16;
    let e = &mut sector[at..at + 16];
    e[0] = if bootable { 0x80 } else { 0 };
    e[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    e[4] = type_id;
    e[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
    e[8..12].copy_from_slice(&(lba.min(u32::MAX as u64) as u32).to_le_bytes());
    e[12..16].copy_from_slice(&(sectors.min(u32::MAX as u64) as u32).to_le_bytes());
}
