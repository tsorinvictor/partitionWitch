use eframe::egui::{self, ProgressBar, RichText, Ui};
use pw_core::human_size;
use pw_layout::{
    Table,
    types::{gpt_attribute_names, is_hidden},
};
use pw_win::{Disk, Partition, PartitionEntry};

use crate::{
    app::{Action, Selection},
    disk_map::{fs_name, partition_name, used_fraction},
};

fn rows(ui: &mut Ui, id: &str, rows: &[(&str, String)]) {
    egui::Grid::new(id).num_columns(2).spacing([12.0, 4.0]).striped(true).show(ui, |ui| {
        for (key, value) in rows {
            ui.label(RichText::new(*key).weak());
            ui.label(value);
            ui.end_row();
        }
    });
}

fn yes_no(v: bool) -> String {
    if v { "Yes" } else { "No" }.into()
}

fn bytes(n: u64) -> String {
    format!("{} ({n} bytes)", human_size(n))
}

pub fn show(ui: &mut Ui, disks: &[Disk], selection: Selection) -> Option<Action> {
    match selection {
        Selection::None => {
            ui.weak("Select a disk or partition to see its properties.");
            None
        }
        Selection::Disk(d) => disk(ui, d, &disks[d]),
        Selection::Partition(d, p) => partition(ui, d, p, &disks[d].partitions[p]),
        Selection::Free(d, offset, size) => {
            ui.heading("Unallocated space");
            ui.label(format!("Disk {}", disks[d].info.index));
            rows(ui, "free", &[("Starts at", bytes(offset)), ("Size", bytes(size))]);
            None
        }
    }
}

fn disk(ui: &mut Ui, d: usize, disk: &Disk) -> Option<Action> {
    let info = &disk.info;
    ui.heading(format!("Disk {}", info.index));
    let mut r = vec![
        ("Model", info.model.clone()),
        ("Vendor", info.vendor.clone()),
        ("Serial number", info.serial.clone()),
        ("Firmware", info.firmware.clone()),
        ("Bus", info.bus.into()),
        (
            "Media",
            match info.ssd {
                Some(true) => "SSD".into(),
                Some(false) => "HDD".into(),
                None => "Unknown".into(),
            },
        ),
        ("Removable", yes_no(info.removable)),
        ("Capacity", bytes(info.size)),
        ("Logical sector", format!("{} bytes", info.sector_size)),
        ("Physical sector", info.physical_sector_size.map_or("Unknown".into(), |s| format!("{s} bytes"))),
        ("Partition style", disk.style().into()),
    ];
    match &disk.table {
        Ok(Table::Mbr(mbr)) => r.push(("Disk signature", format!("{:08X}", mbr.disk_signature))),
        Ok(Table::Gpt(gpt)) => {
            r.push(("Disk GUID", gpt.disk_guid.to_string().to_uppercase()));
            r.push(("Primary GPT", if gpt.primary_ok { "OK" } else { "Damaged" }.into()));
            r.push(("Backup GPT", if gpt.backup_ok { "OK" } else { "Damaged" }.into()));
        }
        Ok(Table::Uninitialized) => {}
        Err(e) => r.push(("Error", e.clone())),
    }
    rows(ui, "disk", &r);
    ui.add_space(8.0);
    ui.button("Health (SMART)…").clicked().then_some(Action::Health(d))
}

fn partition(ui: &mut Ui, d: usize, i: usize, p: &Partition) -> Option<Action> {
    ui.heading(partition_name(p));
    let mut r = vec![("Type", p.type_name().to_string())];
    match &p.entry {
        PartitionEntry::Mbr(m) => {
            r.push(("Type ID", format!("0x{:02X}", m.type_id)));
            r.push(("Kind", if m.is_logical() { "Logical" } else { "Primary" }.into()));
            r.push(("Active", yes_no(m.bootable)));
            r.push(("Hidden", yes_no(is_hidden(m.type_id))));
        }
        PartitionEntry::Gpt(g) => {
            r.push(("Type GUID", g.type_guid.to_string().to_uppercase()));
            r.push(("Partition GUID", g.unique_guid.to_string().to_uppercase()));
            r.push(("Name", g.name.clone()));
            let attrs = gpt_attribute_names(g.attributes);
            r.push(("Attributes", if attrs.is_empty() { "None".into() } else { attrs.join(", ") }));
        }
    }
    r.push(("Starts at", bytes(p.offset)));
    r.push(("Size", bytes(p.size)));
    r.push(("File system", fs_name(p).into()));
    match &p.fs {
        Ok(fs) => {
            r.push(("Label", fs.label.clone().unwrap_or_default()));
            r.push(("Serial number", fs.serial.clone().unwrap_or_default()));
            r.push(("Cluster size", fs.cluster_size.map_or(String::new(), |c| format!("{c} bytes"))));
            if let Some(total) = fs.total_bytes {
                r.push(("Capacity", bytes(total)));
            }
            if let (Some(used), Some(total)) = (fs.used_bytes, fs.total_bytes) {
                r.push(("Used", bytes(used)));
                r.push(("Free", bytes(total.saturating_sub(used))));
            }
        }
        Err(e) => r.push(("Error", e.clone())),
    }
    if let Some(v) = &p.volume {
        r.push((
            "Mounted at",
            if v.mount_points.is_empty() { "No drive letter".into() } else { v.mount_points.join(", ") },
        ));
        r.push(("Volume path", v.guid_path.clone()));
    }
    rows(ui, "partition", &r);

    if let Some(f) = used_fraction(p) {
        ui.add_space(6.0);
        ui.add(ProgressBar::new(f).text(format!("{:.1}% used", f * 100.0)));
    }
    ui.add_space(8.0);
    let mounted = p.volume.is_some();
    let mut action = None;
    ui.horizontal(|ui| {
        if ui.add_enabled(mounted, egui::Button::new("Explore…")).clicked() {
            action = Some(Action::Explore(d, i));
        }
        if ui.add_enabled(mounted, egui::Button::new("Space analyzer…")).clicked() {
            action = Some(Action::Analyze(d, i));
        }
    });
    if !mounted {
        ui.weak("Windows has not mounted this partition, so it cannot be browsed yet.");
    }
    action
}
