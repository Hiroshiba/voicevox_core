//! `vvm_format_version=2`での`Manifest`と`CharacterMeta`。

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
            high_sampling_rate: DEFAULT_SAMPLING_RATE,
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
