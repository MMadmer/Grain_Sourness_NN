//! Reading of sensor recordings.

use std::{fs, path::Path};

use anyhow::{Context, Result, bail, ensure};

/// Sampling rate of the E14-440 converter used for every recording, Hz.
pub const SAMPLE_RATE: u32 = 5000;
/// Scale of WAV files, volts.
const VOLTS_PER_COUNT: f32 = 1e-4;

/// Loads a WAV or text recording in volts.
pub fn load(path: &Path) -> Result<Vec<f32>> {
    let bytes = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let samples = if bytes.starts_with(b"RIFF") {
        parse_wav(&bytes).map(|counts| counts.into_iter().map(|c| f32::from(c) * VOLTS_PER_COUNT).collect())
    } else {
        parse_text(&bytes)
    };
    samples.with_context(|| format!("cannot parse {}", path.display()))
}

/// Parses one-column (`volts`) and two-column (`seconds volts`) text, skipping any instrument header.
pub fn parse_text(bytes: &[u8]) -> Result<Vec<f32>> {
    // LGraph headers use the Windows-1251 encoding, therefore the conversion has to be lossy.
    let text = String::from_utf8_lossy(bytes);
    let rows: Vec<(Option<f32>, f32)> = text.lines().filter_map(parse_line).collect();
    ensure!(!rows.is_empty(), "no numeric samples found");
    if let (Some((Some(start), _)), Some((Some(end), _))) = (rows.first(), rows.last())
        && rows.len() > 1
    {
        let rate = (rows.len() - 1) as f32 / (end - start);
        ensure!((rate / SAMPLE_RATE as f32 - 1.0).abs() < 0.01, "expected a sampling rate of {SAMPLE_RATE} Hz, the time column corresponds to {rate:.0} Hz");
    }
    Ok(rows.into_iter().map(|(_, value)| value).collect())
}

/// Returns the optional time and the value.
fn parse_line(line: &str) -> Option<(Option<f32>, f32)> {
    let mut fields = line.split_ascii_whitespace();
    let first: f32 = fields.next()?.parse().ok()?;
    let row = match fields.next() {
        Some(second) => (Some(first), second.parse().ok()?),
        None => (None, first),
    };
    (fields.next().is_none() && row.1.is_finite()).then_some(row)
}

fn parse_wav(bytes: &[u8]) -> Result<Vec<i16>> {
    ensure!(bytes.len() >= 12 && &bytes[8..12] == b"WAVE", "not a WAVE file");
    let mut offset = 12;
    let mut format_checked = false;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into()?) as usize;
        let body = bytes.get(offset + 8..offset + 8 + size).context("truncated chunk")?;
        match id {
            b"fmt " => {
                ensure!(size >= 16, "invalid format chunk");
                let field = |at: usize| u16::from_le_bytes([body[at], body[at + 1]]);
                let rate = u32::from_le_bytes(body[4..8].try_into()?);
                ensure!(
                    field(0) == 1 && field(2) == 1 && field(14) == 16 && rate == SAMPLE_RATE,
                    "expected mono 16-bit PCM at {SAMPLE_RATE} Hz"
                );
                format_checked = true;
            }
            b"data" => {
                ensure!(format_checked, "data chunk precedes the format chunk");
                return Ok(body.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect());
            }
            _ => {}
        }
        offset += 8 + size + size % 2;
    }
    bail!("no data chunk")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_formats_are_supported() {
        let lgraph = b"Module: E-14-440\r\nNumber Of Channels : 1\r\n Ch  1\r\n\r\n   0.0000   -0.001\r\n   0.0002   0.015\r\n";
        assert_eq!(parse_text(lgraph).unwrap(), [-0.001, 0.015]);
        assert_eq!(parse_text(b"-0.3131\r\n0.5\r\n").unwrap(), [-0.3131, 0.5]);
        assert!(parse_text(b"no samples here\n").is_err());
    }

    #[test]
    fn sampling_rate_of_the_time_column_is_checked() {
        let text = |step: f32| (0..100).map(|i| format!("{:.4} 0.5\n", i as f32 * step)).collect::<String>();
        assert_eq!(parse_text(text(0.0002).as_bytes()).unwrap().len(), 100);
        assert!(parse_text(text(0.0001).as_bytes()).is_err());
    }

    #[test]
    fn wav_samples_are_scaled_to_volts() {
        let counts = [0i16, 1, -15_000, i16::MAX];
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        bytes.extend(16u32.to_le_bytes());
        bytes.extend([1u16, 1].iter().flat_map(|v| v.to_le_bytes()));
        bytes.extend([SAMPLE_RATE, SAMPLE_RATE * 2].iter().flat_map(|v| v.to_le_bytes()));
        bytes.extend([2u16, 16].iter().flat_map(|v| v.to_le_bytes()));
        bytes.extend(b"data");
        bytes.extend((counts.len() as u32 * 2).to_le_bytes());
        bytes.extend(counts.iter().flat_map(|v| v.to_le_bytes()));
        assert_eq!(parse_wav(&bytes).unwrap(), counts);
        bytes[24] += 1;
        assert!(parse_wav(&bytes).is_err());
    }
}
