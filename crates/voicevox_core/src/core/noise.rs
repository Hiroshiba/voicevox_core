use ndarray::Array1;
use rand_distr::{Distribution as _, StandardNormal};
use rand_pcg::{Pcg64, rand_core::SeedableRng as _};

pub fn generate_initial_noises(length: usize, seed: i32, offset: i32) -> Array1<f32> {
    let mut rng = Pcg64::seed_from_u64((seed as u32).into());
    rng.advance(offset as _);
    StandardNormal.sample_iter(rng).take(length).collect()
}
