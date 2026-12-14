use std::{path::PathBuf, time::Instant};

use anyhow::{Result, ensure};
use burn::tensor::Device;
use clap::{Args, Parser, Subcommand};
use grain_sourness::{dataset, dsp::Extractor, evaluate::cross_validate, instrument::{Instrument, UNCONFIRMED_MODEL}, model::Model, train};

/// Neural network that estimates the percentage of weed impurities in a grain flow.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Estimate the percentage of impurities in recordings.
    Predict {
        #[command(flatten)]
        instrument: InstrumentOptions,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Register recordings of grain with a known percentage of impurities as references of the current setup.
    Calibrate {
        #[command(flatten)]
        instrument: InstrumentOptions,
        /// Known percentage of impurities.
        #[arg(long)]
        grade: f32,
        /// Discard previous references, which is required after the sensor has been moved or on a new day.
        #[arg(long)]
        reset: bool,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Measure the accuracy on setups hidden from training, then train the final model on all data.
    Train {
        /// Output path without an extension.
        #[arg(long, default_value = "models/grain")]
        output: PathBuf,
        #[command(flatten)]
        options: TrainOptions,
    },
    /// Measure the accuracy on setups hidden from training.
    Evaluate {
        #[command(flatten)]
        options: TrainOptions,
    },
}

#[derive(Args)]
struct InstrumentOptions {
    /// Path of the model without an extension; the built-in model is used by default.
    #[arg(long)]
    model: Option<PathBuf>,
    #[arg(long, default_value = "calibration.json")]
    calibration: PathBuf,
}

impl InstrumentOptions {
    fn model(&self) -> Result<Model> {
        self.model.as_deref().map_or_else(Model::embedded, Model::load)
    }
}

#[derive(Args)]
struct TrainOptions {
    /// Directory with manifest.csv and recordings.
    #[arg(long, default_value = "data")]
    data: PathBuf,
    /// Networks per ensemble.
    #[arg(long, default_value_t = 5)]
    members: usize,
    #[arg(long, default_value_t = train::Config::default().steps)]
    steps: usize,
    #[arg(long, default_value_t = train::Config::default().seed)]
    seed: u64,
    /// Train on the processor instead of the graphics card.
    #[arg(long)]
    cpu: bool,
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Predict { instrument, files } => predict(&instrument, &files),
        Command::Calibrate { instrument, grade, reset, files } => calibrate(&instrument, grade, reset, &files),
        Command::Train { output, options } => run_training(&options, Some(output)),
        Command::Evaluate { options } => run_training(&options, None),
    }
}

fn predict(options: &InstrumentOptions, files: &[PathBuf]) -> Result<()> {
    let instrument = Instrument::new(options.model()?, options.calibration.clone())?;
    ensure!(!instrument.references().is_empty(), "the instrument is not calibrated, run the calibrate command first");
    if !instrument.is_confirmed() {
        eprintln!("warning: {UNCONFIRMED_MODEL}");
    }
    if instrument.calibrated_grades() == 1 {
        eprintln!("warning: only one reference grade, the sensitivity of the setup is unknown and the error may be large");
    }
    let mut failed = 0;
    for file in files {
        match instrument.measure_file(file) {
            Ok((indices, seconds)) => {
                let estimate = instrument.estimate(&indices).expect("references are present");
                println!("{}: {estimate:.1} % (flow of {seconds:.1} s)", file.display());
            }
            Err(error) => {
                eprintln!("{error:#}");
                failed += 1;
            }
        }
    }
    if let Some(error) = instrument.typical_error() {
        println!("Typical error of one pour on an unfamiliar setup: ±{error:.1} percentage points");
    }
    ensure!(failed == 0, "{failed} of {} recordings were not measured", files.len());
    Ok(())
}

fn calibrate(options: &InstrumentOptions, grade: f32, reset: bool, files: &[PathBuf]) -> Result<()> {
    let model = options.model()?;
    let mut instrument = if reset { Instrument::uncalibrated(model, options.calibration.clone()) } else { Instrument::new(model, options.calibration.clone())? };
    // All files are measured before the calibration is changed.
    let measured = files.iter().map(|file| instrument.measure_file(file)).collect::<Result<Vec<_>>>()?;
    for (indices, _) in measured {
        instrument.add_reference(grade, indices)?;
    }
    println!("{} reference pours, {} grades", instrument.references().len(), instrument.calibrated_grades());
    Ok(())
}

fn run_training(options: &TrainOptions, output: Option<PathBuf>) -> Result<()> {
    let device = if options.cpu { Device::flex() } else { Device::wgpu(Default::default()) };
    let config = train::Config { steps: options.steps, seed: options.seed, ..Default::default() };
    let bands = Extractor::default().bands();

    let start = Instant::now();
    let pours = dataset::load(&options.data)?;
    println!("{} pours loaded in {:.1} s", pours.len(), start.elapsed().as_secs_f32());

    let show = |stage: &'static str| {
        let start = Instant::now();
        move |step: usize, loss: f32| println!("{stage}: step {step}, loss {loss:.3}, {:.0} s", start.elapsed().as_secs_f32())
    };
    let report = cross_validate(&pours, bands, options.members, &config, &device, show("validation"))?;
    println!("\nMean absolute error on setups hidden from training, percentage points:\n{report}\n");

    if let Some(output) = output {
        let (network, shape) = train::train(&pours, bands, &vec![None; options.members], &config, &device, show("final model"))?;
        Model::from_network(network, shape, Some(report))?.save(&output)?;
        println!("saved to {}", output.with_added_extension("bpk").display());
    }
    Ok(())
}
