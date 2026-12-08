use eframe::egui::{self, ProgressBar, RichText, Ui};
use pw_core::{MIB, human_size};
use pw_layout::{
    PartitionEntry, Table,
    types::{gpt_attribute_names, is_hidden},
};
use pw_win::{Disk, Partition};

use crate::{
    app::Selection,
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

pub fn show(ui: &mut Ui, disks: &[Disk], selection: Selection) {
    match selection {
        Selection::None => {
            ui.weak("Select a disk or partition to see its properties. Right-click one for what you can do with it.");
        }
        Selection::Disk(d) => disk(ui, &disks[d]),
        Selection::Partition(d, p) => partition(ui, &disks[d].partitions[p]),
        Selection::Free(d, offset, size) => {
            ui.heading("Unallocated space");
            ui.label(format!("Disk {}", disks[d].info.index));
            rows(ui, "free", &[("Starts at", bytes(offset)), ("Size", bytes(size))]);
        }
    }
}

fn disk(ui: &mut Ui, disk: &Disk) {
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
    if let Ok(Table::Mbr(_) | Table::Gpt(_)) = disk.table {
        r.push(("Disk type", if disk.dynamic.is_some() { "Dynamic" } else { "Basic" }.into()));
    }
    match &disk.dynamic {
        Some(Ok(d)) => {
            for (v, (fs, _)) in d.ldm.volumes.iter().zip(&d.contents) {
                let size: u64 = v.extents.iter().map(|e| e.1).sum::<u64>() * info.sector_size as u64;
                let fs = fs.as_ref().map_or("Unreadable", |f| f.kind.name());
                r.push((&v.name, format!("{} volume, {} on this disk, {fs}", v.kind.name(), human_size(size))));
            }
        }
        Some(Err(e)) => r.push(("Dynamic disk error", e.clone())),
        None => {}
    }
    rows(ui, "disk", &r);
}

fn alignment(offset: u64) -> String {
    if offset.is_multiple_of(MIB) {
        "Aligned to 1 MiB".into()
    } else if offset.is_multiple_of(4096) {
        "Aligned to 4 KiB".into()
    } else {
        "Not aligned: slower on drives with 4 KiB physical sectors".into()
    }
}

fn partition(ui: &mut Ui, p: &Partition) {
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
    r.push(("Alignment", alignment(p.offset)));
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
}
