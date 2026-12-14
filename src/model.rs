//! Ensemble of neural networks that map a spectrogram of a grain flow to a scalar impurity index.
//!
//! Members share no weights. They are stored in common tensors with a leading member dimension, so the whole
//! ensemble is trained and evaluated by single batched operations.

use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use burn::{
    module::{Module, Param},
    store::ModuleRecord,
    tensor::{Bytes, Device, Distribution, Tensor, TensorData, activation::gelu, module::conv1d, ops::ConvOptions},
};
use serde::{Deserialize, Serialize};

use crate::{dsp::Features, evaluate::Report};

const KERNEL: usize = 5;
/// Brings the index to the scale of percent at the usual magnitude of weights.
const INDEX_SCALE: f32 = 5.0;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Shape {
    pub members: usize,
    pub features: usize,
    pub hidden: usize,
    pub embedding: usize,
}

#[derive(Module, Debug)]
pub struct Network {
    mean: Param<Tensor<3>>,
    deviation: Param<Tensor<3>>,
    input_weight: Param<Tensor<3>>,
    input_bias: Param<Tensor<3>>,
    temporal_weight: Param<Tensor<3>>,
    mixing_weight: Param<Tensor<3>>,
    mixing_bias: Param<Tensor<3>>,
    embedding_weight: Param<Tensor<3>>,
    embedding_bias: Param<Tensor<3>>,
    index_weight: Param<Tensor<3>>,
    log_rigidity: Param<Tensor<1>>,
}

impl Network {
    pub fn new(shape: Shape, device: &Device) -> Self {
        let Shape { members, features, hidden, embedding } = shape;
        let weight = |dims: [usize; 3], inputs: usize| {
            let spread = 1.0 / (inputs as f64).sqrt();
            Param::from_tensor(Tensor::random(dims, Distribution::Normal(0.0, spread), device))
        };
        let zeros = |dims: [usize; 3]| Param::from_tensor(Tensor::zeros(dims, device));
        Self {
            mean: zeros([members, 1, features]).set_require_grad(false),
            deviation: Param::from_tensor(Tensor::ones([members, 1, features], device)).set_require_grad(false),
            input_weight: weight([members, features, hidden], features),
            input_bias: zeros([members, 1, hidden]),
            temporal_weight: weight([members * hidden, 1, KERNEL], KERNEL),
            mixing_weight: weight([members, hidden, hidden], hidden),
            mixing_bias: zeros([members, 1, hidden]),
            embedding_weight: weight([members, 2 * hidden, embedding], 2 * hidden),
            embedding_bias: zeros([members, 1, embedding]),
            index_weight: weight([members, embedding, 1], embedding),
            log_rigidity: Param::from_tensor(Tensor::ones([members], device)),
        }
    }

    /// Sets the normalisation of inputs, `members × features` values each.
    pub fn with_normalisation(mut self, mean: Vec<f32>, deviation: Vec<f32>) -> Self {
        let dims = self.mean.val().dims();
        let device = self.mean.val().device();
        let tensor = |values| Param::from_tensor(Tensor::from_data(TensorData::new(values, dims), &device)).set_require_grad(false);
        self.mean = tensor(mean);
        self.deviation = tensor(deviation);
        self
    }

    /// Normalises frames shaped `members × frames × features`.
    pub fn normalise(&self, frames: Tensor<3>) -> Tensor<3> {
        (frames - self.mean.val()) / self.deviation.val()
    }

    /// Computes indices shaped `members × batch` for normalised frames shaped `members × (batch · time) × features`.
    pub fn forward(&self, frames: Tensor<3>, batch: usize, dropout: f64) -> Tensor<2> {
        let [members, total, _] = frames.dims();
        let time = total / batch;
        let hidden = self.input_bias.val().dims()[2];
        let drop = |x: Tensor<3>| {
            if dropout == 0.0 {
                return x;
            }
            let keep = 1.0 - dropout;
            let mask = Tensor::random(x.dims(), Distribution::Bernoulli(keep), &x.device());
            x * mask / keep
        };

        let state = gelu(frames.matmul(self.input_weight.val()) + self.input_bias.val());

        // Every channel is filtered in time separately, then channels are mixed; the result refines the state.
        let channels = state.clone().reshape([members, batch, time, hidden]).permute([1, 0, 3, 2]).reshape([batch, members * hidden, time]);
        let options = ConvOptions::new([1], [KERNEL / 2], [1], members * hidden);
        let filtered = conv1d(channels, self.temporal_weight.val(), None, options);
        let filtered = filtered.reshape([batch, members, hidden, time]).permute([1, 0, 3, 2]).reshape([members, total, hidden]);
        let refinement = gelu(filtered.matmul(self.mixing_weight.val()) + self.mixing_bias.val());
        let state = (state + drop(refinement)).reshape([members, batch, time, hidden]);

        // Statistics pooling makes the result independent of the flow duration.
        let mean = state.clone().mean_dim(2);
        let deviation = ((state - mean.clone()).square().mean_dim(2) + 1e-5).sqrt();
        let pooled = Tensor::cat(vec![mean, deviation], 3).reshape([members, batch, 2 * hidden]);
        let embedding = drop(pooled).matmul(self.embedding_weight.val()) + self.embedding_bias.val();
        embedding.matmul(self.index_weight.val()).reshape([members, batch]) * INDEX_SCALE
    }

    /// Rigidity of the calibration slope of every member.
    pub fn rigidity(&self) -> Tensor<1> {
        self.log_rigidity.val().exp()
    }
}

/// Description stored next to the weights.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Description {
    pub shape: Shape,
    /// Accuracy on setups that were excluded from training.
    pub report: Option<Report>,
}

/// Trained ensemble ready for inference on the processor.
pub struct Model {
    network: Network,
    rigidity: Vec<f32>,
    identifier: String,
    pub description: Description,
}

impl Model {
    /// Moves a trained network from the training device to the processor.
    pub fn from_network(network: Network, shape: Shape, report: Option<Report>) -> Result<Self> {
        Self::from_record(network.into_record(), Description { shape, report })
    }

    fn from_record(record: ModuleRecord, description: Description) -> Result<Self> {
        let network = Network::new(description.shape, &Device::flex())
            .try_load_record(record)
            .map_err(|e| anyhow::anyhow!("weights do not match the description: {e}"))?
            .valid();
        let rigidity = network.rigidity().into_data().try_into_vec().map_err(|e| anyhow::anyhow!("{e}"))?;
        // FNV-1a hash of the weights ties calibrations to the model.
        let weights = network.clone().into_record().into_bytes().map_err(|e| anyhow::anyhow!("cannot encode weights: {e}"))?;
        let hash = weights.iter().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3));
        Ok(Self { network, rigidity, identifier: format!("{hash:016x}"), description })
    }

    /// Model shipped with the program.
    pub fn embedded() -> Result<Self> {
        Self::from_bytes(include_bytes!("../models/grain.bpk"), include_bytes!("../models/grain.json"))
    }

    fn from_bytes(weights: &[u8], description: &[u8]) -> Result<Self> {
        let description: Description = serde_json::from_slice(description).context("invalid model description")?;
        let record = ModuleRecord::from_bytes(Bytes::from_bytes_vec(weights.to_vec())).map_err(|e| anyhow::anyhow!("invalid weights: {e}"))?;
        Self::from_record(record, description)
    }

    /// Loads `<path>.bpk` and `<path>.json`.
    pub fn load(path: &Path) -> Result<Self> {
        let read = |extension| {
            let file = path.with_added_extension(extension);
            fs::read(&file).with_context(|| format!("cannot read {}", file.display()))
        };
        Self::from_bytes(&read("bpk")?, &read("json")?)
    }

    /// Saves `<path>.bpk` and `<path>.json`.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(directory) = path.parent() {
            fs::create_dir_all(directory)?;
        }
        let weights = self.network.clone().into_record().into_bytes().map_err(|e| anyhow::anyhow!("cannot encode weights: {e}"))?;
        fs::write(path.with_added_extension("bpk"), &weights[..])?;
        fs::write(path.with_added_extension("json"), serde_json::to_string_pretty(&self.description)? + "\n")?;
        Ok(())
    }

    pub fn rigidity(&self) -> &[f32] {
        &self.rigidity
    }

    pub fn identifier(&self) -> &str {
        &self.identifier
    }

    /// Computes the index of every member for one flow.
    pub fn indices(&self, features: &Features) -> Result<Vec<f32>> {
        let Shape { members, features: width, .. } = self.description.shape;
        ensure!(features.width == width, "the model expects {width} features, received {}", features.width);
        ensure!(features.frames > 0, "the signal contains no flow");
        let data = TensorData::new(features.data.clone(), [1, features.frames, width]);
        let frames = Tensor::<3>::from_data(data, &Device::flex()).repeat_dim(0, members);
        let indices = self.network.forward(self.network.normalise(frames), 1, 0.0);
        indices.into_data().try_into_vec().map_err(|e| anyhow::anyhow!("{e}"))
    }
}
