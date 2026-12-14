#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::Result;
use eframe::egui::{self, Color32, RichText};
use egui_plot::{HLine, Line, Plot, PlotPoints, Points};
use grain_sourness::{
    instrument::{Instrument, UNCONFIRMED_MODEL},
    model::Model,
    monitor::{BlockReader, Monitor},
    recording::{self, SAMPLE_RATE},
};

const CALIBRATION_FILE: &str = "calibration.json";
const DEFAULT_SOURCE: &str = "adc_reader/output";
const POLL_INTERVAL: Duration = Duration::from_millis(200);
const PLOT_COLUMNS: usize = 1500;
/// Older measurements are removed.
const MAX_MEASUREMENTS: usize = 2000;
const ACCENT: Color32 = Color32::from_rgb(226, 170, 60);
const WARNING: Color32 = Color32::from_rgb(230, 110, 80);

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1100.0, 700.0]).with_min_inner_size([820.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native("Grain Sourness", options, Box::new(|cc| {
        cc.egui_ctx.set_theme(egui::Theme::Dark);
        Ok(Box::new(App::new()?))
    }))
}

/// Measurement of one pour or of one segment of a continuous flow.
struct Measurement {
    name: String,
    indices: Vec<f32>,
    is_registered: bool,
}

struct Live {
    reader: BlockReader,
    monitor: Monitor,
    last_poll: Instant,
}

struct App {
    instrument: Instrument,
    source: PathBuf,
    live: Option<Live>,
    /// Signal shown while the live mode is off.
    recording: Vec<f32>,
    measurements: Vec<Measurement>,
    reference_grade: f32,
    status: Option<String>,
}

impl App {
    fn new() -> Result<Self> {
        let path = PathBuf::from(CALIBRATION_FILE);
        // A calibration made with another model cannot be used, therefore the program starts uncalibrated.
        let (instrument, status) = match Instrument::new(Model::embedded()?, path.clone()) {
            Ok(instrument) => (instrument, None),
            Err(error) => (Instrument::uncalibrated(Model::embedded()?, path), Some(format!("{error:#}"))),
        };
        let mut app = Self { instrument, source: DEFAULT_SOURCE.into(), live: None, recording: Vec::new(), measurements: Vec::new(), reference_grade: 0.0, status };
        // Files or a folder dropped on the program are passed as arguments.
        let arguments: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
        let result = match &arguments[..] {
            [] => return Ok(app),
            [folder] if folder.is_dir() => {
                app.source = folder.clone();
                app.start()
            }
            _ => app.open(arguments),
        };
        app.report(result);
        Ok(app)
    }

    fn start(&mut self) -> Result<()> {
        let reader = BlockReader::new(self.source.clone())?;
        self.live = Some(Live { reader, monitor: Monitor::default(), last_poll: Instant::now() });
        Ok(())
    }

    fn report(&mut self, result: Result<()>) {
        self.status = result.err().map(|error| format!("{error:#}"));
    }

    fn poll(&mut self) -> Result<()> {
        let Some(live) = self.live.as_mut().filter(|live| live.last_poll.elapsed() >= POLL_INTERVAL) else { return Ok(()) };
        live.last_poll = Instant::now();
        let samples = live.reader.poll();
        if samples.is_empty() {
            return Ok(());
        }
        let finished = live.monitor.push(&samples);
        for features in finished {
            let indices = self.instrument.indices(&features)?;
            self.add_measurement("live".into(), indices);
        }
        Ok(())
    }

    fn add_measurement(&mut self, name: String, indices: Vec<f32>) {
        self.measurements.push(Measurement { name, indices, is_registered: false });
        self.measurements.drain(..self.measurements.len().saturating_sub(MAX_MEASUREMENTS));
    }

    fn open(&mut self, files: Vec<PathBuf>) -> Result<()> {
        self.live = None;
        for file in files {
            self.recording = recording::load(&file)?;
            let (indices, _) = self.instrument.measure(&self.recording)?;
            let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
            self.add_measurement(name, indices);
        }
        Ok(())
    }

    fn controls(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        ui.heading("Signal");
        ui.label(self.source.display().to_string());
        ui.horizontal(|ui| {
            if ui.button("Folder…").clicked() && let Some(folder) = rfd::FileDialog::new().pick_folder() {
                self.source = folder;
                self.live = None;
            }
            if self.live.is_some() {
                if ui.button("Stop").clicked() {
                    self.live = None;
                }
            } else if ui.button("Start").clicked() {
                let result = self.start();
                self.report(result);
            }
            if ui.button("Open files…").clicked() && let Some(files) = rfd::FileDialog::new().add_filter("Recordings", &["wav", "txt"]).pick_files() {
                let result = self.open(files);
                self.report(result);
            }
        });

        ui.add_space(16.0);
        ui.heading("Calibration");
        ui.label("Pour a portion of the usual mass with a known percentage of weeds, then register the result. Use at least two different percentages, as far apart as possible. Repeat after the sensor has been moved and several times a day.");
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add(egui::DragValue::new(&mut self.reference_grade).range(0.0..=100.0).speed(0.1).suffix(" %"));
            let last = self.measurements.last_mut().filter(|m| !m.is_registered);
            if ui.add_enabled(last.is_some(), egui::Button::new("Register last pour")).clicked() && let Some(last) = last {
                let result = self.instrument.add_reference(self.reference_grade, last.indices.clone());
                last.is_registered = result.is_ok();
                self.report(result);
            }
        });
        let mut removed = None;
        egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
            for (i, reference) in self.instrument.references().iter().enumerate() {
                ui.horizontal(|ui| {
                    if ui.small_button("✖").clicked() {
                        removed = Some(i);
                    }
                    ui.label(format!("{} %", reference.grade));
                });
            }
        });
        if let Some(position) = removed {
            let result = self.instrument.remove_reference(position);
            self.report(result);
        }
        if !self.instrument.references().is_empty() && ui.button("Clear calibration").clicked() {
            let result = self.instrument.clear_references();
            self.report(result);
        }

        if let Some(status) = &self.status {
            ui.add_space(16.0);
            ui.colored_label(WARNING, status);
        }
    }

    fn reading(&self, ui: &mut egui::Ui) {
        let estimate = self.measurements.last().and_then(|m| self.instrument.estimate(&m.indices));
        let value = estimate.map_or("—".into(), |e| format!("{e:.1} %"));
        ui.horizontal(|ui| {
            ui.label(RichText::new(value).size(64.0).color(ACCENT));
            ui.vertical(|ui| {
                ui.add_space(6.0);
                if !self.instrument.is_confirmed() {
                    ui.colored_label(WARNING, format!("Warning: {UNCONFIRMED_MODEL}"));
                }
                match self.instrument.calibrated_grades() {
                    0 => ui.colored_label(WARNING, "Not calibrated"),
                    1 => ui.colored_label(WARNING, "One reference percentage: only the zero level is calibrated"),
                    _ => ui.label("Calibrated"),
                };
                if let Some(error) = self.instrument.typical_error() {
                    ui.label(format!("Typical error of one pour: ±{error:.1} percentage points"));
                }
                if let Some(live) = &self.live {
                    ui.label(if live.monitor.is_flowing() { "Grain is flowing" } else { "Waiting for grain" });
                } else if let Some(last) = self.measurements.last() {
                    ui.label(&last.name);
                }
            });
        });
    }

    fn plots(&self, ui: &mut egui::Ui) {
        let height = (ui.available_height() - 60.0).max(120.0) / 2.0;
        ui.label("Signal, V / time, s");
        let samples: Vec<f32> = self.live.as_ref().map_or_else(|| self.recording.clone(), |live| live.monitor.history().iter().copied().collect());
        Plot::new("signal").height(height).allow_scroll(false).show(ui, |plot| plot.line(Line::new("signal", envelope(&samples)).color(ACCENT)));

        ui.add_space(8.0);
        ui.label("Weeds, % / pour");
        let estimates: Vec<[f64; 2]> = self
            .measurements
            .iter()
            .enumerate()
            .filter_map(|(i, m)| Some([(i + 1) as f64, f64::from(self.instrument.estimate(&m.indices)?)]))
            .collect();
        let mean = estimates.iter().map(|p| p[1]).sum::<f64>() / estimates.len().max(1) as f64;
        Plot::new("estimates").height(height).include_y(0.0).include_y(10.0).allow_scroll(false).show(ui, |plot| {
            if !estimates.is_empty() {
                plot.hline(HLine::new(format!("mean {mean:.1} %"), mean));
            }
            plot.line(Line::new("weeds", estimates.clone()).color(ACCENT));
            plot.points(Points::new("weeds", estimates).radius(3.0).color(ACCENT));
        });
    }
}

/// Reduces a signal to the minimum and the maximum of every plot column.
fn envelope(samples: &[f32]) -> PlotPoints<'static> {
    let size = samples.len().div_ceil(PLOT_COLUMNS).max(1);
    samples
        .chunks(size)
        .enumerate()
        .flat_map(|(i, chunk)| {
            let (low, high) = chunk.iter().fold((f32::MAX, f32::MIN), |(low, high), v| (low.min(*v), high.max(*v)));
            let time = (i * size) as f64 / f64::from(SAMPLE_RATE);
            [[time, f64::from(low)], [time, f64::from(high)]]
        })
        .collect()
}

impl eframe::App for App {
    /// Unlike `ui`, it is also called while the window is minimised.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Err(error) = self.poll() {
            self.live = None;
            self.status = Some(format!("{error:#}"));
        }
        if self.live.is_some() {
            ctx.request_repaint_after(POLL_INTERVAL);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Panel::left("controls").resizable(false).exact_size(300.0).show(ui, |ui| self.controls(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            self.reading(ui);
            self.plots(ui);
        });
    }
}
