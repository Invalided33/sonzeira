//! The loops that run over every sample, written with `std::simd`.
//!
//! One source becomes NEON on phones and SSE or AVX on computers. Each
//! function is tested against the plain loop that it replaces, and
//! `cargo bench` compares the two.

use std::simd::prelude::*;

/// One sample for each ear.
pub type Frame = [f32; 2];

fn load<const N: usize>(frames: &[Frame; N]) -> &[f32] {
    frames.as_flattened()
}

/// Put the samples of the left and the right side by side.
pub fn interleave(left: &[f32], right: &[f32], frames: &mut [Frame]) {
    let (blocks, rest) = frames.as_chunks_mut::<8>();
    let (left, left_rest) = left.as_chunks::<8>();
    let (right, right_rest) = right.as_chunks::<8>();
    for ((block, left), right) in blocks.iter_mut().zip(left).zip(right) {
        let (low, high) = f32x8::from_array(*left).interleave(f32x8::from_array(*right));
        let (first, second) = block.as_flattened_mut().split_at_mut(8);
        low.copy_to_slice(first);
        high.copy_to_slice(second);
    }
    for ((frame, &left), &right) in rest.iter_mut().zip(left_rest).zip(right_rest) {
        *frame = [left, right];
    }
}

/// Change the volume, gradually from one value to the other. A step in the
/// middle of a wave would be heard as a click.
pub fn gain(frames: &mut [Frame], from: f32, to: f32) {
    if from == 1.0 && to == 1.0 {
        return;
    }
    let step = (to - from) / frames.len().max(1) as f32;
    let mut volume = f32x8::splat(from)
        + f32x8::splat(step) * f32x8::from_array([1.0, 1.0, 2.0, 2.0, 3.0, 3.0, 4.0, 4.0]);
    let steps = f32x8::splat(step * 4.0);
    let (blocks, rest) = frames.as_chunks_mut::<4>();
    for block in blocks {
        let louder = f32x8::from_slice(load(block)) * volume;
        louder.copy_to_slice(block.as_flattened_mut());
        volume += steps;
    }
    for (frame, volume) in rest.iter_mut().zip(volume.to_array().as_chunks::<2>().0) {
        *frame = [frame[0] * volume[0], frame[1] * volume[1]];
    }
}

/// `a * b + c`. Only some processors do it in one step, and where they do not
/// the exact result of [`std::simd::StdFloat::mul_add`] is very slow.
#[inline(always)]
fn mul_add(a: f32x8, b: f32x8, c: f32x8) -> f32x8 {
    #[cfg(any(target_arch = "aarch64", target_feature = "fma"))]
    return std::simd::StdFloat::mul_add(a, b, c);
    #[cfg(not(any(target_arch = "aarch64", target_feature = "fma")))]
    return a * b + c;
}

/// Multiply each frame by its weight and add them all up. The length is a
/// multiple of eight.
#[inline(always)]
pub fn weigh(frames: &[Frame], weights: &[Frame]) -> Frame {
    // Two sums, as a processor can start the next one before the last is done.
    let mut sums = [f32x8::splat(0.0); 2];
    let (frames, weights) = (frames.as_chunks::<8>().0, weights.as_chunks::<8>().0);
    for (frames, weights) in frames.iter().zip(weights) {
        let parts = frames
            .as_chunks::<4>()
            .0
            .iter()
            .zip(weights.as_chunks::<4>().0);
        for (sum, (frames, weights)) in sums.iter_mut().zip(parts) {
            let frames = f32x8::from_slice(load(frames));
            *sum = mul_add(frames, f32x8::from_slice(load(weights)), *sum);
        }
    }
    // Left and right alternate. `reduce_sum` would mix them, one at a time.
    let sum = sums[0] + sums[1];
    let sum = sum.extract::<0, 4>() + sum.extract::<4, 4>();
    (sum.extract::<0, 2>() + sum.extract::<2, 2>()).to_array()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Any length may arrive, and none may lose its end.
    const SIZES: [usize; 10] = [0, 1, 3, 7, 8, 9, 31, 191, 480, 961];

    fn noise(count: usize) -> Vec<f32> {
        let mut seed = 1u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed as f32 / u32::MAX as f32 * 2.0 - 1.0
        };
        (0..count).map(|_| next()).collect()
    }

    fn frames(count: usize) -> Vec<Frame> {
        noise(count * 2).as_chunks::<2>().0.to_vec()
    }

    #[test]
    fn interleaving_keeps_every_sample_in_its_place() {
        for size in SIZES {
            let samples = noise(size * 2);
            let (left, right) = samples.split_at(size);
            let mut frames = vec![[f32::NAN; 2]; size];
            interleave(left, right, &mut frames);
            let expected: Vec<Frame> = left.iter().zip(right).map(|(&l, &r)| [l, r]).collect();
            assert_eq!(frames, expected);
        }
    }

    #[test]
    fn the_volume_changes_evenly_and_then_stays() {
        for size in SIZES {
            for (from, to) in [(0.0, 0.0), (0.4, 0.4), (1.0, 1.0), (0.2, 0.9), (1.0, 0.0)] {
                let original = frames(size);
                let mut changed = original.clone();
                gain(&mut changed, from, to);
                for (i, (before, after)) in original.iter().zip(&changed).enumerate() {
                    let volume = from + (to - from) * (i + 1) as f32 / size as f32;
                    for (before, after) in before.iter().zip(after) {
                        assert!((before * volume - after).abs() < 1e-5, "{i} of {size}");
                    }
                }
            }
        }
    }

    #[test]
    fn weighing_adds_each_ear_up_by_itself() {
        for size in [0, 8, 64, 128, 1000] {
            let (frames, weights) = (frames(size), frames(size + 8)[8..].to_vec());
            let sums = weigh(&frames, &weights);
            for ear in 0..2 {
                let expected: f32 = frames
                    .iter()
                    .zip(&weights)
                    .map(|(f, w)| f[ear] * w[ear])
                    .sum();
                assert!(
                    (sums[ear] - expected).abs() < 1e-3,
                    "{} {expected}",
                    sums[ear]
                );
            }
        }
    }
}
