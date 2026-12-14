//! Conversion of a raw voltage signal into the frame features consumed by the network.

use std::{ops::Range, sync::Arc};

use rayon::prelude::*;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex, num_complex::Complex32};

use crate::recording::SAMPLE_RATE;

pub const FRAME: usize = 1024;
pub const HOP: usize = 256;

/// Electrical discharges exceed this level, whereas part of the recordings saturates at 2.57 V.
const CLIP_VOLTS: f32 = 2.5;
const BAND_EDGES: usize = 29;
const BAND_LIMITS_HZ: (f32, f32) = (8.0, 2450.0);
const MAINS_HZ: f32 = 50.0;
/// Half-width of the main lobe of the Hann window, bins.
const WINDOW_LEAKAGE: usize = 2;

const SHAPE_BANDS_HZ: [(f32, f32); 4] = [(4.0, 30.0), (30.0, 200.0), (200.0, 1000.0), (1000.0, 2450.0)];
const SHAPE_STATS: usize = 3;
const TOTAL_GROUPS: usize = 4;

/// Mains-free frequencies that are silent without grain and rise by several orders of magnitude when it flows.
const FLOW_BAND_HZ: (f32, f32) = (60.0, 180.0);
const FLOW_LEVEL: f32 = -5.0;
/// Shortest flow that can be measured, frames (about 2 s). Training uses excerpts of this length.
pub const MIN_FLOW: usize = 40;
/// Interruptions shorter than this number of frames do not split a flow.
pub const FLOW_MAX_GAP: usize = 10;
/// Frames at the edges of a flow contain its start-up and run-out.
pub const FLOW_TRIM: usize = 3;

/// Frame features in row-major order: `frames × features`.
#[derive(Clone, Debug, Default)]
pub struct Features {
    pub data: Vec<f32>,
    pub frames: usize,
    pub width: usize,
}

impl Features {
    pub fn rows(&self) -> impl Iterator<Item = &[f32]> {
        self.data.chunks_exact(self.width.max(1))
    }

    /// Copies a range of frames.
    pub fn slice(&self, range: Range<usize>) -> Self {
        let data = self.data[range.start * self.width..range.end * self.width].to_vec();
        Self { data, frames: range.len(), width: self.width }
    }

    /// Appends properties of the whole flow to every frame: the total amplitude in wide groups of the given number of
    /// band levels and the duration. They are comparable only between pours of the same mass.
    pub fn with_totals(&self, bands: usize) -> Self {
        let amplitude = |levels: &[f32]| levels.iter().map(|level| level.exp()).sum::<f32>().sqrt();
        let mut totals: Vec<f32> = (0..TOTAL_GROUPS)
            .map(|group| group * bands / TOTAL_GROUPS..(group + 1) * bands / TOTAL_GROUPS)
            .map(|range| self.rows().map(|row| amplitude(&row[range.clone()])).sum::<f32>().ln())
            .collect();
        totals.push((self.frames as f32).ln());
        let data = self.rows().flat_map(|row| row.iter().chain(&totals).copied()).collect();
        Self { data, frames: self.frames, width: self.width + totals.len() }
    }
}

/// Number of seconds covered by the given number of frames.
pub fn frames_to_seconds(frames: usize) -> f32 {
    if frames == 0 { 0.0 } else { ((frames - 1) * HOP + FRAME) as f32 / SAMPLE_RATE as f32 }
}

/// Removes the converter offset and limits discharge spikes.
pub fn condition(samples: &[f32]) -> Vec<f32> {
    let offset = median(samples);
    samples.iter().map(|v| (v - offset).clamp(-CLIP_VOLTS, CLIP_VOLTS)).collect()
}

fn median(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    let middle = sorted.len() / 2;
    *sorted.select_nth_unstable_by(middle, f32::total_cmp).1
}

/// Splits a signal into overlapping frames and describes each frame by band levels and waveform shape.
pub struct Extractor {
    forward: Arc<dyn RealToComplex<f32>>,
    inverse: Arc<dyn ComplexToReal<f32>>,
    window: Vec<f32>,
    bands: Vec<Vec<usize>>,
    shape_bins: [Range<usize>; SHAPE_BANDS_HZ.len()],
    flow_bands: Range<usize>,
}

impl Default for Extractor {
    fn default() -> Self {
        let mut planner = RealFftPlanner::new();
        let bands = log_bands();
        let centre = |band: &Vec<usize>| band.iter().map(|b| bin_hz(*b)).sum::<f32>() / band.len() as f32;
        let inside = |band: &Vec<usize>| (FLOW_BAND_HZ.0..FLOW_BAND_HZ.1).contains(&centre(band));
        let first = bands.iter().position(inside).expect("the flow band is covered");
        let count = bands.iter().filter(|band| inside(band)).count();
        let window = (0..FRAME)
            .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / (FRAME - 1) as f32).cos())
            .collect();
        Self {
            forward: planner.plan_fft_forward(FRAME),
            inverse: planner.plan_fft_inverse(FRAME),
            window,
            bands,
            shape_bins: SHAPE_BANDS_HZ.map(|(low, high)| bins_between(low, high)),
            flow_bands: first..first + count,
        }
    }
}

fn bin_hz(bin: usize) -> f32 {
    bin as f32 * SAMPLE_RATE as f32 / FRAME as f32
}

fn bins_between(low: f32, high: f32) -> Range<usize> {
    let first = (0..=FRAME / 2).find(|b| bin_hz(*b) >= low).unwrap_or(FRAME / 2);
    let last = (first..=FRAME / 2).find(|b| bin_hz(*b) >= high).unwrap_or(FRAME / 2 + 1);
    first..last
}

/// Geometric frequency bands without the mains frequency and its harmonics.
fn log_bands() -> Vec<Vec<usize>> {
    let (low, high) = BAND_LIMITS_HZ;
    let edge = |i: usize| low * (high / low).powf(i as f32 / (BAND_EDGES - 1) as f32);
    let is_mains = |bin: &usize| {
        let harmonic = (bin_hz(*bin) / MAINS_HZ).round().max(1.0);
        (bin_hz(*bin) - harmonic * MAINS_HZ).abs() < bin_hz(WINDOW_LEAKAGE)
    };
    let mut bands: Vec<Vec<usize>> = (1..BAND_EDGES)
        .map(|i| {
            let bins = bins_between(edge(i - 1), edge(i));
            if bins.is_empty() { vec![((edge(i - 1) * edge(i)).sqrt() / bin_hz(1)).round() as usize] } else { bins.collect() }
        })
        .map(|bins| bins.into_iter().filter(|bin| !is_mains(bin)).collect())
        .filter(|bins: &Vec<usize>| !bins.is_empty())
        .collect();
    bands.dedup();
    bands
}

impl Extractor {
    /// Number of band levels at the beginning of every feature row.
    pub fn bands(&self) -> usize {
        self.bands.len()
    }

    /// Number of features per frame.
    pub fn width(&self) -> usize {
        self.bands.len() + SHAPE_BANDS_HZ.len() * SHAPE_STATS
    }

    /// Extracts features from a conditioned signal.
    pub fn extract(&self, samples: &[f32]) -> Features {
        let frames = if samples.len() < FRAME { 0 } else { (samples.len() - FRAME) / HOP + 1 };
        let data = (0..frames).into_par_iter().flat_map_iter(|i| self.frame(&samples[i * HOP..i * HOP + FRAME])).collect();
        Features { data, frames, width: self.width() }
    }

    /// Returns whether grain is flowing during the frame.
    pub fn is_flow(&self, row: &[f32]) -> bool {
        let levels = &row[self.flow_bands.clone()];
        levels.iter().sum::<f32>() / levels.len() as f32 > FLOW_LEVEL
    }

    /// Finds the longest run of flow frames without its edges.
    pub fn flow_region(&self, features: &Features) -> Range<usize> {
        let (mut best, mut current) = (0..0, 0..0);
        for (i, _) in features.rows().enumerate().filter(|(_, row)| self.is_flow(row)) {
            if current.is_empty() || i - current.end > FLOW_MAX_GAP {
                current = i..i;
            }
            current.end = i + 1;
            if current.len() > best.len() {
                best = current.clone();
            }
        }
        if best.len() <= 2 * FLOW_TRIM { 0..0 } else { best.start + FLOW_TRIM..best.end - FLOW_TRIM }
    }

    fn frame(&self, samples: &[f32]) -> Vec<f32> {
        let mean = samples.iter().sum::<f32>() / FRAME as f32;
        let centred: Vec<f32> = samples.iter().map(|v| v - mean).collect();
        let mut windowed: Vec<f32> = centred.iter().zip(&self.window).map(|(v, w)| v * w).collect();
        let mut spectrum = self.forward.make_output_vec();
        self.forward.process(&mut windowed, &mut spectrum).expect("buffer sizes match the plan");

        let mut row = Vec::with_capacity(self.width());
        for band in &self.bands {
            let power = band.iter().map(|b| spectrum[*b].norm_sqr()).sum::<f32>() / (FRAME * band.len()) as f32;
            row.push((power + 1e-6).ln());
        }

        // The waveform shape is measured on band-passed frames without the analysis window.
        let mut raw = centred;
        self.forward.process(&mut raw, &mut spectrum).expect("buffer sizes match the plan");
        let mut filtered = self.inverse.make_output_vec();
        for bins in &self.shape_bins {
            let mut band = vec![Complex32::ZERO; spectrum.len()];
            band[bins.clone()].copy_from_slice(&spectrum[bins.clone()]);
            self.inverse.process(&mut band, &mut filtered).expect("buffer sizes match the plan");
            row.extend(shape(&filtered));
        }
        row
    }
}

/// Log-kurtosis, skewness and log of the mean absolute value of a zero-mean signal scaled to unit variance.
fn shape(signal: &[f32]) -> [f32; SHAPE_STATS] {
    let count = signal.len() as f32;
    let deviation = (signal.iter().map(|v| v * v).sum::<f32>() / count).sqrt().max(1e-9);
    let (mut fourth, mut third, mut absolute) = (0.0, 0.0, 0.0);
    for v in signal.iter().map(|v| v / deviation) {
        let square = v * v;
        fourth += square * square;
        third += square * v;
        absolute += v.abs();
    }
    [(fourth / count).max(1e-6).ln(), third / count, (absolute / count).max(1e-6).ln()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f32, amplitude: f32, count: usize) -> Vec<f32> {
        (0..count).map(|i| amplitude * (std::f32::consts::TAU * hz * i as f32 / SAMPLE_RATE as f32).sin()).collect()
    }

    #[test]
    fn totals_grow_with_the_duration() {
        let totals = |frames: usize| {
            let features = Features { data: vec![0.0; frames * 10], frames, width: 10 }.with_totals(8);
            assert_eq!((features.width, features.data.len()), (15, frames * 15));
            features.data[10..15].to_vec()
        };
        assert!(totals(80).iter().zip(totals(40)).all(|(long, short)| (long - short - 2f32.ln()).abs() < 1e-4));
    }

    #[test]
    fn flow_region_covers_only_the_flow() {
        let hum = tone(50.0, 0.3, 40_000);
        let mut signal = hum;
        for hz in [75.0, 125.0, 175.0] {
            tone(hz, 0.5, 20_000).iter().zip(&mut signal[10_000..]).for_each(|(v, s)| *s += v);
        }
        let extractor = Extractor::default();
        let region = extractor.flow_region(&extractor.extract(&signal));
        let seconds = frames_to_seconds(region.len());
        assert!(region.start.abs_diff(10_000 / HOP) <= 5 && (seconds - 4.0).abs() < 0.4, "{region:?}");
    }

    #[test]
    fn tone_is_visible_in_its_own_band() {
        let extractor = Extractor::default();
        let features = extractor.extract(&tone(725.0, 1.0, 8192));
        assert_eq!(features.data.len(), features.frames * extractor.width());
        let row = &features.data[..extractor.bands()];
        let loudest = (0..row.len()).max_by(|a, b| row[*a].total_cmp(&row[*b])).unwrap();
        assert!(extractor.bands[loudest].iter().any(|b| (bin_hz(*b) - 725.0).abs() < 5.0));
    }

    #[test]
    fn conditioning_removes_offset_and_spikes() {
        let mut signal = vec![-0.31; 101];
        signal[50] = 10.0;
        let out = condition(&signal);
        assert_eq!((out[0], out[50]), (0.0, CLIP_VOLTS));
    }
}
