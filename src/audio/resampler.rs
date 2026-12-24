//! Changes the sample rate, for outputs that do not take the one of the file.

use crate::simd::{self, Frame};
use std::f64::consts::PI;

/// How many frames on the way in make up one on the way out. More of them keep
/// more of the highest tones.
const TAPS: usize = 128;
/// Shape of the Kaiser window. This one keeps what does not belong there 90 dB
/// below the music.
const BETA: f64 = 9.0;

pub struct Resampler {
    /// One low-pass filter for each place that a frame on the way out can have
    /// between two on the way in. The weights are there twice, for both ears.
    filters: Vec<Frame>,
    taps: usize,
    /// Both rates, divided by what they have in common.
    from: usize,
    to: usize,
    /// What the next frames on the way out still need.
    input: Vec<Frame>,
    /// Where in `input` the next one starts, in steps of 1/`to`.
    position: usize,
    output: Vec<Frame>,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        let (from, to) = (from as usize, to as usize);
        let common = greatest_common_divisor(from, to);
        let (from, to) = (from / common, to / common);
        // The lower rate decides which tones can stay. Lower tones have longer
        // waves, which take a longer filter.
        let share = (to as f64 / from as f64).min(1.0);
        let taps = (TAPS as f64 / share / 8.0).ceil() as usize * 8;
        let half = taps as f64 / 2.0;
        // The filter needs some room between what stays and what goes.
        let cutoff = share * (1.0 - 5.7 / TAPS as f64);
        let window = |x: f64| bessel(BETA * (1.0 - (x / half).powi(2)).max(0.0).sqrt());
        let mut filters = Vec::with_capacity(to * taps);
        for place in 0..to {
            let weight = |tap| {
                let x = tap as f64 - (half - 1.0) - place as f64 / to as f64;
                let angle = PI * cutoff * x;
                let sinc = if x == 0.0 { 1.0 } else { angle.sin() / angle };
                sinc * window(x)
            };
            let sum: f64 = (0..taps).map(weight).sum();
            filters.extend((0..taps).map(|tap| [(weight(tap) / sum) as f32; 2]));
        }
        Self {
            filters,
            taps,
            from,
            to,
            // Silence comes before the first frame.
            input: vec![[0.0; 2]; taps / 2 - 1],
            position: 0,
            output: Vec::new(),
        }
    }

    /// Convert more audio. Some of it stays inside until what follows is known.
    pub fn process(&mut self, input: &[Frame]) -> &[Frame] {
        self.input.extend_from_slice(input);
        self.output.clear();
        let (mut start, mut place) = (self.position / self.to, self.position % self.to);
        while let Some(input) = self.input.get(start..start + self.taps) {
            let filter = &self.filters[place * self.taps..][..self.taps];
            self.output.push(simd::weigh(input, filter));
            place += self.from;
            start += place / self.to;
            place %= self.to;
        }
        self.input.drain(..start);
        self.position = place;
        &self.output
    }

    /// Convert what is left. Silence follows the last frame.
    pub fn finish(&mut self) -> &[Frame] {
        self.process(&vec![[0.0; 2]; self.taps / 2])
    }
}

fn greatest_common_divisor(a: usize, b: usize) -> usize {
    if b == 0 {
        a
    } else {
        greatest_common_divisor(b, a % b)
    }
}

/// The modified Bessel function of order zero, for the Kaiser window.
fn bessel(x: f64) -> f64 {
    let terms = (1..40).scan(1.0, |term, k| {
        *term *= (x / (2.0 * f64::from(k))).powi(2);
        Some(*term)
    });
    1.0 + terms.sum::<f64>()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tone on the left and a softer one, a quarter of a wave later, on the
    /// right.
    fn tone(hertz: f64, rate: u32, count: usize) -> Vec<Frame> {
        let angle = |i: usize| i as f64 / f64::from(rate) * hertz * 2.0 * PI;
        let frame = |i| [angle(i).sin() as f32, angle(i).cos() as f32 / 2.0];
        (0..count).map(frame).collect()
    }

    fn convert(from: u32, to: u32, input: &[Frame], block: usize) -> Vec<Frame> {
        let mut resampler = Resampler::new(from, to);
        let mut output = Vec::new();
        for input in input.chunks(block) {
            output.extend_from_slice(resampler.process(input));
        }
        output.extend_from_slice(resampler.finish());
        output
    }

    /// The largest error away from the two ends, in decibels.
    fn error(heard: &[Frame], expected: &[Frame]) -> f32 {
        let inside = 2000..expected.len() - 2000;
        let (heard, expected) = (&heard[inside.clone()], &expected[inside]);
        20.0 * crate::audio::difference(heard, expected).log10()
    }

    #[test]
    fn tones_stay_what_they_are() {
        for (from, to) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (96_000, 48_000),
            (22_050, 48_000),
            (8_000, 44_100),
            (48_000, 192_000),
        ] {
            let count = from as usize / 4;
            let length = (count * to as usize).div_ceil(from as usize);
            for share in [0.01, 0.2, 0.44] {
                let hertz = f64::from(from.min(to)) * share;
                let output = convert(from, to, &tone(hertz, from, count), 1024);
                assert_eq!(output.len(), length);
                let error = error(&output, &tone(hertz, to, length));
                assert!(error < -80.0, "{hertz} Hz, {from} to {to}: {error} dB");
            }
        }
    }

    #[test]
    fn tones_above_the_new_limit_disappear() {
        for (from, to, hertz) in [(48_000, 44_100, 22_500.0), (96_000, 48_000, 30_000.0)] {
            let output = convert(from, to, &tone(hertz, from, from as usize), 1024);
            let error = error(&output, &vec![[0.0; 2]; output.len()]);
            assert!(error < -80.0, "{hertz} Hz, {from} to {to}: {error} dB");
        }
    }

    #[test]
    fn the_size_of_the_blocks_does_not_matter() {
        let input = tone(1000.0, 44_100, 5000);
        let whole = convert(44_100, 48_000, &input, input.len());
        for block in [1, 7, 1152] {
            assert_eq!(convert(44_100, 48_000, &input, block), whole);
        }
    }
}
