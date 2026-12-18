use ndarray::Array1;
use rand::RngExt as _;
use rand_chacha::ChaCha8Rng;
use rand_core::SeedableRng as _;
use rand_distr::StandardNormal;

/// # Panics
///
/// `length`が大きすぎて最後のサンプルの位置が`i64::MAX`を超えるとパニックする。
/// `f32`は1要素4バイトなので、この場合は出力配列が64ビットのアドレス空間にも収まらない。
pub fn generate_initial_noises(length: usize, seed: i32, offset: i32) -> Array1<f32> {
    // StandardNormalが消費する乱数の個数は一定でないため、256サンプルごとに
    // 独立したストリームを使い、最初のブロック内だけ正規乱数を読み飛ばす。
    const BLOCK_SIZE: usize = 256;

    let offset = i64::from(offset);
    if length > 0 && offset.checked_add_unsigned((length - 1) as u64).is_none() {
        panic!("at 4 bytes per sample, length={length} cannot fit in a 64-bit address space");
    }

    let template = ChaCha8Rng::seed_from_u64((seed as u32).into());
    let (mut block, skip) = num_integer::div_mod_floor(offset, BLOCK_SIZE as i64);
    let mut skip = skip as usize;
    let mut noises = Vec::with_capacity(length);
    while noises.len() < length {
        let mut rng = template.clone();
        rng.set_stream(block as u64);
        let take = (BLOCK_SIZE - skip).min(length - noises.len());
        let samples = rng.sample_iter::<f64, _>(StandardNormal);
        noises.extend(samples.skip(skip).take(take).map(|x| x as f32));
        block += 1;
        skip = 0;
    }
    assert_eq!(length, noises.len());
    noises.into()
}

#[cfg(test)]
#[path = "noise/snapshot.rs"] // build.rsからもこのファイルを読み込むため、rustfmt用に明示する。
mod snapshot;

#[cfg(test)]
mod tests {
    use ndarray::s;
    use rstest::rstest;

    use super::generate_initial_noises;

    #[rstest]
    #[case(i32::MIN, i32::MIN)]
    #[case(-1, -257)]
    #[case(42, 0)]
    #[case(i32::MAX, i32::MAX - 257)]
    fn offset_matches_slicing(#[case] seed: i32, #[case] offset: i32) {
        let whole = generate_initial_noises(1024, seed, offset).mapv(f32::to_bits);
        for (start, len) in [
            (0, 0),
            (1, 512),
            (17, 513),
            (255, 2),
            (256, 256),
            (257, 767),
        ] {
            let part = generate_initial_noises(len, seed, offset + start as i32);
            assert_eq!(whole.slice(s![start..start + len]), part.mapv(f32::to_bits));
        }
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    #[should_panic(expected = "cannot fit in a 64-bit address space")]
    fn rejects_index_overflow_before_allocating() {
        generate_initial_noises(usize::MAX, 0, 0);
    }
}
