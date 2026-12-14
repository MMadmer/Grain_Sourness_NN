//! End-to-end checks on synthetic signals.

use burn::tensor::Device;
use grain_sourness::{
    dataset::Pour,
    dsp::{Extractor, condition},
    evaluate::{Report, cross_validate},
    instrument::Instrument,
    model::Model,
    train::{Config, train},
};

/// Mains hum with an interval of flow. The grade changes the spectrum of the flow, the gain its level.
fn recording(grade: f32, gain: f32, seed: u32) -> Vec<f32> {
    let mut state = seed.wrapping_mul(0x9E37_79B9) | 1;
    let mut smooth = 0.0;
    (0..40_000)
        .map(|i| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let white = state as f32 / u32::MAX as f32 - 0.5;
            smooth += 0.1 * (white - smooth);
            let hum = 0.1 * (std::f32::consts::TAU * 50.0 * i as f32 / 5000.0).sin();
            let flow = if (10_000..32_000).contains(&i) { gain * (3.0 * smooth * (1.0 + 0.15 * grade) + 0.3 * white) } else { 0.0 };
            0.3 + hum + flow
        })
        .collect()
}

/// Three setups, in each of which the grade grows with time and the sensitivity of the sensor drifts upwards.
/// The actual impurities are `effect` times the declared grade.
fn pours(effect: f32) -> (Vec<Pour>, usize) {
    let extractor = Extractor::default();
    let mut pours = Vec::new();
    for (setup, gain) in [("a", 1.0), ("b", 1.3), ("c", 0.8)] {
        for i in 0..40 {
            let grade = (i / 10 * 2) as f32;
            let drift = 1.0 + 0.01 * i as f32;
            let features = extractor.extract(&condition(&recording(effect * grade, gain * drift, 1000 + pours.len() as u32)));
            let region = extractor.flow_region(&features);
            assert!((60..=90).contains(&region.len()), "{region:?}");
            pours.push(Pour { setup: setup.into(), grade, features: features.slice(region).with_totals(extractor.bands()) });
        }
    }
    (pours, extractor.bands())
}

fn validate(effect: f32) -> Report {
    let (pours, bands) = pours(effect);
    let config = Config { steps: 150, ..Default::default() };
    cross_validate(&pours, bands, 1, &config, &Device::flex(), |_, _| {}).unwrap()
}

#[test]
fn impurities_are_recognised_despite_the_drift() {
    let report = validate(1.0);
    assert_eq!(report.setups.len(), 3);
    assert!(report.is_confirmed() && report.response.sensitivity > 0.5, "{report}");
    assert!(report.setups.iter().all(|s| s.two_grade_error < 0.5 * s.constant_error), "{report}");
}

#[test]
fn drift_alone_does_not_confirm_the_model() {
    let report = validate(0.0);
    assert!(!report.is_confirmed(), "{report}");
}

#[test]
fn saved_model_gives_identical_results() {
    let (pours, bands) = pours(1.0);
    let (network, shape) = train(&pours, bands, &[None, None], &Config { steps: 3, ..Default::default() }, &Device::flex(), |_, _| {}).unwrap();
    let model = Model::from_network(network, shape, None).unwrap();
    let path = std::env::temp_dir().join(format!("grain_sourness_model_{}", std::process::id()));
    model.save(&path).unwrap();
    let loaded = Model::load(&path).unwrap();
    for extension in ["bpk", "json"] {
        std::fs::remove_file(path.with_extension(extension)).unwrap();
    }
    assert_eq!(loaded.identifier(), model.identifier());
    assert_eq!(loaded.indices(&pours[0].features).unwrap(), model.indices(&pours[0].features).unwrap());
}

#[test]
fn built_in_model_is_calibrated_and_measures() {
    let path = std::env::temp_dir().join(format!("grain_sourness_calibration_{}.json", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut instrument = Instrument::new(Model::embedded().unwrap(), path.clone()).unwrap();
    let (indices, seconds) = instrument.measure(&recording(4.0, 1.0, 7)).unwrap();
    assert!(indices.iter().all(|i| i.is_finite()) && (seconds - 4.4).abs() < 0.5, "{seconds}");
    assert_eq!(instrument.estimate(&indices), None);
    instrument.add_reference(4.0, indices.clone()).unwrap();
    let restored = Instrument::new(Model::embedded().unwrap(), path.clone()).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!((restored.estimate(&indices).unwrap() - 4.0).abs() < 1e-3);
    assert!(instrument.measure(&vec![0.3; 20_000]).is_err());
}
