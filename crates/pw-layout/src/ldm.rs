//! Reads the Logical Disk Manager database that describes a Windows dynamic disk's volumes. Its integers are
//! big-endian; records hold variable-length numbers and strings, each led by its length in bytes.

use std::collections::HashMap;

use pw_core::BlockDevice;
use uuid::Uuid;

use crate::{Error, Table, types::GPT_LDM_METADATA};

const MBR_DYNAMIC: u8 = 0x42;
const MBR_PRIVHEAD_LBA: u64 = 6;
const MAX_METADATA_BYTES: u64 = 16 * 1024 * 1024;
const VBLK_HEADER: usize = 0x10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LdmKind {
    Simple,
    Spanned,
    Striped,
    Mirrored,
    Raid5,
}

impl LdmKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::Spanned => "spanned",
            Self::Striped => "striped",
            Self::Mirrored => "mirrored",
            Self::Raid5 => "RAID-5",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LdmVolume {
    pub name: String,
    pub kind: LdmKind,
    /// The parts of the volume on this disk, as `(first_lba, sectors)` in volume order.
    pub extents: Vec<(u64, u64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ldm {
    /// Disks in the disk group, this one included.
    pub disks: usize,
    /// The volumes with at least one part on this disk.
    pub volumes: Vec<LdmVolume>,
    /// Where the database and its headers are, as `(first_lba, sectors)`: what to erase once the disk is basic.
    pub metadata: Vec<(u64, u64)>,
}

fn corrupt(what: &str) -> Error {
    Error::Corrupt(format!("dynamic disk database: {what}"))
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().unwrap())
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let out = self.b.get(self.at..self.at + n).ok_or(corrupt("record is cut short"))?;
        self.at += n;
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.bytes(1)?[0])
    }

    fn be64(&mut self) -> Result<u64, Error> {
        Ok(be64(self.bytes(8)?, 0))
    }

    fn number(&mut self) -> Result<u64, Error> {
        let n = self.u8()? as usize;
        if n > 8 {
            return Err(corrupt("number longer than 8 bytes"));
        }
        Ok(self.bytes(n)?.iter().fold(0, |acc, &b| acc << 8 | b as u64))
    }

    fn string(&mut self) -> Result<String, Error> {
        let n = self.u8()? as usize;
        Ok(String::from_utf8_lossy(self.bytes(n)?).into_owned())
    }
}

enum Record {
    Volume { id: u64, name: String },
    Component { id: u64, kind: u8, volume: u64 },
    Partition { start: u64, volume_offset: u64, size: u64, component: u64, disk: u64 },
    Disk { id: u64, guid: String },
}

fn parse_record(r: &[u8]) -> Result<Option<Record>, Error> {
    let record_type = *r.get(0x13).ok_or(corrupt("record is cut short"))?;
    let mut c = Reader { b: r, at: 0x18 };
    let id = c.number()?;
    let name = c.string()?;
    Ok(Some(match record_type & 0x0F {
        1 => Record::Volume { id, name },
        2 => {
            c.string()?;
            let kind = c.u8()?;
            c.bytes(4)?;
            c.number()?;
            c.bytes(16)?;
            Record::Component { id, kind, volume: c.number()? }
        }
        3 => {
            c.bytes(12)?;
            let start = c.be64()?;
            let volume_offset = c.be64()?;
            let size = c.number()?;
            let component = c.number()?;
            Record::Partition { start, volume_offset, size, component, disk: c.number()? }
        }
        4 if record_type >> 4 == 3 => Record::Disk { id, guid: c.string()?.to_ascii_lowercase() },
        4 => Record::Disk { id, guid: Uuid::from_slice(c.bytes(16)?).unwrap().to_string() },
        _ => return Ok(None),
    }))
}

/// The records of the database, put back together from VBLKs that may each hold a fragment of one.
fn records(config: &[u8], sector_size: usize) -> Result<Vec<Record>, Error> {
    let vmdb =
        config.chunks_exact(sector_size).position(|s| s.starts_with(b"VMDB")).ok_or(corrupt("VMDB not found"))?
            * sector_size;
    let header = &config[vmdb..];
    let (vblk_size, first) = (be32(header, 0x08) as usize, be32(header, 0x0C) as usize);
    if vblk_size <= VBLK_HEADER || vblk_size > 64 * 1024 {
        return Err(corrupt("bad VBLK size"));
    }

    let mut out = Vec::new();
    let mut fragments: HashMap<u32, Vec<(u16, &[u8])>> = HashMap::new();
    for block in config.get(vmdb + first..).unwrap_or(&[]).chunks_exact(vblk_size) {
        if !block.starts_with(b"VBLK") {
            continue;
        }
        let (group, index, count) = (be32(block, 0x08), be16(block, 0x0C), be16(block, 0x0E));
        match count {
            0 => {}
            1 => out.extend(parse_record(block)?),
            _ => {
                let parts = fragments.entry(group).or_default();
                parts.push((index, block));
                if parts.len() == count as usize {
                    parts.sort_by_key(|p| p.0);
                    let mut record = parts[0].1[..VBLK_HEADER].to_vec();
                    for (_, part) in parts.iter() {
                        record.extend_from_slice(&part[VBLK_HEADER..]);
                    }
                    out.extend(parse_record(&record)?);
                }
            }
        }
    }
    Ok(out)
}

fn privhead_lba(dev: &dyn BlockDevice, table: &Table) -> Result<Option<u64>, Error> {
    let ss = dev.sector_size() as u64;
    match table {
        Table::Mbr(mbr) if mbr.partitions.iter().any(|p| p.type_id == MBR_DYNAMIC) => Ok(Some(MBR_PRIVHEAD_LBA)),
        Table::Gpt(gpt) => {
            let Some(meta) = gpt.partitions.iter().find(|p| p.type_guid == GPT_LDM_METADATA) else { return Ok(None) };
            if meta.sectors() * ss > MAX_METADATA_BYTES {
                return Err(corrupt("metadata partition is too large"));
            }
            let bytes = dev.read_vec(meta.first_lba * ss, (meta.sectors() * ss) as usize)?;
            let at = bytes.chunks_exact(ss as usize).rposition(|s| s.starts_with(b"PRIVHEAD"));
            Ok(Some(meta.first_lba + at.ok_or(corrupt("PRIVHEAD not found"))? as u64))
        }
        _ => Ok(None),
    }
}

/// The dynamic disk's volumes, or `None` for a basic disk.
pub fn read_ldm(dev: &dyn BlockDevice, table: &Table) -> Result<Option<Ldm>, Error> {
    let Some(privhead) = privhead_lba(dev, table)? else { return Ok(None) };
    let ss = dev.sector_size() as u64;
    let total = dev.size() / ss;
    let head = dev.read_vec(privhead * ss, ss as usize)?;
    if !head.starts_with(b"PRIVHEAD") {
        return Err(corrupt("PRIVHEAD not found"));
    }
    let disk_guid = String::from_utf8_lossy(&head[0x30..0x70]).trim_end_matches('\0').to_ascii_lowercase();
    let data_start = be64(&head, 0x11B);
    let (config_start, config_sectors) = (be64(&head, 0x12B), be64(&head, 0x133));
    if config_sectors == 0
        || config_sectors * ss > MAX_METADATA_BYTES
        || config_start.checked_add(config_sectors).is_none_or(|end| end > total)
    {
        return Err(corrupt("database lies outside the disk"));
    }
    let config = dev.read_vec(config_start * ss, (config_sectors * ss) as usize)?;
    let records = records(&config, ss as usize)?;

    let disk_ids: Vec<(u64, &str)> = records
        .iter()
        .filter_map(|r| match r {
            Record::Disk { id, guid } => Some((*id, guid.as_str())),
            _ => None,
        })
        .collect();
    let this_disk = match disk_ids.as_slice() {
        [(id, _)] => *id,
        ids => ids.iter().find(|(_, g)| *g == disk_guid).ok_or(corrupt("this disk is not in its own database"))?.0,
    };

    let mut volumes = Vec::new();
    for record in &records {
        let Record::Volume { id, name } = record else { continue };
        let components: Vec<(u64, u8)> = records
            .iter()
            .filter_map(|r| match r {
                Record::Component { id: c, kind, volume } if volume == id => Some((*c, *kind)),
                _ => None,
            })
            .collect();
        let mut parts: Vec<(u64, u64, u64, u64)> = records
            .iter()
            .filter_map(|r| match r {
                Record::Partition { start, volume_offset, size, component, disk }
                    if components.iter().any(|c| c.0 == *component) =>
                {
                    Some((*volume_offset, *disk, *start, *size))
                }
                _ => None,
            })
            .collect();
        parts.sort_unstable();
        let kind = match components.as_slice() {
            [(_, 1)] => LdmKind::Striped,
            [(_, 3)] => LdmKind::Raid5,
            [_] if parts.len() == 1 => LdmKind::Simple,
            [_] => LdmKind::Spanned,
            _ => LdmKind::Mirrored,
        };
        let mut extents = Vec::new();
        for &(_, _, start, size) in parts.iter().filter(|p| p.1 == this_disk) {
            let first_lba = data_start.checked_add(start).ok_or(corrupt("volume lies outside the disk"))?;
            if first_lba.checked_add(size).is_none_or(|end| end > total) {
                return Err(corrupt("volume lies outside the disk"));
            }
            extents.push((first_lba, size));
        }
        if !extents.is_empty() {
            volumes.push(LdmVolume { name: name.clone(), kind, extents });
        }
    }
    volumes.sort_by_key(|v| v.extents[0].0);

    let mut metadata = vec![(privhead, 1), (config_start, config_sectors)];
    if let Table::Gpt(gpt) = table {
        metadata.extend(
            gpt.partitions.iter().filter(|p| p.type_guid == GPT_LDM_METADATA).map(|p| (p.first_lba, p.sectors())),
        );
    }
    Ok(Some(Ldm { disks: disk_ids.len(), volumes, metadata }))
}

#[cfg(test)]
mod tests {
    use pw_core::MemDisk;

    use super::*;
    use crate::{Gpt, GptPartition, Mbr, MbrPartition, types::GPT_LDM_DATA};

    const TOTAL: u64 = 16384;
    const DATA_START: u64 = 2048;
    const THIS_DISK: &str = "6c3e7c3a-1b2d-4e5f-8a9b-0c1d2e3f4a5b";

    fn number(v: u64) -> Vec<u8> {
        let bytes: Vec<u8> = v.to_be_bytes().into_iter().skip_while(|&b| b == 0).collect();
        [vec![bytes.len() as u8], bytes].concat()
    }

    fn string(s: &str) -> Vec<u8> {
        [vec![s.len() as u8], s.as_bytes().to_vec()].concat()
    }

    /// A record from byte 0x10 of its first VBLK on: status, flags, type, size, then the fields.
    fn record(record_type: u8, id: u64, name: &str, fields: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0, 0, 0, record_type, 0, 0, 0, 0];
        r.extend(number(id));
        r.extend(string(name));
        r.extend(fields.concat());
        r
    }

    fn volume(id: u64, name: &str) -> Vec<u8> {
        record(0x51, id, name, &[])
    }

    fn component(id: u64, volume: u64, kind: u8) -> Vec<u8> {
        record(
            0x32,
            id,
            "Volume-01",
            &[string("ACTIVE"), vec![kind], vec![0; 4], number(1), vec![0; 16], number(volume)],
        )
    }

    fn partition(component: u64, disk: u64, start: u64, volume_offset: u64, size: u64) -> Vec<u8> {
        let fields = [
            vec![0; 12],
            start.to_be_bytes().to_vec(),
            volume_offset.to_be_bytes().to_vec(),
            number(size),
            number(component),
            number(disk),
        ];
        record(0x33, 900 + start, "Disk1-01", &fields)
    }

    fn member(id: u64, guid: &str) -> Vec<u8> {
        record(0x34, id, "Disk", &[string(guid)])
    }

    /// The database: a VMDB at sector 17, then 128-byte VBLKs, splitting records that do not fit in one.
    fn config(records: &[Vec<u8>]) -> Vec<u8> {
        let mut config = vec![0u8; 2048 * 512];
        let vmdb = 17 * 512;
        config[vmdb..vmdb + 4].copy_from_slice(b"VMDB");
        config[vmdb + 8..vmdb + 12].copy_from_slice(&128u32.to_be_bytes());
        config[vmdb + 12..vmdb + 16].copy_from_slice(&512u32.to_be_bytes());
        let mut at = vmdb + 512 + 128;
        for (group, r) in records.iter().enumerate() {
            let parts: Vec<&[u8]> = r.chunks(128 - VBLK_HEADER).collect();
            for (i, part) in parts.iter().enumerate() {
                let block = &mut config[at..at + 128];
                block[..4].copy_from_slice(b"VBLK");
                block[8..12].copy_from_slice(&(group as u32 + 1).to_be_bytes());
                block[12..14].copy_from_slice(&(i as u16).to_be_bytes());
                block[14..16].copy_from_slice(&(parts.len() as u16).to_be_bytes());
                block[VBLK_HEADER..VBLK_HEADER + part.len()].copy_from_slice(part);
                at += 128;
            }
        }
        config
    }

    fn privhead(config_start: u64) -> Vec<u8> {
        let mut h = vec![0u8; 512];
        h[..8].copy_from_slice(b"PRIVHEAD");
        h[0x30..0x30 + THIS_DISK.len()].copy_from_slice(THIS_DISK.to_uppercase().as_bytes());
        h[0x11B..0x123].copy_from_slice(&DATA_START.to_be_bytes());
        h[0x12B..0x133].copy_from_slice(&config_start.to_be_bytes());
        h[0x133..0x13B].copy_from_slice(&2048u64.to_be_bytes());
        h
    }

    fn mbr_dynamic(records: &[Vec<u8>]) -> (MemDisk, Table) {
        let mut disk = MemDisk::new(vec![0; (TOTAL * 512) as usize], 512);
        let config_start = TOTAL - 2048;
        disk.data_mut()[6 * 512..7 * 512].copy_from_slice(&privhead(config_start));
        disk.data_mut()[(config_start * 512) as usize..].copy_from_slice(&config(records));
        let container =
            MbrPartition { bootable: false, type_id: 0x42, first_lba: 63, sectors: TOTAL - 63, ebr_lba: None };
        (disk, Table::Mbr(Mbr { partitions: vec![container], ..Mbr::new(1) }))
    }

    fn simple(name: &str, first_lba: u64, sectors: u64) -> LdmVolume {
        LdmVolume { name: name.into(), kind: LdmKind::Simple, extents: vec![(first_lba, sectors)] }
    }

    #[test]
    fn basic_disks_have_no_database() {
        let disk = MemDisk::new(vec![0; 4096], 512);
        assert_eq!(read_ldm(&disk, &Table::Mbr(Mbr::new(1))).unwrap(), None);
    }

    #[test]
    fn simple_volumes_on_an_mbr_disk() {
        let long_name = "A volume name long enough to spread its record over several VBLKs ".repeat(2);
        let (disk, table) = mbr_dynamic(&[
            member(1, THIS_DISK),
            volume(10, "Volume1"),
            component(20, 10, 2),
            partition(20, 1, 4096, 0, 1024),
            volume(11, &long_name),
            component(21, 11, 2),
            partition(21, 1, 0, 0, 2048),
        ]);
        let ldm = read_ldm(&disk, &table).unwrap().unwrap();
        assert_eq!(ldm.disks, 1);
        assert_eq!(ldm.volumes, vec![simple(&long_name, DATA_START, 2048), simple("Volume1", DATA_START + 4096, 1024)]);
        assert_eq!(ldm.metadata, vec![(6, 1), (TOTAL - 2048, 2048)]);
    }

    #[test]
    fn other_layouts_are_recognized() {
        let (disk, table) = mbr_dynamic(&[
            member(1, "aaaaaaaa-0000-0000-0000-000000000000"),
            member(2, THIS_DISK),
            volume(10, "Spanned"),
            component(20, 10, 2),
            partition(20, 2, 3000, 1000, 500),
            partition(20, 2, 0, 0, 1000),
            volume(11, "Striped"),
            component(21, 11, 1),
            partition(21, 2, 4000, 0, 100),
            partition(21, 1, 4000, 0, 100),
            volume(12, "Mirror"),
            component(22, 12, 2),
            component(23, 12, 2),
            partition(22, 1, 5000, 0, 100),
            partition(23, 2, 5000, 0, 100),
            volume(13, "Elsewhere"),
            component(24, 13, 2),
            partition(24, 1, 6000, 0, 100),
        ]);
        let ldm = read_ldm(&disk, &table).unwrap().unwrap();
        assert_eq!(ldm.disks, 2);
        let found: Vec<_> = ldm.volumes.iter().map(|v| (v.name.as_str(), v.kind, v.extents.clone())).collect();
        assert_eq!(
            found,
            vec![
                ("Spanned", LdmKind::Spanned, vec![(DATA_START, 1000), (DATA_START + 3000, 500)]),
                ("Striped", LdmKind::Striped, vec![(DATA_START + 4000, 100)]),
                ("Mirror", LdmKind::Mirrored, vec![(DATA_START + 5000, 100)]),
            ]
        );
    }

    #[test]
    fn damaged_databases_are_reported() {
        let (mut disk, table) = mbr_dynamic(&[member(1, THIS_DISK)]);
        disk.data_mut()[((TOTAL - 2048 + 17) * 512) as usize] = 0;
        assert!(matches!(read_ldm(&disk, &table), Err(Error::Corrupt(_))), "no VMDB");

        let (mut disk, table) =
            mbr_dynamic(&[member(1, THIS_DISK), volume(10, "V"), component(20, 10, 2), partition(20, 1, TOTAL, 0, 10)]);
        assert!(matches!(read_ldm(&disk, &table), Err(Error::Corrupt(_))), "volume past the end");
        disk.data_mut()[6 * 512] = 0;
        assert!(matches!(read_ldm(&disk, &table), Err(Error::Corrupt(_))), "no PRIVHEAD");
    }

    #[test]
    fn gpt_disks_keep_the_database_in_their_metadata_partition() {
        let mut dev = MemDisk::new(vec![0; (TOTAL * 512) as usize], 512);
        let meta = (TOTAL - 34 - 2048, 2048);
        dev.data_mut()[((meta.0 + 2047) * 512) as usize..((meta.0 + 2048) * 512) as usize]
            .copy_from_slice(&privhead(meta.0));
        dev.data_mut()[(meta.0 * 512) as usize..((meta.0 + 2047) * 512) as usize].copy_from_slice(
            &config(&[member(1, THIS_DISK), volume(10, "V"), component(20, 10, 2), partition(20, 1, 0, 0, 100)])
                [..2047 * 512],
        );
        let entry = |slot, type_guid, first_lba: u64, sectors: u64| GptPartition {
            slot,
            type_guid,
            unique_guid: Uuid::new_v4(),
            first_lba,
            last_lba: first_lba + sectors - 1,
            attributes: 0,
            name: String::new(),
        };
        let table = Table::Gpt(Gpt {
            disk_guid: Uuid::new_v4(),
            first_usable: 34,
            last_usable: TOTAL - 34,
            entry_count: 128,
            entry_size: 128,
            partitions: vec![entry(0, GPT_LDM_METADATA, meta.0, meta.1), entry(1, GPT_LDM_DATA, DATA_START, 8192)],
            primary_ok: true,
            backup_ok: true,
        });
        let ldm = read_ldm(&dev, &table).unwrap().unwrap();
        assert_eq!(ldm.volumes, vec![simple("V", DATA_START, 100)]);
        assert_eq!(ldm.metadata, vec![(meta.0 + 2047, 1), (meta.0, 2048), meta]);
    }
}
