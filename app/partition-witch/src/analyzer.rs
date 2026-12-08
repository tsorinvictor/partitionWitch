use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc::{Receiver, channel},
    },
    thread,
    time::Duration,
};

use eframe::egui::{self, Context, ScrollArea, Ui};
use pw_core::human_size;
use pw_win::Partition;

use crate::{disk_map::partition_name, explorer::volume_root};

const MAX_CHILDREN: usize = 200;

struct Node {
    name: String,
    size: u64,
    total_files: u64,
    direct_files: u64,
    direct_bytes: u64,
    dirs: Vec<Node>,
}

fn walk(path: &Path, name: String, progress: &AtomicU64, cancel: &AtomicBool) -> Node {
    let mut node = Node { name, size: 0, total_files: 0, direct_files: 0, direct_bytes: 0, dirs: Vec::new() };
    let Ok(entries) = fs::read_dir(path) else { return node };
    for entry in entries.flatten() {
        if cancel.load(Relaxed) {
            break;
        }
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            let child = walk(&entry.path(), entry.file_name().to_string_lossy().into_owned(), progress, cancel);
            node.size += child.size;
            node.total_files += child.total_files;
            node.dirs.push(child);
        } else {
            let len = entry.metadata().map_or(0, |m| m.len());
            node.size += len;
            node.direct_bytes += len;
            node.direct_files += 1;
            node.total_files += 1;
            progress.fetch_add(1, Relaxed);
        }
    }
    node.dirs.sort_unstable_by_key(|d| std::cmp::Reverse(d.size));
    node
}

pub struct Analyzer {
    title: String,
    progress: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    pending: Option<Receiver<Node>>,
    result: Option<Node>,
}

impl Analyzer {
    pub fn start(p: &Partition, ctx: &Context) -> Option<Self> {
        let root = volume_root(p)?;
        let progress = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let (thread_progress, thread_cancel, ctx) = (progress.clone(), cancel.clone(), ctx.clone());
        thread::spawn(move || {
            let tree = walk(&root, root.display().to_string(), &thread_progress, &thread_cancel);
            let _ = tx.send(tree);
            ctx.request_repaint();
        });
        Some(Self {
            title: format!("Space analyzer — {}", partition_name(p)),
            progress,
            cancel,
            pending: Some(rx),
            result: None,
        })
    }

    /// Returns false once the user closes the window.
    pub fn show(&mut self, ctx: &Context) -> bool {
        if let Some(tree) = self.pending.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.result = Some(tree);
            self.pending = None;
        }
        let mut open = true;
        egui::Window::new(&self.title).open(&mut open).default_size([600.0, 520.0]).show(ctx, |ui| {
            match &self.result {
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!("Scanning… {} files so far", self.progress.load(Relaxed)));
                    });
                    ctx.request_repaint_after(Duration::from_millis(200));
                }
                Some(root) => {
                    ui.label(format!("{} in {} files", human_size(root.size), root.total_files));
                    ui.separator();
                    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| tree(ui, root));
                }
            }
        });
        open
    }
}

impl Drop for Analyzer {
    fn drop(&mut self) {
        self.cancel.store(true, Relaxed);
    }
}

fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 { 0.0 } else { part as f64 * 100.0 / whole as f64 }
}

fn tree(ui: &mut Ui, node: &Node) {
    for child in node.dirs.iter().take(MAX_CHILDREN) {
        let text =
            format!("📁 {}  ·  {}  ·  {:.1}%", child.name, human_size(child.size), percent(child.size, node.size));
        if child.dirs.is_empty() && child.direct_files == 0 {
            ui.label(text);
        } else {
            egui::CollapsingHeader::new(text)
                .id_salt(std::ptr::from_ref(child) as usize)
                .show(ui, |ui| tree(ui, child));
        }
    }
    if node.dirs.len() > MAX_CHILDREN {
        ui.weak(format!("…and {} smaller folders", node.dirs.len() - MAX_CHILDREN));
    }
    if node.direct_files > 0 {
        ui.weak(format!(
            "📄 {} files in this folder  ·  {}  ·  {:.1}%",
            node.direct_files,
            human_size(node.direct_bytes),
            percent(node.direct_bytes, node.size)
        ));
    }
}
