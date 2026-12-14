//! Episodic training.
//!
//! An episode imitates the use of the instrument: several reference pours calibrate the index, after which other pours
//! of the same setup have to be estimated. Setups are never mixed inside an episode, hence the network is forced to
//! learn features that keep their meaning when the sensor installation changes.
//!
//! The grade usually grows in the course of a measurement day, which makes a slow drift of the sensor a tempting
//! substitute for the grade. Therefore an episode covers only neighbouring pours, either around a change of the grade or
//! inside a series with a constant grade, and a part of the loss disregards any linear trend of the index.

use std::ops::Range;

use anyhow::{Result, ensure};
use burn::{
    module::Module,
    optim::{AdamWConfig, GradientsParams},
    tensor::{Device, Distribution, Int, Tensor, TensorData},
};

use crate::{
    dataset::{Pour, series, setups},
    dsp::MIN_FLOW,
    model::{Network, Shape},
};

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub hidden: usize,
    pub embedding: usize,
    pub steps: usize,
    pub learning_rate: f64,
    pub weight_decay: f32,
    pub dropout: f64,
    /// Deviation of a random smooth equaliser common to all pours of an episode, in deviations of a feature.
    pub equaliser: f64,
    /// Deviation of noise added to normalised features.
    pub noise: f64,
    pub seed: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self { hidden: 24, embedding: 12, steps: 600, learning_rate: 4e-3, weight_decay: 0.05, dropout: 0.2, equaliser: 0.15, noise: 0.15, seed: 1 }
    }
}

const EPISODES: usize = 4;
const REFERENCES: usize = 6;
const QUERIES: usize = 24;
/// Number of pours on each side of the middle of an episode.
const REACH: usize = 12;
/// Shortest series with a constant grade that is used for episodes of its own.
const MIN_SERIES: usize = 8;
/// Length of a random excerpt of a pour, frames.
const EXCERPT: usize = MIN_FLOW;
const EQUALISER_KNOTS: usize = 6;
const WARM_UP: f64 = 0.3;

/// Deterministic generator (SplitMix64) for the composition of episodes.
pub(crate) struct Sampler(pub u64);

impl Sampler {
    pub fn below(&mut self, bound: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % bound as u64) as usize
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// Neighbouring pours before and after a certain moment.
struct Window {
    before: Vec<usize>,
    after: Vec<usize>,
}

#[derive(Default)]
struct Windows {
    /// Windows around changes of the grade, grouped by setup.
    changes: Vec<Vec<Window>>,
    /// Windows with a constant grade, grouped by series.
    constant: Vec<Vec<Window>>,
}

/// Trains one ensemble member per element of `held_out`; pours of the named setup are excluded from its training.
pub fn train(pours: &[Pour], bands: usize, held_out: &[Option<&str>], config: &Config, device: &Device, mut progress: impl FnMut(usize, f32)) -> Result<(Network, Shape)> {
    ensure!(!pours.is_empty() && !held_out.is_empty(), "nothing to train");
    let features = pours[0].features.width;
    let members = held_out.len();
    let shape = Shape { members, features, hidden: config.hidden, embedding: config.embedding };
    let device = device.clone().autodiff();
    let plain = device.clone().inner();
    device.seed(config.seed);

    let windows: Vec<Windows> = held_out.iter().map(|name| split(pours, *name)).collect();
    ensure!(windows.iter().all(|w| !w.changes.is_empty()), "training requires a setup with several grades");
    let (mean, deviation) = normalisation(pours, held_out, features);
    let mut network = Network::new(shape, &device).with_normalisation(mean, deviation);
    let mut optimizer = AdamWConfig::new().with_weight_decay(config.weight_decay).init();

    let mut starts = Vec::with_capacity(pours.len());
    let mut data = Vec::new();
    for pour in pours {
        starts.push(data.len() / features);
        data.extend_from_slice(&pour.features.data);
    }
    let frames = Tensor::<2>::from_data(TensorData::new(data.clone(), [data.len() / features, features]), &plain);
    let knots = equaliser_basis(bands, features, &plain);

    // The normalisation is constant during training.
    let normaliser = network.valid();

    const PER_EPISODE: usize = REFERENCES + QUERIES;
    let batch = EPISODES * PER_EPISODE;
    let mut sampler = Sampler(config.seed);
    for step in 0..config.steps {
        let mut grades = Vec::with_capacity(members * batch);
        let mut order = Vec::with_capacity(members * EPISODES * QUERIES);
        let mut selection = Vec::with_capacity(members * batch * EXCERPT);
        for windows in &windows {
            for _ in 0..EPISODES {
                let selected = episode(windows, &mut sampler);
                order.extend(selected[REFERENCES..].iter().map(|i| *i as f32));
                for index in selected {
                    let pour = &pours[index];
                    grades.push(pour.grade);
                    let length = pour.features.frames;
                    let offset = sampler.below(length.saturating_sub(EXCERPT) + 1);
                    selection.extend((0..EXCERPT).map(|t| (starts[index] + (offset + t) % length) as i32));
                }
            }
        }

        let selection = Tensor::<1, Int>::from_data(TensorData::new(selection, [members * batch * EXCERPT]), &plain);
        let input = frames.clone().select(0, selection).reshape([members, batch * EXCERPT, features]);
        let input = normaliser.normalise(input);
        let equaliser = Tensor::<2>::random([members * EPISODES, EQUALISER_KNOTS], Distribution::Normal(0.0, config.equaliser), &plain).matmul(knots.clone());
        let equaliser = equaliser.reshape([members, EPISODES, 1, features]).repeat_dim(2, PER_EPISODE * EXCERPT).reshape([members, batch * EXCERPT, features]);
        let noise = Tensor::random([members, batch * EXCERPT, features], Distribution::Normal(0.0, config.noise), &plain);
        let input = Tensor::from_inner(input + equaliser + noise);

        let index = network.forward(input, batch, config.dropout).reshape([members, EPISODES, PER_EPISODE]);
        let grades = Tensor::<3>::from_data(TensorData::new(grades, [members, EPISODES, PER_EPISODE]), &device);
        let estimated = calibrate(&network, index.clone().narrow(2, 0, REFERENCES), grades.clone().narrow(2, 0, REFERENCES), index.clone().narrow(2, REFERENCES, QUERIES));
        let grades = grades.narrow(2, REFERENCES, QUERIES);
        let order = Tensor::<3>::from_data(TensorData::new(order, [members, EPISODES, QUERIES]), &device);
        let detrended = without_trend(index.narrow(2, REFERENCES, QUERIES) - grades.clone(), order);

        // Members are independent, therefore their mean losses are summed.
        let loss = (huber(estimated - grades) + huber(detrended)) * members as f32;
        if step % 50 == 0 || step + 1 == config.steps {
            progress(step + 1, loss.clone().into_scalar::<f32>() / members as f32);
        }
        let gradients = GradientsParams::from_grads(loss.backward(), &network);
        network = optimizer.step(learning_rate(step, config), network, gradients);
    }
    Ok((network, shape))
}

/// Differentiable counterpart of [`crate::calibration::Calibration::estimate`].
fn calibrate(network: &Network, reference_index: Tensor<3>, reference_grade: Tensor<3>, index: Tensor<3>) -> Tensor<3> {
    let mean_index = reference_index.clone().mean_dim(2);
    let mean_grade = reference_grade.clone().mean_dim(2);
    let deviation = reference_index - mean_index.clone();
    let covariance = (deviation.clone() * (reference_grade - mean_grade.clone())).mean_dim(2);
    let variance = deviation.square().mean_dim(2);
    let rigidity = network.rigidity();
    let members = rigidity.dims()[0];
    let rigidity = rigidity.reshape([members, 1, 1]);
    mean_grade + (rigidity.clone() + covariance) / (rigidity + variance) * (index - mean_index)
}

/// Huber loss with the threshold of one percentage point.
fn huber(error: Tensor<3>) -> Tensor<1> {
    let error = error.abs();
    let near = error.clone().clamp_max(1.0);
    (near.clone().square() * 0.5 + (error - near)).mean()
}

/// Residual of the linear regression of every episode on the order of pours.
fn without_trend(values: Tensor<3>, order: Tensor<3>) -> Tensor<3> {
    let order = order.clone() - order.mean_dim(2);
    let values = values.clone() - values.mean_dim(2);
    let slope = (values.clone() * order.clone()).sum_dim(2) / (order.clone().square().sum_dim(2) + 1.0);
    values - slope * order
}

/// Splits the chronological sequence of pours of every setup into windows; the held-out setup is skipped.
fn split(pours: &[Pour], held_out: Option<&str>) -> Windows {
    let mut windows = Windows::default();
    for setup in setups(pours).iter().filter(|setup| held_out != Some(setup.as_str())) {
        let sequence: Vec<usize> = (0..pours.len()).filter(|i| pours[*i].setup == *setup).collect();
        let grades: Vec<f32> = sequence.iter().map(|i| pours[*i].grade).collect();
        let around = |middle: usize, limits: Range<usize>| Window {
            before: sequence[limits.start.max(middle.saturating_sub(REACH))..middle].to_vec(),
            after: sequence[middle..limits.end.min(middle + REACH)].to_vec(),
        };
        let series = series(&grades);
        if series.len() > 1 {
            windows.changes.push(series[1..].iter().map(|s| around(s.start, 0..sequence.len())).collect());
        }
        let long = series.into_iter().filter(|s| s.len() >= MIN_SERIES);
        windows.constant.extend(long.map(|s| (s.start + MIN_SERIES / 2..=s.end - MIN_SERIES / 2).map(|middle| around(middle, s.clone())).collect()));
    }
    windows
}

/// Selects reference pours from one or both sides of a random window followed by query pours from both sides.
fn episode(windows: &Windows, sampler: &mut Sampler) -> Vec<usize> {
    let groups = if windows.constant.is_empty() || sampler.below(2) == 0 { &windows.changes } else { &windows.constant };
    let group = sampler.pick(groups);
    let window = sampler.pick(group);
    let sides = [&window.before, &window.after];
    let (first, alternation) = (sampler.below(2), sampler.below(2));
    let mut selected: Vec<usize> = (0..REFERENCES).map(|i| *sampler.pick(sides[(first + i * alternation) % 2])).collect();

    // Queries repeat references only if a side has no other pours.
    let free = sides.map(|side| {
        let rest: Vec<usize> = side.iter().copied().filter(|i| !selected.contains(i)).collect();
        if rest.is_empty() { side.clone() } else { rest }
    });
    selected.extend((0..QUERIES).map(|i| *sampler.pick(&free[i % 2])));
    selected
}

fn normalisation(pours: &[Pour], held_out: &[Option<&str>], features: usize) -> (Vec<f32>, Vec<f32>) {
    let (mut means, mut deviations) = (Vec::new(), Vec::new());
    for name in held_out {
        let (mut sum, mut squares, mut count) = (vec![0f64; features], vec![0f64; features], 0f64);
        for row in pours.iter().filter(|p| *name != Some(p.setup.as_str())).flat_map(|p| p.features.rows()) {
            count += 1.0;
            for (i, value) in row.iter().enumerate() {
                sum[i] += f64::from(*value);
                squares[i] += f64::from(*value).powi(2);
            }
        }
        for i in 0..features {
            let mean = sum[i] / count;
            means.push(mean as f32);
            deviations.push((squares[i] / count - mean * mean).max(1e-6).sqrt() as f32);
        }
    }
    (means, deviations)
}

/// Piecewise linear interpolation of the equaliser knots over the band levels; shape features are not affected.
fn equaliser_basis(bands: usize, features: usize, device: &Device) -> Tensor<2> {
    let mut basis = vec![0f32; EQUALISER_KNOTS * features];
    for band in 0..bands {
        let position = band as f32 / (bands - 1) as f32 * (EQUALISER_KNOTS - 1) as f32;
        let knot = (position as usize).min(EQUALISER_KNOTS - 2);
        let share = position - knot as f32;
        basis[knot * features + band] = 1.0 - share;
        basis[(knot + 1) * features + band] = share;
    }
    Tensor::from_data(TensorData::new(basis, [EQUALISER_KNOTS, features]), device)
}

/// One-cycle schedule with cosine segments.
fn learning_rate(step: usize, config: &Config) -> f64 {
    let progress = step as f64 / config.steps as f64;
    let cosine = |from: f64, to: f64, share: f64| to + (from - to) * 0.5 * (1.0 + (std::f64::consts::PI * share).cos());
    let peak = config.learning_rate;
    if progress < WARM_UP { cosine(peak / 25.0, peak, progress / WARM_UP) } else { cosine(peak, peak / 1e4, (progress - WARM_UP) / (1.0 - WARM_UP)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pours(grades: &[(&str, f32)]) -> Vec<Pour> {
        let features = crate::dsp::Features { data: vec![0.0], frames: 1, width: 1 };
        grades.iter().map(|(setup, grade)| Pour { setup: (*setup).into(), grade: *grade, features: features.clone() }).collect()
    }

    #[test]
    fn episodes_stay_inside_one_setup() {
        let sequence: Vec<(&str, f32)> = (0..20).map(|i| ("a", (i / 10) as f32)).chain((0..3).map(|i| ("b", i as f32))).chain((0..9).map(|_| ("c", 0.0))).collect();
        let pours = pours(&sequence);
        let windows = split(&pours, Some("d"));
        assert_eq!((windows.changes.len(), windows.constant.len()), (2, 3));
        let mut sampler = Sampler(7);
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..500 {
            let selected = episode(&windows, &mut sampler);
            assert_eq!(selected.len(), REFERENCES + QUERIES);
            let setup = &pours[selected[0]].setup;
            assert!(selected.iter().all(|i| pours[*i].setup == *setup));
            seen.insert(setup.clone());
        }
        assert_eq!(seen.len(), 3);
        assert!(split(&pours, Some("a")).changes.iter().flatten().all(|w| w.before.iter().all(|i| pours[*i].setup == "b")));
    }

    #[test]
    fn linear_trend_is_removed() {
        let device = Device::flex();
        let order: Vec<f32> = (0..8).map(|i| i as f32).collect();
        let tensor = |values: Vec<f32>| Tensor::<3>::from_data(TensorData::new(values, [1, 1, 8]), &device);
        let rest = |values: Vec<f32>| without_trend(tensor(values), tensor(order.clone())).abs().max().into_scalar::<f32>();
        assert!(rest(order.iter().map(|i| 3.0 * i + 5.0).collect()) < 0.3);
        assert!(rest(order.iter().map(|i| if *i < 4.0 { 0.0 } else { 10.0 }).collect()) > 2.0);
    }
}
