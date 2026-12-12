use std::{collections::BTreeSet, sync::LazyLock};

use enum_map::Enum;
use macros::{InferenceInputSignature, InferenceOperation, InferenceOutputSignature};
use ndarray::{Array1, Array2};
use serde::Deserialize;

use crate::StyleType;

use super::super::{
    InferenceDomain, InferenceInputSignature as _, InferenceOutputSignature as _, OutputTensor,
};

pub(crate) enum FrameDecodeV2Domain {}

impl InferenceDomain for FrameDecodeV2Domain {
    type Operation = FrameDecodeV2Operation;

    fn style_types() -> &'static BTreeSet<StyleType> {
        static STYLE_TYPES: LazyLock<BTreeSet<StyleType>> =
            LazyLock::new(|| [StyleType::FrameDecode, StyleType::Sing].into());
        &STYLE_TYPES
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Enum, InferenceOperation)]
#[serde(rename_all = "snake_case")]
#[inference_operation(
    type Domain = FrameDecodeV2Domain;
)]
pub(crate) enum FrameDecodeV2Operation {
    #[inference_operation(
        type Input = SfDecodeV2Input;
        type Output = SfDecodeV2Output;
    )]
    SfDecodeV2,
}

#[derive(InferenceInputSignature)]
#[inference_input_signature(
    type Signature = SfDecodeV2;
)]
pub(crate) struct SfDecodeV2Input {
    pub(crate) frame_phonemes: Array2<i64>,
    pub(crate) frame_f0s: Array2<f32>,
    pub(crate) frame_volumes: Array2<f32>,
    pub(crate) speaker_id: Array1<i64>,
    pub(crate) frame_tensions: Array2<f32>,
}

#[derive(InferenceOutputSignature)]
pub(crate) struct SfDecodeV2Output {
    pub(crate) wav: Array2<f32>,
}
