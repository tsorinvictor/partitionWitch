use eframe::egui::{Align2, Color32, FontId, Rect, Sense, Stroke, StrokeKind, Ui, pos2, vec2};
use pw_core::{MIB, free_gaps, human_size};
use pw_fs::FsKind;
use pw_layout::Table;
use pw_win::{Disk, Partition};

use crate::app::{Action, Selection};

const HEIGHT: f32 = 64.0;
const MIN_SEGMENT: f32 = 64.0;

enum Segment {
    Partition(usize),
    Free { offset: u64, size: u64 },
}

/// The unallocated `(offset, size)` regions of at least 1 MiB on `disk`.
pub fn free_regions(disk: &Disk) -> Vec<(u64, u64)> {
    let ss = disk.info.sector_size as u64;
    let (start, end) = match &disk.table {
        Ok(Table::Gpt(g)) => (g.first_usable * ss, (g.last_usable + 1) * ss),
        Ok(Table::Mbr(_)) => (ss, disk.info.size),
        Ok(Table::Uninitialized) => (0, disk.info.size),
        Err(_) => return Vec::new(),
    };
    let used: Vec<_> = disk.partitions.iter().map(|p| (p.offset, p.size)).collect();
    free_gaps(&used, start, end, MIB)
}

fn segments(disk: &Disk) -> Vec<(u64, u64, Segment)> {
    if disk.table.is_err() {
        return Vec::new();
    }
    let mut segs: Vec<_> = disk
        .partitions
        .iter()
        .enumerate()
        .map(|(i, p)| (p.offset, p.size, Segment::Partition(i)))
        .chain(free_regions(disk).into_iter().map(|(offset, size)| (offset, size, Segment::Free { offset, size })))
        .collect();
    segs.sort_by_key(|s| s.0);
    segs
}

/// Every segment gets a readable minimum width; the rest is shared in proportion to size.
fn widths(sizes: &[u64], total: f32) -> Vec<f32> {
    let n = sizes.len() as f32;
    let min = (total / n).min(MIN_SEGMENT);
    let spare = total - min * n;
    let sum = sizes.iter().sum::<u64>().max(1) as f32;
    sizes.iter().map(|&s| min + spare * s as f32 / sum).collect()
}

pub fn fs_color(kind: Option<FsKind>) -> Color32 {
    match kind {
        Some(FsKind::Ntfs) => Color32::from_rgb(59, 130, 246),
        Some(FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32) => Color32::from_rgb(34, 197, 94),
        Some(FsKind::ExFat) => Color32::from_rgb(20, 184, 166),
        Some(FsKind::ReFs) => Color32::from_rgb(99, 102, 241),
        Some(FsKind::Ext2 | FsKind::Ext3 | FsKind::Ext4) => Color32::from_rgb(249, 115, 22),
        Some(FsKind::LinuxSwap) => Color32::from_rgb(180, 83, 9),
        Some(FsKind::BitLocker) => Color32::from_rgb(168, 85, 247),
        Some(FsKind::Unknown) | None => Color32::from_rgb(148, 163, 184),
    }
}

pub fn fs_kind(p: &Partition) -> Option<FsKind> {
    p.fs.as_ref().ok().map(|f| f.kind)
}

pub fn fs_name(p: &Partition) -> &'static str {
    fs_kind(p).map_or("Unreadable", FsKind::name)
}

pub fn partition_name(p: &Partition) -> String {
    let letter = p.volume.as_ref().and_then(|v| v.letter()).map(|l| &l[..2]);
    let label = p.fs.as_ref().ok().and_then(|f| f.label.as_deref());
    match (letter, label) {
        (Some(letter), Some(label)) => format!("{letter} {label}"),
        (Some(letter), None) => letter.to_string(),
        (None, label) => format!("*: {}", label.unwrap_or(p.type_name())),
    }
}

pub fn used_fraction(p: &Partition) -> Option<f32> {
    let fs = p.fs.as_ref().ok()?;
    let (used, total) = (fs.used_bytes?, fs.total_bytes?);
    (total > 0).then(|| (used as f64 / total as f64).clamp(0.0, 1.0) as f32)
}

/// Draws the disk as a bar of segments. `menu` fills a segment's context menu.
pub fn show(
    ui: &mut Ui,
    disk_index: usize,
    disk: &Disk,
    selection: &mut Selection,
    menu: impl Fn(&mut Ui, Selection) -> Option<Action>,
) -> Option<Action> {
    let segs = segments(disk);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), HEIGHT), Sense::hover());
    let mut action = None;
    let sizes: Vec<u64> = segs.iter().map(|s| s.1).collect();
    let mut x = rect.left();
    for ((offset, _, seg), w) in segs.iter().zip(widths(&sizes, rect.width())) {
        let r = Rect::from_min_size(pos2(x, rect.top()), vec2(w, HEIGHT)).shrink(1.5);
        x += w;

        let (target, color, title, subtitle, used) = match seg {
            Segment::Partition(i) => {
                let p = &disk.partitions[*i];
                let subtitle = format!("{} · {}", fs_name(p), human_size(p.size));
                (
                    Selection::Partition(disk_index, *i),
                    fs_color(fs_kind(p)),
                    partition_name(p),
                    subtitle,
                    used_fraction(p),
                )
            }
            Segment::Free { offset, size } => (
                Selection::Free(disk_index, *offset, *size),
                ui.visuals().weak_text_color(),
                "Unallocated".to_string(),
                human_size(*size),
                None,
            ),
        };

        let response = ui.interact(r, ui.scope_id().with(("segment", disk_index, offset)), Sense::click());
        if response.clicked() {
            *selection = target;
        }

        let visuals = ui.visuals();
        let painter = ui.painter_at(r);
        painter.rect_filled(r, 3.0, visuals.extreme_bg_color);
        if let Some(used) = used {
            let fill = Rect::from_min_size(r.min, vec2(r.width() * used, r.height()));
            painter.rect_filled(fill, 3.0, color.gamma_multiply(0.22));
        }
        painter.rect_filled(Rect::from_min_size(r.min, vec2(r.width(), 6.0)), 0.0, color);
        let stroke = if *selection == target {
            Stroke::new(2.5, visuals.selection.stroke.color)
        } else if response.hovered() {
            Stroke::new(1.5, visuals.widgets.hovered.bg_stroke.color)
        } else {
            Stroke::new(1.0, visuals.widgets.noninteractive.bg_stroke.color)
        };
        painter.rect_stroke(r, 3.0, stroke, StrokeKind::Inside);
        painter.text(
            r.min + vec2(6.0, 12.0),
            Align2::LEFT_TOP,
            &title,
            FontId::proportional(13.0),
            visuals.strong_text_color(),
        );
        painter.text(
            r.min + vec2(6.0, 32.0),
            Align2::LEFT_TOP,
            &subtitle,
            FontId::proportional(12.0),
            visuals.text_color(),
        );
        let response = response.on_hover_text(format!("{title}\n{subtitle}\nStarts at {}", human_size(*offset)));
        response.context_menu(|ui| {
            *selection = target;
            action = menu(ui, target);
        });
    }
    action
}

#[cfg(test)]
mod tests {
    use super::widths;

    #[test]
    fn widths_fill_the_bar_and_respect_the_minimum() {
        let w = widths(&[1, 1_000_000, 10], 600.0);
        assert!((w.iter().sum::<f32>() - 600.0).abs() < 0.01);
        assert!(w.iter().all(|&x| x >= 64.0));
        assert!(w[1] > w[0]);
    }
}
