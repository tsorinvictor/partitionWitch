use std::{
    sync::mpsc::{Receiver, channel},
    thread,
};

use eframe::egui::{self, Context, RichText, ScrollArea, Ui};
use pw_core::human_size;
use pw_win::{Disk, scan_disks};

use crate::{
    analyzer::Analyzer,
    details,
    disk_map::{self, fs_name, partition_name},
    explorer::Explorer,
    health::HealthWindow,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selection {
    None,
    Disk(usize),
    Partition(usize, usize),
    Free(usize, u64, u64),
}

pub enum Action {
    Health(usize),
    Explore(usize, usize),
    Analyze(usize, usize),
}

pub struct App {
    disks: Vec<Disk>,
    scan: Option<Receiver<Vec<Disk>>>,
    selection: Selection,
    health: Option<HealthWindow>,
    explorer: Option<Explorer>,
    analyzer: Option<Analyzer>,
    about_open: bool,
}

impl App {
    pub fn new(ctx: &Context) -> Self {
        let mut app = Self {
            disks: Vec::new(),
            scan: None,
            selection: Selection::None,
            health: None,
            explorer: None,
            analyzer: None,
            about_open: false,
        };
        app.rescan(ctx);
        app
    }

    fn rescan(&mut self, ctx: &Context) {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let _ = tx.send(scan_disks());
            ctx.request_repaint();
        });
        self.scan = Some(rx);
    }

    fn poll_scan(&mut self) {
        if let Some(disks) = self.scan.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.disks = disks;
            self.scan = None;
            self.selection = Selection::None;
        }
    }

    fn run(&mut self, action: Action, ctx: &Context) {
        match action {
            Action::Health(d) => self.health = Some(HealthWindow::open(&self.disks[d].info)),
            Action::Explore(d, p) => self.explorer = Explorer::open(&self.disks[d].partitions[p]),
            Action::Analyze(d, p) => self.analyzer = Analyzer::start(&self.disks[d].partitions[p], ctx),
        }
    }

    fn toolbar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading("Partition Witch");
            ui.separator();
            let scanning = self.scan.is_some();
            if ui.add_enabled(!scanning, egui::Button::new("⟳ Refresh")).clicked() {
                self.rescan(ui.ctx());
            }
            if scanning {
                ui.spinner();
                ui.label("Reading disks…");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("About").clicked() {
                    self.about_open = true;
                }
            });
        });
    }

    fn disk_list(&mut self, ui: &mut Ui) {
        for (d, disk) in self.disks.iter().enumerate() {
            ui.horizontal(|ui| {
                let title = RichText::new(format!("Disk {}", disk.info.index)).strong();
                if ui.selectable_label(self.selection == Selection::Disk(d), title).clicked() {
                    self.selection = Selection::Disk(d);
                }
                ui.label(format!(
                    "{} · {} · {} · {}",
                    disk.info.model,
                    human_size(disk.info.size),
                    disk.style(),
                    disk.info.bus
                ));
            });
            if let Err(e) = &disk.table {
                ui.colored_label(ui.visuals().error_fg_color, format!("Cannot read this disk: {e}"));
            }
            disk_map::show(ui, d, disk, &mut self.selection);
            ui.add_space(10.0);
        }
    }

    fn partition_table(&mut self, ui: &mut Ui) {
        egui::Grid::new("partitions").striped(true).num_columns(7).spacing([16.0, 4.0]).show(ui, |ui| {
            for h in ["Partition", "Disk", "Type", "File system", "Capacity", "Used", "Free"] {
                ui.label(RichText::new(h).strong());
            }
            ui.end_row();
            for (d, disk) in self.disks.iter().enumerate() {
                for (i, p) in disk.partitions.iter().enumerate() {
                    let selected = self.selection == Selection::Partition(d, i);
                    if ui.selectable_label(selected, partition_name(p)).clicked() {
                        self.selection = Selection::Partition(d, i);
                    }
                    ui.label(disk.info.index.to_string());
                    ui.label(p.type_name());
                    ui.label(fs_name(p));
                    ui.label(human_size(p.size));
                    let fs = p.fs.as_ref().ok();
                    let used = fs.and_then(|f| f.used_bytes);
                    let free = fs.and_then(|f| Some(f.total_bytes?.saturating_sub(f.used_bytes?)));
                    ui.label(used.map_or("—".into(), human_size));
                    ui.label(free.map_or("—".into(), human_size));
                    ui.end_row();
                }
            }
        });
    }

    fn about(&mut self, ctx: &Context) {
        egui::Window::new("About Partition Witch").open(&mut self.about_open).resizable(false).show(ctx, |ui| {
            ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
            ui.label("A free, open-source disk and partition manager for Windows.");
            ui.label("Licensed under the GNU General Public License, version 3.");
            ui.label("It comes with ABSOLUTELY NO WARRANTY.");
            ui.add_space(6.0);
            ui.label("This version is read-only: it never writes to your disks.");
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.poll_scan();
        let ctx = ui.ctx().clone();

        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui));
        egui::Panel::bottom("status").show(ui, |ui| {
            let count = self.disks.len();
            ui.label(format!("{count} disk{} · read-only", if count == 1 { "" } else { "s" }));
        });

        let mut action = None;
        egui::Panel::right("details").resizable(true).default_size(340.0).show(ui, |ui| {
            ScrollArea::vertical().show(ui, |ui| action = details::show(ui, &self.disks, self.selection));
        });

        egui::CentralPanel::default().show(ui, |ui| {
            ScrollArea::vertical().show(ui, |ui| {
                self.disk_list(ui);
                ui.separator();
                self.partition_table(ui);
            });
        });

        if let Some(action) = action {
            self.run(action, &ctx);
        }
        if let Some(w) = &mut self.health
            && !w.show(&ctx)
        {
            self.health = None;
        }
        if let Some(w) = &mut self.explorer
            && !w.show(&ctx)
        {
            self.explorer = None;
        }
        if let Some(w) = &mut self.analyzer
            && !w.show(&ctx)
        {
            self.analyzer = None;
        }
        self.about(&ctx);
    }
}
