use std::{collections::BTreeSet, sync::LazyLock};

use enum_map::Enum;
use macros::{InferenceInputSignature, InferenceOperation, InferenceOutputSignature};
use ndarray::{Array1, Array2};
use serde::Deserialize;

use crate::StyleType;

use super::super::{
    InferenceDomain, InferenceInputSignature as _, InferenceOutputSignature as _, OutputTensor,
};

pub(crate) enum FrameDecodeV1Domain {}

impl InferenceDomain for FrameDecodeV1Domain {
    type Operation = FrameDecodeV1Operation;

    fn style_types() -> &'static BTreeSet<StyleType> {
        static STYLE_TYPES: LazyLock<BTreeSet<StyleType>> =
            LazyLock::new(|| [StyleType::FrameDecode, StyleType::Sing].into());
        &STYLE_TYPES
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Enum, InferenceOperation)]
#[serde(rename_all = "snake_case")]
#[inference_operation(
    type Domain = FrameDecodeV1Domain;
)]
pub(crate) enum FrameDecodeV1Operation {
    #[serde(rename = "sf_decode")]
    #[inference_operation(
        type Input = SfDecodeV1Input;
        type Output = SfDecodeV1Output;
    )]
    SfDecodeV1,
}

#[derive(InferenceInputSignature)]
#[inference_input_signature(
    type Signature = SfDecodeV1;
)]
pub(crate) struct SfDecodeV1Input {
    pub(crate) frame_phonemes: Array2<i64>,
    pub(crate) frame_f0s: Array2<f32>,
    pub(crate) frame_volumes: Array2<f32>,
    pub(crate) speaker_id: Array1<i64>,
}

#[derive(InferenceOutputSignature)]
pub(crate) struct SfDecodeV1Output {
    pub(crate) wav: Array2<f32>,
}
