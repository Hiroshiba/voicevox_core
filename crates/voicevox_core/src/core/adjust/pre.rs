//! 推論の入力の前処理。

use std::num::NonZero;

use easy_ext::ext;
use ndarray::{Array1, Array2, Axis};

/// 音が途切れてしまうのを避けるworkaround処理のためのパディング幅（フレーム数）
// TODO: Rust 1.90であれば`{float}::round`がそのまま使える
pub(crate) const PADDING_FRAME_LENGTH: usize = 38; // (0.4秒 * FRAME_RATE).round()

/// 音が途切れてしまうのを避けるworkaround処理。
// TODO: 改善したらここのpadding処理を取り除く
pub(crate) fn pad_decoder_feature(
    f0: Array1<f32>,
    phoneme: Array2<f32>,
) -> (NonZero<usize>, Array1<f32>, Array2<f32>) {
    const START_AND_END_PADDING_SIZE: NonZero<usize> =
        NonZero::new(2 * PADDING_FRAME_LENGTH).unwrap();

    let length_with_padding = START_AND_END_PADDING_SIZE.saturating_add(f0.len());
    let f0_with_padding = make_f0_with_padding(f0, PADDING_FRAME_LENGTH);
    let phoneme_with_padding = make_phoneme_with_padding(phoneme, PADDING_FRAME_LENGTH);
    return (length_with_padding, f0_with_padding, phoneme_with_padding);

    fn make_f0_with_padding(f0_slice: Array1<f32>, padding_size: usize) -> Array1<f32> {
        // 音が途切れてしまうのを避けるworkaround処理
        // 改善したらこの関数を削除する
        let padding = Array1::<f32>::zeros(padding_size);
        ndarray::concatenate![Axis(0), padding, f0_slice, padding]
    }

    fn make_phoneme_with_padding(phoneme_slice: Array2<f32>, padding_size: usize) -> Array2<f32> {
        // 音が途切れてしまうのを避けるworkaround処理
        // 改善したらこの関数を削除する
        let mut padding = Array2::<f32>::zeros((padding_size, phoneme_slice.ncols()));
        padding
            .slice_mut(ndarray::s![.., 0])
            .assign(&ndarray::arr0(1.0));
        ndarray::concatenate![Axis(0), padding, phoneme_slice, padding]
    }
}

#[ext(Array1ExtForPreProcess)]
impl<T> Array1<T> {
    pub(crate) fn into_one_row(self) -> Array2<T> {
        let n = self.len();
        self.into_shape_with_order([1, n]).expect("should be ok")
    }
}
