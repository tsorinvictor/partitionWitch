use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, channel},
    },
    thread,
    time::Instant,
};

use eframe::egui::{self, Color32, Context, Id, Modal, ProgressBar, RichText, ScrollArea, Sense, vec2};
use pw_core::{BlockDevice, MIB, human_size};
use pw_ops::{Operation, Progress, execute, resume_move};
use pw_win::{Volume, WinDisk, check_volume};

type Report = std::io::Result<(bool, String)>;

pub struct CheckWindow {
    title: String,
    volume: Volume,
    can_fix: bool,
    running: Option<Receiver<Report>>,
    result: Option<Report>,
}

impl CheckWindow {
    pub fn open(name: &str, volume: Volume, can_fix: bool) -> Self {
        Self { title: format!("Check file system — {name}"), volume, can_fix, running: None, result: None }
    }

    fn start(&mut self, fix: bool, ctx: &Context) {
        let (tx, rx) = channel();
        let (volume, ctx) = (self.volume.clone(), ctx.clone());
        thread::spawn(move || {
            let _ = tx.send(check_volume(&volume, fix));
            ctx.request_repaint();
        });
        self.running = Some(rx);
        self.result = None;
    }

    /// Returns false once the user closes the window.
    pub fn show(&mut self, ctx: &Context) -> bool {
        if let Some(r) = self.running.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.result = Some(r);
            self.running = None;
        }
        let mut open = true;
        egui::Window::new(&self.title).open(&mut open).default_width(560.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                let idle = self.running.is_none();
                if ui.add_enabled(idle, egui::Button::new("Check only")).clicked() {
                    self.start(false, ctx);
                }
                let fix = ui
                    .add_enabled(idle && self.can_fix, egui::Button::new("Check and fix errors"))
                    .on_hover_text("Programs using the partition lose their open files while it is checked.")
                    .on_disabled_hover_text("Windows runs from this partition, so it can only be checked.");
                if fix.clicked() {
                    self.start(true, ctx);
                }
                if !idle {
                    ui.spinner();
                    ui.label("Checking…");
                }
            });
            match &self.result {
                None => {}
                Some(Err(e)) => {
                    ui.colored_label(ui.visuals().error_fg_color, format!("The check could not run: {e}"));
                }
                Some(Ok((clean, report))) => {
                    let (text, color) = if *clean {
                        ("No problems found.", Color32::from_rgb(34, 197, 94))
                    } else {
                        ("Windows reported problems. See the report below.", ui.visuals().warn_fg_color)
                    };
                    ui.label(RichText::new(text).color(color).strong());
                    ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(report).monospace()).wrap());
                    });
                }
            }
        });
        open
    }
}

const CELLS: usize = 1000;
const UNREAD: u8 = 0;
const GOOD: u8 = 1;
const BAD: u8 = 2;

struct Scan {
    cells: Vec<u8>,
    bad_bytes: u64,
    error: Option<String>,
    done: bool,
}

/// Reads a range of a disk and maps which parts of it cannot be read.
pub struct SurfaceWindow {
    title: String,
    len: u64,
    scan: Arc<Mutex<Scan>>,
    cancel: Arc<AtomicBool>,
    started: Instant,
    finished: Option<f32>,
}

impl SurfaceWindow {
    pub fn start(title: String, disk: u32, offset: u64, len: u64, ctx: &Context) -> Self {
        let cells = (len.div_ceil(MIB) as usize).clamp(1, CELLS);
        let scan = Arc::new(Mutex::new(Scan { cells: vec![UNREAD; cells], bad_bytes: 0, error: None, done: false }));
        let cancel = Arc::new(AtomicBool::new(false));
        let (state, stop, ctx) = (scan.clone(), cancel.clone(), ctx.clone());
        thread::spawn(move || {
            let result = read_cells(disk, offset, len, cells, &state, &stop, &ctx);
            let mut s = state.lock().unwrap();
            s.error = result.err().map(|e| e.to_string());
            s.done = true;
            ctx.request_repaint();
        });
        Self { title, len, scan, cancel, started: Instant::now(), finished: None }
    }

    /// Returns false once the user closes the window.
    pub fn show(&mut self, ctx: &Context) -> bool {
        let mut open = true;
        let s = self.scan.lock().unwrap();
        let read = s.cells.iter().filter(|&&c| c != UNREAD).count();
        let bad = s.cells.iter().filter(|&&c| c == BAD).count();
        if s.done && self.finished.is_none() {
            self.finished = Some(self.started.elapsed().as_secs_f32());
        }
        egui::Window::new(&self.title).open(&mut open).default_width(560.0).show(ctx, |ui| {
            ui.label(format!("Reading {} sector by sector.", human_size(self.len)));
            let fraction = read as f32 / s.cells.len() as f32;
            ui.add(ProgressBar::new(fraction).show_percentage());
            let width = ui.available_width();
            let per_row = (width / 11.0).floor().max(1.0) as usize;
            let rows = s.cells.len().div_ceil(per_row);
            let (rect, _) = ui.allocate_exact_size(vec2(width, rows as f32 * 11.0), Sense::hover());
            let painter = ui.painter_at(rect);
            for (i, &c) in s.cells.iter().enumerate() {
                let min = rect.min + vec2((i % per_row) as f32 * 11.0, (i / per_row) as f32 * 11.0);
                let color = match c {
                    GOOD => Color32::from_rgb(34, 197, 94),
                    BAD => Color32::from_rgb(239, 68, 68),
                    _ => ui.visuals().faint_bg_color,
                };
                painter.rect_filled(egui::Rect::from_min_size(min, vec2(9.0, 9.0)), 1.0, color);
            }
            ui.add_space(4.0);
            ui.label(format!("Each square is {} of the disk.", human_size(self.len.div_ceil(s.cells.len() as u64))));
            if bad > 0 {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    format!("{} in {bad} area(s) could not be read.", human_size(s.bad_bytes)),
                );
            }
            match (&s.error, self.finished) {
                (Some(e), _) => {
                    ui.colored_label(ui.visuals().error_fg_color, format!("The test stopped: {e}"));
                }
                (None, Some(secs)) if read == s.cells.len() => {
                    ui.label(format!("Finished in {secs:.0} s. {}", if bad == 0 { "No read errors." } else { "" }));
                }
                (None, Some(_)) => {
                    ui.label("Stopped.");
                }
                (None, None) => {
                    if ui.button("Stop").clicked() {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                }
            }
        });
        if !s.done {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        open
    }
}

impl Drop for SurfaceWindow {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn read_cells(
    disk: u32,
    offset: u64,
    len: u64,
    cells: usize,
    state: &Mutex<Scan>,
    cancel: &AtomicBool,
    ctx: &Context,
) -> std::io::Result<()> {
    let dev = WinDisk::open(disk)?;
    let ss = dev.sector_size() as u64;
    let mut buf = vec![0u8; MIB as usize];
    for cell in 0..cells {
        let start = offset + len * cell as u64 / cells as u64;
        let end = offset + len * (cell as u64 + 1) / cells as u64;
        let mut bad = 0;
        let mut at = start;
        while at < end {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            let n = (end - at).min(MIB) as usize;
            if dev.read_at(at, &mut buf[..n]).is_err() {
                bad +=
                    (0..n as u64).step_by(ss as usize).filter(|i| dev.read_at(at + i, &mut buf[..1]).is_err()).count()
                        as u64
                        * ss;
            }
            at += n as u64;
        }
        let mut s = state.lock().unwrap();
        s.cells[cell] = if bad == 0 { GOOD } else { BAD };
        s.bad_bytes += bad;
        drop(s);
        ctx.request_repaint();
    }
    Ok(())
}

enum Message {
    Progress(Progress),
    Done(Result<(), String>),
}

type Job = Box<dyn FnOnce(&mut dyn FnMut(Progress), &AtomicBool) -> Result<(), String> + Send>;

/// Runs the pending operations, or finishes an interrupted move, and shows the progress. Nothing else can be clicked
/// meanwhile.
pub struct ApplyWindow {
    rx: Receiver<Message>,
    cancel: Arc<AtomicBool>,
    progress: Option<Progress>,
}

impl ApplyWindow {
    pub fn start(ops: Vec<Operation>, ctx: &Context) -> Self {
        Self::run(Box::new(move |progress, cancel| execute(&ops, progress, cancel)), ctx)
    }

    pub fn resume(ctx: &Context) -> Self {
        Self::run(Box::new(resume_move), ctx)
    }

    fn run(job: Job, ctx: &Context) -> Self {
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let (stop, ctx) = (cancel.clone(), ctx.clone());
        thread::spawn(move || {
            let result = job(
                &mut |p| {
                    let _ = tx.send(Message::Progress(p));
                    ctx.request_repaint();
                },
                &stop,
            );
            let _ = tx.send(Message::Done(result));
            ctx.request_repaint();
        });
        Self { rx, cancel, progress: None }
    }

    /// Returns the outcome once every step has run or one has failed.
    pub fn show(&mut self, ctx: &Context) -> Option<Result<(), String>> {
        for message in self.rx.try_iter() {
            match message {
                Message::Progress(p) => self.progress = Some(p),
                Message::Done(result) => return Some(result),
            }
        }
        Modal::new(Id::unique("apply")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.heading("Applying changes");
            ui.add_space(6.0);
            if let Some(p) = &self.progress {
                ui.label(format!("Step {} of {}: {}", p.step + 1, p.steps, p.description));
                ui.add(ProgressBar::new(p.fraction).show_percentage());
                let overall = (p.step as f32 + p.fraction) / p.steps as f32;
                ui.add(ProgressBar::new(overall).text("Overall"));
            }
            ui.add_space(6.0);
            let stopping = self.cancel.load(Ordering::Relaxed);
            let stop = ui
                .add_enabled(!stopping, egui::Button::new(if stopping { "Stopping…" } else { "Stop" }))
                .on_hover_text(
                    "Stops a wipe or move in progress, or before the next step starts. Finished steps stay done, and \
                     a stopped move can be finished later.",
                );
            if stop.clicked() {
                self.cancel.store(true, Ordering::Relaxed);
            }
        });
        None
    }
}
