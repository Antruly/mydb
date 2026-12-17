//! Temporary cosine geometry for cold builds. Squared distance between unit
//! vectors is twice their cosine distance. Translating every unit vector by
//! the same per-axis midpoint preserves that distance, even for embeddings
//! with a large common offset. Neither the translation nor these codes are
//! persisted. Published navigation still uses the original per-axis codec.

use super::super::distance::{dot_i8, norm};

pub(crate) struct CenteredCosine {
    axes: Vec<(usize, f32)>,
    inverse_step: f32,
    coarse: usize,
    stride: usize,
    #[cfg(target_arch = "x86_64")]
    vnni: bool,
}

impl CenteredCosine {
    pub(crate) fn calibrate(
        lows: &[f32],
        highs: &[f32],
        deviations: &[f64],
        rows: usize,
    ) -> Option<Self> {
        // Only use the compact integer metric where the complete observed
        // range fits without clipping, and every varying coordinate still
        // gets at least eight steps per standard deviation. Narrow axes may
        // use half the step. Wider dynamic ranges keep the scan codec.
        let dim = lows.len();
        if !(128..=4096).contains(&dim)
            || rows == 0
            || highs.len() != dim
            || deviations.len() != dim
        {
            return None;
        }
        let width = lows
            .iter()
            .zip(highs)
            .map(|(l, h)| h - l)
            .fold(0f32, f32::max);
        let inverse_step = 254.0 / width;
        if !inverse_step.is_normal() || !(inverse_step * 2.0).is_normal() {
            return None;
        }
        let mut axes = Vec::with_capacity(dim);
        let mut fine = Vec::new();
        for i in 0..dim {
            let (lo, hi) = (lows[i], highs[i]);
            let sigma = (deviations[i] / rows as f64).sqrt();
            let center = lo * 0.5 + hi * 0.5;
            if !center.is_finite() || !sigma.is_finite() || hi < lo {
                return None;
            }
            if lo == hi || sigma * f64::from(inverse_step) >= 8.0 {
                if (hi - center).abs().max((lo - center).abs()) * inverse_step >= 127.5 {
                    return None;
                }
                axes.push((i, center));
            } else if sigma * f64::from(inverse_step) >= 4.0 && hi - lo <= width * 0.5 {
                if (hi - center).abs().max((lo - center).abs()) * (inverse_step * 2.) >= 127.5 {
                    return None;
                }
                fine.push((i, center));
            } else {
                return None;
            }
        }
        let coarse = axes.len();
        let stride = coarse.next_multiple_of(64) + fine.len().next_multiple_of(64);
        axes.extend(fine);
        #[cfg(target_arch = "x86_64")]
        let vnni = std::is_x86_feature_detected!("avx512vnni")
            && std::is_x86_feature_detected!("avx512bw")
            && std::is_x86_feature_detected!("avx512f");
        Some(Self {
            axes,
            inverse_step,
            coarse,
            stride,
            #[cfg(target_arch = "x86_64")]
            vnni,
        })
    }

    pub(crate) fn stride(&self) -> usize {
        self.stride
    }

    /// Return the squared norm and its correction for an unsigned first
    /// operand. The two bands share integer units by weighting coarse
    /// products by four. Padding is zero and never contributes to a dot.
    pub(super) fn encode(&self, vector: &[f32], codes: &mut [i8]) -> Option<(i32, i32)> {
        let length = norm(vector);
        if !length.is_normal() || codes.len() != self.stride || self.axes.len() != vector.len() {
            return None;
        }
        let inv = length.recip();
        let (mut squared, mut sum) = (0, 0);
        let split = self.coarse.next_multiple_of(64);
        codes.fill(0);
        for (axes, offset, factor, weight) in [
            (&self.axes[..self.coarse], 0, self.inverse_step, 4),
            (&self.axes[self.coarse..], split, 2.0 * self.inverse_step, 1),
        ] {
            for (&(i, center), out) in axes.iter().zip(&mut codes[offset..]) {
                let value = ((f64::from(vector[i]) * inv) as f32 - center) * factor;
                if !(value.abs() < 127.5) {
                    return None;
                }
                *out = value.round() as i8;
                let n = i32::from(*out);
                sum += weight * n;
                squared += weight * n * n;
            }
        }
        Some((squared, squared + 256 * sum))
    }

    #[inline]
    pub(super) fn distance(&self, a: &[i8], b: &[i8], na: (i32, i32), nb: (i32, i32)) -> f64 {
        let split = self.coarse.next_multiple_of(64);
        #[cfg(target_arch = "x86_64")]
        if self.vnni && a.len() == self.stride && b.len() == self.stride {
            // SAFETY: calibration checked the ISA, both bands are padded to
            // full cache lines and the two rows have exactly that length.
            let dot = unsafe { biased_dot(a, b, split) };
            return f64::from(na.0 + nb.1 - 2 * dot);
        }
        let dot = 4 * dot_i8(&a[..split], &b[..split]) + dot_i8(&a[split..], &b[split..]);
        f64::from(na.0 + nb.0 - 2 * dot)
    }
    /// Score consecutive unseen neighbors together so the query cache lines
    /// and the unsigned bias conversion are shared across data rows.
    #[inline]
    pub(super) fn batch4(
        &self,
        a: &[i8],
        b: [&[i8]; 4],
        na: (i32, i32),
        nb: [(i32, i32); 4],
    ) -> [f64; 4] {
        #[cfg(target_arch = "x86_64")]
        if self.vnni && a.len() == self.stride && b.iter().all(|x| x.len() == self.stride) {
            // SAFETY: lengths, ISA and padding have the same checks as distance().
            let dots = unsafe { biased_batch(a, b, self.coarse.next_multiple_of(64)) };
            return std::array::from_fn(|i| f64::from(na.0 + nb[i].1 - 2 * dots[i]));
        }
        std::array::from_fn(|i| self.distance(a, b[i], na, nb[i]))
    }
}

// At most 4096 non-padding terms, each bounded by 4 * 255 * 127.
// Even twice the biased dot and both corrected norms fit in i32.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vnni")]
unsafe fn biased_dot(a: &[i8], b: &[i8], split: usize) -> i32 {
    use std::arch::x86_64::*;
    let bias = _mm512_set1_epi8(i8::MIN);
    let step = |acc, i: usize| {
        let x = _mm512_loadu_si512(a.as_ptr().add(i).cast());
        let y = _mm512_loadu_si512(b.as_ptr().add(i).cast());
        _mm512_dpbusd_epi32(acc, _mm512_xor_si512(x, bias), y)
    };
    let mut acc = [_mm512_setzero_si512(); 4];
    let mut i = 0;
    while i + 256 <= split {
        for j in 0..4 {
            acc[j] = step(acc[j], i + j * 64);
        }
        i += 256;
    }
    for lane in &mut acc {
        if i == split {
            break;
        }
        *lane = step(*lane, i);
        i += 64;
    }
    let coarse = _mm512_add_epi32(
        _mm512_add_epi32(acc[0], acc[1]),
        _mm512_add_epi32(acc[2], acc[3]),
    );
    let mut sum = _mm512_slli_epi32::<2>(coarse);
    while i < a.len() {
        sum = step(sum, i);
        i += 64;
    }
    _mm512_reduce_add_epi32(sum)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vnni")]
unsafe fn biased_batch(a: &[i8], b: [&[i8]; 4], split: usize) -> [i32; 4] {
    use std::arch::x86_64::*;
    let bias = _mm512_set1_epi8(i8::MIN);
    let mut acc = [_mm512_setzero_si512(); 4];
    for (start, end, coarse) in [(0, split, true), (split, a.len(), false)] {
        for i in (start..end).step_by(64) {
            let x = _mm512_xor_si512(_mm512_loadu_si512(a.as_ptr().add(i).cast()), bias);
            for j in 0..4 {
                let y = _mm512_loadu_si512(b[j].as_ptr().add(i).cast());
                acc[j] = _mm512_dpbusd_epi32(acc[j], x, y);
            }
        }
        if coarse {
            for lane in &mut acc {
                *lane = _mm512_slli_epi32::<2>(*lane);
            }
        }
    }
    acc.map(|x| _mm512_reduce_add_epi32(x))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_integer_metric_matches_weighted_ssd_in_both_directions() {
        for dim in [128, 129, 255, 257, 511, 769, 1536, 4096] {
            let mut hi = vec![1.; dim];
            let mut variance = vec![1.0; dim];
            for i in (0..dim).step_by(7) {
                hi[i] = 0.25;
                variance[i] = 0.04 * 0.04;
            }
            let lo = hi.iter().map(|x| -x).collect::<Vec<_>>();
            let codec = CenteredCosine::calibrate(&lo, &hi, &variance, 1).unwrap();
            assert!(codec.coarse > 0 && codec.coarse < dim);
            let split = codec.coarse.next_multiple_of(64);
            let generate = |seed: usize| {
                let mut row = vec![0; codec.stride()];
                let mut n = 0;
                let mut sum = 0;
                for (j, code) in row.iter_mut().enumerate() {
                    if (codec.coarse..split).contains(&j) || j >= split + dim - codec.coarse {
                        continue;
                    }
                    *code = match seed {
                        0 => -127,
                        1 => 127,
                        _ => (((j * seed + 51) % 255) as i16 - 127) as i8,
                    };
                    let x = i32::from(*code);
                    let w = if j < split { 4 } else { 1 };
                    n += w * x * x;
                    sum += w * x;
                }
                (row, (n, n + 256 * sum))
            };
            for (left, right) in [(0, 1), (1, 43), (17, 29), (43, 43)] {
                let (a, na) = generate(left);
                let (b, nb) = generate(right);
                let exact = a
                    .iter()
                    .zip(&b)
                    .enumerate()
                    .map(|(i, (&x, &y))| {
                        let weight = if i < split { 4 } else { 1 };
                        weight * (i64::from(x) - i64::from(y)).pow(2)
                    })
                    .sum::<i64>();
                assert_eq!(codec.distance(&a, &b, na, nb), exact as f64);
                assert_eq!(
                    codec.batch4(&a, [&b, &a, &b, &a], na, [nb, na, nb, na]),
                    [exact as f64, 0., exact as f64, 0.]
                );
                assert_eq!(codec.distance(&b, &a, nb, na), exact as f64);
            }
        }
    }

    #[test]
    fn cosine_calibration_declines_unresolved_axes_and_invalid_norms() {
        let lows = [-1.; 128];
        let highs = [1.; 128];
        let mut var = [1.; 128];
        var[3] = 0.000001;
        assert!(CenteredCosine::calibrate(&lows, &highs, &var, 1).is_none());
        var[3] = 1.;
        let codec = CenteredCosine::calibrate(&lows, &highs, &var, 1).unwrap();
        let mut codes = vec![0; codec.stride()];
        assert!(codec.encode(&[0.; 128], &mut codes).is_none());
        assert!(codec.encode(&[f32::INFINITY; 128], &mut codes).is_none());
        assert!(codec.encode(&[1.; 128], &mut codes).is_some());
    }
}
