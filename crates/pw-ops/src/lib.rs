mod exec;
mod mover;
mod plan;
mod wipe;

use pw_core::human_size;
use pw_fs::FsKind;
use pw_layout::{Style, types::gpt_type_name};
use uuid::Uuid;

pub use exec::{Interrupted, Progress, execute, forget_move, interrupted_move, resume_move};
pub use plan::{apply, available_letters, is_protected, simulate};
pub use wipe::wipe;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsChoice {
    Fat,
    Fat32,
    ExFat,
    Ntfs,
}

impl FsChoice {
    pub const ALL: [Self; 4] = [Self::Ntfs, Self::Fat32, Self::ExFat, Self::Fat];

    pub fn name(self) -> &'static str {
        match self {
            Self::Fat => "FAT",
            Self::Fat32 => "FAT32",
            Self::ExFat => "exFAT",
            Self::Ntfs => "NTFS",
        }
    }

    pub fn kind(self) -> FsKind {
        match self {
            Self::Fat => FsKind::Fat16,
            Self::Fat32 => FsKind::Fat32,
            Self::ExFat => FsKind::ExFat,
            Self::Ntfs => FsKind::Ntfs,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatSpec {
    pub fs: FsChoice,
    pub label: String,
    pub cluster_size: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WipeMethod {
    Zeros,
    Ones,
    Random,
    /// Zeros, then ones, then random data.
    ThreePass,
}

impl WipeMethod {
    pub const ALL: [Self; 4] = [Self::Zeros, Self::Ones, Self::Random, Self::ThreePass];

    pub fn name(self) -> &'static str {
        match self {
            Self::Zeros => "Fill with zeros",
            Self::Ones => "Fill with ones",
            Self::Random => "Fill with random data",
            Self::ThreePass => "Three passes (zeros, ones, random)",
        }
    }
}

/// One queued change. Disks are named by their Windows number and partitions by their byte offset on the disk;
/// after a `Resize` that moves a partition, later changes name it by its new offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Operation {
    Initialize {
        disk: u32,
        style: Style,
    },
    /// `offset` and `size` describe the free region to use.
    Create {
        disk: u32,
        offset: u64,
        size: u64,
        logical: bool,
        format: Option<FormatSpec>,
        letter: Option<char>,
    },
    Delete {
        disk: u32,
        offset: u64,
    },
    DeleteAll {
        disk: u32,
    },
    Format {
        disk: u32,
        offset: u64,
        spec: FormatSpec,
    },
    SetLabel {
        disk: u32,
        offset: u64,
        label: String,
    },
    SetLetter {
        disk: u32,
        offset: u64,
        letter: Option<char>,
    },
    SetActive {
        disk: u32,
        offset: u64,
        active: bool,
    },
    SetHidden {
        disk: u32,
        offset: u64,
        hidden: bool,
    },
    SetMbrType {
        disk: u32,
        offset: u64,
        type_id: u8,
    },
    SetGptType {
        disk: u32,
        offset: u64,
        type_guid: Uuid,
    },
    SetSerial {
        disk: u32,
        offset: u64,
        serial: u32,
    },
    ToLogical {
        disk: u32,
        offset: u64,
    },
    ToPrimary {
        disk: u32,
        offset: u64,
    },
    WipePartition {
        disk: u32,
        offset: u64,
        method: WipeMethod,
    },
    WipeDisk {
        disk: u32,
        method: WipeMethod,
    },
    /// Switches between MBR and GPT, leaving every partition where it is.
    ConvertStyle {
        disk: u32,
        style: Style,
    },
    /// Turns a dynamic disk whose volumes are all simple into a basic disk with one partition per volume.
    ToBasic {
        disk: u32,
    },
    RepairGpt {
        disk: u32,
    },
    /// Moves the partition at `offset` to `new_offset`, gives it `new_size`, or both.
    Resize {
        disk: u32,
        offset: u64,
        new_offset: u64,
        new_size: u64,
    },
    /// Shrinks the partition at `offset` to `size` and creates a new partition in the space that frees.
    Split {
        disk: u32,
        offset: u64,
        size: u64,
        format: Option<FormatSpec>,
        letter: Option<char>,
    },
    /// Copies the files of the partition at `other` into `folder` on the partition at `offset`, deletes `other`,
    /// and grows the partition at `offset` over the space.
    Merge {
        disk: u32,
        offset: u64,
        other: u64,
        folder: String,
    },
    /// Copies the partition at `from_offset` on `from_disk` into the free region `[offset, offset + size)` on `disk`,
    /// growing its file system when the copy is larger. A logical copy starts 1 MiB into the region, as with `Create`.
    /// Only the space the files use is copied, unless `every_sector` is set.
    Copy {
        from_disk: u32,
        from_offset: u64,
        disk: u32,
        offset: u64,
        size: u64,
        logical: bool,
        letter: Option<char>,
        every_sector: bool,
    },
    /// Replaces everything on `disk` with copies of the partitions of `from_disk`, at the same places and sizes, or,
    /// with `fit`, with the data partitions grown in proportion to fill `disk`.
    CopyDisk {
        from_disk: u32,
        disk: u32,
        fit: bool,
        every_sector: bool,
    },
    /// Replaces everything on `disk` with the partitions Windows needs to start, from `from_disk`, the disk it runs
    /// from, and makes `disk` start it. With `fit`, Windows' own partition grows to fill `disk`.
    MigrateOs {
        from_disk: u32,
        disk: u32,
        fit: bool,
    },
}

impl Operation {
    pub fn disk(&self) -> u32 {
        match *self {
            Self::Initialize { disk, .. }
            | Self::Create { disk, .. }
            | Self::Delete { disk, .. }
            | Self::DeleteAll { disk }
            | Self::Format { disk, .. }
            | Self::SetLabel { disk, .. }
            | Self::SetLetter { disk, .. }
            | Self::SetActive { disk, .. }
            | Self::SetHidden { disk, .. }
            | Self::SetMbrType { disk, .. }
            | Self::SetGptType { disk, .. }
            | Self::SetSerial { disk, .. }
            | Self::ToLogical { disk, .. }
            | Self::ToPrimary { disk, .. }
            | Self::WipePartition { disk, .. }
            | Self::WipeDisk { disk, .. }
            | Self::ConvertStyle { disk, .. }
            | Self::ToBasic { disk }
            | Self::RepairGpt { disk }
            | Self::Resize { disk, .. }
            | Self::Split { disk, .. }
            | Self::Merge { disk, .. }
            | Self::Copy { disk, .. }
            | Self::CopyDisk { disk, .. }
            | Self::MigrateOs { disk, .. } => disk,
        }
    }

    pub fn describe(&self) -> String {
        let at = |disk: &u32, offset: &u64| format!("the partition at {} on disk {disk}", human_size(*offset));
        match self {
            Self::Initialize { disk, style } => format!("Initialize disk {disk} as {style:?}"),
            Self::Create { disk, size, logical, format, .. } => format!(
                "Create a {} {} partition{} on disk {disk}",
                human_size(*size),
                if *logical { "logical" } else { "primary" },
                format.as_ref().map_or(String::new(), |f| format!(" formatted as {}", f.fs.name()))
            ),
            Self::Delete { disk, offset } => format!("Delete {}", at(disk, offset)),
            Self::DeleteAll { disk } => format!("Delete all partitions on disk {disk}"),
            Self::Format { disk, offset, spec } => format!("Format {} as {}", at(disk, offset), spec.fs.name()),
            Self::SetLabel { disk, offset, label } => format!("Label {} \"{label}\"", at(disk, offset)),
            Self::SetLetter { disk, offset, letter: Some(l) } => format!("Give {} the letter {l}:", at(disk, offset)),
            Self::SetLetter { disk, offset, letter: None } => format!("Remove the letter of {}", at(disk, offset)),
            Self::SetActive { disk, offset, active } => {
                format!("Mark {} as {}", at(disk, offset), if *active { "active" } else { "inactive" })
            }
            Self::SetHidden { disk, offset, hidden } => {
                format!("{} {}", if *hidden { "Hide" } else { "Unhide" }, at(disk, offset))
            }
            Self::SetMbrType { disk, offset, type_id } => {
                format!("Set the type of {} to 0x{type_id:02X}", at(disk, offset))
            }
            Self::SetGptType { disk, offset, type_guid } => {
                format!("Set the type of {} to {}", at(disk, offset), gpt_type_name(type_guid))
            }
            Self::SetSerial { disk, offset, serial } => {
                format!("Set the serial number of {} to {:04X}-{:04X}", at(disk, offset), serial >> 16, serial & 0xFFFF)
            }
            Self::ToLogical { disk, offset } => format!("Convert {} to logical", at(disk, offset)),
            Self::ToPrimary { disk, offset } => format!("Convert {} to primary", at(disk, offset)),
            Self::WipePartition { disk, offset, method } => format!("Wipe {} ({})", at(disk, offset), method.name()),
            Self::WipeDisk { disk, method } => format!("Wipe disk {disk} ({})", method.name()),
            Self::ConvertStyle { disk, style } => format!("Convert disk {disk} to {style:?}"),
            Self::ToBasic { disk } => format!("Convert disk {disk} to a basic disk"),
            Self::RepairGpt { disk } => format!("Repair the GPT of disk {disk}"),
            Self::Resize { disk, offset, new_offset, new_size } if new_offset == offset => {
                format!("Resize {} to {}", at(disk, offset), human_size(*new_size))
            }
            Self::Resize { disk, offset, new_offset, new_size } => format!(
                "Move {} {} by {}, with a size of {}",
                at(disk, offset),
                if new_offset > offset { "right" } else { "left" },
                human_size(new_offset.abs_diff(*offset)),
                human_size(*new_size)
            ),
            Self::Split { disk, offset, size, .. } => format!(
                "Split {}, keeping {} in it and making a new partition from the rest",
                at(disk, offset),
                human_size(*size)
            ),
            Self::Merge { disk, offset, other, folder } => format!(
                "Merge the partition at {} into {}, as the folder \"{folder}\"",
                human_size(*other),
                at(disk, offset)
            ),
            Self::Copy { from_disk, from_offset, disk, size, .. } => {
                format!("Copy {} to disk {disk}, in {} of free space", at(from_disk, from_offset), human_size(*size))
            }
            Self::CopyDisk { from_disk, disk, fit, .. } => format!(
                "Copy disk {from_disk} onto disk {disk}, replacing everything on it{}",
                if *fit { ", with its partitions grown to fill it" } else { "" }
            ),
            Self::MigrateOs { from_disk, disk, fit } => format!(
                "Migrate Windows from disk {from_disk} to disk {disk}, replacing everything on it{}",
                if *fit { ", with Windows' partition grown to fill it" } else { "" }
            ),
        }
    }
}
