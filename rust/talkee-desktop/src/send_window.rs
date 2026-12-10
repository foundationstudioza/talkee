//! `talkee-app --send <file>...`: pick a paired device and send it the files.
//!
//! What the right-click *Send to* > *Talkee device* menu opens, and what dropping files on the main
//! window starts. Its own small process, like the main window: it reads the pairing files directly
//! and sends over the mesh, so it works whether or not the tray app is running. More files can be
//! dropped on it before choosing a device.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Result};
use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, Stroke};

use crate::mesh::{Devices, PeerRow};

const BG: Color32 = Color32::from_rgb(0x0B, 0x0D, 0x10);
const PANEL: Color32 = Color32::from_rgb(0x12, 0x15, 0x1A);
const LINE: Color32 = Color32::from_rgb(0x1E, 0x23, 0x2B);
const TEXT: Color32 = Color32::from_rgb(0xE8, 0xE8, 0xEA);
const DIM: Color32 = Color32::from_rgb(0x8B, 0x8F, 0x98);
const GREEN: Color32 = Color32::from_rgb(0x4A, 0xDE, 0x80);
const RED: Color32 = Color32::from_rgb(0xF8, 0x71, 0x71);

/// Where a send is, shared between the sending thread and the window.
#[derive(Default)]
struct Job {
    /// Index of the file being sent, and bytes done / total for it.
    file: usize,
    done: u64,
    size: u64,
    /// Set once every file is through, or one failed.
    result: Option<Result<String, String>>,
}

struct App {
    files: Vec<PathBuf>,
    devices: Option<Devices>,
    rows: Vec<PeerRow>,
    job: Option<(Arc<Mutex<Job>>, Arc<AtomicBool>)>,
    target: String,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, files: Vec<PathBuf>) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = BG;
        visuals.override_text_color = Some(TEXT);
        cc.egui_ctx.set_visuals(visuals);
        let devices = Devices::open().ok();
        let rows = devices.as_ref().map(|d| d.list()).unwrap_or_default();
        Self { files, devices, rows, job: None, target: String::new() }
    }

    fn start(&mut self, row: &PeerRow, ctx: &egui::Context) {
        let Some(devices) = self.devices.clone() else { return };
        let job = Arc::new(Mutex::new(Job::default()));
        let stop = Arc::new(AtomicBool::new(false));
        self.job = Some((job.clone(), stop.clone()));
        self.target = row.name.clone();
        let (files, id, name, ctx) = (self.files.clone(), row.id.clone(), row.name.clone(), ctx.clone());
        thread::spawn(move || {
            let mut queued = false;
            let mut result = Ok(String::new());
            for (i, path) in files.iter().enumerate() {
                if let Ok(mut j) = job.lock() {
                    j.file = i;
                }
                let sent = devices.send(&id, path, &mut |p| {
                    if let Ok(mut j) = job.lock() {
                        j.done = p.done;
                        j.size = p.size;
                    }
                    ctx.request_repaint();
                    !stop.load(Ordering::Relaxed)
                });
                match sent {
                    Ok(s) => queued |= s.queued,
                    Err(e) => {
                        result = Err(e.to_string());
                        break;
                    }
                }
            }
            if result.is_ok() {
                // A phone collects files when Talkee is open there, so they wait on this PC till then.
                result = Ok(match (files.len(), queued) {
                    (1, false) => format!("Sent to {name}. It is in Talkee's inbox there."),
                    (n, false) => format!("{n} files sent to {name}. They are in Talkee's inbox there."),
                    (1, true) => format!("Ready for {name}. It picks the file up when Talkee is open there."),
                    (n, true) => format!("{n} files ready for {name}. It picks them up when Talkee is open there."),
                });
            }
            if let Ok(mut j) = job.lock() {
                j.result = Some(result);
            }
            ctx.request_repaint();
        });
    }
}

fn file_name(p: &std::path::Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

pub fn size_text(n: u64) -> String {
    match n {
        0..=1023 => format!("{n} B"),
        1024..=1_048_575 => format!("{:.0} KB", n as f64 / 1024.0),
        1_048_576..=1_073_741_823 => format!("{:.1} MB", n as f64 / 1_048_576.0),
        _ => format!("{:.2} GB", n as f64 / 1_073_741_824.0),
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Files dropped on the window join the list, until a send has started.
        if self.job.is_none() {
            let dropped: Vec<PathBuf> =
                ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
            for p in dropped {
                if p.is_file() && !self.files.contains(&p) {
                    self.files.push(p);
                }
            }
        }
        let mut close = false;
        egui::CentralPanel::default()
            .frame(Frame::default().fill(BG).inner_margin(Margin::symmetric(20, 16)))
            .show(ctx, |ui| {
                let title = match self.files.len() {
                    0 => "Send files".to_string(),
                    1 => format!("Send {}", file_name(&self.files[0])),
                    n => format!("Send {n} files"),
                };
                ui.label(egui::RichText::new(title).size(16.0).strong());
                ui.add_space(4.0);
                if self.files.len() > 1 {
                    for f in self.files.iter().take(6) {
                        ui.label(egui::RichText::new(file_name(f)).color(DIM).size(12.0));
                    }
                    if self.files.len() > 6 {
                        ui.label(egui::RichText::new(format!("and {} more", self.files.len() - 6)).color(DIM).size(12.0));
                    }
                }
                if self.files.is_empty() {
                    ui.label(egui::RichText::new("Drop files here.").color(DIM).size(12.5));
                }
                ui.add_space(12.0);

                match &self.job {
                    None => {
                        ui.label(egui::RichText::new("To which device?").size(13.5).strong());
                        ui.add_space(6.0);
                        if self.devices.is_none() || self.rows.is_empty() {
                            ui.label(
                                egui::RichText::new("No paired devices yet. Pair one in the Talkee window first.")
                                    .color(DIM)
                                    .size(12.5),
                            );
                        }
                        let mut chosen = None;
                        for row in &self.rows {
                            Frame::default()
                                .fill(PANEL)
                                .stroke(Stroke::new(1.0_f32, LINE))
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(Margin::symmetric(12, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.label(egui::RichText::new(&row.name).size(13.5).strong());
                                        ui.label(egui::RichText::new(row.kind).color(DIM).size(12.0));
                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            if ui.add_enabled(!self.files.is_empty(), egui::Button::new("Send")).clicked() {
                                                chosen = Some(row.clone());
                                            }
                                        });
                                    });
                                });
                            ui.add_space(6.0);
                        }
                        if let Some(row) = chosen {
                            self.start(&row, ctx);
                        }
                    }
                    Some((job, stop)) => {
                        let j = job.lock().map(|j| (j.file, j.done, j.size, j.result.clone())).ok();
                        let Some((file, done, size, result)) = j else { return };
                        match result {
                            None => {
                                let name = self.files.get(file).map(|f| file_name(f)).unwrap_or_default();
                                ui.label(
                                    egui::RichText::new(format!("Sending to {}: {name}", self.target)).size(13.0),
                                );
                                ui.add_space(6.0);
                                let frac = if size == 0 { 0.0 } else { done as f32 / size as f32 };
                                ui.add(egui::ProgressBar::new(frac).desired_width(ui.available_width()));
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{} of {}{}",
                                        size_text(done),
                                        size_text(size),
                                        if self.files.len() > 1 { format!("  \u{b7}  file {} of {}", file + 1, self.files.len()) } else { String::new() }
                                    ))
                                    .color(DIM)
                                    .size(12.0),
                                );
                                ui.add_space(8.0);
                                if ui.button("Cancel").clicked() {
                                    stop.store(true, Ordering::Relaxed);
                                }
                                ctx.request_repaint_after(Duration::from_millis(250));
                            }
                            Some(Ok(msg)) => {
                                ui.label(egui::RichText::new(msg).color(GREEN).size(13.0));
                                ui.add_space(8.0);
                                if ui.button("Close").clicked() {
                                    close = true;
                                }
                            }
                            Some(Err(msg)) => {
                                ui.label(egui::RichText::new(msg).color(RED).size(13.0));
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    if ui.button("Try again").clicked() {
                                        // Same files; a retry resumes where the last one stopped.
                                        self.job = None;
                                    }
                                    if ui.button("Close").clicked() {
                                        close = true;
                                    }
                                });
                            }
                        }
                    }
                }
            });
        if close {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

/// Runs the send window until it is closed.
pub fn run(files: Vec<PathBuf>) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Talkee: send files")
            .with_inner_size([380.0, 360.0])
            .with_min_inner_size([320.0, 240.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "Talkee send",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, files)))),
    )
    .map_err(|e| anyhow!("the window failed: {e}"))
}

/// Opens the send window for `files` in its own process.
pub fn spawn(files: &[PathBuf]) -> Result<()> {
    let exe = std::env::current_exe()?;
    std::process::Command::new(exe).arg("--send").args(files).spawn()?;
    Ok(())
}
