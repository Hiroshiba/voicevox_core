//! 推論の出力の後処理。

use std::num::NonZero;

use anyhow::anyhow;
use easy_ext::ext;
use itertools::{Itertools as _, chain};
use ndarray::{Array, Array1, Dim, Ix, RemoveAxis};
use typed_floats::{NonNaNFinite, PositiveFinite};

use crate::{
    error::ErrorRepr,
    frame::{FRAME_RATE, TALK_WAVE_SAMPLES_PER_FRAME},
    numerics::non_nan_finite_f32,
};

/// 音声生成の際、音声特徴量の前後に確保すべきマージン幅（フレーム数）
/// モデルの受容野から計算される
pub const MARGIN: usize = 14;

// TODO: typed_floatsにissueかPRを出しに行き、スライス変換かbytemuck対応を入れてもらう
/// 推論結果の`[f32]`を`[NonNaNFinite<f32>]`として解釈する。
///
/// # Errors
///
/// NaNと±infに対して[ErrorRepr::RunModel]。
pub(crate) fn ensure_non_nan_finite(
    xs: &[f32],
    error: fn(&str) -> anyhow::Error,
) -> crate::Result<Vec<NonNaNFinite<f32>>> {
    xs.iter()
        .copied()
        .map(TryInto::try_into)
        .collect::<Result<_, _>>()
        .map_err(|_| {
            let invalid = &chain!(
                xs.iter().copied().any(f32::is_nan).then_some("NaN"),
                xs.contains(&f32::INFINITY).then_some("+inf"),
                xs.contains(&-f32::INFINITY).then_some("-inf"),
            )
            .join(", ");
            assert!(!invalid.is_empty());
            ErrorRepr::RunModel {
                note: None,
                source: error(invalid),
            }
            .into()
        })
}

// FIXME: 推論結果の`-0.0`は`+0.0`と読み替えてもよいのではないか？
// TODO: typed_floatsにissueかPRを出しに行き、スライス変換かbytemuck対応を入れてもらう
/// 推論結果の`[f32]`を`[PositiveFinite<f32>]`として解釈する。
///
/// # Errors
///
/// NaN、+inf、負値（≦ -0.0）に対して[ErrorRepr::RunModel]。
pub(crate) fn ensure_positive_finite(
    xs: &[f32],
    error: fn(&str) -> anyhow::Error,
) -> crate::Result<Vec<PositiveFinite<f32>>> {
    xs.iter()
        .copied()
        .map(TryInto::try_into)
        .collect::<Result<_, _>>()
        .map_err(|_| {
            let invalid = &chain!(
                xs.iter().copied().any(f32::is_nan).then_some("NaN"),
                xs.contains(&f32::INFINITY).then_some("+inf"),
                xs.iter()
                    .copied()
                    .any(f32::is_sign_negative)
                    .then_some("negative (≦ -0.0) values"),
            )
            .join(", ");
            assert!(!invalid.is_empty());
            ErrorRepr::RunModel {
                note: None,
                source: error(invalid),
            }
            .into()
        })
}

/// 追加した安全マージンを生成音声から取り除く
///
/// # Panics
///
/// `internal_state.nrows()`が`2 * TALK_WAVE_SAMPLES_PER_FRAME * MARGIN`より小さいならパニックする。
pub(crate) fn trim_margin_from_wave(wave_with_margin: Array1<f32>) -> Array1<f32> {
    let len = wave_with_margin.len();
    if len < 2 * TALK_WAVE_SAMPLES_PER_FRAME * MARGIN {
        panic!("too short: {len}");
    }
    wave_with_margin.slice_move(ndarray::s![
        MARGIN * TALK_WAVE_SAMPLES_PER_FRAME..len - MARGIN * TALK_WAVE_SAMPLES_PER_FRAME
    ])
}

pub(crate) fn ensure_minimum_phoneme_length(
    mut output: Vec<NonNaNFinite<f32>>,
) -> Vec<PositiveFinite<f32>> {
    const PHONEME_LENGTH_MINIMAL: NonNaNFinite<f32> = non_nan_finite_f32!(0.01);

    for output_item in output.iter_mut() {
        if *output_item < PHONEME_LENGTH_MINIMAL {
            *output_item = PHONEME_LENGTH_MINIMAL;
        }
    }

    const _: () = assert!(PHONEME_LENGTH_MINIMAL.is_sign_positive());
    // TODO: typed_floatsにissueかPRを出しに行き、スライス変換かbytemuck対応を入れてもらう
    output
        .into_iter()
        .map(TryInto::try_into)
        .collect::<Result<_, _>>()
        .expect("should be positive")
}

/// # Errors
///
/// 次の場合[ErrorRepr::RunModel]。
///
/// - 波形の長さからサンプリングレートを算出できない場合
/// - 算出したサンプリングレートが、与えられた`expected_sampling_rate`と異なる場合
pub(crate) fn check_actual_sampling_rate(
    actual_wave_len: usize,
    frame_length: NonZero<usize>,
    expected_sampling_rate: NonZero<u32>,
    name: &'static str,
) -> crate::Result<()> {
    let actual_sampling_rate = {
        let weird_size_err = || {
            ErrorRepr::RunModel {
                note: None,
                source: anyhow!("`{name}` returned weird size of wave"),
            }
            .into()
        };

        let (actual_wave_samples_per_frame, 0) =
            num_integer::div_rem(actual_wave_len, frame_length.get())
        else {
            return Err(weird_size_err());
        };
        let actual_sampling_rate_float = actual_wave_samples_per_frame as f64 * FRAME_RATE;
        let actual_sampling_rate =
            NonZero::new(actual_sampling_rate_float as u32).ok_or_else(weird_size_err)?;
        if actual_sampling_rate.get() as f64 != actual_sampling_rate_float {
            return Err(weird_size_err());
        }
        actual_sampling_rate
    };
    if actual_sampling_rate != expected_sampling_rate {
        return Err(ErrorRepr::RunModel {
            note: None,
            source: anyhow!(
                "`{name}` returned a wave with a sampling rate of {actual_sampling_rate} Hz, \
                 expected {expected_sampling_rate} Hz",
            ),
        }
        .into());
    }
    Ok(())
}

#[ext(Array1ExtForPostProcess)]
impl<T> Array1<T> {
    pub(crate) fn into_vec(self) -> Vec<T> {
        let (vec, offset) = self.into_raw_vec_and_offset();
        if let Some(offset) = offset
            && offset != 0
        {
            unimplemented!("offset = {offset}");
        }
        vec
    }
}

#[ext(ArrayExt)]
impl<T, const N: usize> Array<T, Dim<[Ix; N]>>
where
    Dim<[Ix; N]>: RemoveAxis,
{
    pub(crate) fn squeeze_into_1d(self) -> crate::Result<Array1<T>> {
        let orig_shape = self.dim();
        self.into_dyn()
            .squeeze()
            .into_dimensionality()
            .map_err(|_| {
                let source = anyhow!("could not squeeze a {orig_shape:?} array into a 1D one")
                    .context("unexpected output shape");
                ErrorRepr::RunModel { note: None, source }.into()
            })
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZero;

    use rstest::rstest;

    use crate::{ErrorKind, numerics::non_zero};

    #[rstest]
    #[case(1024, 48000, Ok(()))]
    #[case(512, 24000, Ok(()))]
    #[case(512, 48000, Err(ErrorKind::RunModel))]
    #[case(1023, 48000, Err(ErrorKind::RunModel))]
    #[case(0, 48000, Err(ErrorKind::RunModel))]
    fn check_actual_sampling_rate_works(
        #[case] wave_len: usize,
        #[case] sampling_rate: u32,
        #[case] expected: Result<(), ErrorKind>,
    ) {
        let actual = super::check_actual_sampling_rate(
            wave_len,
            non_zero!(2usize),
            NonZero::new(sampling_rate).unwrap(),
            "sf_decode_v2",
        );
        assert_eq!(expected, actual.map_err(|err| err.kind()));
    }
}
