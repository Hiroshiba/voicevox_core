use std::{
    collections::BTreeSet,
    fmt::{self, Debug, Display},
    marker::PhantomData,
    num::NonZero,
};

use duplicate::duplicate;
use educe::Educe;
use enum_map::EnumMap;
use indexmap::IndexMap;
use itertools::{Itertools as _, iproduct};
use thiserror::Error;

use crate::{
    StyleType,
    error::{
        ApiNameInErrorMessages, ApiNamesInErrorMessages, ErrorRepr, LoadModelError,
        LoadModelErrorKind, LoadModelResult,
    },
};

use super::{
    infer::{
        self, InferenceDomain, InferenceInputSignature, InferenceRuntime, InferenceSessionOptions,
        InferenceSignature,
        domains::{
            FrameDecodeV1Domain, FrameDecodeV2Domain, InferenceDomainMap, SingingTeacherV1Domain,
            SingingTeacherV2Domain, StreamingTalkDomain, TalkDomain, inference_domain_map_values,
        },
        session_set::InferenceSessionSet,
    },
    metas::{self, ExtendedCharacter, ExtendedStyleMeta, StyleId, VoiceModelMeta},
    voice_model::{
        ModelBytesWithInnerVoiceIdsByDomain, VoiceModelHeader, VoiceModelId,
        manifest::{InnerVoiceId, StyleIdToInnerVoiceId},
    },
};

/// `Synthesizer::load_voice_model`の実行時に、同じ[`id`]の`VoiceModelFile`が既に読み込まれていたときのふるまい。
///
/// [`id`]: VoiceModelId
#[cfg_attr(doc, doc(alias = "VoicevoxLoadVoiceModelOptions"))]
#[derive(Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
#[cfg_attr(test, derive(strum::EnumIter))]
#[non_exhaustive]
pub enum OnExistingVoiceModelId {
    /// エラー。
    ///
    /// デフォルトのふるまい。
    #[default]
    Error,

    /// 再読み込みする。
    ///
    /// VOICEVOX
    /// COREでは、長文のテキストを一度に音声合成するとCPU/GPUメモリが大量に占有されたままになる。再読み込みを行うとメモリの使用量が元に戻る。
    ///
    /// ただし以下の条件を満たす場合、満たさなくなるまで古いメモリは解放されない。
    ///
    /// - 指定された音声モデルを使った処理が実行中。
    /// - 指定された音声モデルを使った`SynthesisStream`が存在している。
    Reload,

    /// 何もしない。
    Skip,
}

// TODO: 次の破壊的変更のときに、別々のエラーに分離する

#[derive(Debug, Error)]
pub(crate) struct StyleNotFoundError {
    style_id: StyleId,
    details: StyleNotFoundErrorDetails,
}

#[derive(Debug)]
pub(crate) enum StyleNotFoundErrorDetails {
    NoSuchStyleId,
    MissingFeatures {
        expected: BTreeSet<StyleFeature>,
        actual: BTreeSet<StyleFeature>,
    },
}

impl Display for StyleNotFoundError {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { style_id, .. } = self;

        match &self.details {
            StyleNotFoundErrorDetails::NoSuchStyleId => {
                write!(fmt, "ID `{style_id}`のスタイルが見つかりませんでした。")?;
                match ApiNamesInErrorMessages::get().synthesizer_unload_voice_model {
                    ApiNameInErrorMessages::Some(unload_voice_model) => write!(
                        fmt,
                        "対応する音声モデルがまだ読み込まれていないか、\
                         `{unload_voice_model}`により取り除かれています",
                    ),
                    ApiNameInErrorMessages::Na => {
                        fmt.write_str("対応する音声モデルがまだ読み込まれていません")
                    }
                }
            }
            StyleNotFoundErrorDetails::MissingFeatures { expected, actual } => write!(
                fmt,
                "ID `{style_id}`のスタイルが持つ機能は`{{{actual}}}`ですが、\
                 この操作を行うには`{expected}`が必要です",
                actual = actual.iter().format(", "),
                expected = expected.iter().format(" | "),
            ),
        }
    }
}

// TODO: VOICEVOX/voicevox_project#102
/// スタイルが利用できる推論ドメイン。スタイルの種類が同じでも、モデルによってバージョンが異なる。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, strum::Display)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum StyleFeature {
    TalkV1,
    TalkV2,
    SingingTeacherV1,
    SingingTeacherV2,
    FrameDecodeV1,
    FrameDecodeV2,
}

#[derive(Debug)]
pub(crate) struct Status<R: InferenceRuntime> {
    pub(crate) rt: &'static R,
    loaded_models: std::sync::Mutex<LoadedModels<R>>,
    session_options: InferenceDomainMap<SessionOptionsByDomain>,
}

impl<R: InferenceRuntime> Status<R> {
    pub(crate) fn new(
        rt: &'static R,
        session_options: InferenceDomainMap<SessionOptionsByDomain>,
    ) -> Self {
        Self {
            rt,
            loaded_models: Default::default(),
            session_options,
        }
    }

    pub(crate) fn insert_model(
        &self,
        model_header: &VoiceModelHeader,
        model_contents: &InferenceDomainMap<ModelBytesWithInnerVoiceIdsByDomain>,
        on_existing: OnExistingVoiceModelId,
    ) -> crate::Result<()> {
        self.loaded_models
            .lock()
            .unwrap()
            .ensure_acceptable(model_header, on_existing)?;

        let session_sets_with_inner_ids = model_contents
            .create_session_sets(self.rt, &self.session_options)
            .map_err(|source| LoadModelError {
                path: model_header.path.clone(),
                context: LoadModelErrorKind::InvalidModelData,
                source: Some(source),
            })?;

        self.loaded_models.lock().unwrap().insert(
            model_header,
            session_sets_with_inner_ids,
            on_existing,
        )?;
        Ok(())
    }

    pub(crate) fn unload_model(&self, voice_model_id: VoiceModelId) -> crate::Result<()> {
        self.loaded_models.lock().unwrap().remove(voice_model_id)
    }

    pub(crate) fn metas(&self) -> VoiceModelMeta {
        self.loaded_models.lock().unwrap().metas()
    }

    /// 与えられた`style_id`と`Ds`に対応する推論セッション、モデル内ID、サンプリングレートを持つ`Inferer`を返す。
    ///
    /// `StyleId` → `InnerVoiceId`のマッピングが存在しない場合は、`InnerVoiceId`としては
    /// `style_id`と同じ値を返す。
    pub(crate) fn inferer<A, Ds: InferenceDomainCandidates>(
        &self,
        style_id: StyleId,
    ) -> crate::Result<Ds::Output<A, R>> {
        Ds::inferer::<A, R>(&self.loaded_models.lock().unwrap(), style_id)
    }

    pub(crate) fn is_loaded_model(&self, voice_model_id: VoiceModelId) -> bool {
        self.loaded_models
            .lock()
            .unwrap()
            .contains_voice_model(voice_model_id)
    }

    // FIXME: この関数はcompatible_engineとテストでのみ使われるが、テストのために`StyleType`を
    // 引数に含めるようにする
    pub(crate) fn is_loaded_model_by_style_id(&self, style_id: StyleId) -> bool {
        self.loaded_models.lock().unwrap().contains_style(style_id)
    }
}

/// 読み込んだモデルの`Session`とそのメタ情報を保有し、追加/削除/取得の操作を提供する。
///
/// この構造体のメソッドは、すべて一瞬で完了すべきである。
#[derive(Educe)]
#[educe(Default(bound = "R: InferenceRuntime"))]
pub(crate) struct LoadedModels<R: InferenceRuntime>(IndexMap<VoiceModelId, LoadedModel<R>>);

impl<R: InferenceRuntime> Debug for LoadedModels<R> {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_map()
            .entries(self.0.keys().map(|id| (id, format_args!("_"))))
            .finish()
    }
}

struct LoadedModel<R: InferenceRuntime> {
    metas: Vec<ExtendedCharacter>,
    session_sets_with_inner_ids: InferenceDomainMap<SessionSetsWithInnerVoiceIdsByDomain<R>>,
}

impl<R: InferenceRuntime> LoadedModels<R> {
    fn metas(&self) -> VoiceModelMeta {
        metas::merge(self.characters().map(|character| &character.meta))
    }

    fn inferer<A, D: InferenceDomainExt>(&self, style_id: StyleId) -> Option<Inferer<A, R, D>> {
        self.styles_with_id(style_id).find_map(|(model, style)| {
            let (inner_voice_ids, session_set) = model
                .session_sets_with_inner_ids
                .get::<D>(style.meta.r#type)?;
            let inner_voice_id = inner_voice_ids
                .get(&style_id)
                .copied()
                .unwrap_or_else(|| InnerVoiceId::new(style_id.0));
            Some(Inferer {
                session_set: session_set.clone(),
                inner_voice_id,
                sampling_rate: style.sampling_rate,
                _marker: PhantomData,
            })
        })
    }

    fn contains_voice_model(&self, model_id: VoiceModelId) -> bool {
        self.0.contains_key(&model_id)
    }

    fn contains_style(&self, style_id: StyleId) -> bool {
        self.styles_with_id(style_id).next().is_some()
    }

    fn style_not_found_error(
        &self,
        style_id: StyleId,
        expected: impl Into<BTreeSet<StyleFeature>>,
    ) -> StyleNotFoundError {
        let mut actual = None;
        for (model, style) in self.styles_with_id(style_id) {
            model
                .session_sets_with_inner_ids
                .visit_style_type(style.meta.r#type, actual.get_or_insert_default());
        }
        let details = match actual {
            None => StyleNotFoundErrorDetails::NoSuchStyleId,
            Some(actual) => StyleNotFoundErrorDetails::MissingFeatures {
                expected: expected.into(),
                actual,
            },
        };
        StyleNotFoundError { style_id, details }
    }

    /// 音声モデルを受け入れ可能かをチェックする。
    ///
    /// # Errors
    ///
    /// 次の場合にエラーを返す。
    ///
    /// 1. `on_existing`が`Error`かつ、現在持っている音声モデルIDが`model_header`と重複するとき
    /// 2. 1.を満たさず、現在持っているスタイルIDが`model_header`と重複するとき
    // FIXME: コメントとテストを書く
    // - https://github.com/VOICEVOX/voicevox_core/pull/761#discussion_r1589978521
    // - https://github.com/VOICEVOX/voicevox_core/pull/761#discussion_r1589976759
    fn ensure_acceptable(
        &self,
        model_header: &VoiceModelHeader,
        on_existing: OnExistingVoiceModelId,
    ) -> LoadModelResult<()> {
        let error = |context| LoadModelError {
            path: model_header.path.clone(),
            context,
            source: None,
        };

        if self.0.contains_key(&model_header.manifest.id) {
            return match on_existing {
                OnExistingVoiceModelId::Error => {
                    Err(error(LoadModelErrorKind::ModelAlreadyLoaded {
                        id: model_header.manifest.id,
                    }))
                }
                OnExistingVoiceModelId::Reload | OnExistingVoiceModelId::Skip => Ok(()),
            };
        }

        // FIXME: https://github.com/VOICEVOX/voicevox_core/pull/761#discussion_r1590200343

        let loaded = self.characters().map(|character| &character.meta);
        let external = model_header.metas.iter();
        for (loaded, external) in iproduct!(loaded, external) {
            if loaded.speaker_uuid == external.speaker_uuid {
                loaded.warn_diff_except_styles(external);
            }
        }

        let loaded = self.styles().map(|(_, style)| style.meta.id);
        let external = model_header
            .metas
            .iter()
            .flat_map(|character| &character.styles)
            .map(|style| style.id);
        if let Some((id, _)) =
            iproduct!(loaded, external).find(|(loaded, external)| loaded == external)
        {
            return Err(error(LoadModelErrorKind::StyleAlreadyLoaded { id }));
        }
        Ok(())
    }

    fn insert(
        &mut self,
        model_header: &VoiceModelHeader,
        session_sets_with_inner_ids: InferenceDomainMap<SessionSetsWithInnerVoiceIdsByDomain<R>>,
        on_existing: OnExistingVoiceModelId,
    ) -> crate::Result<()> {
        self.ensure_acceptable(model_header, on_existing)?;

        let entry = self.0.entry(model_header.manifest.id);
        let model = LoadedModel {
            metas: model_header.extended_metas(),
            session_sets_with_inner_ids,
        };

        match entry {
            indexmap::map::Entry::Occupied(mut entry) => match on_existing {
                OnExistingVoiceModelId::Error => {
                    unreachable!("should have been rejected by `ensure_acceptable`");
                }
                OnExistingVoiceModelId::Reload => {
                    entry.insert(model);
                    Ok(())
                }
                OnExistingVoiceModelId::Skip => Ok(()),
            },
            indexmap::map::Entry::Vacant(entry) => {
                entry.insert(model);
                Ok(())
            }
        }
    }

    fn remove(&mut self, model_id: VoiceModelId) -> crate::Result<()> {
        if self.0.shift_remove(&model_id).is_none() {
            return Err(ErrorRepr::ModelNotFound { model_id }.into());
        }
        Ok(())
    }

    fn characters(&self) -> impl Iterator<Item = &ExtendedCharacter> + Clone {
        self.0.values().flat_map(|LoadedModel { metas, .. }| metas)
    }

    fn styles(&self) -> impl Iterator<Item = (&LoadedModel<R>, ExtendedStyleMeta<'_>)> {
        self.0.values().flat_map(|model| {
            model
                .metas
                .iter()
                .flat_map(ExtendedCharacter::styles)
                .map(move |style| (model, style))
        })
    }

    fn styles_with_id(
        &self,
        style_id: StyleId,
    ) -> impl Iterator<Item = (&LoadedModel<R>, ExtendedStyleMeta<'_>)> {
        self.styles()
            .filter(move |(_, style)| style.meta.id == style_id)
    }
}

pub(crate) trait InferenceDomainExt: InferenceDomain {
    const FEATURE: StyleFeature;

    fn visit<R: InferenceRuntime>(
        map: &InferenceDomainMap<SessionSetsWithInnerVoiceIdsByDomain<R>>,
    ) -> Option<&(StyleIdToInnerVoiceId, InferenceSessionSet<R, Self>)>;
}

macro_rules! impl_inference_domain_ext {
    ($($domain:ident => $field:ident, $feature:ident;)+) => {
        $(
            impl InferenceDomainExt for $domain {
                const FEATURE: StyleFeature = StyleFeature::$feature;

                fn visit<R: InferenceRuntime>(
                    map: &InferenceDomainMap<SessionSetsWithInnerVoiceIdsByDomain<R>>,
                ) -> Option<&(StyleIdToInnerVoiceId, InferenceSessionSet<R, Self>)> {
                    map.$field.as_ref()
                }
            }
        )+

        impl<R: InferenceRuntime> InferenceDomainMap<SessionSetsWithInnerVoiceIdsByDomain<R>> {
            /// このモデルで`style_type`のスタイルが利用できる機能を`features`に追加する。
            fn visit_style_type(
                &self,
                style_type: StyleType,
                features: &mut BTreeSet<StyleFeature>,
            ) {
                $(
                    if self.get::<$domain>(style_type).is_some() {
                        features.insert($domain::FEATURE);
                    }
                )+
            }
        }
    };
}

impl_inference_domain_ext! {
    TalkDomain             => talk,               TalkV1;
    StreamingTalkDomain    => streaming_talk,     TalkV2;
    SingingTeacherV1Domain => singing_teacher_v1, SingingTeacherV1;
    SingingTeacherV2Domain => singing_teacher_v2, SingingTeacherV2;
    FrameDecodeV1Domain    => frame_decode_v1,    FrameDecodeV1;
    FrameDecodeV2Domain    => frame_decode_v2,    FrameDecodeV2;
}

/// [`Status::inferer`]で探す`InferenceDomain`の候補。
pub(crate) trait InferenceDomainCandidates {
    type Output<A, R: InferenceRuntime>;

    fn inferer<A, R: InferenceRuntime>(
        loaded_models: &LoadedModels<R>,
        style_id: StyleId,
    ) -> crate::Result<Self::Output<A, R>>;
}

impl<D: InferenceDomainExt> InferenceDomainCandidates for D {
    type Output<A, R: InferenceRuntime> = Inferer<A, R, D>;

    fn inferer<A, R: InferenceRuntime>(
        loaded_models: &LoadedModels<R>,
        style_id: StyleId,
    ) -> crate::Result<Self::Output<A, R>> {
        loaded_models.inferer::<A, D>(style_id).ok_or_else(|| {
            loaded_models
                .style_not_found_error(style_id, [D::FEATURE])
                .into()
        })
    }
}

impl<D1: InferenceDomainExt, D2: InferenceDomainExt> InferenceDomainCandidates for (D1, D2) {
    type Output<A, R: InferenceRuntime> = MaybeLegacyInferer<A, R, D1, D2>;

    fn inferer<A, R: InferenceRuntime>(
        loaded_models: &LoadedModels<R>,
        style_id: StyleId,
    ) -> crate::Result<Self::Output<A, R>> {
        loaded_models
            .inferer::<A, D1>(style_id)
            .map(MaybeLegacyInferer::Legacy)
            .or_else(|| {
                loaded_models
                    .inferer::<A, D2>(style_id)
                    .map(MaybeLegacyInferer::Modern)
            })
            .ok_or_else(|| {
                loaded_models
                    .style_not_found_error(style_id, [D1::FEATURE, D2::FEATURE])
                    .into()
            })
    }
}

#[cfg_attr(test, derive(derive_more::Debug))]
pub(crate) enum MaybeLegacyInferer<A, R: InferenceRuntime, D1: InferenceDomain, D2: InferenceDomain>
{
    Legacy(Inferer<A, R, D1>),
    Modern(Inferer<A, R, D2>),
}

impl<A, R: InferenceRuntime, D1: InferenceDomain, D2: InferenceDomain>
    MaybeLegacyInferer<A, R, D1, D2>
{
    pub(crate) fn sampling_rate(&self) -> NonZero<u32> {
        match self {
            Self::Legacy(inferer) => inferer.sampling_rate,
            Self::Modern(inferer) => inferer.sampling_rate,
        }
    }
}

#[derive(Educe, derive_more::Debug)]
#[educe(Clone)]
pub(crate) struct Inferer<A, R: InferenceRuntime, D: InferenceDomain> {
    #[debug("_")]
    session_set: InferenceSessionSet<R, D>,
    inner_voice_id: InnerVoiceId,
    pub(crate) sampling_rate: NonZero<u32>,
    #[debug(ignore)]
    _marker: PhantomData<fn(A) -> A>,
}

impl<A: infer::AsyncExt, R: InferenceRuntime, D: InferenceDomain> Inferer<A, R, D> {
    pub(crate) async fn run<F, I>(
        &self,
        input: F,
        cancellable: A::Cancellable,
    ) -> crate::Result<<I::Signature as InferenceSignature>::Output>
    where
        F: FnOnce(InnerVoiceId) -> I,
        I: InferenceInputSignature<Signature: InferenceSignature<Domain = D>>,
    {
        self.session_set
            .get()
            .run::<A>(input(self.inner_voice_id), cancellable)
            .await
    }
}

impl<R: InferenceRuntime> InferenceDomainMap<SessionSetsWithInnerVoiceIdsByDomain<R>> {
    fn get<D: InferenceDomainExt>(
        &self,
        style_type: StyleType,
    ) -> Option<&(StyleIdToInnerVoiceId, InferenceSessionSet<R, D>)> {
        let sessions = D::visit(self)?;
        D::style_types().contains(&style_type).then_some(sessions)
    }
}

impl InferenceDomainMap<ModelBytesWithInnerVoiceIdsByDomain> {
    fn create_session_sets<R: InferenceRuntime>(
        &self,
        rt: &R,
        session_options: &InferenceDomainMap<SessionOptionsByDomain>,
    ) -> anyhow::Result<InferenceDomainMap<SessionSetsWithInnerVoiceIdsByDomain<R>>> {
        duplicate! {
            [
                field;
                [ talk ];
                [ streaming_talk ];
                [ singing_teacher_v1 ];
                [ singing_teacher_v2 ];
                [ frame_decode_v1 ];
                [ frame_decode_v2 ];
            ]
            let field = self
                .field
                .as_ref()
                .map(|(inner_voice_ids, model_bytes)| {
                    let session_set = InferenceSessionSet::new(rt, model_bytes, &session_options.field)?;
                    Ok::<_, anyhow::Error>((inner_voice_ids.clone(), session_set))
                })
                .transpose()?;
        }

        Ok(InferenceDomainMap {
            talk,
            streaming_talk,
            singing_teacher_v1,
            singing_teacher_v2,
            frame_decode_v1,
            frame_decode_v2,
        })
    }
}

type SessionOptionsByDomain =
    inference_domain_map_values!(for<D> EnumMap<D::Operation, InferenceSessionOptions>);

type SessionSetsWithInnerVoiceIdsByDomain<R> =
    inference_domain_map_values!(for<D> Option<(StyleIdToInnerVoiceId, InferenceSessionSet<R, D>)>);

#[cfg(test)]
mod tests {
    use std::sync::{Arc, LazyLock};

    use enum_map::{Enum, EnumMap, enum_map};
    use ndarray::{Array, Dimension};
    use pretty_assertions::assert_eq;
    use rstest::{fixture, rstest};
    use serde_json::json;
    use strum::IntoEnumIterator as _;
    use uuid::{Uuid, uuid};

    use crate::{
        OnExistingVoiceModelId, SupportedDevices,
        core::infer::domains::{
            FrameDecodeV2Domain, SingingTeacherV1Domain, SingingTeacherV2Domain,
            StreamingTalkDomain,
        },
        frame::DEFAULT_SAMPLING_RATE,
    };

    use super::{
        super::{
            devices::{DeviceSpec, GpuSpec},
            infer::{
                InferenceOperation, InferenceRuntime, InferenceSessionOptions, InputScalarKind,
                OutputScalarKind, OutputTensor, ParamInfo, PushInputTensor,
                domains::{
                    FrameDecodeV1Operation, FrameDecodeV2Operation, InferenceDomainMap,
                    SingingTeacherV1Operation, SingingTeacherV2Operation, StreamingTalkOperation,
                    TalkDomain, TalkOperation, inference_domain_map,
                },
            },
            voice_model::{
                ModelBytes, ModelBytesWithInnerVoiceIdsByDomain, VoiceModelHeader,
                manifest::Manifest,
            },
        },
        ExtendedCharacter, LoadedModel, Status,
    };

    #[rstest]
    #[case(DeviceSpec::Gpu(GpuSpec::Cuda), 0)]
    #[case(DeviceSpec::Gpu(GpuSpec::Cuda), 1)]
    #[case(DeviceSpec::Gpu(GpuSpec::Cuda), 8)]
    #[case(DeviceSpec::Cpu, 2)]
    #[case(DeviceSpec::Cpu, 4)]
    #[case(DeviceSpec::Cpu, 8)]
    #[case(DeviceSpec::Cpu, 0)]
    fn status_new_works(#[case] device_for_heavy: DeviceSpec, #[case] cpu_num_threads: u16) {
        let light_session_options = InferenceSessionOptions::new(cpu_num_threads, DeviceSpec::Cpu);
        let heavy_session_options = InferenceSessionOptions::new(cpu_num_threads, device_for_heavy);
        let session_options = InferenceDomainMap {
            talk: enum_map! {
                TalkOperation::PredictDuration | TalkOperation::PredictIntonation => {
                    light_session_options
                }
                TalkOperation::Decode => heavy_session_options,
            },
            streaming_talk: enum_map! {
                StreamingTalkOperation::PredictDuration
                | StreamingTalkOperation::PredictIntonation
                | StreamingTalkOperation::GenerateFullIntermediate => light_session_options,
                StreamingTalkOperation::RenderAudioSegment => heavy_session_options,
            },
            singing_teacher_v1: enum_map! {
                SingingTeacherV1Operation::PredictSingConsonantLength
                | SingingTeacherV1Operation::PredictSingF0V1
                | SingingTeacherV1Operation::PredictSingVolumeV1 => light_session_options,
            },
            singing_teacher_v2: enum_map! {
                SingingTeacherV2Operation::PredictSingConsonantLength
                | SingingTeacherV2Operation::PredictSingF0V2
                | SingingTeacherV2Operation::PredictSingVolumeV2 => light_session_options,
            },
            frame_decode_v1: enum_map! {
                FrameDecodeV1Operation::SfDecodeV1 => heavy_session_options,
            },
            frame_decode_v2: enum_map! {
                FrameDecodeV2Operation::SfDecodeV2 => heavy_session_options,
            },
        };
        let status = Status::new(&InferenceRuntimeMock, session_options);

        assert_eq!(
            light_session_options,
            status.session_options.streaming_talk[StreamingTalkOperation::PredictDuration],
        );
        assert_eq!(
            light_session_options,
            status.session_options.streaming_talk[StreamingTalkOperation::PredictIntonation],
        );
        assert_eq!(
            light_session_options,
            status.session_options.streaming_talk[StreamingTalkOperation::GenerateFullIntermediate],
        );
        assert_eq!(
            heavy_session_options,
            status.session_options.streaming_talk[StreamingTalkOperation::RenderAudioSegment],
        );

        assert!(status.loaded_models.lock().unwrap().0.is_empty());
    }

    #[rstest]
    fn is_loaded_model_returns_false_for_nonexisting_model_id(
        status: Status<InferenceRuntimeMock>,
    ) {
        assert!(!status.is_loaded_model(uuid!("00000000-0000-4000-a000-000000000001").into()));
    }

    #[rstest]
    fn inferer_keeps_style_sampling_rate(status: Status<InferenceRuntimeMock>) {
        let h = header(uuid!("00000000-0000-4000-a000-000000000001"), [0]);
        status
            .insert_model(&h, &DUMMY_CONTENTS, OnExistingVoiceModelId::Error)
            .unwrap();

        let inferer = status.inferer::<(), TalkDomain>(0.into()).unwrap();
        status.unload_model(h.manifest.id).unwrap();
        assert_eq!(inferer.sampling_rate.get(), 24000);
    }

    #[rstest]
    fn inferer_distinguishes_unknown_style_from_missing_features(
        status: Status<InferenceRuntimeMock>,
    ) {
        let h = header(uuid!("00000000-0000-4000-a000-000000000001"), [0]);
        status
            .insert_model(&h, &DUMMY_CONTENTS, OnExistingVoiceModelId::Error)
            .unwrap();

        let err = status.inferer::<(), TalkDomain>(1.into()).unwrap_err();
        assert_eq!(crate::ErrorKind::StyleNotFound, err.kind());
        assert_eq!(
            "ID `1`のスタイルが見つかりませんでした。対応する音声モデルがまだ読み込まれていないか、\
             `Synthesizer::unload_voice_model`により取り除かれています",
            err.to_string(),
        );

        let err = status
            .inferer::<(), StreamingTalkDomain>(0.into())
            .unwrap_err();
        assert_eq!(crate::ErrorKind::StyleNotFound, err.kind());
        assert_eq!(
            "ID `0`のスタイルが持つ機能は`{talk_v1}`ですが、\
             この操作を行うには`talk_v2`が必要です",
            err.to_string(),
        );

        let err = status
            .inferer::<(), (SingingTeacherV1Domain, SingingTeacherV2Domain)>(0.into())
            .unwrap_err();
        assert_eq!(crate::ErrorKind::StyleNotFound, err.kind());
        assert_eq!(
            "ID `0`のスタイルが持つ機能は`{talk_v1}`ですが、\
             この操作を行うには`singing_teacher_v1 | singing_teacher_v2`が必要です",
            err.to_string(),
        );
    }

    #[rstest]
    fn missing_features_reports_versions_for_each_style(status: Status<InferenceRuntimeMock>) {
        let model = LoadedModel {
            metas: vec![ExtendedCharacter {
                meta: serde_json::from_value(json!({
                    "name": "",
                    "styles": [
                        { "id": 0, "name": "", "type": "singing_teacher" },
                        { "id": 1, "name": "", "type": "frame_decode" },
                        { "id": 2, "name": "", "type": "sing" }
                    ],
                    "version": "",
                    "speaker_uuid": ""
                }))
                .unwrap(),
                sampling_rate: DEFAULT_SAMPLING_RATE,
            }],
            session_sets_with_inner_ids: InferenceDomainMap {
                singing_teacher_v2: Some(Default::default()),
                frame_decode_v1: Some(Default::default()),
                ..inference_domain_map!(None)
            },
        };
        status
            .loaded_models
            .lock()
            .unwrap()
            .0
            .insert(Uuid::nil().into(), model);

        let err = status
            .inferer::<(), SingingTeacherV1Domain>(0.into())
            .unwrap_err();
        assert_eq!(
            "ID `0`のスタイルが持つ機能は`{singing_teacher_v2}`ですが、\
             この操作を行うには`singing_teacher_v1`が必要です",
            err.to_string(),
        );

        let err = status
            .inferer::<(), FrameDecodeV2Domain>(1.into())
            .unwrap_err();
        assert_eq!(
            "ID `1`のスタイルが持つ機能は`{frame_decode_v1}`ですが、\
             この操作を行うには`frame_decode_v2`が必要です",
            err.to_string(),
        );

        let err = status
            .inferer::<(), (TalkDomain, StreamingTalkDomain)>(2.into())
            .unwrap_err();
        assert_eq!(
            "ID `2`のスタイルが持つ機能は`{singing_teacher_v2, frame_decode_v1}`ですが、\
             この操作を行うには`talk_v1 | talk_v2`が必要です",
            err.to_string(),
        );
    }

    #[rstest]
    fn insert_model_without_id_duplications_succeeds_regardless_of_on_existing(
        status: Status<InferenceRuntimeMock>,
    ) {
        let h1 = &header(uuid!("00000000-0000-4000-a000-000000000001"), [0, 1]);
        let h2 = &header(uuid!("00000000-0000-4000-a000-000000000002"), [2, 3]);

        for o in OnExistingVoiceModelId::iter() {
            status.insert_model(h1, &DUMMY_CONTENTS, o).unwrap();
            status.insert_model(h2, &DUMMY_CONTENTS, o).unwrap();
            assert!(status.is_loaded_model(h1.manifest.id));
            assert!(status.is_loaded_model(h2.manifest.id));

            status.unload_model(h1.manifest.id).unwrap();
            status.unload_model(h2.manifest.id).unwrap();
            assert!(!status.is_loaded_model(h1.manifest.id));
            assert!(!status.is_loaded_model(h2.manifest.id));
        }
    }

    #[rstest]
    fn style_id_duplication_is_denied_regardless_of_on_existing(
        status: Status<InferenceRuntimeMock>,
    ) {
        use OnExistingVoiceModelId::Error;

        let h1 = &header(uuid!("00000000-0000-4000-a000-000000000001"), [0, 1]);
        let h2 = &header(uuid!("00000000-0000-4000-a000-000000000002"), [1, 2]);

        status.insert_model(h1, &DUMMY_CONTENTS, Error).unwrap();

        for o in OnExistingVoiceModelId::iter() {
            let err = status.insert_model(h2, &DUMMY_CONTENTS, o).unwrap_err();
            assert_eq!(crate::ErrorKind::StyleAlreadyLoaded, err.kind());
        }
    }

    #[rstest]
    fn same_model_id_bypasses_style_id_check(status: Status<InferenceRuntimeMock>) {
        use OnExistingVoiceModelId::{Error, Reload, Skip};

        let h1 = &header(uuid!("00000000-0000-4000-a000-000000000001"), [0, 1]);
        let h2 = &header(uuid!("00000000-0000-4000-a000-000000000001"), [1, 2]);

        status.insert_model(h1, &DUMMY_CONTENTS, Error).unwrap();

        let err = status.insert_model(h1, &DUMMY_CONTENTS, Error).unwrap_err();
        assert_eq!(crate::ErrorKind::ModelAlreadyLoaded, err.kind());
        status.insert_model(h2, &DUMMY_CONTENTS, Reload).unwrap();
        status.insert_model(h1, &DUMMY_CONTENTS, Skip).unwrap();
    }

    #[rstest]
    fn on_existing_error_denies_model_id_duplication(status: Status<InferenceRuntimeMock>) {
        use OnExistingVoiceModelId::Error;

        let h = &header(uuid!("00000000-0000-4000-a000-000000000001"), [0]);

        status.insert_model(h, &DUMMY_CONTENTS, Error).unwrap();
        let err = status.insert_model(h, &DUMMY_CONTENTS, Error).unwrap_err();
        assert_eq!(crate::ErrorKind::ModelAlreadyLoaded, err.kind());
    }

    #[rstest]
    fn on_existing_reload_allows_model_id_duplication(status: Status<InferenceRuntimeMock>) {
        use OnExistingVoiceModelId::Reload;

        let h = &header(uuid!("00000000-0000-4000-a000-000000000001"), [0]);

        status.insert_model(h, &DUMMY_CONTENTS, Reload).unwrap();
        status.insert_model(h, &DUMMY_CONTENTS, Reload).unwrap();
    }

    #[rstest]
    fn on_existing_skip_allows_model_id_duplication(status: Status<InferenceRuntimeMock>) {
        use OnExistingVoiceModelId::Skip;

        let h = &header(uuid!("00000000-0000-4000-a000-000000000001"), [0]);

        status.insert_model(h, &DUMMY_CONTENTS, Skip).unwrap();
        status.insert_model(h, &DUMMY_CONTENTS, Skip).unwrap();
    }

    #[fixture]
    fn status() -> Status<InferenceRuntimeMock> {
        Status::new(
            &InferenceRuntimeMock,
            inference_domain_map!(enum_map!(_ => InferenceSessionOptions::new(0, DeviceSpec::Cpu))),
        )
    }

    fn header<const N: usize>(model_id: Uuid, styles: [u32; N]) -> VoiceModelHeader {
        let styles = styles
            .into_iter()
            .map(|id| json!({ "id": id, "name": "" }))
            .collect::<Vec<_>>();
        VoiceModelHeader {
            manifest: serde_json::from_str::<Manifest>(&format!(
                r#"
                {{
                  "vvm_format_version": 3,
                  "id": "{model_id}",
                  "metas_filename": "metas.json",
                  "talk": {{
                    "predict_duration": {{
                      "type": "onnx",
                      "filename": "predict_duration.onnx"
                    }},
                    "predict_intonation": {{
                      "type": "onnx",
                      "filename": "predict_intonation.onnx"
                    }},
                    "decode": {{
                      "type": "onnx",
                      "filename": "decode.onnx"
                    }}
                  }}
                }}"#,
            ))
            .unwrap()
            .body,
            metas: serde_json::from_value(json!([{
                "name": "",
                "styles": styles,
                "version": "",
                "speaker_uuid": ""
            }]))
            .unwrap(),
            path: "".into(),
        }
    }

    static DUMMY_CONTENTS: LazyLock<InferenceDomainMap<ModelBytesWithInnerVoiceIdsByDomain>> =
        LazyLock::new(|| InferenceDomainMap {
            talk: Some((
                Default::default(),
                EnumMap::from_fn(|op: TalkOperation| ModelBytes::Onnx(vec![op.into_usize() as u8])),
            )),
            streaming_talk: None,
            singing_teacher_v1: None,
            singing_teacher_v2: None,
            frame_decode_v1: None,
            frame_decode_v2: None,
        });

    struct InferenceRuntimeMock;

    impl InferenceRuntime for InferenceRuntimeMock {
        type Session = ();
        type RunContext = DummyRunContext;

        const DISPLAY_NAME: &'static str = "InferenceRuntimeMock";

        fn supported_devices(&self) -> crate::Result<SupportedDevices> {
            unimplemented!();
        }

        fn test_gpu(&self, _: GpuSpec) -> anyhow::Result<()> {
            unimplemented!();
        }

        fn new_session(
            &self,
            model: &ModelBytes,
            _: InferenceSessionOptions,
        ) -> anyhow::Result<(
            Self::Session,
            Vec<ParamInfo<InputScalarKind>>,
            Vec<ParamInfo<OutputScalarKind>>,
        )> {
            let ModelBytes::Onnx(model) = model else {
                unreachable!()
            };
            let [op] = **model else { unreachable!() };
            let op = TalkOperation::from_usize(op.into());
            let (in_infos, out_infos) = TalkOperation::PARAM_INFOS[op];
            Ok(((), in_infos.to_owned(), out_infos.to_owned()))
        }

        fn run_blocking(_: Self::RunContext) -> anyhow::Result<Vec<OutputTensor>> {
            unimplemented!();
        }

        async fn run_async(_: Self::RunContext, _: bool) -> anyhow::Result<Vec<OutputTensor>> {
            unimplemented!();
        }
    }

    enum DummyRunContext {}

    impl<T> From<Arc<T>> for DummyRunContext {
        fn from(_: Arc<T>) -> Self {
            unimplemented!();
        }
    }

    impl PushInputTensor for DummyRunContext {
        fn push_int64(
            &mut self,
            _: &'static str,
            _: Array<i64, impl Dimension + 'static>,
        ) -> anyhow::Result<()> {
            unimplemented!();
        }

        fn push_float32(
            &mut self,
            _: &'static str,
            _: Array<f32, impl Dimension + 'static>,
        ) -> anyhow::Result<()> {
            unimplemented!();
        }
    }
}
