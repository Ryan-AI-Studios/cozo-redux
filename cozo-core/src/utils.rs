/*
 * Copyright 2022, The Cozo Project Authors.
 *
 * This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
 * If a copy of the MPL was not distributed with this file,
 * You can obtain one at https://mozilla.org/MPL/2.0/.
 */

#[inline(always)]
pub(crate) fn swap_option_result<T, E>(d: Result<Option<T>, E>) -> Option<Result<T, E>> {
    match d {
        Ok(Some(s)) => Some(Ok(s)),
        Ok(None) => None,
        Err(e) => Some(Err(e)),
    }
}

#[derive(Default)]
pub(crate) struct TempCollector<T: serde::Serialize + for<'a> serde::Deserialize<'a> + Clone> {
    // pub(crate) inner: Vec<T>,
    pub(crate) inner: swapvec::SwapVec<T>,
}

impl<T: serde::Serialize + for<'a> serde::Deserialize<'a> + Clone> TempCollector<T> {
    pub(crate) fn push(&mut self, val: T) {
        self.inner.push(val).unwrap();
    }
    pub(crate) fn into_iter(self) -> impl Iterator<Item = T> {
        self.inner.into_iter().map(|v| v.unwrap())
    }
}

/// Vector arithmetic. Every variant does the same operations in the same order, so results do
/// not depend on the processor.
pub(crate) mod simd {
    const LANES: usize = 32;

    #[inline(always)]
    fn fold(a: &[f32], b: &[f32], f: impl Fn(f32, f32) -> f32) -> f32 {
        let mut sums = [0f32; LANES];
        let (xs, x_rest) = a.as_chunks::<LANES>();
        let (ys, y_rest) = b.as_chunks::<LANES>();
        let rest: f32 = x_rest.iter().zip(y_rest).map(|(x, y)| f(*x, *y)).sum();
        for (x, y) in xs.iter().zip(ys) {
            for i in 0..LANES {
                sums[i] += f(x[i], y[i]);
            }
        }
        sums.iter().sum::<f32>() + rest
    }

    #[inline(always)]
    fn l2_squared_body(a: &[f32], b: &[f32]) -> f32 {
        fold(a, b, |x, y| (x - y) * (x - y))
    }

    #[inline(always)]
    fn dot_body(a: &[f32], b: &[f32]) -> f32 {
        fold(a, b, |x, y| x * y)
    }

    macro_rules! with_avx2 {
        ($name:ident, $avx2:ident, $body:ident) => {
            #[cfg(target_arch = "x86_64")]
            #[target_feature(enable = "avx2")]
            unsafe fn $avx2(a: &[f32], b: &[f32]) -> f32 {
                $body(a, b)
            }

            pub(crate) fn $name(a: &[f32], b: &[f32]) -> f32 {
                debug_assert_eq!(a.len(), b.len());
                #[cfg(target_arch = "x86_64")]
                if std::arch::is_x86_feature_detected!("avx2") {
                    // SAFETY: the processor has AVX2.
                    return unsafe { $avx2(a, b) };
                }
                $body(a, b)
            }
        };
    }

    with_avx2!(l2_squared, l2_squared_avx2, l2_squared_body);
    with_avx2!(dot, dot_avx2, dot_body);

    #[cfg(test)]
    #[test]
    fn matches_plain_loops() {
        for len in [0, 1, 31, 32, 33, 768] {
            let a: Vec<f32> = (0..len).map(|i| (i % 7) as f32).collect();
            let b: Vec<f32> = (0..len).map(|i| (i % 5) as f32).collect();
            let pairs = || a.iter().zip(&b);
            assert_eq!(dot(&a, &b), pairs().map(|(x, y)| x * y).sum::<f32>());
            let l2 = pairs().map(|(x, y)| (x - y) * (x - y)).sum::<f32>();
            assert_eq!(l2_squared(&a, &b), l2);
            assert_eq!(l2_squared_body(&a, &b), l2);
        }
    }
}
