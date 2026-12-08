use eframe::egui::{self, Context, RichText, Ui};
use pw_core::human_size;
use pw_win::{DiskInfo, Health, NvmeHealth, SmartAttribute, read_health};

pub struct HealthWindow {
    title: String,
    health: Result<Health, String>,
}

impl HealthWindow {
    pub fn open(info: &DiskInfo) -> Self {
        Self {
            title: format!("Health — Disk {} ({})", info.index, info.model),
            health: read_health(info.index, info.is_nvme()).map_err(|e| e.to_string()),
        }
    }

    /// Returns false once the user closes the window.
    pub fn show(&mut self, ctx: &Context) -> bool {
        let mut open = true;
        egui::Window::new(&self.title).open(&mut open).default_width(520.0).show(ctx, |ui| match &self.health {
            Err(e) => {
                ui.label("This drive did not report health data.");
                ui.weak(e);
            }
            Ok(health) => {
                let (text, color) = if health.ok() {
                    ("Good", egui::Color32::from_rgb(34, 197, 94))
                } else {
                    ("Warning: the drive reports a problem", ui.visuals().error_fg_color)
                };
                ui.label(RichText::new(text).color(color).strong().size(16.0));
                ui.add_space(6.0);
                match health {
                    Health::Nvme(h) => nvme(ui, h),
                    Health::Ata(attrs) => ata(ui, attrs),
                }
            }
        });
        open
    }
}

fn nvme(ui: &mut Ui, h: &NvmeHealth) {
    let rows = [
        ("Temperature", format!("{} °C", h.temperature_c)),
        ("Life used", format!("{}%", h.percentage_used)),
        ("Available spare", format!("{}% (threshold {}%)", h.available_spare, h.spare_threshold)),
        ("Critical warning", format!("0x{:02X}", h.critical_warning)),
        ("Data read", human_size(h.bytes_read.min(u64::MAX as u128) as u64)),
        ("Data written", human_size(h.bytes_written.min(u64::MAX as u128) as u64)),
        ("Power-on hours", h.power_on_hours.to_string()),
        ("Power cycles", h.power_cycles.to_string()),
        ("Unsafe shutdowns", h.unsafe_shutdowns.to_string()),
        ("Media errors", h.media_errors.to_string()),
        ("Error log entries", h.error_log_entries.to_string()),
    ];
    egui::Grid::new("nvme").num_columns(2).striped(true).show(ui, |ui| {
        for (k, v) in rows {
            ui.label(RichText::new(k).weak());
            ui.label(v);
            ui.end_row();
        }
    });
}

fn ata(ui: &mut Ui, attrs: &[SmartAttribute]) {
    egui::Grid::new("smart").num_columns(6).striped(true).show(ui, |ui| {
        for h in ["ID", "Attribute", "Current", "Worst", "Threshold", "Raw"] {
            ui.label(RichText::new(h).strong());
        }
        ui.end_row();
        for a in attrs {
            let name = if a.failing() {
                RichText::new(a.name).color(ui.visuals().error_fg_color)
            } else {
                RichText::new(a.name)
            };
            ui.label(a.id.to_string());
            ui.label(name);
            ui.label(a.current.to_string());
            ui.label(a.worst.to_string());
            ui.label(a.threshold.to_string());
            ui.label(a.raw.to_string());
            ui.end_row();
        }
    });
}
