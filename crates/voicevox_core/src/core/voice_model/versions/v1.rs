//! `vvm_format_version=1`での`Manifest`と`CharacterMeta`。
//!
//! ## 最新版（[`v3`]）との違い
//!
//! - 以下の`InferenceDomain`を受け付けない。
//!     - `streaming_talk`
//!     - `singing_teacher_v2`
//!     - `frame_decode_v2`
//! - 以下の`InferenceDomain`の名前が異なる。
//!     - `singing_teacher_v1`が`singing_teacher`
//!     - `frame_decode_v1`が`frame_decode`
//! - metasでは[`StyleType::StreamingTalk`]を受け付けない。
//!
//! [`v3`]: super::v3

use serde::Deserialize;

use crate::{
    CharacterMeta, CharacterVersion, StyleId, StyleMeta, StyleType, VoiceModelId,
    core::{
        infer::domains::{
            FrameDecodeV1Domain, InferenceDomainMap, SingingTeacherV1Domain, TalkDomain,
        },
        voice_model::manifest::{ManifestBody, ManifestDomain},
    },
    frame::DEFAULT_SAMPLING_RATE,
};

#[derive(Deserialize)]
pub(in super::super) struct ManifestBodyV1 {
    id: VoiceModelId,
    metas_filename: String,
    talk: Option<ManifestDomain<TalkDomain>>,
    singing_teacher: Option<ManifestDomain<SingingTeacherV1Domain>>,
    frame_decode: Option<ManifestDomain<FrameDecodeV1Domain>>,
}

impl From<ManifestBodyV1> for ManifestBody {
    fn from(v1: ManifestBodyV1) -> Self {
        Self {
            id: v1.id,
            metas_filename: v1.metas_filename,
            sampling_rate: DEFAULT_SAMPLING_RATE,
            domains: InferenceDomainMap {
                talk: v1.talk,
                streaming_talk: None,
                singing_teacher_v1: v1.singing_teacher,
                singing_teacher_v2: None,
                frame_decode_v1: v1.frame_decode,
                frame_decode_v2: None,
            },
        }
    }
}

pub(in super::super) type VoiceModelMetaV1 = Vec<CharacterMetaV1>;

#[derive(Deserialize)]
pub(in super::super) struct CharacterMetaV1 {
    name: String,
    styles: Vec<StyleMetaV1>,
    version: CharacterVersion,
    speaker_uuid: String,
    order: Option<u32>,
}

impl From<CharacterMetaV1> for CharacterMeta {
    fn from(v1: CharacterMetaV1) -> Self {
        Self {
            name: v1.name,
            styles: v1.styles.into_iter().map(Into::into).collect(),
            version: v1.version,
            speaker_uuid: v1.speaker_uuid,
            order: v1.order,
        }
    }
}

#[derive(Deserialize)]
struct StyleMetaV1 {
    id: StyleId,
    name: String,
    #[serde(default)]
    r#type: StyleTypeV1,
    order: Option<u32>,
}

impl From<StyleMetaV1> for StyleMeta {
    fn from(value: StyleMetaV1) -> Self {
        Self {
            id: value.id,
            name: value.name,
            r#type: value.r#type.into(),
            order: value.order,
        }
    }
}

#[derive(Default, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StyleTypeV1 {
    #[default]
    Talk,
    SingingTeacher,
    FrameDecode,
    Sing,
}

impl From<StyleTypeV1> for StyleType {
    fn from(value: StyleTypeV1) -> Self {
        match value {
            StyleTypeV1::Talk => Self::Talk,
            StyleTypeV1::SingingTeacher => Self::SingingTeacher,
            StyleTypeV1::FrameDecode => Self::FrameDecode,
            StyleTypeV1::Sing => Self::Sing,
        }
    }
}
