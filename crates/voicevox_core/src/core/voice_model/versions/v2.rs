//! `vvm_format_version=2`での`Manifest`と`CharacterMeta`。
//!
//! ## 最新版（[`v3`]）との違い
//!
//! - 以下の`InferenceDomain`を受け付けない。
//!     - `singing_teacher_v2`
//!     - `frame_decode_v2`
//! - 以下の`InferenceDomain`の名前が異なる。
//!     - `singing_teacher_v1`が`singing_teacher`
//!     - `frame_decode_v1`が`frame_decode`
//!
//! [`v3`]: super::v3

use serde::Deserialize;

use crate::{
    CharacterMeta, VoiceModelId,
    core::{
        infer::domains::{
            FrameDecodeV1Domain, InferenceDomainMap, SingingTeacherV1Domain, StreamingTalkDomain,
            TalkDomain,
        },
        voice_model::manifest::{ManifestBody, ManifestDomain},
    },
    frame::DEFAULT_SAMPLING_RATE,
};

#[derive(Deserialize)]
pub(in super::super) struct ManifestBodyV2 {
    id: VoiceModelId,
    metas_filename: String,
    talk: Option<ManifestDomain<TalkDomain>>,
    streaming_talk: Option<ManifestDomain<StreamingTalkDomain>>,
    singing_teacher: Option<ManifestDomain<SingingTeacherV1Domain>>,
    frame_decode: Option<ManifestDomain<FrameDecodeV1Domain>>,
}

impl From<ManifestBodyV2> for ManifestBody {
    fn from(v2: ManifestBodyV2) -> Self {
        Self {
            id: v2.id,
            metas_filename: v2.metas_filename,
            sampling_rate: DEFAULT_SAMPLING_RATE,
            domains: InferenceDomainMap {
                talk: v2.talk,
                streaming_talk: v2.streaming_talk,
                singing_teacher_v1: v2.singing_teacher,
                singing_teacher_v2: None,
                frame_decode_v1: v2.frame_decode,
                frame_decode_v2: None,
            },
        }
    }
}

pub(in super::super) type VoiceModelMetaV2 = Vec<CharacterMeta>;
