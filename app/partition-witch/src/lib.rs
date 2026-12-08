mod actions;
mod analyzer;
mod app;
mod details;
mod dialogs;
mod disk_map;
mod explorer;
mod health;
mod tools;

pub fn run() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Partition Witch")
            .with_inner_size([1200.0, 760.0])
            .with_min_inner_size([800.0, 500.0]),
        ..Default::default()
    };
    eframe::run_native("Partition Witch", options, Box::new(|cc| Ok(Box::new(app::App::new(&cc.egui_ctx)))))
}
