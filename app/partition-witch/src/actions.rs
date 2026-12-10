use eframe::egui::{self, Ui};
use pw_core::MIB;
use pw_layout::{PartitionEntry, Style, Table, types::is_hidden};
use pw_ops::{Operation, WipeMethod, is_protected};
use pw_win::{Disk, Partition};

use crate::{
    app::{Action, Selection},
    dialogs::{Dialog, neighbours},
};

const PENDING: &str = "Apply or discard the pending changes first.";
const PROTECTED: &str = "Windows runs or starts from this partition, so it cannot be changed while Windows is running.";

pub struct Item {
    label: &'static str,
    action: Option<Action>,
    hint: &'static str,
}

fn item(label: &'static str, action: Action) -> Item {
    Item { label, action: Some(action), hint: "" }
}

fn when(enabled: bool, hint: &'static str, label: &'static str, action: Action) -> Item {
    Item { label, action: enabled.then_some(action), hint }
}

/// What can be done to the selection. `letters` are the drive letters still free; `pending` is whether changes are
/// queued, in which case the tools that read the disks are unavailable because the disks do not match the view yet.
pub fn items(disks: &[Disk], selection: Selection, letters: &[char], pending: bool) -> Vec<Item> {
    match selection {
        Selection::None => Vec::new(),
        Selection::Disk(d) => disk_items(d, disks, pending),
        Selection::Free(d, offset, size) => {
            let disk = &disks[d];
            let ready = matches!(disk.table, Ok(Table::Mbr(_) | Table::Gpt(_)));
            vec![when(
                ready,
                "Initialize the disk first.",
                "Create partition…",
                Action::Open(Dialog::create(disk, offset, size, letters)),
            )]
        }
        Selection::Partition(d, i) => partition_items(d, i, disks, letters, pending),
    }
}

fn disk_items(d: usize, disks: &[Disk], pending: bool) -> Vec<Item> {
    let disk = &disks[d];
    let index = disk.info.index;
    let mut items = Vec::new();
    if let Ok(Table::Uninitialized) = disk.table {
        for (label, style) in [("Initialize as MBR", Style::Mbr), ("Initialize as GPT", Style::Gpt)] {
            items.push(item(label, Action::Queue(Operation::Initialize { disk: index, style })));
        }
    }
    let protected = disk.partitions.iter().any(|p| is_protected(disk, p));
    let hint = "Windows runs from this disk.";
    match &disk.table {
        // Converting to basic stays hidden until it is tested on a disk Windows itself made dynamic.
        _ if disk.dynamic.is_some() => {}
        Ok(Table::Mbr(_)) => {
            let op = Operation::ConvertStyle { disk: index, style: Style::Gpt };
            items.push(when(!protected, hint, "Convert to GPT", Action::Queue(op)));
        }
        Ok(Table::Gpt(gpt)) => {
            let op = Operation::ConvertStyle { disk: index, style: Style::Mbr };
            items.push(when(!protected, hint, "Convert to MBR", Action::Queue(op)));
            if !gpt.primary_ok || !gpt.backup_ok {
                items.push(item("Repair GPT", Action::Queue(Operation::RepairGpt { disk: index })));
            }
        }
        _ => {}
    }
    items.push(when(
        !protected && !disk.partitions.is_empty(),
        if protected { hint } else { "The disk has no partitions to copy." },
        "Copy disk…",
        Action::Open(Dialog::copy_disk(disks, disk)),
    ));
    if disk.has_system() {
        items.push(item("Migrate Windows to another disk…", Action::Open(Dialog::migrate(disks, disk))));
    }
    items.push(when(
        !protected && !disk.partitions.is_empty(),
        hint,
        "Delete all partitions",
        Action::Queue(Operation::DeleteAll { disk: index }),
    ));
    items.push(when(
        !protected,
        hint,
        "Wipe disk…",
        Action::Open(Dialog::Wipe { disk: index, offset: None, method: WipeMethod::Zeros }),
    ));
    items.push(when(!pending, PENDING, "Surface test…", Action::Surface(d, None)));
    items.push(item("Health (SMART)…", Action::Health(d)));
    items
}

fn partition_items(d: usize, i: usize, disks: &[Disk], letters: &[char], pending: bool) -> Vec<Item> {
    let disk = &disks[d];
    let p = &disk.partitions[i];
    let (index, offset) = (disk.info.index, p.offset);
    let free = !is_protected(disk, p);
    let fs = p.fs.as_ref().ok();
    let letter = p.volume.as_ref().and_then(|v| v.letter()).and_then(|l| l.chars().next());
    let serial = fs.and_then(|f| f.serial.clone()).unwrap_or_default();
    let change = |label, action| when(free, PROTECTED, label, action);

    let mut items = vec![
        change("Format…", Action::Open(Dialog::format(index, offset))),
        change("Delete", Action::Queue(Operation::Delete { disk: index, offset })),
        change("Move/resize…", Action::Open(Dialog::resize(disk, p))),
        when(
            free,
            "Windows runs or starts from this partition, so it cannot be copied while Windows is running.",
            "Copy…",
            Action::Open(Dialog::copy(disks, disk, p, letters)),
        ),
        change("Split…", Action::Open(Dialog::split(disk, p, letters))),
        when(
            free && !neighbours(disk, p).is_empty(),
            if free { "There is no partition next to this one to merge with." } else { PROTECTED },
            "Merge…",
            Action::Open(Dialog::merge(disk, p)),
        ),
        when(
            fs.is_some(),
            "The file system cannot be read.",
            "Change label…",
            Action::Open(Dialog::Label {
                disk: index,
                offset,
                label: fs.and_then(|f| f.label.clone()).unwrap_or_default(),
            }),
        ),
        change("Change drive letter…", Action::Open(Dialog::Letter { disk: index, offset, letter, current: letter })),
        change("Change serial number…", Action::Open(Dialog::Serial { disk: index, offset, text: serial })),
    ];
    if offset % MIB != 0 {
        items.push(match aligned(disk, p) {
            Some(op) => change("Align to 1 MB", Action::Queue(op)),
            None => Item {
                label: "Align to 1 MB",
                action: None,
                hint: "There is no free space next to the partition to move it onto a 1 MB boundary.",
            },
        });
    }
    match &p.entry {
        PartitionEntry::Mbr(m) => {
            let hidden = is_hidden(m.type_id);
            items.extend([
                change(
                    if hidden { "Unhide" } else { "Hide" },
                    Action::Queue(Operation::SetHidden { disk: index, offset, hidden: !hidden }),
                ),
                change(
                    "Change type ID…",
                    Action::Open(Dialog::MbrType { disk: index, offset, text: format!("{:02X}", m.type_id) }),
                ),
            ]);
            if m.is_logical() {
                items.push(change("Convert to primary", Action::Queue(Operation::ToPrimary { disk: index, offset })));
            } else {
                items.push(change(
                    if m.bootable { "Mark as inactive" } else { "Mark as active" },
                    Action::Queue(Operation::SetActive { disk: index, offset, active: !m.bootable }),
                ));
                items.push(change("Convert to logical", Action::Queue(Operation::ToLogical { disk: index, offset })));
            }
        }
        PartitionEntry::Gpt(g) => {
            let hidden = g.attributes & (1 << 62) != 0;
            items.extend([
                change(
                    if hidden { "Unhide" } else { "Hide" },
                    Action::Queue(Operation::SetHidden { disk: index, offset, hidden: !hidden }),
                ),
                change(
                    "Change type GUID…",
                    Action::Open(Dialog::GptType { disk: index, offset, text: g.type_guid.to_string().to_uppercase() }),
                ),
            ]);
        }
    }
    items.push(change(
        "Wipe partition…",
        Action::Open(Dialog::Wipe { disk: index, offset: Some(offset), method: WipeMethod::Zeros }),
    ));

    let mounted = p.volume.as_ref().is_some_and(|v| !v.guid_path.is_empty());
    let tool = |label, action| {
        if pending {
            when(false, PENDING, label, action)
        } else {
            when(mounted, "Windows has not mounted this partition.", label, action)
        }
    };
    items.extend([
        tool("Check file system…", Action::Check(d, i)),
        tool("Explore…", Action::Explore(d, i)),
        tool("Space analyzer…", Action::Analyze(d, i)),
        when(!pending, PENDING, "Surface test…", Action::Surface(d, Some(i))),
    ]);
    items
}

/// Moves the partition to the nearest 1 MB boundary it has free space for, the next one first.
fn aligned(disk: &Disk, p: &Partition) -> Option<Operation> {
    let ss = disk.info.sector_size as u64;
    let (start, end) = disk.table.as_ref().ok()?.room(p.offset / ss, disk.geometry()).ok()?;
    [p.offset.next_multiple_of(MIB), p.offset / MIB * MIB]
        .into_iter()
        .find(|&o| o >= start * ss && o + p.size <= end * ss)
        .map(|new_offset| Operation::Resize { disk: disk.info.index, offset: p.offset, new_offset, new_size: p.size })
}

/// The items as a wrapped row of buttons.
pub fn buttons(ui: &mut Ui, items: Vec<Item>) -> Option<Action> {
    let mut chosen = None;
    ui.horizontal_wrapped(|ui| {
        for Item { label, action, hint } in items {
            let response = ui.add_enabled(action.is_some(), egui::Button::new(label)).on_disabled_hover_text(hint);
            if response.clicked() {
                chosen = action;
            }
        }
    });
    chosen
}

/// The items as the entries of an open context menu.
pub fn menu(ui: &mut Ui, items: Vec<Item>) -> Option<Action> {
    let mut chosen = None;
    for Item { label, action, hint } in items {
        let response = ui.add_enabled(action.is_some(), egui::Button::new(label)).on_disabled_hover_text(hint);
        if response.clicked() {
            chosen = action;
            ui.close();
        }
    }
    chosen
}
