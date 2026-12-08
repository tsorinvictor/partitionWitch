use std::{fs, path::PathBuf};

use eframe::egui::{self, Context, RichText, ScrollArea};
use pw_core::human_size;
use pw_win::Partition;

use crate::disk_map::partition_name;

struct Entry {
    name: String,
    is_dir: bool,
    size: u64,
}

pub struct Explorer {
    title: String,
    root: PathBuf,
    path: PathBuf,
    entries: Result<Vec<Entry>, String>,
}

fn list(path: &PathBuf) -> Result<Vec<Entry>, String> {
    let mut entries: Vec<Entry> = fs::read_dir(path)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|e| {
            let meta = e.metadata().ok();
            Entry {
                name: e.file_name().to_string_lossy().into_owned(),
                is_dir: meta.as_ref().is_some_and(|m| m.is_dir()),
                size: meta.map_or(0, |m| m.len()),
            }
        })
        .collect();
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(entries)
}

pub fn volume_root(p: &Partition) -> Option<PathBuf> {
    let v = p.volume.as_ref()?;
    Some(PathBuf::from(v.letter().unwrap_or(&v.guid_path)))
}

impl Explorer {
    pub fn open(p: &Partition) -> Option<Self> {
        let root = volume_root(p)?;
        Some(Self {
            title: format!("Explore — {}", partition_name(p)), entries: list(&root), path: root.clone(), root
        })
    }

    fn go(&mut self, path: PathBuf) {
        self.entries = list(&path);
        self.path = path;
    }

    /// Returns false once the user closes the window.
    pub fn show(&mut self, ctx: &Context) -> bool {
        let mut open = true;
        let mut target = None;
        egui::Window::new(&self.title).open(&mut open).default_size([560.0, 480.0]).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let can_go_up = self.path != self.root;
                if ui.add_enabled(can_go_up, egui::Button::new("⬆ Up")).clicked() {
                    target = self.path.parent().map(PathBuf::from);
                }
                ui.label(self.path.display().to_string());
            });
            ui.separator();
            match &self.entries {
                Err(e) => {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
                Ok(entries) => {
                    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                        egui::Grid::new("entries").num_columns(2).striped(true).spacing([24.0, 2.0]).show(ui, |ui| {
                            for e in entries {
                                if e.is_dir {
                                    if ui.link(format!("📁 {}", e.name)).clicked() {
                                        target = Some(self.path.join(&e.name));
                                    }
                                    ui.label("");
                                } else {
                                    ui.label(format!("📄 {}", e.name));
                                    ui.label(RichText::new(human_size(e.size)).weak());
                                }
                                ui.end_row();
                            }
                        });
                    });
                }
            }
        });
        if let Some(path) = target {
            self.go(path);
        }
        open
    }
}
