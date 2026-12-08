use uuid::{Uuid, uuid};

pub const GPT_EFI_SYSTEM: Uuid = uuid!("C12A7328-F81F-11D2-BA4B-00A0C93EC93B");
pub const GPT_MS_RESERVED: Uuid = uuid!("E3C9E316-0B5C-4DB8-817D-F92DF00215AE");
pub const GPT_BASIC_DATA: Uuid = uuid!("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7");
pub const GPT_WINDOWS_RECOVERY: Uuid = uuid!("DE94BBA4-06D1-4D40-A16A-BFD50179D6AC");
pub const GPT_LDM_METADATA: Uuid = uuid!("5808C8AA-7E8F-42E0-85D2-E1E90434CFB3");
pub const GPT_LDM_DATA: Uuid = uuid!("AF9B60A0-1431-4F62-BC68-3311714A69AD");
const GPT_LINUX_FS: Uuid = uuid!("0FC63DAF-8483-4772-8E79-3D69D8477DE4");
const GPT_LINUX_SWAP: Uuid = uuid!("0657FD6D-A4AB-43C4-84E5-0933C84B4F4F");
const GPT_LINUX_LVM: Uuid = uuid!("E6D6D379-F507-44C2-A23C-238F2A3DF928");
const GPT_LINUX_RAID: Uuid = uuid!("A19D880F-05FC-4D3B-A006-743F0F84911E");

pub const GPT_HIDDEN: u64 = 1 << 62;
/// Required by the platform, and no drive letter: what Windows gives its recovery partition.
const GPT_RECOVERY_ATTRIBUTES: u64 = 1 << 63 | 1;

/// MBR type IDs and the GPT types that mean the same thing.
const MBR_GPT: [(u8, Uuid); 7] = [
    (0x07, GPT_BASIC_DATA),
    (0x27, GPT_WINDOWS_RECOVERY),
    (0xEF, GPT_EFI_SYSTEM),
    (0x83, GPT_LINUX_FS),
    (0x82, GPT_LINUX_SWAP),
    (0x8E, GPT_LINUX_LVM),
    (0xFD, GPT_LINUX_RAID),
];

/// Well-known GPT partition types and their names.
pub const GPT_TYPES: &[(Uuid, &str)] = &[
    (GPT_EFI_SYSTEM, "EFI System"),
    (GPT_MS_RESERVED, "Microsoft Reserved"),
    (GPT_BASIC_DATA, "Basic Data"),
    (GPT_WINDOWS_RECOVERY, "Windows Recovery"),
    (GPT_LDM_METADATA, "Dynamic Disk Metadata"),
    (GPT_LDM_DATA, "Dynamic Disk Data"),
    (uuid!("E75CAF8F-F680-4CEE-AFA3-B001E56EFC2D"), "Storage Spaces"),
    (GPT_LINUX_FS, "Linux Filesystem"),
    (uuid!("4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709"), "Linux Root (x86-64)"),
    (uuid!("933AC7E1-2EB4-4F13-B844-0E14E2AEF915"), "Linux Home"),
    (GPT_LINUX_SWAP, "Linux Swap"),
    (GPT_LINUX_LVM, "Linux LVM"),
    (GPT_LINUX_RAID, "Linux RAID"),
    (uuid!("21686148-6449-6E6F-744E-656564454649"), "BIOS Boot"),
    (uuid!("48465300-0000-11AA-AA11-00306543ECAC"), "Apple HFS+"),
    (uuid!("7C3457EF-0000-11AA-AA11-00306543ECAC"), "Apple APFS"),
];

pub fn gpt_type_name(guid: &Uuid) -> &'static str {
    GPT_TYPES.iter().find(|(g, _)| g == guid).map_or("Unknown", |(_, name)| name)
}

pub fn gpt_attribute_names(attributes: u64) -> Vec<&'static str> {
    [
        (0, "Required by platform"),
        (2, "Legacy BIOS bootable"),
        (60, "Read-only"),
        (62, "Hidden"),
        (63, "No drive letter"),
    ]
    .iter()
    .filter(|(bit, _)| attributes & (1 << bit) != 0)
    .map(|(_, name)| *name)
    .collect()
}

/// The GPT type and attributes for a partition of MBR type `type_id`, if GPT has one.
pub fn gpt_type_for_mbr(type_id: u8) -> Option<(Uuid, u64)> {
    let (key, attributes) = match type_id {
        0x27 => (0x27, GPT_RECOVERY_ATTRIBUTES),
        0x01 | 0x04 | 0x06 | 0x0B | 0x0C | 0x0E => (0x07, 0),
        t if is_hidden(t) => (0x07, GPT_HIDDEN),
        t => (t, 0),
    };
    MBR_GPT.iter().find(|(id, _)| *id == key).map(|(_, guid)| (*guid, attributes))
}

/// The MBR type ID for a GPT partition, hidden if the partition is, if MBR has one.
pub fn mbr_type_for_gpt(type_guid: &Uuid, attributes: u64) -> Option<u8> {
    let id = MBR_GPT.iter().find(|(_, guid)| guid == type_guid)?.0;
    Some(if id == 0x07 && attributes & GPT_HIDDEN != 0 { 0x17 } else { id })
}

pub fn is_extended(type_id: u8) -> bool {
    matches!(type_id, 0x05 | 0x0F | 0x85)
}

pub fn is_hidden(type_id: u8) -> bool {
    matches!(type_id, 0x11 | 0x14 | 0x16 | 0x17 | 0x1B | 0x1C | 0x1E | 0x27)
}

pub fn mbr_type_name(type_id: u8) -> &'static str {
    match type_id {
        0x01 => "FAT12",
        0x04 | 0x06 | 0x0E => "FAT16",
        0x05 | 0x0F => "Extended",
        0x07 => "NTFS / exFAT",
        0x0B | 0x0C => "FAT32",
        0x11 => "Hidden FAT12",
        0x14 | 0x16 | 0x1E => "Hidden FAT16",
        0x17 => "Hidden NTFS / exFAT",
        0x1B | 0x1C => "Hidden FAT32",
        0x27 => "Windows Recovery",
        0x42 => "Dynamic Disk",
        0x82 => "Linux Swap",
        0x83 => "Linux",
        0x85 => "Linux Extended",
        0x8E => "Linux LVM",
        0xA5 => "FreeBSD",
        0xAF => "Apple HFS",
        0xEE => "GPT Protective",
        0xEF => "EFI System",
        0xFD => "Linux RAID",
        _ => "Unknown",
    }
}
