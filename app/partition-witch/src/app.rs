use std::{
    sync::mpsc::{Receiver, channel},
    thread,
};

use eframe::egui::{self, Context, Id, Modal, RichText, ScrollArea, Ui};
use pw_core::human_size;
use pw_ops::{Interrupted, Operation, apply, available_letters, forget_move, interrupted_move, is_protected, simulate};
use pw_win::{Disk, scan_disks};

use crate::{
    actions::{self, Item},
    analyzer::Analyzer,
    details,
    dialogs::{Dialog, Outcome},
    disk_map::{self, fs_name, partition_name},
    explorer::Explorer,
    health::HealthWindow,
    tools::{ApplyWindow, CheckWindow, SurfaceWindow},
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
    Check(usize, usize),
    /// A whole disk, or one of its partitions.
    Surface(usize, Option<usize>),
    Open(Dialog),
    Queue(Operation),
}

pub struct App {
    /// The disks as they are now.
    disks: Vec<Disk>,
    /// The disks as they will be once `ops` are applied. Selections index into this.
    view: Vec<Disk>,
    ops: Vec<Operation>,
    scan: Option<Receiver<Vec<Disk>>>,
    selection: Selection,
    dialog: Option<Dialog>,
    message: Option<(String, String)>,
    confirm_apply: bool,
    /// What an interrupted move was doing, while the user has not chosen whether to finish it yet.
    interrupted: Option<Interrupted>,
    applying: Option<ApplyWindow>,
    health: Option<HealthWindow>,
    explorer: Option<Explorer>,
    analyzer: Option<Analyzer>,
    check: Option<CheckWindow>,
    surface: Option<SurfaceWindow>,
    about_open: bool,
}

impl App {
    pub fn new(ctx: &Context) -> Self {
        let mut app = Self {
            disks: Vec::new(),
            view: Vec::new(),
            ops: Vec::new(),
            scan: None,
            selection: Selection::None,
            dialog: None,
            message: None,
            confirm_apply: false,
            interrupted: None,
            applying: None,
            health: None,
            explorer: None,
            analyzer: None,
            check: None,
            surface: None,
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
            self.view = disks.clone();
            self.disks = disks;
            self.ops.clear();
            self.scan = None;
            self.selection = Selection::None;
            self.interrupted = interrupted_move();
        }
    }

    fn letters(&self) -> Vec<char> {
        available_letters(&self.disks, &self.view)
    }

    fn items(&self, selection: Selection) -> Vec<Item> {
        actions::items(&self.view, selection, &self.letters(), !self.ops.is_empty())
    }

    /// Points the selection at the same partition in the new view, or at its disk if the partition is gone.
    fn set_view(&mut self, view: Vec<Disk>) {
        let old = std::mem::replace(&mut self.view, view);
        self.selection = match self.selection {
            Selection::Partition(d, i) => {
                let offset = old[d].partitions[i].offset;
                match self.view[d].partitions.iter().position(|p| p.offset == offset) {
                    Some(i) => Selection::Partition(d, i),
                    None => Selection::Disk(d),
                }
            }
            Selection::Free(d, ..) => Selection::Disk(d),
            s => s,
        };
    }

    fn queue(&mut self, op: Operation) {
        let mut view = self.view.clone();
        match apply(&mut view, &op) {
            Ok(()) => {
                self.ops.push(op);
                self.set_view(view);
            }
            Err(e) => self.message = Some(("This change cannot be made".into(), e)),
        }
    }

    fn undo(&mut self) {
        self.ops.pop();
        match simulate(&self.disks, &self.ops) {
            Ok(view) => self.set_view(view),
            Err(e) => self.message = Some(("Undo failed".into(), e)),
        }
    }

    fn discard(&mut self) {
        self.ops.clear();
        self.set_view(self.disks.clone());
    }

    fn run(&mut self, action: Action, ctx: &Context) {
        let partition = |d: usize, i: usize| &self.disks[d].partitions[i];
        match action {
            Action::Health(d) => self.health = Some(HealthWindow::open(&self.disks[d].info)),
            Action::Explore(d, i) => self.explorer = Explorer::open(partition(d, i)),
            Action::Analyze(d, i) => self.analyzer = Analyzer::start(partition(d, i), ctx),
            Action::Check(d, i) => {
                let p = partition(d, i);
                if let Some(volume) = p.volume.clone() {
                    let can_fix = !is_protected(&self.disks[d], p);
                    self.check = Some(CheckWindow::open(&partition_name(p), volume, can_fix));
                }
            }
            Action::Surface(d, i) => {
                let disk = &self.disks[d];
                let index = disk.info.index;
                let (title, offset, len) = match i {
                    Some(i) => {
                        let p = &disk.partitions[i];
                        (format!("Surface test — {}", partition_name(p)), p.offset, p.size)
                    }
                    None => (format!("Surface test — Disk {index}"), 0, disk.info.size),
                };
                self.surface = Some(SurfaceWindow::start(title, index, offset, len, ctx));
            }
            Action::Open(dialog) => self.dialog = Some(dialog),
            Action::Queue(op) => self.queue(op),
        }
    }

    fn toolbar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading("Partition Witch");
            ui.separator();
            let scanning = self.scan.is_some();
            let pending = !self.ops.is_empty();
            if ui.add_enabled(!scanning && !pending, egui::Button::new("⟳ Refresh")).clicked() {
                self.rescan(ui.ctx());
            }
            ui.separator();
            if ui.add_enabled(pending, egui::Button::new(RichText::new("✔ Apply").strong())).clicked() {
                self.confirm_apply = true;
            }
            if ui.add_enabled(pending, egui::Button::new("↶ Undo")).clicked() {
                self.undo();
            }
            if ui.add_enabled(pending, egui::Button::new("✖ Discard")).clicked() {
                self.discard();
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

    fn pending_list(&mut self, ui: &mut Ui) {
        ui.heading("Pending changes");
        ui.add_space(4.0);
        if self.ops.is_empty() {
            ui.weak("Nothing yet. Changes you make are listed here and written only when you click Apply.");
        }
        for (i, op) in self.ops.iter().enumerate() {
            ui.label(format!("{}. {}", i + 1, op.describe()));
        }
    }

    fn disk_list(&mut self, ui: &mut Ui) -> Option<Action> {
        let (letters, pending) = (self.letters(), !self.ops.is_empty());
        let view = &self.view;
        let selection = &mut self.selection;
        let menu = |ui: &mut Ui, s: Selection| actions::menu(ui, actions::items(view, s, &letters, pending));
        let mut action = None;
        for (d, disk) in view.iter().enumerate() {
            ui.horizontal(|ui| {
                let title = RichText::new(format!("Disk {}", disk.info.index)).strong();
                let response = ui.selectable_label(*selection == Selection::Disk(d), title);
                if response.clicked() {
                    *selection = Selection::Disk(d);
                }
                response.context_menu(|ui| action = menu(ui, Selection::Disk(d)));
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
            if let Some(a) = disk_map::show(ui, d, disk, selection, menu) {
                action = Some(a);
            }
            ui.add_space(10.0);
        }
        action
    }

    fn partition_table(&mut self, ui: &mut Ui) -> Option<Action> {
        let (letters, pending) = (self.letters(), !self.ops.is_empty());
        let view = &self.view;
        let selection = &mut self.selection;
        let mut action = None;
        egui::Grid::new("partitions").striped(true).num_columns(7).spacing([16.0, 4.0]).show(ui, |ui| {
            for h in ["Partition", "Disk", "Type", "File system", "Capacity", "Used", "Free"] {
                ui.label(RichText::new(h).strong());
            }
            ui.end_row();
            for (d, disk) in view.iter().enumerate() {
                for (i, p) in disk.partitions.iter().enumerate() {
                    let target = Selection::Partition(d, i);
                    let response = ui.selectable_label(*selection == target, partition_name(p));
                    if response.clicked() {
                        *selection = target;
                    }
                    response.context_menu(|ui| {
                        *selection = target;
                        action = actions::menu(ui, actions::items(view, target, &letters, pending));
                    });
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
        action
    }

    fn confirm(&mut self, ctx: &Context) {
        if !self.confirm_apply {
            return;
        }
        let response = Modal::new(Id::unique("confirm")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.heading(format!("Apply {} change(s)?", self.ops.len()));
            ui.add_space(6.0);
            for (i, op) in self.ops.iter().enumerate() {
                ui.label(format!("{}. {}", i + 1, op.describe()));
            }
            ui.add_space(6.0);
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "Data on partitions that are deleted, formatted or wiped cannot be recovered. \
                 Close programs that use these disks before you continue.",
            );
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button(RichText::new("Apply").strong()).clicked() {
                    self.applying = Some(ApplyWindow::start(self.ops.clone(), ctx));
                    self.confirm_apply = false;
                }
                if ui.button("Cancel").clicked() {
                    self.confirm_apply = false;
                }
            });
        });
        if response.should_close() {
            self.confirm_apply = false;
        }
    }

    fn interrupted(&mut self, ctx: &Context) {
        let Some(found) = &self.interrupted else { return };
        if self.applying.is_some() {
            return;
        }
        let response = Modal::new(Id::unique("interrupted")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.heading("Finish the interrupted change");
            ui.add_space(6.0);
            ui.label(&found.description);
            ui.add_space(6.0);
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "The partition cannot be used until the change is finished, and no other changes can be applied \
                 before then.",
            );
            if !found.resumable {
                ui.label(
                    "Connect the disk and click Refresh to finish the change. Forget it only if the disk is gone for \
                     good: its partition then stays out of the partition table, half changed.",
                );
            }
            ui.separator();
            ui.horizontal(|ui| {
                let finish = found.resumable && ui.button(RichText::new("Finish the change").strong()).clicked();
                let forget = !found.resumable && ui.button("Forget the change").clicked();
                (finish, forget, ui.button("Later").clicked())
            })
            .inner
        });
        let (finish, forget, later) = response.inner;
        if finish {
            self.applying = Some(ApplyWindow::resume(ctx));
        }
        if forget && let Err(e) = forget_move() {
            self.message = Some(("The change could not be forgotten".into(), e));
        }
        if finish || forget || later || response.should_close() {
            self.interrupted = None;
        }
    }
    fn message(&mut self, ctx: &Context) {
        let Some((title, text)) = &self.message else { return };
        let response = Modal::new(Id::unique("message")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading(title);
            ui.add_space(6.0);
            ui.label(text);
            ui.separator();
            ui.button("OK").clicked()
        });
        if response.inner || response.should_close() {
            self.message = None;
        }
    }

    fn about(&mut self, ctx: &Context) {
        egui::Window::new("About Partition Witch").open(&mut self.about_open).resizable(false).show(ctx, |ui| {
            ui.label(format!("Version {}", env!("CARGO_PKG_VERSION")));
            ui.label("A free, open-source disk and partition manager for Windows.");
            ui.label("Licensed under the GNU General Public License, version 3.");
            ui.label("It comes with ABSOLUTELY NO WARRANTY.");
            ui.add_space(6.0);
            ui.label("Changes are queued and written to your disks only when you click Apply.");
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
            let pending = self.ops.len();
            ui.label(format!(
                "{count} disk{} · {pending} pending change{}",
                if count == 1 { "" } else { "s" },
                if pending == 1 { "" } else { "s" }
            ));
        });

        let mut action = None;
        egui::Panel::left("pending").resizable(true).default_size(240.0).show(ui, |ui| {
            ScrollArea::vertical().show(ui, |ui| self.pending_list(ui));
        });
        egui::Panel::right("details").resizable(true).default_size(340.0).show(ui, |ui| {
            ScrollArea::vertical().show(ui, |ui| {
                if !self.view.is_empty() {
                    details::show(ui, &self.view, self.selection);
                    ui.add_space(8.0);
                    action = actions::buttons(ui, self.items(self.selection));
                }
            });
        });

        egui::CentralPanel::default().show(ui, |ui| {
            ScrollArea::vertical().show(ui, |ui| {
                if let Some(a) = self.disk_list(ui) {
                    action = Some(a);
                }
                ui.separator();
                if let Some(a) = self.partition_table(ui) {
                    action = Some(a);
                }
            });
        });

        if let Some(action) = action {
            self.run(action, &ctx);
        }
        if let Some(dialog) = &mut self.dialog {
            let letters = available_letters(&self.disks, &self.view);
            match dialog.show(&ctx, &letters) {
                Outcome::Open => {}
                Outcome::Cancel => self.dialog = None,
                Outcome::Queue(op) => {
                    self.dialog = None;
                    self.queue(op);
                }
            }
        }
        self.confirm(&ctx);
        if let Some(result) = self.applying.as_mut().and_then(|w| w.show(&ctx)) {
            self.applying = None;
            self.message = Some(match result {
                Ok(()) => ("Done".into(), "All changes were applied.".into()),
                Err(e) => ("Not all changes were applied".into(), e),
            });
            self.rescan(&ctx);
        }
        self.message(&ctx);
        if self.message.is_none() {
            self.interrupted(&ctx);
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
        if let Some(w) = &mut self.check
            && !w.show(&ctx)
        {
            self.check = None;
        }
        if let Some(w) = &mut self.surface
            && !w.show(&ctx)
        {
            self.surface = None;
        }
        self.about(&ctx);
    }
}
