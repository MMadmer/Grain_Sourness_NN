//! Continuous measurement of a live signal.

use std::{
    collections::VecDeque,
    fs, mem,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result};

use crate::{
    dsp::{Extractor, FLOW_MAX_GAP, FLOW_TRIM, FRAME, Features, HOP, MIN_FLOW, condition},
    recording::{self, SAMPLE_RATE},
};

/// Samples in a complete block written by `adc_reader`.
const BLOCK: usize = 5024;
const HISTORY: usize = 20 * SAMPLE_RATE as usize;
/// A longer flow is divided into segments of this number of frames (about 12 s, the longest pour used in training).
const SEGMENT: usize = 230;
/// Frames at the end of an unfinished flow that may turn out to be its run-out.
const TAIL: usize = FLOW_MAX_GAP + FLOW_TRIM;

/// Follows the directory in which `adc_reader` stores numbered blocks `thread_N.txt`.
pub struct BlockReader {
    directory: PathBuf,
    next: u64,
    /// Creation time of the latest processed block. It changes when the reader is restarted and numbers blocks anew.
    previous: Option<SystemTime>,
}

impl BlockReader {
    /// Complete blocks that already exist are ignored.
    pub fn new(directory: PathBuf) -> Result<Self> {
        let entries = fs::read_dir(&directory).with_context(|| format!("cannot read {}", directory.display()))?;
        let number = |name: &str| name.strip_prefix("thread_")?.strip_suffix(".txt")?.parse::<u64>().ok();
        let last = entries.flatten().filter_map(|entry| number(entry.file_name().to_str()?)).max();
        let mut reader = Self { directory, next: last.unwrap_or(0), previous: None };
        if reader.next > 0 {
            reader.previous = created(&reader.path(reader.next - 1));
        }
        reader.poll();
        Ok(reader)
    }

    fn path(&self, number: u64) -> PathBuf {
        self.directory.join(format!("thread_{number}.txt"))
    }

    /// Returns samples of all blocks completed since the previous call. The directory may be absent for a moment,
    /// because `adc_reader` recreates it at the start.
    pub fn poll(&mut self) -> Vec<f32> {
        if self.previous.is_some() && created(&self.path(self.next - 1)) != self.previous {
            (self.next, self.previous) = (0, None);
        }
        let mut samples = Vec::new();
        while let Ok(block) = recording::load(&self.path(self.next)) {
            // The newest block may still be being written.
            if block.len() < BLOCK && !self.path(self.next + 1).exists() {
                break;
            }
            samples.extend(block);
            self.previous = created(&self.path(self.next));
            self.next += 1;
        }
        samples
    }
}

fn created(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|metadata| metadata.created()).ok()
}

/// Detects flows in a continuous signal and divides them into segments for measurement.
#[derive(Default)]
pub struct Monitor {
    extractor: Extractor,
    /// Latest samples for display and for the estimation of the converter offset.
    history: VecDeque<f32>,
    /// Samples that have not formed a complete frame yet.
    pending: Vec<f32>,
    is_flowing: bool,
    /// Start-up frames of the current flow that still have to be skipped.
    start_up: usize,
    flow: Vec<f32>,
    /// Frames passed since the latest flow frame.
    gap: usize,
}

impl Monitor {
    pub fn history(&self) -> &VecDeque<f32> {
        &self.history
    }

    pub fn is_flowing(&self) -> bool {
        self.is_flowing
    }

    /// Appends samples to the signal and returns segments completed by them.
    pub fn push(&mut self, samples: &[f32]) -> Vec<Features> {
        samples.chunks(BLOCK).flat_map(|block| self.push_block(block)).collect()
    }

    fn push_block(&mut self, samples: &[f32]) -> Vec<Features> {
        self.history.extend(samples);
        self.history.drain(..self.history.len().saturating_sub(HISTORY));
        self.pending.extend(samples);
        if self.pending.len() < FRAME {
            return Vec::new();
        }

        // Pending samples are the tail of the history, hence both are conditioned with a common offset.
        let conditioned = condition(self.history.make_contiguous());
        let features = self.extractor.extract(&conditioned[conditioned.len() - self.pending.len()..]);
        self.pending.drain(..features.frames * HOP);
        features.rows().filter_map(|row| self.push_frame(row)).collect()
    }

    fn push_frame(&mut self, row: &[f32]) -> Option<Features> {
        if self.extractor.is_flow(row) {
            if !self.is_flowing {
                (self.is_flowing, self.start_up) = (true, FLOW_TRIM);
            }
            self.gap = 0;
        } else if self.is_flowing {
            self.gap += 1;
        } else {
            return None;
        }

        if self.start_up > 0 {
            self.start_up -= 1;
        } else {
            self.flow.extend_from_slice(row);
        }
        if self.gap > FLOW_MAX_GAP {
            let finished = self.segment(self.gap + FLOW_TRIM);
            self.is_flowing = false;
            self.flow.clear();
            finished
        } else if self.flow.len() == (SEGMENT + TAIL) * row.len() {
            let rest = self.flow.split_off(SEGMENT * row.len());
            Some(Features { data: mem::replace(&mut self.flow, rest), frames: SEGMENT, width: row.len() })
        } else {
            None
        }
    }

    fn segment(&self, excluded: usize) -> Option<Features> {
        let width = self.extractor.width();
        let frames = (self.flow.len() / width).checked_sub(excluded)?;
        (frames >= MIN_FLOW).then(|| Features { data: self.flow[..frames * width].to_vec(), frames, width })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(flow: std::ops::Range<usize>, count: usize) -> Vec<f32> {
        let tone = |hz: f32, i: usize| (std::f32::consts::TAU * hz * i as f32 / SAMPLE_RATE as f32).sin();
        let grain = |i: usize| [75.0, 125.0, 175.0].iter().map(|hz| 0.5 * tone(*hz, i)).sum::<f32>();
        (0..count).map(|i| 0.2 * tone(50.0, i) + if flow.contains(&i) { grain(i) } else { 0.0 }).collect()
    }

    #[test]
    fn pour_gives_one_segment_for_any_block_size() {
        let samples = signal(20_000..50_000, 70_000);
        let reference = Monitor::default().push(&samples);
        assert_eq!(reference.len(), 1);
        assert!((100..120).contains(&reference[0].frames), "{}", reference[0].frames);
        for size in [777, BLOCK, 30_000] {
            let mut monitor = Monitor::default();
            let segments: Vec<Features> = samples
                .chunks(size)
                .flat_map(|chunk| monitor.push(chunk))
                .collect();
            assert_eq!((segments.len(), segments[0].frames), (1, reference[0].frames), "{size}");
            assert!(segments[0].data.iter().zip(&reference[0].data).all(|(a, b)| (a - b).abs() < 0.05));
            assert!(!monitor.is_flowing());
        }
    }

    #[test]
    fn continuous_flow_is_divided_into_segments() {
        let mut monitor = Monitor::default();
        let segments = monitor.push(&signal(0..300_000, 300_000));
        assert_eq!(segments.len(), (300_000 / HOP - FLOW_TRIM - TAIL) / SEGMENT);
        assert!(segments.iter().all(|s| s.frames == SEGMENT && s.data.len() == SEGMENT * s.width));
        assert!(monitor.history().len() == HISTORY && monitor.flow.len() <= (SEGMENT + TAIL) * monitor.extractor.width());
    }

    #[test]
    fn reader_follows_blocks_and_restarts() {
        let directory = std::env::temp_dir().join(format!("grain_sourness_blocks_{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        assert!(BlockReader::new(directory.clone()).is_err());
        fs::create_dir_all(&directory).unwrap();
        let write = |number: usize, lines: usize| fs::write(directory.join(format!("thread_{number}.txt")), "0.5\n".repeat(lines)).unwrap();
        write(0, BLOCK);
        let mut reader = BlockReader::new(directory.clone()).unwrap();
        assert!(reader.poll().is_empty());
        write(1, BLOCK);
        write(2, 100);
        assert_eq!(reader.poll().len(), BLOCK);
        write(2, BLOCK);
        assert_eq!(reader.poll().len(), BLOCK);
        assert!(reader.poll().is_empty());

        fs::remove_dir_all(&directory).unwrap();
        assert!(reader.poll().is_empty());
        fs::create_dir_all(&directory).unwrap();
        write(0, BLOCK);
        assert_eq!(reader.poll().len(), BLOCK);

        // The restart happens between two calls and the new numbering passes the old one.
        fs::remove_dir_all(&directory).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        fs::create_dir_all(&directory).unwrap();
        (0..3).for_each(|number| write(number, BLOCK));
        assert_eq!(reader.poll().len(), 3 * BLOCK);
        fs::remove_dir_all(&directory).unwrap();
    }
}
