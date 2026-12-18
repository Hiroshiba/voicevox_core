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

const FRAME_DECODE_V2_SAMPLING_RATE: NonZero<u32> = NonZero::new(48000).unwrap();

#[derive(Deserialize)]
pub(in super::super) struct ManifestBodyV3 {
    id: VoiceModelId,
    metas_filename: String,
    #[serde(flatten)]
    domains: InferenceDomainMap<ManifestDomains>,
}

// こういうルールは`ManifestBodyV3`のコンストラクト時に起動する方が綺麗ではあるが、
// `ManifestBody`になる前に機能しておけばとりあえずよいこととする。
impl TryFrom<ManifestBodyV3> for ManifestBody {
    type Error = &'static str;

    fn try_from(v3: ManifestBodyV3) -> Result<Self, Self::Error> {
        let ManifestBodyV3 { domains, .. } = v3;

        if domains.singing_teacher_v1.is_some() && domains.singing_teacher_v2.is_some() {
            return Err("`singing_teacher_v2`は``singing_teacher_v1`と併用できません");
        }

        let has_24khz_output = domains.frame_decode_v1.is_some()
            || domains.talk.is_some()
            || domains.streaming_talk.is_some();
        let sampling_rate = match domains.frame_decode_v2 {
            Some(_) if has_24khz_output => {
                return Err("`frame_decode_v2`は\
                            `frame_decode_v1`、`talk`、`streaming_talk`のいずれとも併用できません");
            }
            Some(_) => FRAME_DECODE_V2_SAMPLING_RATE,
            None => DEFAULT_SAMPLING_RATE,
        };

        Ok(Self {
            id: v3.id,
            metas_filename: v3.metas_filename,
            sampling_rate,
            domains,
        })
    }
}
