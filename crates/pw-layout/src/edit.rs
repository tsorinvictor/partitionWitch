use pw_core::MIB;
use uuid::Uuid;

use crate::{
    Error, Gpt, GptPartition, Mbr, MbrPartition, Table,
    types::{is_extended, mbr_type_name},
};

const MBR_MAX_SECTORS: u64 = 1 << 32;
const GPT_ENTRIES: u32 = 128;
const GPT_ENTRY_SIZE: u32 = 128;
const GPT_HIDDEN: u64 = 1 << 62;
const MBR_EXTENDED_LBA: u8 = 0x0F;
const HIDDEN_PAIRS: [(u8, u8); 7] =
    [(0x01, 0x11), (0x04, 0x14), (0x06, 0x16), (0x07, 0x17), (0x0B, 0x1B), (0x0C, 0x1C), (0x0E, 0x1E)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub sector_size: u32,
    pub total_sectors: u64,
}

impl Geometry {
    /// 1 MiB in sectors: the alignment Windows uses, and the room left before a logical partition for its EBR.
    pub fn align_sectors(&self) -> u64 {
        MIB / self.sector_size as u64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Mbr,
    Gpt,
}

/// The free region a new partition takes. A logical partition starts 1 MiB into it, after its EBR.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPartition {
    pub first_lba: u64,
    pub sectors: u64,
    pub logical: bool,
    pub mbr_type: u8,
    pub gpt_type: Uuid,
    pub name: String,
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::Invalid(msg.into())
}

fn overlaps(a: (u64, u64), b: (u64, u64)) -> bool {
    a.0 < b.0 + b.1 && b.0 < a.0 + a.1
}

fn not_found(first_lba: u64) -> Error {
    invalid(format!("No partition starts at sector {first_lba}."))
}

fn mbr_only(table: &mut Table) -> Result<&mut Mbr, Error> {
    match table {
        Table::Mbr(mbr) => Ok(mbr),
        _ => Err(invalid("This only applies to MBR disks.")),
    }
}

/// Primaries keep their slot order; logicals follow, sorted along the disk as the EBR chain requires.
fn normalize(mbr: &mut Mbr) {
    mbr.partitions.sort_by_key(|p| p.ebr_lba.map_or((0, 0), |e| (1, e)));
}

fn data_mut(mbr: &mut Mbr, first_lba: u64) -> Result<&mut MbrPartition, Error> {
    mbr.partitions.iter_mut().find(|p| p.first_lba == first_lba && !is_extended(p.type_id)).ok_or(not_found(first_lba))
}

fn gpt_mut(gpt: &mut Gpt, first_lba: u64) -> Result<&mut GptPartition, Error> {
    gpt.partitions.iter_mut().find(|p| p.first_lba == first_lba).ok_or(not_found(first_lba))
}

/// What a partition occupies on disk: a logical partition also owns the EBR sectors before it.
fn footprint(p: &MbrPartition) -> (u64, u64) {
    let start = p.ebr_lba.unwrap_or(p.first_lba);
    (start, p.first_lba + p.sectors - start)
}

fn primary_slots_used(mbr: &Mbr) -> usize {
    mbr.partitions.iter().filter(|p| !p.is_logical()).count()
}

fn random_u32() -> u32 {
    Uuid::new_v4().as_u128() as u32 | 1
}

impl Table {
    pub fn new(style: Style, geo: Geometry) -> Result<Self, Error> {
        match style {
            Style::Mbr if geo.total_sectors > MBR_MAX_SECTORS => {
                Err(invalid("MBR cannot address a disk this large. Use GPT instead."))
            }
            Style::Mbr => Ok(Self::Mbr(Mbr::new(random_u32()))),
            Style::Gpt => {
                let entry_sectors = (GPT_ENTRIES * GPT_ENTRY_SIZE).div_ceil(geo.sector_size) as u64;
                let reserved = 2 * (2 + entry_sectors);
                if geo.total_sectors <= reserved + geo.align_sectors() {
                    return Err(invalid("The disk is too small for GPT."));
                }
                Ok(Self::Gpt(Gpt {
                    disk_guid: Uuid::new_v4(),
                    first_usable: 2 + entry_sectors,
                    last_usable: geo.total_sectors - 2 - entry_sectors,
                    entry_count: GPT_ENTRIES,
                    entry_size: GPT_ENTRY_SIZE,
                    partitions: Vec::new(),
                    primary_ok: true,
                    backup_ok: true,
                }))
            }
        }
    }

    /// Sectors partitions may use, as `[start, end)`.
    pub fn usable(&self, geo: Geometry) -> (u64, u64) {
        match self {
            Self::Gpt(gpt) => (gpt.first_usable, gpt.last_usable + 1),
            _ => (1, geo.total_sectors.min(MBR_MAX_SECTORS)),
        }
    }

    /// Adds a partition and returns its first sector.
    pub fn add(&mut self, new: NewPartition, geo: Geometry) -> Result<u64, Error> {
        let (start, end) = self.usable(geo);
        let region = (new.first_lba, new.sectors);
        if new.sectors == 0 || new.first_lba < start || new.first_lba + new.sectors > end {
            return Err(invalid("The partition must lie inside the disk's usable space."));
        }
        match self {
            Self::Uninitialized => Err(invalid("Initialize the disk first.")),
            Self::Gpt(gpt) => {
                if gpt.partitions.iter().any(|p| overlaps(region, (p.first_lba, p.sectors()))) {
                    return Err(invalid("The partition overlaps an existing one."));
                }
                let slot = (0..gpt.entry_count)
                    .find(|s| gpt.partitions.iter().all(|p| p.slot != *s))
                    .ok_or(invalid("The GPT has no free partition entries."))?;
                gpt.partitions.push(GptPartition {
                    slot,
                    type_guid: new.gpt_type,
                    unique_guid: Uuid::new_v4(),
                    first_lba: new.first_lba,
                    last_lba: new.first_lba + new.sectors - 1,
                    attributes: 0,
                    name: new.name,
                });
                gpt.partitions.sort_by_key(|p| p.slot);
                Ok(new.first_lba)
            }
            Self::Mbr(mbr) => {
                let data = mbr.partitions.iter().filter(|p| !is_extended(p.type_id));
                if data.map(footprint).any(|f| overlaps(region, f)) {
                    return Err(invalid("The partition overlaps an existing one."));
                }
                let extended = mbr.extended().map(|e| (e.first_lba, e.sectors));
                let slots_full = primary_slots_used(mbr) >= 4;
                let slots_error =
                    "An MBR disk holds at most four primary partitions, and an extended partition counts as one.";

                if !new.logical {
                    if extended.is_some_and(|e| overlaps(region, e)) {
                        return Err(invalid(
                            "This space is inside the extended partition. Create a logical partition.",
                        ));
                    }
                    if slots_full {
                        return Err(invalid(slots_error));
                    }
                    mbr.partitions.push(MbrPartition {
                        bootable: false,
                        type_id: new.mbr_type,
                        first_lba: new.first_lba,
                        sectors: new.sectors,
                        ebr_lba: None,
                    });
                    normalize(mbr);
                    return Ok(new.first_lba);
                }

                let gap = geo.align_sectors();
                if new.sectors <= gap {
                    return Err(invalid("A logical partition needs more than 1 MiB of space."));
                }
                match extended {
                    Some(e) if new.first_lba < e.0 || new.first_lba + new.sectors > e.0 + e.1 => {
                        return Err(invalid("Logical partitions must lie inside the extended partition."));
                    }
                    Some(_) => {}
                    None if slots_full => return Err(invalid(slots_error)),
                    None => {
                        // Spanning the whole free gap leaves room for more logical partitions later.
                        let gap_end = mbr
                            .partitions
                            .iter()
                            .map(|p| footprint(p).0)
                            .filter(|&s| s >= new.first_lba + new.sectors)
                            .min()
                            .unwrap_or(end);
                        mbr.partitions.push(MbrPartition {
                            bootable: false,
                            type_id: MBR_EXTENDED_LBA,
                            first_lba: new.first_lba,
                            sectors: gap_end - new.first_lba,
                            ebr_lba: None,
                        });
                    }
                }
                let first_lba = new.first_lba + gap;
                mbr.partitions.push(MbrPartition {
                    bootable: false,
                    type_id: new.mbr_type,
                    first_lba,
                    sectors: new.sectors - gap,
                    ebr_lba: Some(new.first_lba),
                });
                normalize(mbr);
                Ok(first_lba)
            }
        }
    }

    /// Removes a partition. Removing the last logical partition also removes the extended partition.
    pub fn remove(&mut self, first_lba: u64) -> Result<(), Error> {
        match self {
            Self::Uninitialized => Err(not_found(first_lba)),
            Self::Gpt(gpt) => {
                let before = gpt.partitions.len();
                gpt.partitions.retain(|p| p.first_lba != first_lba);
                if gpt.partitions.len() == before { Err(not_found(first_lba)) } else { Ok(()) }
            }
            Self::Mbr(mbr) => {
                let target = data_mut(mbr, first_lba)?.clone();
                mbr.partitions.retain(|p| *p != target);
                if target.is_logical() && !mbr.partitions.iter().any(MbrPartition::is_logical) {
                    mbr.partitions.retain(|p| p.is_logical() || !is_extended(p.type_id));
                }
                Ok(())
            }
        }
    }

    pub fn clear(&mut self) {
        match self {
            Self::Uninitialized => {}
            Self::Mbr(mbr) => mbr.partitions.clear(),
            Self::Gpt(gpt) => gpt.partitions.clear(),
        }
    }

    /// Makes one primary partition the boot partition, clearing the flag on the others.
    pub fn set_active(&mut self, first_lba: u64, active: bool) -> Result<(), Error> {
        let mbr = mbr_only(self).map_err(|_| invalid("GPT disks have no active partition."))?;
        if data_mut(mbr, first_lba)?.is_logical() {
            return Err(invalid("Only primary partitions can be active."));
        }
        for p in mbr.partitions.iter_mut().filter(|p| !p.is_logical()) {
            p.bootable = active && p.first_lba == first_lba;
        }
        Ok(())
    }

    pub fn set_hidden(&mut self, first_lba: u64, hidden: bool) -> Result<(), Error> {
        match self {
            Self::Uninitialized => Err(not_found(first_lba)),
            Self::Gpt(gpt) => {
                let p = gpt_mut(gpt, first_lba)?;
                p.attributes = if hidden { p.attributes | GPT_HIDDEN } else { p.attributes & !GPT_HIDDEN };
                Ok(())
            }
            Self::Mbr(mbr) => {
                let p = data_mut(mbr, first_lba)?;
                let pair = HIDDEN_PAIRS
                    .iter()
                    .find(|(visible, hid)| p.type_id == *visible || p.type_id == *hid)
                    .ok_or(invalid(format!("A {} partition cannot be hidden.", mbr_type_name(p.type_id))))?;
                p.type_id = if hidden { pair.1 } else { pair.0 };
                Ok(())
            }
        }
    }

    pub fn set_mbr_type(&mut self, first_lba: u64, type_id: u8) -> Result<(), Error> {
        if type_id == 0 || type_id == 0xEE || is_extended(type_id) {
            return Err(invalid(format!("Type 0x{type_id:02X} cannot be given to a partition.")));
        }
        data_mut(mbr_only(self)?, first_lba)?.type_id = type_id;
        Ok(())
    }

    pub fn set_gpt_type(&mut self, first_lba: u64, type_guid: Uuid) -> Result<(), Error> {
        let Self::Gpt(gpt) = self else { return Err(invalid("This only applies to GPT disks.")) };
        if type_guid.is_nil() {
            return Err(invalid("The type GUID cannot be all zeros."));
        }
        gpt_mut(gpt, first_lba)?.type_guid = type_guid;
        Ok(())
    }

    /// Turns a primary partition next to the extended partition (or anywhere, if there is none) into a logical
    /// one. The sector just before it must be free, to hold its EBR.
    pub fn to_logical(&mut self, first_lba: u64) -> Result<(), Error> {
        let mbr = mbr_only(self)?;
        let target = data_mut(mbr, first_lba)?.clone();
        if target.is_logical() {
            return Err(invalid("The partition is already logical."));
        }
        let ebr = first_lba.checked_sub(1).filter(|&e| e >= 1).ok_or(invalid("There is no room for an EBR."))?;
        let others: Vec<_> = mbr.partitions.iter().filter(|p| !is_extended(p.type_id) && **p != target).collect();
        if others.iter().any(|p| overlaps((ebr, 1), footprint(p))) {
            return Err(invalid("The sector before the partition is in use, so it cannot hold an EBR."));
        }
        let end = target.first_lba + target.sectors;
        let new_extended = match mbr.extended().map(|e| (e.first_lba, e.first_lba + e.sectors)) {
            None => (ebr, end),
            Some((es, ee)) if ee <= first_lba => {
                if others.iter().any(|p| !p.is_logical() && overlaps((ee, first_lba - ee), footprint(p))) {
                    return Err(invalid("Another partition lies between this one and the extended partition."));
                }
                (es, end)
            }
            Some((es, ee)) if es >= end => {
                if others.iter().any(|p| !p.is_logical() && overlaps((end, es - end), footprint(p))) {
                    return Err(invalid("Another partition lies between this one and the extended partition."));
                }
                (ebr, ee)
            }
            Some(_) => return Err(invalid("The partition overlaps the extended partition.")),
        };

        mbr.partitions.retain(|p| *p != target && (p.is_logical() || !is_extended(p.type_id)));
        mbr.partitions.push(MbrPartition {
            bootable: false,
            type_id: MBR_EXTENDED_LBA,
            first_lba: new_extended.0,
            sectors: new_extended.1 - new_extended.0,
            ebr_lba: None,
        });
        mbr.partitions.push(MbrPartition { bootable: false, ebr_lba: Some(ebr), ..target });
        normalize(mbr);
        Ok(())
    }

    /// Turns the first or last logical partition into a primary one, shrinking the extended partition around
    /// the rest (or removing it if none are left).
    pub fn to_primary(&mut self, first_lba: u64) -> Result<(), Error> {
        let mbr = mbr_only(self)?;
        let target = data_mut(mbr, first_lba)?.clone();
        if !target.is_logical() {
            return Err(invalid("The partition is already primary."));
        }
        let mut logicals: Vec<_> = mbr.partitions.iter().filter(|p| p.is_logical()).cloned().collect();
        logicals.sort_by_key(|p| p.ebr_lba);
        let index = logicals.iter().position(|p| *p == target).unwrap();
        let last = logicals.len() - 1;
        let extended = mbr.extended().cloned().ok_or(invalid("The extended partition is missing."))?;
        let new_extended = match index {
            _ if last == 0 => None,
            0 => {
                let start = logicals[1].ebr_lba.unwrap();
                Some((start, extended.first_lba + extended.sectors - start))
            }
            i if i == last => {
                let prev = &logicals[last - 1];
                Some((extended.first_lba, prev.first_lba + prev.sectors - extended.first_lba))
            }
            _ => return Err(invalid("Only the first or last logical partition can become primary.")),
        };
        // The extended entry is swapped for the target's, plus one more if an extended partition remains.
        if primary_slots_used(mbr) + usize::from(new_extended.is_some()) > 4 {
            return Err(invalid("There is no free primary slot."));
        }

        mbr.partitions.retain(|p| *p != target && *p != extended);
        if let Some((first_lba, sectors)) = new_extended {
            mbr.partitions.push(MbrPartition { first_lba, sectors, ..extended });
        }
        mbr.partitions.push(MbrPartition { ebr_lba: None, ..target });
        normalize(mbr);
        Ok(())
    }

    /// The sectors to write for this table, as `(lba, bytes)` pairs.
    pub fn to_sectors(&self, geo: Geometry) -> Vec<(u64, Vec<u8>)> {
        match self {
            Self::Uninitialized => Vec::new(),
            Self::Mbr(mbr) => mbr.to_sectors(geo.sector_size),
            Self::Gpt(gpt) => gpt.to_sectors(geo.total_sectors, geo.sector_size),
        }
    }
}

#[cfg(test)]
mod tests {
    use pw_core::{BlockDevice, MemDisk};

    use super::*;
    use crate::{PartitionEntry, read_table, types::GPT_BASIC_DATA};

    const GEO: Geometry = Geometry { sector_size: 512, total_sectors: 200 * 2048 };

    fn new(first_mib: u64, size_mib: u64, logical: bool) -> NewPartition {
        NewPartition {
            first_lba: first_mib * 2048,
            sectors: size_mib * 2048,
            logical,
            mbr_type: 0x07,
            gpt_type: GPT_BASIC_DATA,
            name: "data".into(),
        }
    }

    fn write_and_read(table: &Table) -> Table {
        let disk = MemDisk::new(vec![0; (GEO.total_sectors * 512) as usize], 512);
        for (lba, bytes) in table.to_sectors(GEO) {
            disk.write_at(lba * 512, &bytes).unwrap();
        }
        read_table(&disk).unwrap()
    }

    fn starts(table: &Table) -> Vec<u64> {
        let mut starts: Vec<_> = table.data_partitions().iter().map(PartitionEntry::first_lba).collect();
        starts.sort_unstable();
        starts
    }

    fn mbr() -> Table {
        Table::new(Style::Mbr, GEO).unwrap()
    }

    #[test]
    fn new_tables() {
        let Table::Gpt(gpt) = Table::new(Style::Gpt, GEO).unwrap() else { panic!() };
        assert_eq!((gpt.first_usable, gpt.last_usable), (34, GEO.total_sectors - 34));
        let huge = Geometry { sector_size: 512, total_sectors: (1 << 32) + 1 };
        assert!(Table::new(Style::Mbr, huge).is_err());
        assert!(Table::new(Style::Gpt, huge).is_ok());
    }

    #[test]
    fn fifth_primary_is_refused() {
        let mut t = mbr();
        for i in 0..4 {
            t.add(new(1 + i * 10, 10, false), GEO).unwrap();
        }
        assert!(t.add(new(50, 10, false), GEO).is_err());
        assert!(t.add(new(50, 10, true), GEO).is_err());
    }

    #[test]
    fn overlaps_and_bounds_are_refused() {
        let mut t = Table::new(Style::Gpt, GEO).unwrap();
        t.add(new(1, 10, false), GEO).unwrap();
        assert!(t.add(new(10, 10, false), GEO).is_err());
        assert!(t.add(new(195, 10, false), GEO).is_err());
        assert!(t.add(NewPartition { first_lba: 0, ..new(0, 1, false) }, GEO).is_err());
    }

    #[test]
    fn logical_partitions_create_and_remove_the_extended_partition() {
        let mut t = mbr();
        t.add(new(1, 10, false), GEO).unwrap();
        assert_eq!(t.add(new(20, 30, true), GEO).unwrap(), 21 * 2048);
        let Table::Mbr(m) = &t else { panic!() };
        assert_eq!(m.extended().map(|e| (e.first_lba, e.sectors)), Some((20 * 2048, 180 * 2048)));

        assert!(t.add(new(12, 5, true), GEO).is_err(), "outside the extended partition");
        assert!(t.add(new(40, 5, false), GEO).is_err(), "primary inside the extended partition");
        t.add(new(50, 10, true), GEO).unwrap();
        assert_eq!(write_and_read(&t), t);

        t.remove(21 * 2048).unwrap();
        let read = write_and_read(&t);
        assert_eq!(starts(&read), vec![2048, 51 * 2048], "a stale head EBR would bring the first logical back");
        t.remove(51 * 2048).unwrap();
        let read = write_and_read(&t);
        let Table::Mbr(m) = &read else { panic!() };
        assert!(m.extended().is_none());
        assert_eq!(starts(&read), vec![2048]);
    }

    #[test]
    fn only_one_primary_is_active() {
        let mut t = mbr();
        t.add(new(1, 10, false), GEO).unwrap();
        t.add(new(11, 10, false), GEO).unwrap();
        t.add(new(30, 10, true), GEO).unwrap();
        t.set_active(2048, true).unwrap();
        t.set_active(11 * 2048, true).unwrap();
        let Table::Mbr(m) = &t else { panic!() };
        let active: Vec<_> = m.partitions.iter().filter(|p| p.bootable).map(|p| p.first_lba).collect();
        assert_eq!(active, vec![11 * 2048]);
        assert!(t.set_active(31 * 2048, true).is_err());
        assert!(Table::new(Style::Gpt, GEO).unwrap().set_active(2048, true).is_err());
    }

    #[test]
    fn hiding_switches_type_or_attribute() {
        let mut t = mbr();
        t.add(new(1, 10, false), GEO).unwrap();
        t.set_hidden(2048, true).unwrap();
        let Table::Mbr(m) = &t else { panic!() };
        assert_eq!(m.partitions[0].type_id, 0x17);
        t.set_hidden(2048, false).unwrap();
        t.set_mbr_type(2048, 0x83).unwrap();
        assert!(t.set_hidden(2048, true).is_err());

        let mut g = Table::new(Style::Gpt, GEO).unwrap();
        g.add(new(1, 10, false), GEO).unwrap();
        g.set_hidden(2048, true).unwrap();
        let Table::Gpt(gpt) = &g else { panic!() };
        assert_eq!(gpt.partitions[0].attributes, GPT_HIDDEN);
    }

    #[test]
    fn type_changes_are_validated() {
        let mut t = mbr();
        t.add(new(1, 10, false), GEO).unwrap();
        assert!(t.set_mbr_type(2048, 0x05).is_err());
        assert!(t.set_mbr_type(2048, 0).is_err());
        assert!(t.set_gpt_type(2048, GPT_BASIC_DATA).is_err());
    }

    #[test]
    fn primary_and_logical_conversions() {
        let mut t = mbr();
        t.add(new(1, 10, false), GEO).unwrap();
        t.add(new(70, 10, false), GEO).unwrap();
        t.add(new(20, 20, true), GEO).unwrap();
        t.add(new(40, 20, true), GEO).unwrap();

        t.to_primary(41 * 2048).unwrap();
        let read = write_and_read(&t);
        let Table::Mbr(m) = &read else { panic!() };
        assert_eq!(m.extended().map(|e| (e.first_lba, e.sectors)), Some((20 * 2048, 20 * 2048)));
        assert_eq!(m.partitions.iter().filter(|p| p.is_logical()).count(), 1);

        assert!(t.to_logical(70 * 2048).is_err(), "a primary lies between it and the extended partition");
        t.to_primary(21 * 2048).unwrap();
        let Table::Mbr(m) = &t else { panic!() };
        assert!(m.extended().is_none());
        assert!(t.to_primary(21 * 2048).is_err());

        t.to_logical(70 * 2048).unwrap();
        let read = write_and_read(&t);
        let Table::Mbr(m) = &read else { panic!() };
        assert_eq!(m.extended().map(|e| (e.first_lba, e.sectors)), Some((70 * 2048 - 1, 10 * 2048 + 1)));
        assert_eq!(starts(&read), vec![2048, 21 * 2048, 41 * 2048, 70 * 2048]);
    }

    #[test]
    fn gpt_slots_are_reused() {
        let mut t = Table::new(Style::Gpt, GEO).unwrap();
        t.add(new(1, 10, false), GEO).unwrap();
        t.add(new(11, 10, false), GEO).unwrap();
        t.remove(2048).unwrap();
        t.add(new(30, 10, false), GEO).unwrap();
        let Table::Gpt(g) = write_and_read(&t) else { panic!() };
        let slots: Vec<_> = g.partitions.iter().map(|p| (p.slot, p.first_lba)).collect();
        assert_eq!(slots, vec![(0, 30 * 2048), (1, 11 * 2048)]);
    }
}
