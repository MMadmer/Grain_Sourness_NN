//! Conversion of the network index into a percentage with the help of reference pours.

use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

/// A pour of grain with a known percentage of impurities measured on the current setup.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reference {
    pub grade: f32,
    /// Index produced by every member of the ensemble.
    pub indices: Vec<f32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Calibration {
    /// Identifier of the model that produced the indices.
    pub model: String,
    pub references: Vec<Reference>,
}

impl Calibration {
    pub fn new(model: &str) -> Self {
        Self { model: model.into(), references: Vec::new() }
    }

    /// Loads the calibration of the given model with a known number of ensemble members; a missing file yields an
    /// empty calibration.
    pub fn load(path: &Path, model: &str, members: usize) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::new(model));
        }
        let text = fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
        let calibration: Self = serde_json::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))?;
        ensure!(calibration.model == model, "{} belongs to another model, the instrument has to be calibrated again", path.display());
        ensure!(calibration.references.iter().all(|r| r.indices.len() == members), "{} is damaged, the instrument has to be calibrated again", path.display());
        Ok(calibration)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        fs::write(path, serde_json::to_string_pretty(self)? + "\n").with_context(|| format!("cannot write {}", path.display()))
    }

    /// Number of different grades among the references.
    pub fn grades(&self) -> usize {
        let mut grades: Vec<f32> = self.references.iter().map(|r| r.grade).collect();
        grades.sort_by(f32::total_cmp);
        grades.dedup();
        grades.len()
    }

    /// Estimates the percentage of impurities; `None` without references.
    ///
    /// The zero level is taken from the references. The sensitivity is a regression slope shrunk towards one by
    /// the rigidity learned in training, therefore a single grade adjusts the zero level only.
    pub fn estimate(&self, indices: &[f32], rigidity: &[f32]) -> Option<f32> {
        if self.references.is_empty() || indices.is_empty() {
            return None;
        }
        let count = self.references.len() as f32;
        let mean_grade = self.references.iter().map(|r| r.grade).sum::<f32>() / count;
        let grades: Vec<f32> = indices
            .iter()
            .zip(rigidity)
            .enumerate()
            .map(|(member, (index, rigidity))| {
                let mean_index = self.references.iter().map(|r| r.indices[member]).sum::<f32>() / count;
                let (mut covariance, mut variance) = (0.0, 0.0);
                for reference in &self.references {
                    let deviation = reference.indices[member] - mean_index;
                    covariance += deviation * (reference.grade - mean_grade) / count;
                    variance += deviation * deviation / count;
                }
                let slope = (rigidity + covariance) / (rigidity + variance);
                mean_grade + slope * (index - mean_index)
            })
            .collect();
        Some((grades.iter().sum::<f32>() / grades.len() as f32).clamp(0.0, 100.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(grade: f32, index: f32) -> Reference {
        Reference { grade, indices: vec![index] }
    }

    #[test]
    fn one_grade_shifts_and_two_grades_scale() {
        let mut calibration = Calibration::default();
        assert_eq!(calibration.estimate(&[1.0], &[0.0]), None);
        calibration.references.push(reference(2.0, 10.0));
        assert_eq!(calibration.estimate(&[11.0], &[1.0]).unwrap(), 3.0);
        calibration.references.push(reference(10.0, 12.0));
        assert!((calibration.estimate(&[11.0], &[0.0]).unwrap() - 6.0).abs() < 1e-5);
        assert!((calibration.estimate(&[10.5], &[0.0]).unwrap() - 4.0).abs() < 1e-5);
        assert_eq!(calibration.grades(), 2);
    }
}
