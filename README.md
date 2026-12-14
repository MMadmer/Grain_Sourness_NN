# Grain Sourness NN

A tool for creating a neural network that estimates the percentage of weed impurities in a grain flow from the signal
of a sensor installed on a pipe or a conveyor. It is written in Rust and includes training, an honest assessment of the
model, a command line tool and a desktop application for live measurements.

> **Intended use.** The model reacts to impurities on days hidden from training and separates large differences, such as
> clean grain and 10 %. It does not reliably separate neighbouring percentages that differ by 2. It requires calibration
> and pours of the same mass, see [Results](#results).

![Application window](docs/window.png)

## Results

Every row shows a measurement day that was hidden from training and then calibrated by its own reference pours (three
per percentage, or one if the percentage has three pours or fewer). Values are mean absolute errors in percentage
points; reference pours are excluded, and all percentages have equal weights.

| Setup | Pours | Impurities, % | One reference percentage | Two reference percentages | Pour number only | Constant answer |
|---|---|---|---|---|---|---|
| 2023-01-27 | 100 | 2, 4, 6, 8, 10 | 1.96 | 1.97 | 0.92 | 2.40 |
| 2023-03-09 | 38 | 2, 4 | 0.86 | 0.86 | 0.76 | 1.00 |
| 2023-03-21 | 87 | 4, 6, 8, 10 | 1.87 | 1.19 | 0.80 | 2.00 |
| 2023-05-10 | 31 | 0, 10 | 3.95 | 0.99 | 20.50 | 5.00 |
| 2023-05-12 | 60 | 4, 6 | 1.06 | 1.06 | 1.00 | 1.00 |
| 2023-05-16 | 8 | 3, 6, 10 | 1.61 | 1.08 | 3.53 | 2.33 |
| **Mean** | | | **1.89** | **1.19** | 4.58 | 2.29 |

"Pour number only" is the same calibration applied to the sequential number of the pour without any use of the signal.
"Constant answer" is the median percentage of the setup.

Another check compares steps of the network output at 12 changes of the percentage with steps at random moments. Nine
steps have the right direction, and the probability of chance is 0.0001. Other random seeds give the same conclusion.

What has to be kept in mind:

- The network receives properties of the whole pour: the total amplitude in four frequency ranges and the duration.
  Without them it shows no reaction to impurities. These properties are comparable only between pours of the same mass.
  A continuous flow would additionally require the feed rate.
- The output is compressed: it changes by about 0.34 per percentage point. The evidence comes mostly from the large
  changes of the percentage. On days with only two neighbouring percentages the error is close to the constant answer.
- On every day with a long series the percentage was only increased, so it is easily confused with the drift of the
  sensor. On the two largest setups the pour number alone predicts the percentage better than the network.
- The zero level of the sensor differs between days, hence the calibration is mandatory.
- The whole-pour properties were chosen with the help of the same recordings, so the errors may be somewhat optimistic.
- Mixtures were prepared and mixed by hand, so the declared percentages are approximate.

The method itself is verified by tests on synthetic signals: impurities that change the spectrum are recognised under a
simultaneous drift, and a drift without impurities is rejected.

The previous version of this project reported an accuracy close to 100 %, but did not work in practice. Its samples
were one-second windows with an overlap of 90 %, which were divided into training and test sets at random, so that the
test set repeated the training set. Trained again in the same way, that network reaches 97 % on random windows, 33 % on
unfamiliar recordings of the same day and 12 % on another day, where guessing gives 20–30 %. In addition, the live mode
read text files as binary numbers. The old code is available in the history of the repository.

## Collecting data

1. Change the percentage in a random order, for example 4, 0, 10, 2, 8, 0, 6, and never in a growing sequence.
2. Keep the mass of every pour constant and write down the feed rate, especially for a continuous flow.
3. Return to clean grain several times a day, which reveals the drift of the sensor.
4. Measure on several days and reinstall the sensor between them; every day is a separate setup.
5. Cover the whole range on every day, including large differences such as 0 and 10 %.

Place recordings in `data/recordings` and add them to `data/manifest.csv` in chronological order. Supported formats are
text with one column (volts) or two columns (seconds and volts) and mono 16-bit WAV with a scale of 0.1 mV per count.
The sampling rate is 5 kHz. Rows with an empty percentage are not used in training.

## Training

```
cargo run --release --bin grain-sourness -- train
```

The command assesses the accuracy on hidden setups, states whether the sensitivity to impurities is confirmed, trains
the final ensemble on all recordings and saves it to `models/grain.*`; the next build embeds the new model. The programs
warn the user as long as the sensitivity is not confirmed. A graphics card is used through WebGPU (Vulkan or
DirectX 12), and `--cpu` selects the processor. The whole process takes about 20 seconds on a GeForce RTX 3070 Laptop.
The `evaluate` command performs the assessment only.

## Measuring

```
cargo run --release --bin grain-sourness-gui
```

1. Start `adc_reader/adc_reader.exe`. It reads the E14-440 converter at 5 kHz and stores numbered blocks in
   `adc_reader/output`.
2. Choose this folder in the application and press **Start**. Recordings can also be opened as WAV or text files.
3. Calibrate the instrument: pour a portion of the usual mass with a known percentage of weeds and press **Register last pour**. Use at least
   two different percentages, as far apart as possible, with about three pours each.
4. Further pours are measured automatically. A continuous flow is divided into segments of 12 seconds.

Calibration is mandatory, because the zero level and the sensitivity of the sensor change from one installation and day
to another. In the available recordings the level also drifts within an hour, so the calibration has to be repeated
several times a day.

The same steps on the command line:

```
grain-sourness calibrate --reset --grade 0 clean_1.txt clean_2.txt clean_3.txt
grain-sourness calibrate --grade 10 weeds_1.txt weeds_2.txt weeds_3.txt
grain-sourness predict sample_1.txt sample_2.txt
```

## How it works

1. The signal is split into frames of 0.2 s. Each frame is described by levels of logarithmic frequency bands, from
   which the mains frequency and its harmonics are excluded, and by the waveform shape in four wide bands.
2. Grain flow is detected by the level between 60 and 180 Hz.
3. An encoder with a depthwise temporal convolution processes the frames. The mean and the deviation of its output over
   time are reduced to one number, the impurity index. Every frame is accompanied by the total amplitude and the
   duration of the whole pour. Five independent networks form an ensemble.
4. The index is converted to a percentage by a regression on reference pours, which is a part of the network during
   training. Every training episode consists of neighbouring pours of one setup: some of them calibrate the network, and
   the others are estimated. A part of the loss disregards any linear trend, so that a drift is not rewarded.

## Repository

| Path | Contents |
|---|---|
| `src/` | Signal processing, network, training, evaluation, command line and desktop applications |
| `tests/` | Checks of the whole pipeline on synthetic signals |
| `data/` | Recordings and the manifest |
| `models/` | Trained model with its accuracy report |
| `adc_reader/` | Acquisition program for the L-Card E14-440 converter (C++, Visual Studio) |

The percentage of the 2023-05-12 series marked as 4 % is uncertain: the name of its first file contained "2 %", whereas
the series was stored among the 4 % recordings.
