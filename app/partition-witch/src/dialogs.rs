use eframe::egui::{self, ComboBox, Context, DragValue, Id, Modal, RichText, Ui};
use pw_core::{MIB, human_size};
use pw_fs::FsKind;
use pw_layout::{
    Table,
    types::{GPT_TYPES, gpt_type_name, mbr_type_name},
};
use pw_ops::{FormatSpec, FsChoice, Operation, WipeMethod, is_protected};
use pw_win::{Disk, Partition};
use uuid::Uuid;

use crate::disk_map::free_regions;

const EVERY_SECTOR: &str = "Copy every sector, not just the space the files use (slower)";
const CLUSTER_SIZES: [u32; 10] = [512, 1024, 2048, 4096, 8192, 16384, 32768, 65536, 131072, 262144];

#[derive(Clone)]
pub struct CreateForm {
    disk: u32,
    start: u64,
    free_mib: u64,
    mbr: bool,
    before_mib: u64,
    size_mib: u64,
    logical: bool,
    format: bool,
    spec: FormatSpec,
    letter: Option<char>,
}

#[derive(Clone)]
pub struct ResizeForm {
    disk: u32,
    offset: u64,
    size: u64,
    /// The bytes the partition may occupy, as `[start, end)`.
    room: (u64, u64),
    new_offset: u64,
    new_size: u64,
}

#[derive(Clone)]
pub struct SplitForm {
    disk: u32,
    offset: u64,
    size: u64,
    first_mib: u64,
    format: bool,
    spec: FormatSpec,
    letter: Option<char>,
}

#[derive(Clone)]
pub struct MergeForm {
    disk: u32,
    offset: u64,
    /// The neighbours that can be merged in, by offset, with a name to show.
    choices: Vec<(u64, String)>,
    other: u64,
    folder: String,
}

/// A free region a copy can go to, trimmed to whole MiB.
#[derive(Clone)]
struct Place {
    disk: u32,
    start: u64,
    free_mib: u64,
    logical: bool,
    name: String,
}

#[derive(Clone)]
pub struct CopyForm {
    from_disk: u32,
    from_offset: u64,
    /// The size of the partition, rounded up to whole MiB.
    min_mib: u64,
    places: Vec<Place>,
    place: usize,
    size_mib: u64,
    letter: Option<char>,
    every_sector: bool,
}

#[derive(Clone)]
pub struct CopyDiskForm {
    from_disk: u32,
    /// The disks it can be copied onto, by number, with a name to show.
    choices: Vec<(u32, String)>,
    disk: u32,
    fit: bool,
    every_sector: bool,
}

#[derive(Clone)]
pub struct MigrateForm {
    from_disk: u32,
    /// The disks Windows can move to, by number, with a name to show.
    choices: Vec<(u32, String)>,
    disk: u32,
    fit: bool,
}

#[derive(Clone)]
pub enum Dialog {
    Create(CreateForm),
    Migrate(MigrateForm),
    Copy(CopyForm),
    CopyDisk(CopyDiskForm),
    Resize(ResizeForm),
    Split(SplitForm),
    Merge(MergeForm),
    Format { disk: u32, offset: u64, spec: FormatSpec },
    Label { disk: u32, offset: u64, label: String },
    Letter { disk: u32, offset: u64, letter: Option<char>, current: Option<char> },
    MbrType { disk: u32, offset: u64, text: String },
    GptType { disk: u32, offset: u64, text: String },
    Serial { disk: u32, offset: u64, text: String },
    Wipe { disk: u32, offset: Option<u64>, method: WipeMethod },
}

pub enum Outcome {
    Open,
    Cancel,
    Queue(Operation),
}

fn blank_spec() -> FormatSpec {
    FormatSpec { fs: FsChoice::Ntfs, label: String::new(), cluster_size: None }
}

/// Whether `[start, end)` lies inside the extended partition of an MBR disk, so a partition there is logical.
fn in_extended(disk: &Disk, start: u64, end: u64) -> bool {
    let ss = disk.info.sector_size as u64;
    match &disk.table {
        Ok(Table::Mbr(m)) => {
            m.extended().is_some_and(|e| start >= e.first_lba * ss && end <= (e.first_lba + e.sectors) * ss)
        }
        _ => false,
    }
}

impl Dialog {
    /// A form for the free region `[offset, offset + size)`, trimmed to whole MiB so partitions stay aligned.
    pub fn create(disk: &Disk, offset: u64, size: u64, letters: &[char]) -> Self {
        let start = offset.next_multiple_of(MIB);
        let end = (offset + size) / MIB * MIB;
        let free_mib = end.saturating_sub(start) / MIB;
        Self::Create(CreateForm {
            disk: disk.info.index,
            start,
            free_mib,
            mbr: matches!(disk.table, Ok(Table::Mbr(_))),
            before_mib: 0,
            size_mib: free_mib,
            logical: in_extended(disk, start, end),
            format: true,
            spec: blank_spec(),
            letter: letters.first().copied(),
        })
    }

    /// A form for copying `p` on `from` into free space large enough for it on any of `disks`.
    pub fn copy(disks: &[Disk], from: &Disk, p: &Partition, letters: &[char]) -> Self {
        let min_mib = p.size.div_ceil(MIB);
        let places: Vec<Place> = disks
            .iter()
            .filter(|d| {
                d.info.sector_size == from.info.sector_size && matches!(d.table, Ok(Table::Mbr(_) | Table::Gpt(_)))
            })
            .flat_map(|d| free_regions(d).into_iter().map(move |region| (d, region)))
            .filter_map(|(d, (offset, size))| {
                let start = offset.next_multiple_of(MIB);
                let end = (offset + size) / MIB * MIB;
                let free_mib = end.saturating_sub(start) / MIB;
                let logical = in_extended(d, start, end);
                (free_mib >= min_mib + logical as u64).then(|| Place {
                    disk: d.info.index,
                    start,
                    free_mib,
                    logical,
                    name: format!(
                        "Disk {}: {} free at {}",
                        d.info.index,
                        human_size(free_mib * MIB),
                        human_size(start)
                    ),
                })
            })
            .collect();
        let size_mib = min_mib + places.first().is_some_and(|p| p.logical) as u64;
        Self::Copy(CopyForm {
            from_disk: from.info.index,
            from_offset: p.offset,
            min_mib,
            places,
            place: 0,
            size_mib,
            letter: letters.first().copied(),
            every_sector: false,
        })
    }

    pub fn copy_disk(disks: &[Disk], from: &Disk) -> Self {
        let choices = other_disks(disks, from);
        let disk = choices.first().map_or(from.info.index, |c| c.0);
        Self::CopyDisk(CopyDiskForm { from_disk: from.info.index, choices, disk, fit: true, every_sector: false })
    }

    pub fn migrate(disks: &[Disk], from: &Disk) -> Self {
        let choices = other_disks(disks, from);
        let disk = choices.first().map_or(from.info.index, |c| c.0);
        Self::Migrate(MigrateForm { from_disk: from.info.index, choices, disk, fit: true })
    }

    pub fn resize(disk: &Disk, p: &Partition) -> Self {
        let ss = disk.info.sector_size as u64;
        let room = match &disk.table {
            Ok(t) => {
                t.room(p.offset / ss, disk.geometry()).map_or((p.offset, p.offset + p.size), |(s, e)| (s * ss, e * ss))
            }
            Err(_) => (p.offset, p.offset + p.size),
        };
        Self::Resize(ResizeForm {
            disk: disk.info.index,
            offset: p.offset,
            size: p.size,
            room,
            new_offset: p.offset,
            new_size: p.size,
        })
    }

    pub fn split(disk: &Disk, p: &Partition, letters: &[char]) -> Self {
        let fs = match p.fs.as_ref().map(|f| f.kind) {
            Ok(FsKind::Fat12 | FsKind::Fat16) => FsChoice::Fat,
            Ok(FsKind::Fat32) => FsChoice::Fat32,
            Ok(FsKind::ExFat) => FsChoice::ExFat,
            _ => FsChoice::Ntfs,
        };
        Self::Split(SplitForm {
            disk: disk.info.index,
            offset: p.offset,
            size: p.size,
            first_mib: p.size / MIB / 2,
            format: true,
            spec: FormatSpec { fs, ..blank_spec() },
            letter: letters.first().copied(),
        })
    }

    pub fn merge(disk: &Disk, p: &Partition) -> Self {
        let choices: Vec<(u64, String)> = neighbours(disk, p)
            .into_iter()
            .map(|q| {
                let fs = q.fs.as_ref().ok();
                let label = fs.and_then(|f| f.label.clone()).unwrap_or_else(|| "No label".into());
                let kind = fs.map_or("unreadable", |f| f.kind.name());
                (q.offset, format!("{label} ({kind}, {}, at {})", human_size(q.size), human_size(q.offset)))
            })
            .collect();
        let other = choices.first().map_or(p.offset, |c| c.0);
        let folder = neighbours(disk, p)
            .first()
            .and_then(|q| q.fs.as_ref().ok()?.label.clone())
            .unwrap_or_else(|| "Merged partition".into());
        Self::Merge(MergeForm { disk: disk.info.index, offset: p.offset, choices, other, folder })
    }

    pub fn format(disk: u32, offset: u64) -> Self {
        Self::Format { disk, offset, spec: blank_spec() }
    }

    fn title(&self) -> &'static str {
        match self {
            Self::Create(_) => "Create partition",
            Self::Copy(_) => "Copy partition",
            Self::Migrate(_) => "Migrate Windows to another disk",
            Self::CopyDisk(_) => "Copy disk",
            Self::Resize(_) => "Move or resize partition",
            Self::Split(_) => "Split partition",
            Self::Merge(_) => "Merge partitions",
            Self::Format { .. } => "Format partition",
            Self::Label { .. } => "Change label",
            Self::Letter { .. } => "Change drive letter",
            Self::MbrType { .. } | Self::GptType { .. } => "Change partition type",
            Self::Serial { .. } => "Change serial number",
            Self::Wipe { offset: Some(_), .. } => "Wipe partition",
            Self::Wipe { offset: None, .. } => "Wipe disk",
        }
    }

    /// Shows the dialog. `letters` are the drive letters still free.
    pub fn show(&mut self, ctx: &Context, letters: &[char]) -> Outcome {
        let mut outcome = Outcome::Open;
        let response = Modal::new(Id::unique("dialog")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading(self.title());
            ui.add_space(6.0);
            let op = self.body(ui, letters);
            ui.add_space(6.0);
            if let Err(e) = &op {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.add_enabled(op.is_ok(), egui::Button::new("Add to pending changes")).clicked() {
                    outcome = Outcome::Queue(op.clone().unwrap());
                }
                if ui.button("Cancel").clicked() {
                    outcome = Outcome::Cancel;
                }
            });
        });
        if response.should_close() && matches!(outcome, Outcome::Open) {
            outcome = Outcome::Cancel;
        }
        outcome
    }

    fn body(&mut self, ui: &mut Ui, letters: &[char]) -> Result<Operation, String> {
        match self {
            Self::Create(f) => create_body(ui, f, letters),
            Self::Copy(f) => copy_body(ui, f, letters),
            Self::Migrate(f) => migrate_body(ui, f),
            Self::CopyDisk(f) => copy_disk_body(ui, f),
            Self::Resize(f) => resize_body(ui, f),
            Self::Split(f) => split_body(ui, f, letters),
            Self::Merge(f) => merge_body(ui, f),
            Self::Format { disk, offset, spec } => {
                ui.colored_label(ui.visuals().warn_fg_color, "Formatting erases everything on the partition.");
                spec_editor(ui, spec);
                Ok(Operation::Format { disk: *disk, offset: *offset, spec: spec.clone() })
            }
            Self::Label { disk, offset, label } => {
                ui.horizontal(|ui| {
                    ui.label("New label:");
                    ui.text_edit_singleline(label);
                });
                Ok(Operation::SetLabel { disk: *disk, offset: *offset, label: label.clone() })
            }
            Self::Letter { disk, offset, letter, current } => {
                let mut choices: Vec<char> = current.iter().chain(letters).copied().collect();
                choices.sort_unstable();
                letter_combo(ui, letter, &choices);
                Ok(Operation::SetLetter { disk: *disk, offset: *offset, letter: *letter })
            }
            Self::MbrType { disk, offset, text } => {
                ui.horizontal(|ui| {
                    ui.label("Type ID (hex):");
                    ui.text_edit_singleline(text);
                });
                let type_id = u8::from_str_radix(text.trim().trim_start_matches("0x"), 16)
                    .map_err(|_| "Enter a hexadecimal number from 01 to FF.".to_string())?;
                ui.weak(mbr_type_name(type_id));
                Ok(Operation::SetMbrType { disk: *disk, offset: *offset, type_id })
            }
            Self::GptType { disk, offset, text } => {
                ComboBox::from_id_salt("gpt-type").width(380.0).selected_text("Choose a known type").show_ui(
                    ui,
                    |ui| {
                        for (guid, name) in GPT_TYPES {
                            if ui.selectable_label(false, *name).clicked() {
                                *text = guid.to_string().to_uppercase();
                            }
                        }
                    },
                );
                ui.horizontal(|ui| {
                    ui.label("Type GUID:");
                    ui.add(egui::TextEdit::singleline(text).desired_width(300.0));
                });
                let type_guid = Uuid::parse_str(text.trim()).map_err(|_| "Enter a GUID.".to_string())?;
                ui.weak(gpt_type_name(&type_guid));
                Ok(Operation::SetGptType { disk: *disk, offset: *offset, type_guid })
            }
            Self::Serial { disk, offset, text } => {
                ui.horizontal(|ui| {
                    ui.label("Serial number (XXXX-XXXX):");
                    ui.text_edit_singleline(text);
                });
                let digits: String = text.chars().filter(|c| *c != '-').collect();
                let serial = u32::from_str_radix(digits.trim(), 16)
                    .map_err(|_| "Enter eight hexadecimal digits, such as 1A2B-3C4D.".to_string())?;
                Ok(Operation::SetSerial { disk: *disk, offset: *offset, serial })
            }
            Self::Wipe { disk, offset, method } => {
                let what = if offset.is_some() { "partition" } else { "disk, including its partition table" };
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!("Wiping overwrites the whole {what}. The data cannot be recovered afterwards."),
                );
                for m in WipeMethod::ALL {
                    ui.radio_value(method, m, m.name());
                }
                Ok(match offset {
                    Some(offset) => Operation::WipePartition { disk: *disk, offset: *offset, method: *method },
                    None => Operation::WipeDisk { disk: *disk, method: *method },
                })
            }
        }
    }
}

fn create_body(ui: &mut Ui, f: &mut CreateForm, letters: &[char]) -> Result<Operation, String> {
    if f.free_mib == 0 {
        return Err("This free space is smaller than 1 MB.".into());
    }
    ui.label(format!("Free space: {}", human_size(f.free_mib * MIB)));
    f.before_mib = f.before_mib.min(f.free_mib - 1);
    f.size_mib = f.size_mib.clamp(1, f.free_mib - f.before_mib);
    egui::Grid::new("create").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label("Size:");
        ui.add(DragValue::new(&mut f.size_mib).range(1..=f.free_mib - f.before_mib).suffix(" MB"));
        ui.end_row();
        ui.label("Space before:");
        ui.add(DragValue::new(&mut f.before_mib).range(0..=f.free_mib - 1).suffix(" MB"));
        ui.end_row();
        if f.mbr {
            ui.label("Create as:");
            ui.horizontal(|ui| {
                ui.radio_value(&mut f.logical, false, "Primary");
                ui.radio_value(&mut f.logical, true, "Logical");
            });
            ui.end_row();
        }
        ui.label("Drive letter:");
        letter_combo(ui, &mut f.letter, letters);
        ui.end_row();
    });
    if f.logical {
        ui.weak("The first 1 MB holds the logical partition's table entry.");
    }
    ui.checkbox(&mut f.format, "Format the new partition");
    ui.add_enabled_ui(f.format, |ui| spec_editor(ui, &mut f.spec));
    Ok(Operation::Create {
        disk: f.disk,
        offset: f.start + f.before_mib * MIB,
        size: f.size_mib * MIB,
        logical: f.logical,
        format: f.format.then(|| f.spec.clone()),
        letter: f.letter,
    })
}

fn copy_body(ui: &mut Ui, f: &mut CopyForm, letters: &[char]) -> Result<Operation, String> {
    if f.places.is_empty() {
        return Err(format!("No disk has {} of free space for the copy.", human_size(f.min_mib * MIB)));
    }
    egui::Grid::new("copy").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label("Copy to:");
        ComboBox::from_id_salt("copy-place").width(300.0).selected_text(f.places[f.place].name.as_str()).show_ui(
            ui,
            |ui| {
                for (i, place) in f.places.iter().enumerate() {
                    ui.selectable_value(&mut f.place, i, place.name.as_str());
                }
            },
        );
        ui.end_row();
        let place = &f.places[f.place];
        let min = f.min_mib + place.logical as u64;
        f.size_mib = f.size_mib.clamp(min, place.free_mib);
        ui.label("Size:");
        ui.add(DragValue::new(&mut f.size_mib).range(min..=place.free_mib).suffix(" MB"));
        ui.end_row();
        ui.label("Drive letter:");
        letter_combo(ui, &mut f.letter, letters);
        ui.end_row();
    });
    let place = &f.places[f.place];
    if place.logical {
        ui.weak("The copy is a logical partition; the first 1 MB holds its table entry.");
    }
    ui.weak(
        "The copy keeps the partition's type, label and serial number. FAT, exFAT and NTFS copies grow to fill a \
         larger size.",
    );
    ui.checkbox(&mut f.every_sector, EVERY_SECTOR);
    Ok(Operation::Copy {
        from_disk: f.from_disk,
        from_offset: f.from_offset,
        disk: place.disk,
        offset: place.start,
        size: f.size_mib * MIB,
        logical: place.logical,
        letter: f.letter,
        every_sector: f.every_sector,
    })
}

/// The disks other than `from` that file systems can be copied onto from it, with a name to show.
fn other_disks(disks: &[Disk], from: &Disk) -> Vec<(u32, String)> {
    disks
        .iter()
        .filter(|d| d.info.index != from.info.index && d.info.sector_size == from.info.sector_size)
        .map(|d| (d.info.index, format!("Disk {}: {} ({})", d.info.index, d.info.model, human_size(d.info.size))))
        .collect()
}

fn disk_combo(ui: &mut Ui, label: &str, disk: &mut u32, choices: &[(u32, String)]) {
    egui::Grid::new("disk-choice").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label(label);
        let current = choices.iter().find(|c| c.0 == *disk).map_or("", |c| c.1.as_str()).to_string();
        ComboBox::from_id_salt("disk-choice").width(300.0).selected_text(current).show_ui(ui, |ui| {
            for (index, name) in choices {
                ui.selectable_value(disk, *index, name);
            }
        });
        ui.end_row();
    });
}

fn migrate_body(ui: &mut Ui, f: &mut MigrateForm) -> Result<Operation, String> {
    if f.choices.is_empty() {
        return Err("There is no other disk to migrate Windows to.".into());
    }
    disk_combo(ui, "Migrate to:", &mut f.disk, &f.choices);
    ui.checkbox(&mut f.fit, "Grow the Windows partition to fill the disk");
    ui.weak(
        "The EFI system, Microsoft Reserved, Windows and recovery partitions are copied; other partitions stay \
         behind. The Windows partition is copied from a Volume Shadow Copy snapshot, which keeps temporary data on \
         it until the copy is done.",
    );
    ui.weak(
        "Afterwards, choose the new disk in your PC's boot menu, or make it the first boot disk in the firmware \
         settings. Partition Witch does not change the boot order.",
    );
    ui.colored_label(
        ui.visuals().warn_fg_color,
        format!("Everything on disk {} is erased and replaced by the copy of Windows.", f.disk),
    );
    Ok(Operation::MigrateOs { from_disk: f.from_disk, disk: f.disk, fit: f.fit })
}

fn copy_disk_body(ui: &mut Ui, f: &mut CopyDiskForm) -> Result<Operation, String> {
    if f.choices.is_empty() {
        return Err("There is no other disk to copy onto.".into());
    }
    disk_combo(ui, "Copy onto:", &mut f.disk, &f.choices);
    ui.checkbox(&mut f.fit, "Grow the data partitions to fill the disk");
    ui.checkbox(&mut f.every_sector, EVERY_SECTOR);
    ui.colored_label(
        ui.visuals().warn_fg_color,
        format!("Everything on disk {} is erased and replaced by the copy.", f.disk),
    );
    Ok(Operation::CopyDisk { from_disk: f.from_disk, disk: f.disk, fit: f.fit, every_sector: f.every_sector })
}

/// Sizes are edited in whole MB from the first 1 MB boundary of the room; untouched values keep their exact bytes.
fn resize_body(ui: &mut Ui, f: &mut ResizeForm) -> Result<Operation, String> {
    let (start, end) = f.room;
    let base = start.next_multiple_of(MIB);
    let span = end.saturating_sub(base) / MIB;
    let mut before = f.new_offset.saturating_sub(base) / MIB;
    let mut size = f.new_size / MIB;
    egui::Grid::new("resize").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label("Space before:");
        if ui.add(DragValue::new(&mut before).range(0..=span.saturating_sub(1)).suffix(" MB")).changed() {
            f.new_offset = base + before * MIB;
        }
        ui.end_row();
        ui.label("Size:");
        if ui.add(DragValue::new(&mut size).range(1..=span.saturating_sub(before).max(1)).suffix(" MB")).changed() {
            f.new_size = size * MIB;
        }
        ui.end_row();
        ui.label("Space after:");
        ui.label(human_size(end.saturating_sub(f.new_offset + f.new_size)));
        ui.end_row();
    });
    ui.add_space(4.0);
    ui.weak(
        "NTFS, FAT and exFAT partitions can grow and shrink; shrinking moves files out of the way. Other file systems \
         can be moved, but keep their size.",
    );
    if f.new_offset != f.offset {
        ui.colored_label(
            ui.visuals().warn_fg_color,
            "Moving rewrites all of the partition's data, which can take a long time. If it is interrupted, \
             Partition Witch offers to finish the move the next time it starts.",
        );
    }
    if (f.new_offset, f.new_size) == (f.offset, f.size) {
        return Err("Change the space before or the size.".into());
    }
    Ok(Operation::Resize { disk: f.disk, offset: f.offset, new_offset: f.new_offset, new_size: f.new_size })
}

fn split_body(ui: &mut Ui, f: &mut SplitForm, letters: &[char]) -> Result<Operation, String> {
    let total = f.size / MIB;
    if total < 2 {
        return Err("The partition is too small to split.".into());
    }
    f.first_mib = f.first_mib.clamp(1, total - 1);
    egui::Grid::new("split").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label("This partition keeps:");
        ui.add(DragValue::new(&mut f.first_mib).range(1..=total - 1).suffix(" MB"));
        ui.end_row();
        ui.label("New partition:");
        ui.label(human_size(f.size - f.first_mib * MIB));
        ui.end_row();
        ui.label("Drive letter:");
        letter_combo(ui, &mut f.letter, letters);
        ui.end_row();
    });
    ui.weak("The files stay in this partition, which shrinks; files in the way are moved first.");
    ui.checkbox(&mut f.format, "Format the new partition");
    ui.add_enabled_ui(f.format, |ui| spec_editor(ui, &mut f.spec));
    Ok(Operation::Split {
        disk: f.disk,
        offset: f.offset,
        size: f.first_mib * MIB,
        format: f.format.then(|| f.spec.clone()),
        letter: f.letter,
    })
}

fn merge_body(ui: &mut Ui, f: &mut MergeForm) -> Result<Operation, String> {
    if f.choices.is_empty() {
        return Err("There is no partition next to this one to merge with.".into());
    }
    egui::Grid::new("merge").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label("Merge in:");
        let current = f.choices.iter().find(|c| c.0 == f.other).map_or("", |c| c.1.as_str()).to_string();
        ComboBox::from_id_salt("merge-other").width(300.0).selected_text(current).show_ui(ui, |ui| {
            for (offset, name) in &f.choices {
                ui.selectable_value(&mut f.other, *offset, name);
            }
        });
        ui.end_row();
        ui.label("Into the folder:");
        ui.text_edit_singleline(&mut f.folder);
        ui.end_row();
    });
    ui.weak(
        "Its files are copied into this folder, then it is deleted and this partition grows over its space. This \
         partition needs enough free space for the files.",
    );
    Ok(Operation::Merge { disk: f.disk, offset: f.offset, other: f.other, folder: f.folder.clone() })
}

/// The partitions just before and after `p`, with no other partition between, that can be changed.
pub fn neighbours<'a>(disk: &'a Disk, p: &Partition) -> Vec<&'a Partition> {
    let mut sorted: Vec<&Partition> = disk.partitions.iter().collect();
    sorted.sort_by_key(|q| q.offset);
    let Some(i) = sorted.iter().position(|q| q.offset == p.offset) else { return Vec::new() };
    [i.checked_sub(1), Some(i + 1)]
        .into_iter()
        .flatten()
        .filter_map(|j| sorted.get(j).copied())
        .filter(|q| !is_protected(disk, q))
        .collect()
}

fn spec_editor(ui: &mut Ui, spec: &mut FormatSpec) {
    egui::Grid::new("format").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label("File system:");
        ComboBox::from_id_salt("fs").selected_text(spec.fs.name()).show_ui(ui, |ui| {
            for fs in FsChoice::ALL {
                ui.selectable_value(&mut spec.fs, fs, fs.name());
            }
        });
        ui.end_row();
        ui.label("Label:");
        ui.text_edit_singleline(&mut spec.label);
        ui.end_row();
        ui.label("Cluster size:");
        let current = spec.cluster_size.map_or("Default".to_string(), |c| human_size(c as u64));
        ComboBox::from_id_salt("cluster").selected_text(current).show_ui(ui, |ui| {
            ui.selectable_value(&mut spec.cluster_size, None, "Default");
            for c in CLUSTER_SIZES {
                ui.selectable_value(&mut spec.cluster_size, Some(c), human_size(c as u64));
            }
        });
        ui.end_row();
    });
}

fn letter_combo(ui: &mut Ui, letter: &mut Option<char>, choices: &[char]) {
    let text = letter.map_or("None".to_string(), |l| format!("{l}:"));
    ComboBox::from_id_salt("letter").selected_text(text).show_ui(ui, |ui| {
        ui.selectable_value(letter, None, "None");
        for &c in choices {
            ui.selectable_value(letter, Some(c), RichText::new(format!("{c}:")));
        }
    });
}
