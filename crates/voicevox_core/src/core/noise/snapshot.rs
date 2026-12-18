use std::fmt::Write as _;

use super::generate_initial_noises;

// build.rsではホスト上で実行するため、ターゲット上でもテストする。
#[cfg_attr(test, test)]
pub(super) fn initial_noises_match_snapshot() {
    let mut expected = include_str!("snapshot.txt").lines();
    for seed in [-1, 0, 15, 42] {
        for offset in [-257, -1, 0, 1, 255, 1023, 1_000_000_000] {
            let mut actual = format!("seed={seed} offset={offset}");
            for x in generate_initial_noises(8, seed, offset) {
                write!(actual, " {:08x}", x.to_bits()).unwrap();
            }
            assert_eq!(
                expected.next(),
                Some(actual.as_str()),
                "initial noise differs from the snapshot. Check the versions of rand, rand_chacha, rand_core and rand_distr",
            );
        }
    }
    assert!(expected.next().is_none(), "unexpected extra snapshot data");
}
