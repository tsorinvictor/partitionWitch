use pw_core::{BlockDevice, u32_at, u64_at, utf16_at};
use uuid::Uuid;

use crate::{Error, mbr::write_entry};

const SIGNATURE: &[u8; 8] = b"EFI PART";
const HEADER_SIZE: usize = 92;
const MAX_ENTRY_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GptPartition {
    pub slot: u32,
    pub type_guid: Uuid,
    pub unique_guid: Uuid,
    pub first_lba: u64,
    pub last_lba: u64,
    pub attributes: u64,
    pub name: String,
}

impl GptPartition {
    pub fn sectors(&self) -> u64 {
        self.last_lba - self.first_lba + 1
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gpt {
    pub disk_guid: Uuid,
    pub first_usable: u64,
    pub last_usable: u64,
    pub entry_count: u32,
    pub entry_size: u32,
    pub partitions: Vec<GptPartition>,
    pub primary_ok: bool,
    pub backup_ok: bool,
}

struct Header {
    gpt: Gpt,
    alternate_lba: u64,
}

fn guid_at(b: &[u8], at: usize) -> Uuid {
    Uuid::from_bytes_le(b[at..at + 16].try_into().unwrap())
}

fn read_header(dev: &dyn BlockDevice, lba: u64) -> Result<Header, String> {
    let ss = dev.sector_size() as u64;
    let h = dev.read_vec(lba * ss, ss as usize).map_err(|e| e.to_string())?;
    if &h[..8] != SIGNATURE {
        return Err("missing signature".into());
    }
    let header_size = u32_at(&h, 12) as usize;
    if !(HEADER_SIZE..=h.len()).contains(&header_size) {
        return Err("bad header size".into());
    }
    let mut crc_input = h[..header_size].to_vec();
    crc_input[16..20].fill(0);
    if crc32fast::hash(&crc_input) != u32_at(&h, 16) {
        return Err("header CRC mismatch".into());
    }
    if u64_at(&h, 24) != lba {
        return Err("header is at the wrong LBA".into());
    }

    let entries_lba = u64_at(&h, 72);
    let entry_count = u32_at(&h, 80);
    let entry_size = u32_at(&h, 84);
    let total = entry_count as u64 * entry_size as u64;
    if entry_size < 128 || !entry_size.is_multiple_of(8) || total > MAX_ENTRY_BYTES {
        return Err("bad partition entry array".into());
    }
    let entries = dev.read_vec(entries_lba * ss, total as usize).map_err(|e| e.to_string())?;
    if crc32fast::hash(&entries) != u32_at(&h, 88) {
        return Err("partition entry CRC mismatch".into());
    }

    let partitions = entries
        .chunks_exact(entry_size as usize)
        .enumerate()
        .filter(|(_, e)| e[..16].iter().any(|&b| b != 0))
        .map(|(slot, e)| GptPartition {
            slot: slot as u32,
            type_guid: guid_at(e, 0),
            unique_guid: guid_at(e, 16),
            first_lba: u64_at(e, 32),
            last_lba: u64_at(e, 40),
            attributes: u64_at(e, 48),
            name: utf16_at(e, 56, 72),
        })
        .collect();

    Ok(Header {
        gpt: Gpt {
            disk_guid: guid_at(&h, 56),
            first_usable: u64_at(&h, 40),
            last_usable: u64_at(&h, 48),
            entry_count,
            entry_size,
            partitions,
            primary_ok: false,
            backup_ok: false,
        },
        alternate_lba: u64_at(&h, 32),
    })
}

impl Gpt {
    pub fn parse(dev: &dyn BlockDevice) -> Result<Self, Error> {
        let last_lba = dev.size() / dev.sector_size() as u64 - 1;
        let primary = read_header(dev, 1);
        let backup_lba = primary.as_ref().map_or(last_lba, |h| h.alternate_lba);
        let backup = read_header(dev, backup_lba);
        let (primary_ok, backup_ok) = (primary.is_ok(), backup.is_ok());
        let mut gpt = match (primary, backup) {
            (Ok(h), _) | (Err(_), Ok(h)) => h.gpt,
            (Err(p), Err(b)) => {
                return Err(Error::Corrupt(format!("GPT primary: {p}; backup: {b}")));
            }
        };
        gpt.primary_ok = primary_ok;
        gpt.backup_ok = backup_ok;
        Ok(gpt)
    }

    /// Protective MBR, primary header and entries, backup entries and header, as `(lba, bytes)` pairs.
    pub fn to_sectors(&self, total_sectors: u64, sector_size: u32) -> Vec<(u64, Vec<u8>)> {
        let ss = sector_size as usize;
        let mut entries = vec![0u8; self.entry_count as usize * self.entry_size as usize];
        for p in &self.partitions {
            let at = p.slot as usize * self.entry_size as usize;
            let e = &mut entries[at..at + self.entry_size as usize];
            e[0..16].copy_from_slice(&p.type_guid.to_bytes_le());
            e[16..32].copy_from_slice(&p.unique_guid.to_bytes_le());
            e[32..40].copy_from_slice(&p.first_lba.to_le_bytes());
            e[40..48].copy_from_slice(&p.last_lba.to_le_bytes());
            e[48..56].copy_from_slice(&p.attributes.to_le_bytes());
            for (i, unit) in p.name.encode_utf16().take(36).enumerate() {
                e[56 + i * 2..58 + i * 2].copy_from_slice(&unit.to_le_bytes());
            }
        }
        let entries_crc = crc32fast::hash(&entries);
        let entry_sectors = entries.len().div_ceil(ss) as u64;
        entries.resize(entry_sectors as usize * ss, 0);

        let last = total_sectors - 1;
        let header = |my_lba: u64, alt_lba: u64, entries_lba: u64| {
            let mut h = vec![0u8; ss];
            h[..8].copy_from_slice(SIGNATURE);
            h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
            h[12..16].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
            h[24..32].copy_from_slice(&my_lba.to_le_bytes());
            h[32..40].copy_from_slice(&alt_lba.to_le_bytes());
            h[40..48].copy_from_slice(&self.first_usable.to_le_bytes());
            h[48..56].copy_from_slice(&self.last_usable.to_le_bytes());
            h[56..72].copy_from_slice(&self.disk_guid.to_bytes_le());
            h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
            h[80..84].copy_from_slice(&self.entry_count.to_le_bytes());
            h[84..88].copy_from_slice(&self.entry_size.to_le_bytes());
            h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
            let crc = crc32fast::hash(&h[..HEADER_SIZE]);
            h[16..20].copy_from_slice(&crc.to_le_bytes());
            h
        };

        let mut pmbr = vec![0u8; ss];
        pmbr[510] = 0x55;
        pmbr[511] = 0xAA;
        write_entry(&mut pmbr, 0, false, 0xEE, 1, last);

        let backup_entries_lba = last - entry_sectors;
        vec![
            (0, pmbr),
            (1, header(1, last, 2)),
            (2, entries.clone()),
            (backup_entries_lba, entries),
            (last, header(last, 1, backup_entries_lba)),
        ]
    }
}
