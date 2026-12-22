pub(crate) const BANDS: usize = 8;
const BITS: usize = 12;

// Each bit records the sign of a different deterministic random projection.
// Include the band in each token so GIN can match arrays without confusing positions.
// A projection change requires a model-version bump to rebuild the stored tokens.
pub(crate) fn bands(vector: &[f32]) -> Vec<i32> {
    (0..BANDS)
        .map(|band| {
            let mut bucket = 0;
            for bit in 0..BITS {
                let plane = (band * BITS + bit) as u64;
                let dot: f32 = vector
                    .iter()
                    .enumerate()
                    .map(|(index, value)| {
                        let seed = plane.wrapping_mul(0x9e3779b97f4a7c15);
                        let mut random = seed.wrapping_add(index as u64);
                        random = (random ^ (random >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
                        random = (random ^ (random >> 27)).wrapping_mul(0x94d049bb133111eb);
                        if (random ^ (random >> 31)) & 1 == 0 {
                            *value
                        } else {
                            -*value
                        }
                    })
                    .sum();
                bucket |= i32::from(dot >= 0.0) << bit;
            }
            ((band as i32) << BITS) | bucket
        })
        .collect()
}

pub(crate) fn probes(exact: &[i32]) -> Vec<i32> {
    exact
        .iter()
        .flat_map(|&bucket| {
            std::iter::once(bucket).chain((0..BITS).map(move |bit| bucket ^ (1 << bit)))
        })
        .collect()
}
