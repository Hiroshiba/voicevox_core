use std::{
    collections::BTreeMap,
    fmt::{self, Debug, Display},
    num::NonZero,
    sync::Arc,
};

use derive_more::{Deref, Index};
use derive_new::new;
use enum_map::EnumMap;
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_with::{DisplayFromStr, serde_as};

use crate::{StyleId, VoiceModelId};

use super::{
    super::infer::{
        InferenceDomain,
        domains::{InferenceDomainMap, inference_domain_map_values},
    },
    versions::{v1::ManifestBodyV1, v2::ManifestBodyV2, v3::ManifestBodyV3},
};

impl<'de> Deserialize<'de> for Manifest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        return deserializer.deserialize_any(Visitor);

        struct Visitor;

        impl<'de> de::Visitor<'de> for Visitor {
            type Value = Manifest;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an unsigned integer 'vvm_format_version' field")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: de::MapAccess<'de>,
            {
                let mut root = serde_json::Map::new();
                let mut vvm_format_version = None;

                while let Some(key) = map.next_key::<String>()? {
                    if key == "vvm_format_version" {
                        let value = map.next_value::<serde_json::Value>()?;
                        vvm_format_version =
                            Some(FormatVersion::deserialize(&value).map_err(de::Error::custom)?);
                        root.insert(key, value);
                    } else {
                        let value = map.next_value::<serde_json::Value>()?;
                        root.insert(key, value);
                    }
                }
                let vvm_format_version = vvm_format_version
                    .ok_or_else(|| de::Error::missing_field("vvm_format_version"))?;
                let content_value = serde_json::Value::Object(root);

                let body = match vvm_format_version {
                    FormatVersion::V1 => ManifestBodyV1::deserialize(content_value)
                        .map_err(de::Error::custom)?
                        .into(),
                    FormatVersion::V2 => ManifestBodyV2::deserialize(content_value)
                        .map_err(de::Error::custom)?
                        .into(),
                    FormatVersion::V3 => ManifestBodyV3::deserialize(content_value)
                        .map_err(de::Error::custom)?
                        .try_into()
                        .map_err(de::Error::custom)?,
                };

                Ok(Manifest {
                    vvm_format_version,
                    body,
                })
            }
        }
    }
}

/// モデル内IDの実体
type RawInnerVoiceId = u32;
/// モデル内ID
#[derive(PartialEq, Eq, Clone, Copy, Ord, PartialOrd, Deserialize, Serialize, new, Debug)]
pub(crate) struct InnerVoiceId(RawInnerVoiceId);

impl InnerVoiceId {
    pub(crate) fn raw_id(self) -> RawInnerVoiceId {
        self.0
    }
}

impl Display for InnerVoiceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.raw_id())
    }
}

/// 現在有効なManifestのバージョン
#[derive(Clone, PartialEq, Debug)]
pub(super) enum FormatVersion {
    V1,
    V2,
    V3,
}

impl FormatVersion {
    pub(super) const LATEST: Self = Self::V3;
}

impl<'de> Deserialize<'de> for FormatVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = u64::deserialize(deserializer)?;
        match v {
            1 => Ok(FormatVersion::V1),
            2 => Ok(FormatVersion::V2),
            3 => Ok(FormatVersion::V3),
            _ => Err(de::Error::custom(format!(
                "未知の形式です（`vvm_format_version={v}`）。新しいバージョンのVOICEVOX \
                 COREであれば対応しているかもしれません",
            ))),
        }
    }
}

#[derive(Debug)]
pub(in super::super) struct Manifest {
    pub(super) vvm_format_version: FormatVersion,
    pub(in super::super) body: ManifestBody,
}

#[derive(Debug)]
pub(in super::super) struct ManifestBody {
    pub(in super::super) id: VoiceModelId,
    pub(super) metas_filename: String,
    /// 一部の[`InferenceOperation`]に対するサンプリングレート。
    ///
    /// [`InferenceOperation`]: super::super::infer::InferenceOperation
    pub(super) high_sampling_rate: NonZero<u32>,
    pub(super) domains: InferenceDomainMap<ManifestDomains>,
}

pub(super) type ManifestDomains = inference_domain_map_values!(for<D> Option<ManifestDomain<D>>);

#[derive(derive_more::Debug, Index, Deserialize)]
#[cfg_attr(test, derive(educe::Educe), educe(Default))]
#[debug(bounds(D::Operation: Debug))]
pub(super) struct ManifestDomain<D: InferenceDomain> {
    #[index]
    #[serde(flatten)]
    filenames: EnumMap<D::Operation, ModelFile>,

    #[serde(default)]
    pub(super) style_id_to_inner_voice_id: StyleIdToInnerVoiceId,
}

#[derive(Deserialize, Clone, Debug)]
pub(super) struct ModelFile {
    pub(super) r#type: ModelFileType,
    pub(super) filename: Arc<str>,
}

#[cfg(test)]
impl Default for ModelFile {
    fn default() -> Self {
        Self {
            r#type: ModelFileType::Onnx,
            filename: "".into(),
        }
    }
}

#[derive(Deserialize, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub(super) enum ModelFileType {
    Onnx,
    VvBin,
}

#[serde_as]
#[derive(Default, Clone, derive_more::Debug, Deref, Deserialize)]
#[debug("{_0:?}")]
#[deref(forward)]
pub(crate) struct StyleIdToInnerVoiceId(
    #[serde_as(as = "Arc<BTreeMap<DisplayFromStr, _>>")] Arc<BTreeMap<StyleId, InnerVoiceId>>,
);

#[cfg(test)]
mod tests {
    use std::ops::Deref;

    use rstest::rstest;
    use serde_json::json;

    use super::Manifest;

    #[rstest]
    #[case(
        "{\"vvm_format_version\": 1,
        \"id\": \"a1a2a3a4-b1b2-c1c2-d1d2-d3d4d5d6d7d8\",
        \"metas_filename\": \"metas.json\"}",
        Ok(24000)
    )]
    #[case(
        "{\"vvm_format_version\": 2,
        \"id\": \"a1a2a3a4-b1b2-c1c2-d1d2-d3d4d5d6d7d8\",
        \"metas_filename\": \"metas.json\"}",
        Ok(24000)
    )]
    #[case(
        "{\"vvm_format_version\": 3,
        \"id\": \"a1a2a3a4-b1b2-c1c2-d1d2-d3d4d5d6d7d8\",
        \"metas_filename\": \"metas.json\"}",
        Ok(24000)
    )]
    #[case(
        "{\"vvm_format_version\": 4,
        \"id\": \"a1a2a3a4-b1b2-c1c2-d1d2-d3d4d5d6d7d8\",
        \"metas_filename\": \"metas.json\"}",
        Err(
            "未知の形式です（`vvm_format_version=4`）。新しいバージョンのVOICEVOX COREであれば対応しているかもしれません at line 1 column 24"
        )
    )]
    fn vvm_format_version_works(
        #[case] input: &str,
        #[case] expected: Result<u32, &str>,
    ) -> anyhow::Result<()> {
        let actual = serde_json::from_str::<Manifest>(input).map_err(|e| e.to_string());
        let actual = actual
            .as_ref()
            .map(|manifest| manifest.body.high_sampling_rate.get())
            .map_err(Deref::deref);
        assert_eq!(expected, actual);
        Ok(())
    }

    #[rstest]
    #[case("frame_decode_v1", &["sf_decode"])]
    #[case("talk", &["predict_duration", "predict_intonation", "decode"])]
    #[case(
        "streaming_talk",
        &[
            "predict_duration",
            "predict_intonation",
            "generate_full_intermediate",
            "render_audio_segment",
        ],
    )]
    fn frame_decode_v2_excludes_24khz_domains(#[case] domain: &str, #[case] operations: &[&str]) {
        let file = json!({ "type": "onnx", "filename": "model.onnx" });
        let mut input = json!({
            "vvm_format_version": 3,
            "id": uuid::Uuid::nil().to_string(),
            "metas_filename": "metas.json",
            "high_sampling_rate": 48000
        });
        input[domain] = operations.iter().map(|&op| (op, file.clone())).collect();

        let manifest = serde_json::from_value::<Manifest>(input.clone()).unwrap();
        assert_eq!(manifest.body.high_sampling_rate.get(), 24000);

        input["frame_decode_v2"] = json!({ "sf_decode_v2": file });
        let err = serde_json::from_value::<Manifest>(input)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`frame_decode_v2`") && err.contains(&format!("`{domain}`")));
    }
}
