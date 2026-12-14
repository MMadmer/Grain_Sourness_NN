//! Accuracy on setups that did not take part in training.

use std::fmt;

use anyhow::{Result, ensure};
use burn::tensor::Device;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::{
    calibration::{Calibration, Reference},
    dataset::{Pour, series, setups},
    model::Model,
    train::{Config, Sampler, train},
};

/// Number of reference pours per grade used for the calibration of a held-out setup.
const REFERENCES_PER_GRADE: usize = 3;
/// Number of pours averaged on each side of a position to measure the step of the index.
const STEP_POURS: usize = 4;
/// Series with a constant grade shorter than this are not used to measure the drift.
const DRIFT_SERIES: usize = 10;
const DRAWS: usize = 10_000;
/// The response is considered confirmed if it can be explained by chance with a lower probability.
const SIGNIFICANCE: f32 = 0.01;

/// Mean absolute errors in percentage points. Grades have equal weights regardless of their number of pours.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SetupReport {
    pub setup: String,
    pub grades: Vec<f32>,
    pub pours: usize,
    /// Calibration by one grade, averaged over the choice of the grade.
    pub one_grade_error: f32,
    /// Calibration by the lowest and the highest grades.
    pub two_grade_error: f32,
    /// The same calibration applied to the number of the pour instead of the index. The signal is not used at all.
    pub pour_number_error: f32,
    /// Constant answer equal to the median grade.
    pub constant_error: f32,
}

/// Steps of the index at changes of the grade compared with its behaviour at a constant grade.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Response {
    pub changes: usize,
    /// Changes at which the index moved in the right direction.
    pub correct: usize,
    /// Step of the index per percentage point of the grade; one for an ideal index.
    pub sensitivity: f32,
    /// Probability of an equal or stronger response when steps are taken at random positions.
    pub chance: f32,
    /// Mean growth of the index along a series with a constant grade; zero for an ideal index.
    pub drift: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    pub setups: Vec<SetupReport>,
    pub response: Response,
}

impl Report {
    fn mean(&self, value: impl Fn(&SetupReport) -> f32) -> f32 {
        self.setups.iter().map(value).sum::<f32>() / self.setups.len() as f32
    }

    pub fn one_grade_error(&self) -> f32 {
        self.mean(|s| s.one_grade_error)
    }

    pub fn two_grade_error(&self) -> f32 {
        self.mean(|s| s.two_grade_error)
    }

    /// Returns whether the index demonstrably reacts to the grade rather than to the course of time.
    pub fn is_confirmed(&self) -> bool {
        self.response.sensitivity > 0.0 && self.response.chance < SIGNIFICANCE
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{:<12}{:>6}  {:<14}{:>10}{:>12}{:>13}{:>10}", "setup", "pours", "grades, %", "one grade", "two grades", "pour number", "constant")?;
        let mut row = |name: &str, pours: &str, grades: &str, errors: [f32; 4]| {
            let [one, two, number, constant] = errors;
            writeln!(f, "{name:<12}{pours:>6}  {grades:<14}{one:>10.2}{two:>12.2}{number:>13.2}{constant:>10.2}")
        };
        for s in &self.setups {
            let grades = s.grades.iter().map(f32::to_string).collect::<Vec<_>>().join(" ");
            row(&s.setup, &s.pours.to_string(), &grades, [s.one_grade_error, s.two_grade_error, s.pour_number_error, s.constant_error])?;
        }
        row("mean", "", "", [self.one_grade_error(), self.two_grade_error(), self.mean(|s| s.pour_number_error), self.mean(|s| s.constant_error)])?;

        let Response { changes, correct, sensitivity, chance, drift } = self.response;
        writeln!(f, "\nResponse to changes of the grade: {sensitivity:.2} per percentage point, right direction {correct} of {changes}, probability of chance {chance:.4}")?;
        writeln!(f, "Drift along a series with a constant grade: {drift:+.2}")?;
        let verdict = if self.is_confirmed() { "confirmed" } else { "NOT confirmed, the model must not be used for measurements" };
        write!(f, "Sensitivity to impurities: {verdict}")
    }
}

/// Trains `members` networks for every setup with several grades while the setup itself is hidden from them.
pub fn cross_validate(pours: &[Pour], bands: usize, members: usize, config: &Config, device: &Device, progress: impl FnMut(usize, f32)) -> Result<Report> {
    let names: Vec<String> = setups(pours).into_iter().filter(|name| distinct(pours.iter().filter(|p| p.setup == *name).map(|p| p.grade)).len() > 1).collect();
    ensure!(names.len() > 1, "cross-validation requires at least two setups with several grades");
    let held_out: Vec<Option<&str>> = names.iter().flat_map(|name| std::iter::repeat_n(Some(name.as_str()), members)).collect();
    let (network, shape) = train(pours, bands, &held_out, config, device, progress)?;
    let model = Model::from_network(network, shape, None)?;

    let measured: Vec<Vec<Reference>> = (0..names.len())
        .map(|i| {
            pours
                .par_iter()
                .filter(|pour| pour.setup == names[i])
                .map(|pour| Ok(Reference { grade: pour.grade, indices: model.indices(&pour.features)?[i * members..(i + 1) * members].to_vec() }))
                .collect()
        })
        .collect::<Result<_>>()?;
    let setups: Vec<SetupReport> = names.iter().zip(&measured).enumerate().filter_map(|(i, (name, own))| assess(name, own, &model.rigidity()[i * members..(i + 1) * members])).collect();
    ensure!(!setups.is_empty(), "every setup requires more pours than its calibration");
    Ok(Report { setups, response: response(&measured) })
}

fn distinct(grades: impl Iterator<Item = f32>) -> Vec<f32> {
    let mut grades: Vec<f32> = grades.collect();
    grades.sort_by(f32::total_cmp);
    grades.dedup();
    grades
}

/// Returns `None` if no pours remain after the calibration.
fn assess(setup: &str, measured: &[Reference], rigidity: &[f32]) -> Option<SetupReport> {
    let grades = distinct(measured.iter().map(|m| m.grade));
    let references = |grade: f32| -> Vec<usize> {
        let own: Vec<usize> = (0..measured.len()).filter(|i| measured[*i].grade == grade).collect();
        let count = if own.len() > REFERENCES_PER_GRADE { REFERENCES_PER_GRADE } else { 1 };
        own[..count].to_vec()
    };
    // Reference pours are always excluded from the estimation of the error.
    let error = |selected: &[usize], answer: &dyn Fn(usize) -> f32| {
        let errors: Vec<f32> = grades
            .iter()
            .filter_map(|grade| {
                let rest: Vec<f32> = (0..measured.len()).filter(|i| measured[*i].grade == *grade && !selected.contains(i)).map(|i| (answer(i) - grade).abs()).collect();
                (!rest.is_empty()).then(|| rest.iter().sum::<f32>() / rest.len() as f32)
            })
            .collect();
        (!errors.is_empty()).then(|| errors.iter().sum::<f32>() / errors.len() as f32)
    };
    let calibrated = |selected: &[usize], indices: &dyn Fn(usize) -> Vec<f32>, rigidity: &[f32]| {
        let references = selected.iter().map(|i| Reference { grade: measured[*i].grade, indices: indices(*i) }).collect();
        let calibration = Calibration { model: String::new(), references };
        error(selected, &|i| calibration.estimate(&indices(i), rigidity).expect("references are present"))
    };
    let network = |i: usize| measured[i].indices.clone();

    let both = [references(grades[0]), references(grades[grades.len() - 1])].concat();
    let one_grade_errors = grades.iter().map(|grade| calibrated(&references(*grade), &network, rigidity)).collect::<Option<Vec<f32>>>()?;
    Some(SetupReport {
        setup: setup.into(),
        pours: measured.len(),
        one_grade_error: one_grade_errors.iter().sum::<f32>() / grades.len() as f32,
        two_grade_error: calibrated(&both, &network, rigidity)?,
        pour_number_error: calibrated(&both, &|i| vec![i as f32], &[0.0])?,
        constant_error: error(&both, &|_| grades[grades.len() / 2])?,
        grades,
    })
}

/// Measures steps of the ensemble index in chronological sequences of pours.
fn response(measured: &[Vec<Reference>]) -> Response {
    struct Step {
        grade: f32,
        index: f32,
        /// Inverse variance of the step for the unit variance of a single pour.
        weight: f32,
    }
    let (mut steps, mut drifts) = (Vec::new(), Vec::new());
    for setup in measured {
        let grades: Vec<f32> = setup.iter().map(|m| m.grade).collect();
        let indices: Vec<f32> = setup.iter().map(|m| m.indices.iter().sum::<f32>() / m.indices.len() as f32).collect();
        let mean = |range: std::ops::Range<usize>| indices[range.clone()].iter().sum::<f32>() / range.len() as f32;
        let series = series(&grades);
        let series_of = |pour: usize| series.iter().find(|s| s.contains(&pour)).expect("every pour belongs to a series");
        steps.extend((1..setup.len()).map(|middle| {
            let before = series_of(middle - 1).start.max(middle.saturating_sub(STEP_POURS))..middle;
            let after = middle..series_of(middle).end.min(middle + STEP_POURS);
            let weight = 1.0 / (1.0 / before.len() as f32 + 1.0 / after.len() as f32);
            Step { grade: grades[middle] - grades[middle - 1], index: mean(after) - mean(before), weight }
        }));
        drifts.extend(series.iter().filter(|s| s.len() >= DRIFT_SERIES).map(|s| mean(s.end - STEP_POURS..s.end) - mean(s.start..s.start + STEP_POURS)));
    }

    let changes: Vec<&Step> = steps.iter().filter(|s| s.grade != 0.0).collect();
    let total: f32 = changes.iter().map(|s| s.weight * s.grade * s.index).sum();
    let mut sampler = Sampler(0);
    let stronger = (0..DRAWS)
        .filter(|_| {
            let random = changes.iter().map(|s| {
                let other = sampler.pick(&steps);
                s.weight.sqrt() * s.grade * other.weight.sqrt() * other.index
            });
            random.sum::<f32>() >= total
        })
        .count();
    Response {
        changes: changes.len(),
        correct: changes.iter().filter(|s| s.grade * s.index > 0.0).count(),
        sensitivity: total / changes.iter().map(|s| s.weight * s.grade * s.grade).sum::<f32>(),
        chance: (stronger + 1) as f32 / (DRAWS + 1) as f32,
        drift: drifts.iter().sum::<f32>() / drifts.len().max(1) as f32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pours(index: impl Fn(usize, f32) -> f32) -> Vec<Reference> {
        (0..40).map(|i| (i, (i / 10 * 2) as f32)).map(|(i, grade)| Reference { grade, indices: vec![index(i, grade)] }).collect()
    }

    #[test]
    fn ideal_index_is_confirmed() {
        let ideal = pours(|i, grade| 7.0 + grade + (i * 7 % 5) as f32 * 0.1);
        let report = assess("s", &ideal, &[1e-6]).unwrap();
        assert!(report.two_grade_error < 0.3 && report.constant_error > 1.0);
        let response = response(&[ideal.clone(), ideal]);
        assert!(response.chance < 0.001 && (response.sensitivity - 1.0).abs() < 0.1 && response.drift.abs() < 0.3, "{response:?}");
    }

    #[test]
    fn drift_is_not_taken_for_a_response() {
        let drift = pours(|i, _| i as f32 * 0.2 + (i * 7 % 5) as f32 * 0.1);
        let report = assess("s", &drift, &[1e-6]).unwrap();
        assert!(report.two_grade_error < report.constant_error && report.pour_number_error < report.constant_error);
        let response = response(&[drift.clone(), drift]);
        assert!(response.chance > 0.05 && response.drift > 1.0, "{response:?}");
    }

    #[test]
    fn setup_without_test_pours_is_skipped() {
        let measured = [0.0, 10.0].map(|grade| Reference { grade, indices: vec![grade] });
        assert!(assess("s", &measured, &[1.0]).is_none());
    }
}
