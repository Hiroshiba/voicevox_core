//! `vvm_format_version=3`での`Manifest`。

use std::num::NonZero;

use serde::Deserialize;

use crate::{
    VoiceModelId,
    core::{
        infer::domains::InferenceDomainMap,
        voice_model::manifest::{ManifestBody, ManifestDomains},
    },
    frame::DEFAULT_SAMPLING_RATE,
};

const HIGH_SAMPLING_RATE: NonZero<u32> = NonZero::new(48000).unwrap();

#[derive(Deserialize)]
pub(in super::super) struct ManifestBodyV3 {
    id: VoiceModelId,
    metas_filename: String,
    #[serde(flatten)]
    domains: InferenceDomainMap<ManifestDomains>,
}

impl TryFrom<ManifestBodyV3> for ManifestBody {
    type Error = &'static str;

    fn try_from(v3: ManifestBodyV3) -> Result<Self, Self::Error> {
        let domains = v3.domains;
        let has_24khz_output = domains.frame_decode_v1.is_some()
            || domains.talk.is_some()
            || domains.streaming_talk.is_some();
        let high_sampling_rate = match (&domains.frame_decode_v2, &domains.singing_teacher_v2) {
            (Some(_), _) if has_24khz_output => {
                return Err("`frame_decode_v2`は\
                            `frame_decode_v1`、`talk`、`streaming_talk`のいずれとも併用できません");
            }
            (Some(_), Some(_)) | (Some(_), None) | (None, Some(_)) => HIGH_SAMPLING_RATE,
            (None, None) => DEFAULT_SAMPLING_RATE,
        };

        Ok(Self {
            id: v3.id,
            metas_filename: v3.metas_filename,
            high_sampling_rate,
            domains,
        })
    }
}
