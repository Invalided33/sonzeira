/// Apply volume in place, skipping the pass at unity gain. Avoid relying on
/// tuple layout or alignment: Oboe can deliver a non-multiple of two frames.
#[inline]
pub(super) fn apply(frames: &mut [(f32, f32)], volume: f32) {
    if volume == 1.0 {
        return;
    }
    #[cfg(feature = "portable-simd")]
    let frames = {
        use std::simd::f32x4;
        let gain = f32x4::splat(volume);
        let (pairs, tail) = frames.as_chunks_mut::<2>();
        for [a, b] in pairs {
            let v = f32x4::from_array([a.0, a.1, b.0, b.1]);
            [a.0, a.1, b.0, b.1] = (v * gain).to_array();
        }
        tail
    };
    for (left, right) in frames {
        *left *= volume;
        *right *= volume;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stereo_gain_preserves_channel_order_and_tail() {
        for size in [0, 1, 2, 191, 240, 481, 960] {
            for volume in [0.0, 0.375, 1.0] {
                let mut frames: Vec<_> = (0..size).map(|i| (i as f32 * 0.001, -0.25)).collect();
                let expected: Vec<_> = frames
                    .iter()
                    .map(|(l, r)| (l * volume, r * volume))
                    .collect();
                super::apply(&mut frames, volume);
                assert_eq!(frames, expected);
            }
        }
    }
}
