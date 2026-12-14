//! Labelled recordings described by `manifest.csv`.

use std::{fs, ops::Range, path::Path};

use anyhow::{Context, Result, ensure};
use rayon::prelude::*;

use crate::{
    dsp::{Extractor, Features, condition, frames_to_seconds},
    recording,
};

/// Flows outside of these limits are aborted pours or unattended logging, seconds.
const FLOW_SECONDS: std::ops::RangeInclusive<f32> = 2.0..=12.0;

/// One pour of grain with a known percentage of impurities.
#[derive(Clone, Debug)]
pub struct Pour {
    /// Recordings of one setup share the sensor installation and the measurement day.
    pub setup: String,
    pub grade: f32,
    pub features: Features,
}

struct Entry {
    file: String,
    setup: String,
    grade: f32,
}

/// Loads all graded pours in the order of the manifest, which is chronological.
pub fn load(directory: &Path) -> Result<Vec<Pour>> {
    let path = directory.join("manifest.csv");
    let text = fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    let entries = parse_manifest(&text).with_context(|| format!("cannot parse {}", path.display()))?;
    let extractor = Extractor::default();
    let pours: Vec<Option<Pour>> = entries
        .into_par_iter()
        .map(|entry| {
            let samples = recording::load(&directory.join("recordings").join(&entry.file))?;
            let features = extractor.extract(&condition(&samples));
            let region = extractor.flow_region(&features);
            if !FLOW_SECONDS.contains(&frames_to_seconds(region.len())) {
                eprintln!("{}: skipped, flow of {:.1} s", entry.file, frames_to_seconds(region.len()));
                return Ok(None);
            }
            let features = features.slice(region).with_totals(extractor.bands());
            Ok(Some(Pour { setup: entry.setup, grade: entry.grade, features }))
        })
        .collect::<Result<_>>()?;
    let pours: Vec<Pour> = pours.into_iter().flatten().collect();
    ensure!(!pours.is_empty(), "the data set contains no usable pours");
    Ok(pours)
}

/// Parses `file,setup,grade`; rows without a grade are skipped.
fn parse_manifest(text: &str) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for (number, line) in text.lines().enumerate().skip(1).filter(|(_, line)| !line.trim().is_empty()) {
        let fields: Vec<&str> = line.split(',').map(str::trim).collect();
        let [file, setup, grade] = fields[..] else {
            anyhow::bail!("line {}: expected 3 fields", number + 1);
        };
        if grade.is_empty() {
            continue;
        }
        let grade: f32 = grade.parse().with_context(|| format!("line {}: invalid grade", number + 1))?;
        ensure!((0.0..=100.0).contains(&grade), "line {}: grade out of range", number + 1);
        entries.push(Entry { file: file.into(), setup: setup.into(), grade });
    }
    Ok(entries)
}

/// Names of all setups.
pub fn setups(pours: &[Pour]) -> Vec<String> {
    let mut names: Vec<String> = pours.iter().map(|p| p.setup.clone()).collect();
    names.sort();
    names.dedup();
    names
}

/// Intervals of a chronological sequence of pours in which the grade does not change.
pub fn series(grades: &[f32]) -> Vec<Range<usize>> {
    let mut start = 0;
    grades
        .chunk_by(|a, b| a == b)
        .map(|chunk| {
            start += chunk.len();
            start - chunk.len()..start
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_rows_without_grade_are_skipped() {
        let entries = parse_manifest("file,setup,grade\na.wav,s,\nb.wav,s,4\n").unwrap();
        assert_eq!((entries.len(), entries[0].grade), (1, 4.0));
        assert!(parse_manifest("h\nb.wav,s\n").is_err());
    }

    #[test]
    fn series_are_split_at_changes_of_the_grade() {
        assert_eq!(series(&[2.0, 2.0, 4.0, 2.0]), [0..2, 2..3, 3..4]);
        assert!(series(&[]).is_empty());
    }
}
