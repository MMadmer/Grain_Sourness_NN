//! Model, calibration and signal processing combined into a measuring instrument.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::{
    calibration::{Calibration, Reference},
    dsp::{Extractor, Features, MIN_FLOW, condition, frames_to_seconds},
    evaluate::Report,
    model::Model,
    recording,
};

pub const UNCONFIRMED_MODEL: &str = "the model has not proved its sensitivity to impurities, results are experimental";

pub struct Instrument {
    pub model: Model,
    calibration: Calibration,
    calibration_path: PathBuf,
    extractor: Extractor,
}

impl Instrument {
    /// Creates an instrument with the calibration stored in a file; the file may be absent.
    pub fn new(model: Model, calibration_path: PathBuf) -> Result<Self> {
        let calibration = Calibration::load(&calibration_path, model.identifier(), model.rigidity().len())?;
        Ok(Self { model, calibration, calibration_path, extractor: Extractor::default() })
    }

    /// Creates an instrument that ignores the stored calibration.
    pub fn uncalibrated(model: Model, calibration_path: PathBuf) -> Self {
        let calibration = Calibration::new(model.identifier());
        Self { model, calibration, calibration_path, extractor: Extractor::default() }
    }

    pub fn references(&self) -> &[Reference] {
        &self.calibration.references
    }

    pub fn calibrated_grades(&self) -> usize {
        self.calibration.grades()
    }

    /// Returns whether the model has proved its sensitivity to impurities on setups hidden from training.
    pub fn is_confirmed(&self) -> bool {
        self.model.description.report.as_ref().is_some_and(Report::is_confirmed)
    }

    /// Typical error on unfamiliar setups for the current number of reference grades, percentage points; `None` for
    /// an uncalibrated instrument or an unconfirmed model.
    pub fn typical_error(&self) -> Option<f32> {
        let report = self.model.description.report.as_ref().filter(|report| report.is_confirmed())?;
        match self.calibrated_grades() {
            0 => None,
            1 => Some(report.one_grade_error()),
            _ => Some(report.two_grade_error()),
        }
    }

    pub fn add_reference(&mut self, grade: f32, indices: Vec<f32>) -> Result<()> {
        ensure!((0.0..=100.0).contains(&grade), "the grade has to be between 0 and 100 %");
        self.calibration.references.push(Reference { grade, indices });
        self.calibration.save(&self.calibration_path)
    }

    pub fn remove_reference(&mut self, position: usize) -> Result<()> {
        self.calibration.references.remove(position);
        self.calibration.save(&self.calibration_path)
    }

    pub fn clear_references(&mut self) -> Result<()> {
        self.calibration.references.clear();
        self.calibration.save(&self.calibration_path)
    }

    pub fn estimate(&self, indices: &[f32]) -> Option<f32> {
        self.calibration.estimate(indices, self.model.rigidity())
    }

    pub fn indices(&self, features: &Features) -> Result<Vec<f32>> {
        self.model.indices(&features.with_totals(self.extractor.bands()))
    }

    /// Measures the longest flow of a recording. Returns indices and the duration of the flow in seconds.
    pub fn measure(&self, samples: &[f32]) -> Result<(Vec<f32>, f32)> {
        let features = self.extractor.extract(&condition(samples));
        let region = self.extractor.flow_region(&features);
        ensure!(!region.is_empty(), "the recording contains no grain flow");
        let seconds = frames_to_seconds(region.len());
        ensure!(region.len() >= MIN_FLOW, "the flow of {seconds:.1} s is too short, at least {:.0} s are required", frames_to_seconds(MIN_FLOW).ceil());
        Ok((self.indices(&features.slice(region))?, seconds))
    }

    pub fn measure_file(&self, path: &Path) -> Result<(Vec<f32>, f32)> {
        self.measure(&recording::load(path)?).with_context(|| path.display().to_string())
    }
}
