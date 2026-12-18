//! 音声シンセサイザ。
//!
//! メインの部分。[`crate::core`]と[`crate::engine`]の二つはここで用いる。

use anyhow::{Context as _, anyhow, bail, ensure};
use easy_ext::ext;
use educe::Educe;
use enum_map::enum_map;
use futures_core::{FusedStream, Stream};
use futures_lite::FutureExt as _;
use futures_util::TryFutureExt as _;
use ndarray::{Array1, Array2};
use std::{
    fmt::{self, Debug},
    iter,
    marker::PhantomData,
    num::{NonZero, Saturating},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
};
use sync_wrapper::SyncFuture;
use tracing::{info, warn};
use typed_floats::{NonNaNFinite, PositiveFinite, tf32};

use crate::{
    AccentPhrase, AudioFeatureSlice, AudioQuery, OnExistingVoiceModelId, StyleId, VoiceModelId,
    VoiceModelMeta,
    asyncs::{Async, BlockingThreadPool, SingleTasked},
    audio_feature::AudioFeature,
    collections::{NonEmptyIterator as _, NonEmptySlice, NonEmptyVec},
    core::{
        Array1ExtForPostProcess as _, Array1ExtForPreProcess as _, ArrayExt as _,
        adjust::{MARGIN, PADDING_FRAME_LENGTH, check_actual_sampling_rate},
        devices::{self, DeviceSpec, GpuSpec},
        ensure_minimum_phoneme_length, ensure_non_nan_finite, ensure_positive_finite,
        infer::{
            self, InferenceRuntime, InferenceSessionOptions,
            domains::{
                DecodeInput, DecodeOutput, FrameDecodeV1Domain, FrameDecodeV1Operation,
                FrameDecodeV2Domain, FrameDecodeV2Operation, GenerateFullIntermediateInput,
                GenerateFullIntermediateOutput, InferenceDomainMap, RenderAudioSegmentInput,
                RenderAudioSegmentOutput, SingingTeacherV1Domain, SingingTeacherV1Operation,
                SingingTeacherV2Domain, SingingTeacherV2Operation, StreamingTalkDomain,
                StreamingTalkOperation, TalkDomain, TalkOperation, frame_decode_v1,
                frame_decode_v2, singing_teacher_v1, singing_teacher_v2, streaming_talk, talk,
            },
        },
        pad_decoder_feature,
        status::{InferenceDomainCandidates, Inferer, MaybeLegacyInferer, Status},
        trim_margin_from_wave,
        voice_model::{self, manifest::InnerVoiceId},
    },
    dim::AUDIO_FEATURE_BINS,
    engine::{
        IteratorExt as _, PhonemeCode, WAV_PREFIX_LEN,
        audio_length::AudioSegmentation,
        s16le_wav_prefix,
        song::{
            self,
            interpret::{ConsonantLengthsFeature, PhonemeFeature, SfDecoderFeature},
            queries::{FrameAudioQuery, FramePhoneme, Score},
            validate::{ValidatedNote, ValidatedScore},
        },
        talk::{
            DEFAULT_ENABLE_INTERROGATIVE_UPSPEAK, DecoderFeature, ValidatedAccentPhrase,
            ValidatedAudioQuery, create_kana_from_unvalidated, initial_process, parse_kana,
            split_mora,
        },
        to_s16le_pcm, wav_from_s16le,
    },
    error::ErrorRepr,
    frame::{DEFAULT_SAMPLING_RATE, TALK_WAVE_SAMPLES_PER_FRAME},
    future::FutureExt as _,
    numerics::positive_finite_f32,
};

pub const DEFAULT_CPU_NUM_THREADS: u16 = 0;
pub const DEFAULT_HEAVY_INFERENCE_CANCELLABLE: bool =
    <BlockingThreadPool as infer::AsyncExt>::DEFAULT_HEAVY_INFERENCE_CANCELLABLE;

#[derive(derive_more::Debug)]
#[debug(bound(A::Cancellable: Debug))]
struct SynthesisOptions<A: infer::AsyncExt> {
    enable_interrogative_upspeak: bool,
    cancellable: A::Cancellable,
}

impl<A: infer::AsyncExt> Default for SynthesisOptions<A> {
    fn default() -> Self {
        Self {
            enable_interrogative_upspeak: DEFAULT_ENABLE_INTERROGATIVE_UPSPEAK,
            cancellable: A::DEFAULT_HEAVY_INFERENCE_CANCELLABLE,
        }
    }
}

// FIXME: this is dead code
impl<A: infer::AsyncExt> AsRef<SynthesisOptions<A>> for SynthesisOptions<A> {
    fn as_ref(&self) -> &SynthesisOptions<A> {
        self
    }
}

#[derive(Educe, derive_more::Debug)]
#[educe(Default(bound = "A: infer::AsyncExt"))]
#[debug(bound(A::Cancellable: Debug))]
struct TtsOptions<A: infer::AsyncExt> {
    synthesis: SynthesisOptions<A>,
}

impl<A: infer::AsyncExt> AsRef<SynthesisOptions<A>> for TtsOptions<A> {
    fn as_ref(&self) -> &SynthesisOptions<A> {
        &self.synthesis
    }
}

#[derive(derive_more::Debug)]
#[debug(bound(A::Cancellable: Debug))]
struct FrameSynthesisOptions<A: infer::AsyncExt> {
    cancellable: A::Cancellable,
}

impl<A: infer::AsyncExt> Default for FrameSynthesisOptions<A> {
    fn default() -> Self {
        Self {
            cancellable: A::DEFAULT_HEAVY_INFERENCE_CANCELLABLE,
        }
    }
}

#[derive(derive_more::Debug)]
#[debug(bound(A::Cancellable: Debug))]
struct StreamingSynthesisOptions<A: infer::AsyncExt> {
    synthesis: SynthesisOptions<A>,
    segmentation: AudioSegmentation,
}

impl<A: infer::AsyncExt> Default for StreamingSynthesisOptions<A> {
    fn default() -> Self {
        Self {
            synthesis: Default::default(),
            segmentation: Default::default(),
        }
    }
}

/// ハードウェアアクセラレーションモードを設定する設定値。
#[cfg_attr(doc, doc(alias = "VoicevoxAccelerationMode"))]
#[expect(
    clippy::manual_non_exhaustive,
    reason = "バインディングを作るときはexhaustiveとして扱いたい"
)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AccelerationMode {
    /// 実行環境に合った適切なハードウェアアクセラレーションモードを選択する。
    #[default]
    Auto,
    /// ハードウェアアクセラレーションモードを"CPU"に設定する。
    Cpu,
    /// ハードウェアアクセラレーションモードを"GPU"に設定する。
    Gpu,
    #[doc(hidden)]
    __NonExhaustive,
}

#[derive(Debug)]
struct InitializeOptions {
    acceleration_mode: AccelerationMode,
    cpu_num_threads: u16,
}

impl Default for InitializeOptions {
    fn default() -> Self {
        Self {
            acceleration_mode: Default::default(),
            cpu_num_threads: DEFAULT_CPU_NUM_THREADS,
        }
    }
}

#[derive(Default, Clone, Copy, Debug)]
struct LoadVoiceModelOptions {
    on_existing: OnExistingVoiceModelId,
}

trait AsyncExt: infer::AsyncExt {
    async fn unblock<T, F>(f: F) -> T
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static;
}

impl AsyncExt for SingleTasked {
    async fn unblock<T, F>(f: F) -> T
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        f()
    }
}

impl AsyncExt for BlockingThreadPool {
    async fn unblock<T, F>(f: F) -> T
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        ::blocking::unblock(f).await
    }
}

#[derive(derive_more::Debug)]
struct Inner<T, A: Async> {
    status: Arc<Status<crate::blocking::Onnxruntime>>,
    text_analyzer: T,
    use_gpu: bool,
    #[debug(ignore)]
    _marker: PhantomData<fn(A) -> A>,
}

#[derive(derive_more::Debug)]
struct InnerRefWithoutTextAnalyzer<'a, A: Async> {
    status: &'a Arc<Status<crate::blocking::Onnxruntime>>,
    use_gpu: bool,
    #[debug(ignore)]
    _marker: PhantomData<fn(A) -> A>,
}

impl<T> From<Inner<T, BlockingThreadPool>>
    for Inner<AssumeSingleTasked<AssumeBlockable<T>>, SingleTasked>
{
    fn from(from: Inner<T, BlockingThreadPool>) -> Self {
        Self {
            status: from.status,
            text_analyzer: AssumeSingleTasked(AssumeBlockable(from.text_analyzer)),
            use_gpu: from.use_gpu,
            _marker: PhantomData,
        }
    }
}

#[derive(derive_more::Debug)]
#[debug("{_0:?}")]
struct AssumeSingleTasked<T>(T);

impl<T: crate::blocking::TextAnalyzer> crate::nonblocking::TextAnalyzer for AssumeSingleTasked<T> {
    async fn analyze(&self, text: &str) -> anyhow::Result<Vec<AccentPhrase>> {
        self.0.analyze(text)
    }
}

pub struct AssumeBlockable<T>(T);

impl<T: crate::nonblocking::TextAnalyzer> crate::blocking::TextAnalyzer for AssumeBlockable<T> {
    fn analyze(&self, text: &str) -> anyhow::Result<Vec<AccentPhrase>> {
        self.0.analyze(text).block_on()
    }
}

impl<T, A: AsyncExt> Inner<T, A> {
    fn new(
        onnxruntime: &'static crate::blocking::Onnxruntime,
        text_analyzer: T,
        options: &InitializeOptions,
    ) -> crate::Result<Self> {
        #[cfg(windows)]
        list_windows_video_cards();

        let test_gpus = || {
            info!("GPUをテストします:");
            let availabilities = devices::test_gpus(
                GpuSpec::defaults(),
                crate::blocking::Onnxruntime::DISPLAY_NAME,
                onnxruntime.supported_devices()?,
                |gpu| onnxruntime.test_gpu(gpu),
            );
            for line in availabilities.to_string().lines() {
                info!("  {line}");
            }
            crate::Result::Ok(availabilities)
        };

        let device_for_heavy = match options.acceleration_mode {
            AccelerationMode::Auto => match *test_gpus()?.oks() {
                [] => DeviceSpec::Cpu,
                [gpu, ..] => DeviceSpec::Gpu(gpu),
            },
            AccelerationMode::Cpu => DeviceSpec::Cpu,
            AccelerationMode::Gpu => {
                let availabilities = test_gpus()?;
                match *availabilities.oks() {
                    [] => return Err(ErrorRepr::GpuSupport(availabilities).into()),
                    [gpu, ..] => DeviceSpec::Gpu(gpu),
                }
            }
            AccelerationMode::__NonExhaustive => unreachable!(),
        };

        info!("{device_for_heavy}を利用します");

        // 軽いモデルはこちらを使う
        let light_session_options =
            InferenceSessionOptions::new(options.cpu_num_threads, DeviceSpec::Cpu);

        // 重いモデルはこちらを使う
        let heavy_session_options =
            InferenceSessionOptions::new(options.cpu_num_threads, device_for_heavy);

        let status = Status::new(
            onnxruntime,
            InferenceDomainMap {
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
            },
        )
        .into();

        let use_gpu = matches!(device_for_heavy, DeviceSpec::Gpu(_));

        Ok(Self {
            status,
            text_analyzer,
            use_gpu,
            _marker: PhantomData,
        })
    }

    fn without_text_analyzer(&self) -> InnerRefWithoutTextAnalyzer<'_, A> {
        InnerRefWithoutTextAnalyzer {
            status: &self.status,
            use_gpu: self.use_gpu,
            _marker: PhantomData,
        }
    }

    fn fill_debug_struct_body(&self, mut fmt: fmt::DebugStruct<'_, '_>) -> fmt::Result
    where
        T: Debug,
    {
        let Self {
            status,
            text_analyzer,
            use_gpu,
            _marker: _,
        } = self;

        fmt.field("status", status)
            .field("text_analyzer", text_analyzer)
            .field("use_gpu", use_gpu)
            .finish_non_exhaustive()
    }
}

trait AsInner {
    type TextAnalyzer;
    type Async: AsyncExt;
    fn status(&self) -> &Arc<Status<crate::blocking::Onnxruntime>>;
    fn text_analyzer(&self) -> &Self::TextAnalyzer;
    fn use_gpu(&self) -> bool;

    fn onnxruntime(&self) -> &'static crate::blocking::Onnxruntime {
        self.status().rt
    }

    fn is_gpu_mode(&self) -> bool {
        self.use_gpu()
    }

    async fn load_voice_model(
        &self,
        model: &voice_model::Inner<Self::Async>,
        options: LoadVoiceModelOptions,
    ) -> crate::Result<()> {
        // TOCTOUが起きたとしてもモデルを二度ロードするだけで済む。
        // それよりも`Status`のロック期間を最小にすることを優先したい。
        if options.on_existing == OnExistingVoiceModelId::Skip
            && self.is_loaded_voice_model(model.id())
        {
            return Ok(());
        }

        let model_bytes = model.read_inference_models().await?;

        let status = self.status().clone();
        let header = model.header().clone();
        Self::Async::unblock(move || {
            status.insert_model(&header, &model_bytes, options.on_existing)
        })
        .await
    }

    fn unload_voice_model(&self, voice_model_id: VoiceModelId) -> crate::Result<()> {
        self.status().unload_model(voice_model_id)
    }

    fn is_loaded_voice_model(&self, voice_model_id: VoiceModelId) -> bool {
        self.status().is_loaded_model(voice_model_id)
    }

    fn is_loaded_model_by_style_id(&self, style_id: StyleId) -> bool {
        self.status().is_loaded_model_by_style_id(style_id)
    }

    fn metas(&self) -> VoiceModelMeta {
        self.status().metas()
    }

    async fn create_audio_feature(
        &self,
        audio_query: &AudioQuery,
        style_id: StyleId,
        options: &SynthesisOptions<Self::Async>,
    ) -> crate::Result<AudioFeature> {
        let Saturating(frame_length) = audio_query
            .frame_length()
            .enable_interrogative_upspeak(options.enable_interrogative_upspeak)
            .calculate();
        let audio_query = &audio_query.to_validated()?;
        self.inferer::<StreamingTalkDomain>(style_id)?
            .create_audio_feature(audio_query, frame_length, style_id, options)
            .await
    }

    // ここで`impl Into<…>`を要求すると、futureが`Send`ではなくなってしまうらしい。
    async fn render(&self, audio: AudioFeatureSlice<'_>) -> crate::Result<Vec<u8>> {
        self.inferer::<StreamingTalkDomain>(audio.style_id())?
            .render(audio)
            .await
    }

    async fn synthesis(
        &self,
        audio_query: &AudioQuery,
        style_id: StyleId,
        options: &SynthesisOptions<Self::Async>,
    ) -> crate::Result<Vec<u8>> {
        let audio_query = &audio_query.to_validated()?;
        self.inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)?
            .synthesis(audio_query, options)
            .await
    }

    async fn create_accent_phrases_from_kana(
        &self,
        kana: &str,
        style_id: StyleId,
    ) -> crate::Result<Vec<AccentPhrase>> {
        let accent_phrases = parse_kana(kana)?;
        self.inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)?
            .replace_mora_data(accent_phrases)
            .await
            .map(|phrases| phrases.into_iter().map(Into::into).collect())
    }

    async fn replace_mora_data(
        &self,
        accent_phrases: &[AccentPhrase],
        style_id: StyleId,
    ) -> crate::Result<Vec<AccentPhrase>> {
        let accent_phrases = accent_phrases
            .iter()
            .map(AccentPhrase::to_validated)
            .collect::<Result<Vec<_>, _>>()?;

        self.inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)?
            .replace_mora_data(accent_phrases)
            .await
            .map(|phrases| phrases.into_iter().map(Into::into).collect())
    }

    async fn replace_phoneme_length(
        &self,
        accent_phrases: &[AccentPhrase],
        style_id: StyleId,
    ) -> crate::Result<Vec<AccentPhrase>> {
        let accent_phrases = accent_phrases
            .iter()
            .map(AccentPhrase::to_validated)
            .collect::<Result<Vec<_>, _>>()?;

        self.inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)?
            .replace_phoneme_length(accent_phrases)
            .await
            .map(|phrases| phrases.into_iter().map(Into::into).collect())
    }

    async fn replace_mora_pitch(
        &self,
        accent_phrases: &[AccentPhrase],
        style_id: StyleId,
    ) -> crate::Result<Vec<AccentPhrase>> {
        let accent_phrases = accent_phrases
            .iter()
            .map(AccentPhrase::to_validated)
            .collect::<Result<Vec<_>, _>>()?;

        self.inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)?
            .replace_mora_pitch(accent_phrases)
            .await
            .map(|phrases| phrases.into_iter().map(Into::into).collect())
    }

    async fn create_audio_query_from_kana(
        &self,
        kana: &str,
        style_id: StyleId,
    ) -> crate::Result<AudioQuery> {
        let accent_phrases = parse_kana(kana)?;
        let mut audio_query = self
            .inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)?
            .create_audio_query_from_analyzed(accent_phrases)
            .await?;
        if audio_query.kana.as_deref() != Some(kana) {
            if !kana.contains('\0')
                && let Some(recreated_kana) = &audio_query.kana
            {
                warn!("fixing `{recreated_kana}` → `{kana}`. this is a bug");
            }
            audio_query.kana = Some(kana.to_owned());
        }
        Ok(audio_query.into())
    }

    async fn tts_from_kana(
        &self,
        kana: &str,
        style_id: StyleId,
        options: &TtsOptions<Self::Async>,
    ) -> crate::Result<Vec<u8>> {
        let accent_phrases = parse_kana(kana)?;
        self.inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)?
            .tts_from_analyzed(accent_phrases, options)
            .await
    }

    async fn create_accent_phrases(
        &self,
        text: &str,
        style_id: StyleId,
    ) -> crate::Result<Vec<AccentPhrase>>
    where
        Self::TextAnalyzer: crate::nonblocking::TextAnalyzer,
    {
        let accent_phrases = self.text_analyzer().analyze_and_validate(text).await?;
        let accent_phrases = self
            .inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)?
            .replace_mora_data(accent_phrases)
            .await?;
        Ok(accent_phrases.into_iter().map(Into::into).collect())
    }

    async fn create_audio_query(&self, text: &str, style_id: StyleId) -> crate::Result<AudioQuery>
    where
        Self::TextAnalyzer: crate::nonblocking::TextAnalyzer,
    {
        let accent_phrases = self.text_analyzer().analyze_and_validate(text).await?;
        self.inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)?
            .create_audio_query_from_analyzed(accent_phrases)
            .await
            .map(Into::into)
    }

    async fn tts(
        &self,
        text: &str,
        style_id: StyleId,
        options: &TtsOptions<Self::Async>,
    ) -> crate::Result<Vec<u8>>
    where
        Self::TextAnalyzer: crate::nonblocking::TextAnalyzer,
    {
        let accent_phrases = self.text_analyzer().analyze_and_validate(text).await?;
        self.inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)?
            .tts_from_analyzed(accent_phrases, options)
            .await
    }

    async fn create_sing_frame_audio_query(
        &self,
        score: &Score,
        style_id: StyleId,
    ) -> crate::Result<FrameAudioQuery> {
        let ValidatedScore { notes } = &score.try_into()?;

        let ConsonantLengthsFeature {
            note_lengths,
            note_constants,
            note_vowels,
        } = notes.into();

        let inferer = self.inferer::<(SingingTeacherV1Domain, SingingTeacherV2Domain)>(style_id)?;

        let consonant_lengths = &inferer
            .predict_sing_consonant_length(note_constants, note_vowels, note_lengths)
            .await?
            .into_vec();

        let consonant_lengths = (|| {
            let consonant_lengths = NonEmptySlice::new(consonant_lengths)
                .with_context(|| "output is an empty array")?;
            ensure!(consonant_lengths.len() == notes.len(), "wrong length");
            for (
                &consonant_length,
                ValidatedNote {
                    pau_or_key_and_lyric,
                    ..
                },
            ) in itertools::zip_eq(consonant_lengths, notes)
            {
                if consonant_length == 0 && pau_or_key_and_lyric.has_consonant() {
                    bail!("inferred `0` for mora with a consonant");
                }
                if consonant_length != 0 && !pau_or_key_and_lyric.has_consonant() {
                    bail!("inferred non-zero for mora without a consonant")
                }
            }
            Ok(consonant_lengths)
        })()
        .map_err(|source| ErrorRepr::RunModel { note: None, source })?;

        let phoneme_lengths = song::interpret::phoneme_lengths(
            consonant_lengths,
            &notes
                .iter()
                .map(|&ValidatedNote { frame_length, .. }| frame_length)
                .collect::<NonEmptyVec<_>>(),
        );

        let frame_phonemes = itertools::zip_eq(Vec::from(notes), phoneme_lengths)
            .map(
                |(PhonemeFeature { phoneme, note_id }, frame_length)| FramePhoneme {
                    phoneme: phoneme.into(),
                    frame_length,
                    note_id,
                },
            )
            .collect::<Vec<_>>();

        let (phonemes_by_frame, keys_by_frame) =
            song::validate::frame_phoneme_note_pairs(&frame_phonemes, notes.as_ref())
                .expect("`frame_phonemes`' phonemes should come from `notes`")
                .flat_map(|(p, n)| song::interpret::repeat_phoneme_code_and_key(p, n))
                .unzip_into_array1s();

        let f0s = inferer
            .create_sing_frame_f0_from_arrays(phonemes_by_frame.clone(), keys_by_frame.clone())
            .await?;

        let volumes = inferer
            .create_sing_frame_volume_from_arrays(phonemes_by_frame, keys_by_frame, &f0s)
            .await?;

        Ok(FrameAudioQuery {
            f0: f0s,
            volume: volumes,
            phonemes: frame_phonemes,
            volume_scale: positive_finite_f32!(1.),
            output_sampling_rate: Default::default(),
            output_stereo: false,
        })
    }

    async fn create_sing_frame_f0(
        &self,
        score: &Score,
        frame_audio_query: &FrameAudioQuery,
        style_id: StyleId,
    ) -> crate::Result<Vec<PositiveFinite<f32>>> {
        let ValidatedScore { notes } = score.try_into()?;
        frame_audio_query.validate();

        let (phonemes_by_frame, keys_by_frame) =
            song::validate::frame_phoneme_note_pairs(&frame_audio_query.phonemes, notes.as_ref())?
                .flat_map(|(p, n)| song::interpret::repeat_phoneme_code_and_key(p, n))
                .unzip_into_array1s();

        self.inferer::<(SingingTeacherV1Domain, SingingTeacherV2Domain)>(style_id)?
            .create_sing_frame_f0_from_arrays(phonemes_by_frame, keys_by_frame)
            .await
    }

    async fn create_sing_frame_volume(
        &self,
        score: &Score,
        frame_audio_query: &FrameAudioQuery,
        style_id: StyleId,
    ) -> crate::Result<Vec<NonNaNFinite<f32>>> {
        let ValidatedScore { notes } = score.try_into()?;
        frame_audio_query.validate();

        frame_audio_query.warn_for_f0_len();

        let (phonemes_by_frame, keys_by_frame) =
            song::validate::frame_phoneme_note_pairs(&frame_audio_query.phonemes, notes.as_ref())?
                .flat_map(|(p, n)| song::interpret::repeat_phoneme_code_and_key(p, n))
                .unzip_into_array1s();

        self.inferer::<(SingingTeacherV1Domain, SingingTeacherV2Domain)>(style_id)?
            .create_sing_frame_volume_from_arrays(
                phonemes_by_frame,
                keys_by_frame,
                &frame_audio_query.f0,
            )
            .await
            .map_err(|mut err| {
                if let crate::Error(ErrorRepr::RunModel { note, .. }) = &mut err {
                    assert!(note.is_none());
                    *note = (frame_audio_query.f0.len() != frame_audio_query.total_frame_length())
                        .then_some("おそらく`f0`の長さが、`frame_length`の合計値と異なるためです");
                }
                err
            })
    }

    async fn frame_synthesis(
        &self,
        frame_audio_query: &FrameAudioQuery,
        style_id: StyleId,
        options: &SynthesisOptions<Self::Async>,
    ) -> crate::Result<Vec<u8>> {
        frame_audio_query.validate();

        frame_audio_query.warn_for_f0_len();
        frame_audio_query.warn_for_volume_len();

        let SfDecoderFeature {
            frame_phonemes,
            f0s,
            volumes,
        } = frame_audio_query.into();

        // 一貫性の観点から、推論を行わない場合でも`StyleNotFound`エラーが出るようにする。
        let inferer = self.inferer::<(FrameDecodeV1Domain, FrameDecodeV2Domain)>(style_id)?;

        let pcm = {
            let wave = match &inferer {
                MaybeLegacyInferer::Legacy(inferer) => {
                    inferer
                        .sf_decode_v1(frame_phonemes, f0s, volumes, options.cancellable)
                        .await
                }
                MaybeLegacyInferer::Modern(_) => {
                    unimplemented!(
                        "`frame_decode_v2` operations are \
                         currently for VOICEVOX ENGINE's internal use only",
                    );
                }
            }
            .map_err(|mut err| {
                if let crate::Error(ErrorRepr::RunModel { note, .. }) = &mut err {
                    assert!(note.is_none());
                    *note = (frame_audio_query.f0.len() != frame_audio_query.total_frame_length()
                        || frame_audio_query.volume.len()
                            != frame_audio_query.total_frame_length())
                    .then_some(
                        "おそらく`f0`または`volume`の長さが、\
                         `frame_length`の合計値と異なるためです",
                    );
                }
                err
            })?;

            to_s16le_pcm(
                &wave.into_vec(),
                inferer.sampling_rate(),
                frame_audio_query.pcm_options(),
            )
        };

        Ok(wav_from_s16le(
            &pcm,
            frame_audio_query.output_sampling_rate.get().get(),
            frame_audio_query.output_stereo,
        ))
    }

    fn inferer<Ds: InferenceDomainCandidates>(
        &self,
        style_id: StyleId,
    ) -> crate::Result<Ds::Output<Self::Async, crate::blocking::Onnxruntime>> {
        self.status().inferer::<Self::Async, Ds>(style_id)
    }
}

impl<T, A: AsyncExt> AsInner for Inner<T, A> {
    type TextAnalyzer = T;
    type Async = A;

    fn status(&self) -> &Arc<Status<crate::blocking::Onnxruntime>> {
        &self.status
    }

    fn text_analyzer(&self) -> &Self::TextAnalyzer {
        &self.text_analyzer
    }

    fn use_gpu(&self) -> bool {
        self.use_gpu
    }
}

impl<A: AsyncExt> AsInner for InnerRefWithoutTextAnalyzer<'_, A> {
    type TextAnalyzer = ();
    type Async = A;

    fn status(&self) -> &Arc<Status<crate::blocking::Onnxruntime>> {
        self.status
    }

    fn text_analyzer(&self) -> &Self::TextAnalyzer {
        &()
    }

    fn use_gpu(&self) -> bool {
        self.use_gpu
    }
}

impl<A: infer::AsyncExt, R: InferenceRuntime>
    MaybeLegacyInferer<A, R, TalkDomain, StreamingTalkDomain>
{
    /// 与えられたテキスト解析結果に対し、音高・音素長の生成と音声合成を行う。
    async fn tts_from_analyzed(
        &self,
        accent_phrases: Vec<ValidatedAccentPhrase<'_>>,
        options: &TtsOptions<A>,
    ) -> crate::Result<Vec<u8>> {
        let audio_query = &self
            .create_audio_query_from_analyzed(accent_phrases)
            .await?;
        self.synthesis(audio_query, options.as_ref()).await
    }

    /// 与えられたテキスト解析結果に対して音高・音素長を生成し、[`ValidatedAudioQuery`]にして返す。
    async fn create_audio_query_from_analyzed<'a>(
        &self,
        accent_phrases: Vec<ValidatedAccentPhrase<'a>>,
    ) -> crate::Result<ValidatedAudioQuery<'a>> {
        let accent_phrases = self.replace_mora_data(accent_phrases).await?;
        Ok(accent_phrases.into())
    }

    async fn replace_mora_data<'a>(
        &self,
        accent_phrases: Vec<ValidatedAccentPhrase<'a>>,
    ) -> crate::Result<Vec<ValidatedAccentPhrase<'a>>> {
        let accent_phrases = self.replace_phoneme_length(accent_phrases).await?;
        self.replace_mora_pitch(accent_phrases).await
    }

    async fn replace_phoneme_length<'a>(
        &self,
        mut accent_phrases: Vec<ValidatedAccentPhrase<'a>>,
    ) -> crate::Result<Vec<ValidatedAccentPhrase<'a>>> {
        let (_, phoneme_data_list) = initial_process(&accent_phrases);

        let (_, _, vowel_indexes_data) = split_mora(&phoneme_data_list);

        let phoneme_list_s = bytemuck::allocation::cast_vec(phoneme_data_list);
        let phoneme_length = self.predict_duration(phoneme_list_s.into()).await?;

        let mut index = 1; // 先頭の無音を飛ばす
        for phrase in &mut accent_phrases {
            for mora in phrase.moras.iter_mut().chain(&mut phrase.pause_mora) {
                let vowel_index = vowel_indexes_data[index] as usize;
                if let Some(consonant) = &mut mora.consonant {
                    consonant.length = phoneme_length[vowel_index - 1];
                }
                mora.vowel.length = phoneme_length[vowel_index];
                index += 1;
            }
        }
        Ok(accent_phrases)
    }

    async fn replace_mora_pitch<'a>(
        &self,
        mut accent_phrases: Vec<ValidatedAccentPhrase<'a>>,
    ) -> crate::Result<Vec<ValidatedAccentPhrase<'a>>> {
        let (_, phoneme_data_list) = initial_process(&accent_phrases);

        let (consonant_phoneme_data_list, vowel_phoneme_data_list, _) =
            split_mora(&phoneme_data_list);

        let consonant_phoneme_list = bytemuck::allocation::cast_vec(consonant_phoneme_data_list);
        let vowel_phoneme_list = bytemuck::must_cast_slice(&vowel_phoneme_data_list).to_owned();

        let mut start_accent_list = vec![0];
        let mut end_accent_list = vec![0];
        let mut start_accent_phrase_list = vec![0];
        let mut end_accent_phrase_list = vec![0];
        for phrase in &accent_phrases {
            let end_accent = phrase.accent.get();
            let start_accent = if end_accent == 1 { 1 } else { 2 };
            start_accent_list.extend(one_hot(phrase, start_accent));
            end_accent_list.extend(one_hot(phrase, end_accent));
            start_accent_phrase_list.extend(one_hot(phrase, 1));
            end_accent_phrase_list.extend(one_hot(phrase, phrase.moras.len()));
        }
        start_accent_list.push(0);
        end_accent_list.push(0);
        start_accent_phrase_list.push(0);
        end_accent_phrase_list.push(0);

        let length = vowel_phoneme_list.len();

        let mut f0_list = self
            .predict_intonation(
                length,
                vowel_phoneme_list.into(),
                consonant_phoneme_list.into(),
                start_accent_list.into(),
                end_accent_list.into(),
                start_accent_phrase_list.into(),
                end_accent_phrase_list.into(),
            )
            .await?;

        for i in 0..vowel_phoneme_data_list.len() {
            if vowel_phoneme_data_list[i].is_unvoiced() {
                f0_list[i] = tf32::ZERO.into();
            }
        }

        // TODO: MSRVが1.91になったら`std::iter::chain`にする
        for (index, mora) in accent_phrases
            .iter_mut()
            .flat_map(|phrase| itertools::chain(&mut phrase.moras, &mut phrase.pause_mora))
            .enumerate()
        {
            mora.pitch = f0_list[index + 1];
        }

        return Ok(accent_phrases);

        fn one_hot(
            phrase: &ValidatedAccentPhrase<'_>,
            position: usize,
        ) -> impl Iterator<Item = i64> {
            (1..=phrase.moras.len())
                .map(move |i| i64::from(i == position))
                .chain(phrase.pause_mora.as_ref().map(|_| 0))
        }
    }

    async fn synthesis(
        &self,
        audio_query: &ValidatedAudioQuery<'_>,
        options: &SynthesisOptions<A>,
    ) -> crate::Result<Vec<u8>> {
        let DecoderFeature { f0, phoneme } =
            audio_query.decoder_feature(options.enable_interrogative_upspeak);
        let length = f0.len();
        let wave = &self
            .decode(
                length,
                PhonemeCode::num_phoneme(),
                f0.into(),
                phoneme.into_flattened().into(),
                options.cancellable,
            )
            .await?;
        Ok(wav_from_s16le(
            &to_s16le_pcm(wave, self.sampling_rate(), audio_query.pcm_options()),
            audio_query.output_sampling_rate.get().get(),
            audio_query.output_stereo,
        ))
    }

    /// モデル`predict_duration`を実行して、出力をチェックする。
    async fn predict_duration(
        &self,
        phoneme_vector: Array1<i64>,
    ) -> crate::Result<Vec<PositiveFinite<f32>>> {
        // `TalkDomain`と`StreamingTalkDomain`の両方がある場合、`TalkDomain`を優先
        let output = match self {
            Self::Legacy(inferer) => {
                let talk::PredictDurationOutput { phoneme_length } = inferer
                    .run(
                        |inner_voice_id| talk::PredictDurationInput {
                            phoneme_list: phoneme_vector,
                            speaker_id: inner_voice_id.to_speaker_id(),
                        },
                        A::LIGHT_INFERENCE_CANCELLABLE,
                    )
                    .await?;
                phoneme_length
            }
            Self::Modern(inferer) => {
                let streaming_talk::PredictDurationOutput { phoneme_length } = inferer
                    .run(
                        |inner_voice_id| streaming_talk::PredictDurationInput {
                            phoneme_list: phoneme_vector,
                            speaker_id: inner_voice_id.to_speaker_id(),
                        },
                        A::LIGHT_INFERENCE_CANCELLABLE,
                    )
                    .await?;
                phoneme_length
            }
        };
        // FIXME: 長さもチェックしないと添字でのパニックを引き起こす
        let output = ensure_non_nan_finite(&output.into_vec(), |invalid| {
            anyhow!("`predict_duration` returned an array that contains: {invalid}")
        })?;
        Ok(ensure_minimum_phoneme_length(output))
    }

    /// モデル`predict_intonation`を実行して、出力をチェックする。
    #[expect(
        clippy::too_many_arguments,
        reason = "compatible_engineでの`predict_intonation`の形を考えると、ここの引数を構造体に\
                  まとめたりしても可読性に寄与しない"
    )]
    async fn predict_intonation(
        &self,
        length: usize,
        vowel_phoneme_vector: Array1<i64>,
        consonant_phoneme_vector: Array1<i64>,
        start_accent_vector: Array1<i64>,
        end_accent_vector: Array1<i64>,
        start_accent_phrase_vector: Array1<i64>,
        end_accent_phrase_vector: Array1<i64>,
    ) -> crate::Result<Vec<NonNaNFinite<f32>>> {
        let output = match self {
            Self::Legacy(inferer) => {
                let talk::PredictIntonationOutput { f0_list } = inferer
                    .run(
                        |inner_voice_id| talk::PredictIntonationInput {
                            length: ndarray::arr0(length as i64),
                            vowel_phoneme_list: vowel_phoneme_vector,
                            consonant_phoneme_list: consonant_phoneme_vector,
                            start_accent_list: start_accent_vector,
                            end_accent_list: end_accent_vector,
                            start_accent_phrase_list: start_accent_phrase_vector,
                            end_accent_phrase_list: end_accent_phrase_vector,
                            speaker_id: inner_voice_id.to_speaker_id(),
                        },
                        A::LIGHT_INFERENCE_CANCELLABLE,
                    )
                    .await?;
                f0_list
            }
            Self::Modern(inferer) => {
                let streaming_talk::PredictIntonationOutput { f0_list } = inferer
                    .run(
                        |inner_voice_id| streaming_talk::PredictIntonationInput {
                            length: ndarray::arr0(length as i64),
                            vowel_phoneme_list: vowel_phoneme_vector,
                            consonant_phoneme_list: consonant_phoneme_vector,
                            start_accent_list: start_accent_vector,
                            end_accent_list: end_accent_vector,
                            start_accent_phrase_list: start_accent_phrase_vector,
                            end_accent_phrase_list: end_accent_phrase_vector,
                            speaker_id: inner_voice_id.to_speaker_id(),
                        },
                        A::LIGHT_INFERENCE_CANCELLABLE,
                    )
                    .await?;
                f0_list
            }
        };

        // FIXME: 長さもチェックしないと添字でのパニックを引き起こす
        ensure_non_nan_finite(&output.into_vec(), |invalid| {
            anyhow!("`predict_intonation` returned an array that contains: {invalid}")
        })
    }

    /// モデル`decode`を実行とその前後処理をする。またはそれを模す。
    async fn decode(
        &self,
        length: usize,
        phoneme_size: usize,
        f0: Array1<f32>,
        phoneme_vector: Array1<f32>,
        cancellable: A::Cancellable,
    ) -> crate::Result<Vec<f32>> {
        match self {
            Self::Legacy(inferer) => {
                if inferer.sampling_rate != DEFAULT_SAMPLING_RATE {
                    // 現時点ではここに到達することはないはず。
                    // なお、もし解消を試みるならまず`TALK_WAVE_SAMPLES_PER_FRAME`を解体しなければならない。
                    unimplemented!("must be {DEFAULT_SAMPLING_RATE} Hz for now");
                }
                let (length_with_padding, f0_with_padding, phoneme_with_padding) =
                    pad_decoder_feature(
                        f0,
                        phoneme_vector
                            .into_shape_with_order([length, phoneme_size])
                            .unwrap(),
                    );
                let DecodeOutput { wave: output } = inferer
                    .run(
                        |inner_voice_id| DecodeInput {
                            f0: f0_with_padding
                                .into_shape_with_order([length_with_padding.get(), 1])
                                .unwrap(),
                            phoneme: phoneme_with_padding,
                            speaker_id: inner_voice_id.to_speaker_id(),
                        },
                        cancellable,
                    )
                    .await?;
                let len = output.len();
                check_actual_sampling_rate(
                    len,
                    length_with_padding,
                    inferer.sampling_rate,
                    "decode",
                )?;
                Ok(output
                    .slice_move(ndarray::s![
                        PADDING_FRAME_LENGTH * TALK_WAVE_SAMPLES_PER_FRAME
                            ..len - PADDING_FRAME_LENGTH * TALK_WAVE_SAMPLES_PER_FRAME,
                    ])
                    .as_standard_layout()
                    .into_owned()
                    .into_vec())
            }
            Self::Modern(inferer) => {
                let intermediate = inferer
                    .generate_full_intermediate(length, phoneme_size, f0, phoneme_vector)
                    .await?
                    .into_vec()
                    .into();
                let output_with_margin = inferer.render_audio_segment(intermediate).await?;
                let output = trim_margin_from_wave(output_with_margin);
                Ok(output.to_vec())
            }
        }
    }
}

impl<A: infer::AsyncExt, R: InferenceRuntime> Inferer<A, R, StreamingTalkDomain> {
    async fn create_audio_feature(
        &self,
        audio_query: &ValidatedAudioQuery<'_>,
        expected_frame_length: usize,
        style_id: StyleId,
        options: &SynthesisOptions<A>,
    ) -> crate::Result<AudioFeature> {
        let DecoderFeature { f0, phoneme } =
            audio_query.decoder_feature(options.enable_interrogative_upspeak);

        let spec = self
            .generate_full_intermediate(
                f0.len(),
                PhonemeCode::num_phoneme(),
                f0.into(),
                phoneme.into_flattened().into(),
            )
            .await?;

        let audio_feature = AudioFeature::new(spec, style_id, audio_query.pcm_options());

        assert_eq!(
            expected_frame_length,
            audio_feature.len(),
            "the actual `AudioFeature` length is different from expected value. this is a bug",
        );

        Ok(audio_feature)
    }

    /// `audio.style_id()`は使わない。
    async fn render(&self, audio: AudioFeatureSlice<'_>) -> crate::Result<Vec<u8>> {
        // TODO: 44.1kHzなどの対応
        let spec = audio.segment_with_margin().to_owned();
        let wave_with_margin = self.render_audio_segment(spec).await?;
        let wave = trim_margin_from_wave(wave_with_margin);
        Ok(to_s16le_pcm(
            wave.as_slice()
                .expect("`trim_margin_from_wave` should just trim an array"),
            self.sampling_rate,
            audio.pcm_options(),
        ))
    }

    /// モデル`generate_full_intermediate`の実行と、その前後の処理を行う。
    ///
    /// 無音パディングを付加して音声特徴量を計算し、マージン込みの音声特徴量を返す。
    async fn generate_full_intermediate(
        &self,
        length: usize,
        phoneme_size: usize,
        f0: Array1<f32>,
        phoneme_vector: Array1<f32>,
    ) -> crate::Result<Box<[[f32; AUDIO_FEATURE_BINS]]>> {
        let (length_with_padding, f0_with_padding, phoneme_with_padding) = pad_decoder_feature(
            f0,
            phoneme_vector
                .into_shape_with_order([length, phoneme_size])
                .unwrap(),
        );
        let length_with_padding = length_with_padding.get();

        let GenerateFullIntermediateOutput {
            spec: spec_with_padding,
        } = self
            .run(
                |inner_voice_id| GenerateFullIntermediateInput {
                    f0: f0_with_padding
                        .into_shape_with_order([length_with_padding, 1])
                        .unwrap(),
                    phoneme: phoneme_with_padding,
                    speaker_id: inner_voice_id.to_speaker_id(),
                },
                A::LIGHT_INFERENCE_CANCELLABLE,
            )
            .await?;

        if spec_with_padding.nrows() != length_with_padding {
            return Err(ErrorRepr::RunModel {
                note: None,
                source: anyhow!(
                    "`generate_full_intermediate` returned an output with a different number \
                     of frames than the input: \
                     expected {length_with_padding} frames, got {actual} frames",
                    actual = spec_with_padding.nrows(),
                ),
            }
            .into());
        }

        if spec_with_padding.ncols() != AUDIO_FEATURE_BINS {
            return Err(ErrorRepr::RunModel {
                note: None,
                source: anyhow!(
                    "`generate_full_intermediate` returned an output with {actual} columns. \
                     expected {AUDIO_FEATURE_BINS} columns",
                    actual = spec_with_padding.ncols(),
                ),
            }
            .into());
        }

        let (spec_with_padding, &[]) = spec_with_padding
            .as_slice()
            .expect("`ort` is not considered to output non standard ndarrays")
            .as_chunks()
        else {
            unreachable!("we've checked `ncols`");
        };

        // マージンがデータからはみ出さないことを保証
        // cf. https://github.com/VOICEVOX/voicevox_core/pull/854#discussion_r1803691291
        if MARGIN > PADDING_FRAME_LENGTH {
            unreachable!(
                "Validation error: Too short padding for input, please report this issue on GitHub."
            );
        }
        // マージン分を両端に残して音声特徴量を返す
        Ok((&spec_with_padding[PADDING_FRAME_LENGTH - MARGIN
            ..spec_with_padding.len() - PADDING_FRAME_LENGTH + MARGIN])
            .into())
    }

    /// モデル`render_audio_segment`を実行する。
    async fn render_audio_segment(&self, spec: Array2<f32>) -> crate::Result<Array1<f32>> {
        if self.sampling_rate != DEFAULT_SAMPLING_RATE {
            // 現時点ではここに到達することはないはず。
            // なお、もし解消を試みるならまず`TALK_WAVE_SAMPLES_PER_FRAME`を解体しなければならない。
            unimplemented!("must be {DEFAULT_SAMPLING_RATE} Hz for now");
        }
        let Some(frame_length) = NonZero::new(spec.nrows()) else {
            return Ok(Array1::zeros(0));
        };
        let RenderAudioSegmentOutput { wave } = self
            .run(
                |_| RenderAudioSegmentInput { spec },
                A::DEFAULT_HEAVY_INFERENCE_CANCELLABLE, // TODO: 外部から指定可能にする
            )
            .await?;
        check_actual_sampling_rate(
            wave.len(),
            frame_length,
            self.sampling_rate,
            "render_audio_segment",
        )?;
        Ok(wave)
    }
}

impl<A: infer::AsyncExt, R: InferenceRuntime>
    MaybeLegacyInferer<A, R, SingingTeacherV1Domain, SingingTeacherV2Domain>
{
    async fn create_sing_frame_f0_from_arrays(
        &self,
        phonemes_by_frame: Array1<i64>,
        keys_by_frame: Array1<i64>,
    ) -> crate::Result<Vec<PositiveFinite<f32>>> {
        if phonemes_by_frame.is_empty() && keys_by_frame.is_empty() {
            return Ok(vec![]);
        }

        let f0s = match self {
            Self::Legacy(inferer) => {
                inferer
                    .predict_sing_f0_v1(phonemes_by_frame, keys_by_frame)
                    .await
            }
            Self::Modern(_) => {
                unimplemented!(
                    "`singing_teacher_v2` operations are \
                     currently for VOICEVOX ENGINE's internal use only",
                );
            }
        }?;

        // TODO: typed_floatsにissueかPRを出しに行き、スライス変換かbytemuck対応を入れてもらう

        ensure_positive_finite(&f0s.into_vec(), |invalid| {
            anyhow!("`predict_sing_f0` returned an array that contains: {invalid}")
        })
    }

    async fn create_sing_frame_volume_from_arrays(
        &self,
        phonemes_by_frame: Array1<i64>,
        keys_by_frame: Array1<i64>,
        f0s: &[PositiveFinite<f32>],
    ) -> crate::Result<Vec<NonNaNFinite<f32>>> {
        if phonemes_by_frame.is_empty() && keys_by_frame.is_empty() && f0s.is_empty() {
            return Ok(vec![]);
        }

        // TODO: typed_floatsにissueかPRを出しに行き、スライス変換かbytemuck対応を入れてもらう

        let f0s = f0s.iter().copied().map(Into::into).collect();

        let volumes = match self {
            Self::Legacy(inferer) => {
                inferer
                    .predict_sing_volume_v1(phonemes_by_frame, keys_by_frame, f0s)
                    .await
            }
            Self::Modern(_) => {
                unimplemented!(
                    "`singing_teacher_v2` operations are \
                     currently for VOICEVOX ENGINE's internal use only",
                );
            }
        }?;

        ensure_non_nan_finite(&volumes.into_vec(), |invalid| {
            anyhow!("`predict_sing_volume` returned an array that contains: {invalid}")
        })
    }

    /// モデル`predict_sing_consonant_length`を実行し、出力を`Array1`にsqueezeする。
    async fn predict_sing_consonant_length(
        &self,
        consonant: Array1<i64>,
        vowel: Array1<i64>,
        note_duration: Array1<i64>,
    ) -> crate::Result<Array1<i64>> {
        let consonant_lengths = match self {
            Self::Legacy(inferer) => {
                let singing_teacher_v1::PredictSingConsonantLengthOutput { consonant_lengths } =
                    inferer
                        .run(
                            |inner_voice_id| singing_teacher_v1::PredictSingConsonantLengthInput {
                                consonants: consonant.into_one_row(),
                                vowels: vowel.into_one_row(),
                                note_durations: note_duration.into_one_row(),
                                speaker_id: inner_voice_id.to_speaker_id(),
                            },
                            A::LIGHT_INFERENCE_CANCELLABLE,
                        )
                        .await?;
                consonant_lengths
            }
            Self::Modern(inferer) => {
                let singing_teacher_v2::PredictSingConsonantLengthOutput { consonant_lengths } =
                    inferer
                        .run(
                            |inner_voice_id| singing_teacher_v2::PredictSingConsonantLengthInput {
                                consonants: consonant.into_one_row(),
                                vowels: vowel.into_one_row(),
                                note_durations: note_duration.into_one_row(),
                                speaker_id: inner_voice_id.to_speaker_id(),
                            },
                            A::LIGHT_INFERENCE_CANCELLABLE,
                        )
                        .await?;
                consonant_lengths
            }
        };

        consonant_lengths.squeeze_into_1d()
    }
}

impl<A: infer::AsyncExt, R: InferenceRuntime> Inferer<A, R, SingingTeacherV1Domain> {
    /// モデル`predict_sing_f0`を実行し、出力を`Array1`にsqueezeする。
    async fn predict_sing_f0_v1(
        &self,
        phoneme: Array1<i64>,
        note: Array1<i64>,
    ) -> crate::Result<Array1<f32>> {
        let singing_teacher_v1::PredictSingF0V1Output { f0s } = self
            .run(
                |inner_voice_id| singing_teacher_v1::PredictSingF0V1Input {
                    phonemes: phoneme.into_one_row(),
                    notes: note.into_one_row(),
                    speaker_id: inner_voice_id.to_speaker_id(),
                },
                A::LIGHT_INFERENCE_CANCELLABLE,
            )
            .await?;

        f0s.squeeze_into_1d()
    }

    /// モデル`predict_sing_volume`を実行し、出力を`Array1`にsqueezeする。
    async fn predict_sing_volume_v1(
        &self,
        phoneme: Array1<i64>,
        note: Array1<i64>,
        f0: Array1<f32>,
    ) -> crate::Result<Array1<f32>> {
        let singing_teacher_v1::PredictSingVolumeV1Output { volumes } = self
            .run(
                |inner_voice_id| singing_teacher_v1::PredictSingVolumeV1Input {
                    phonemes: phoneme.into_one_row(),
                    notes: note.into_one_row(),
                    frame_f0s: f0.into_one_row(),
                    speaker_id: inner_voice_id.to_speaker_id(),
                },
                A::LIGHT_INFERENCE_CANCELLABLE,
            )
            .await?;

        volumes.squeeze_into_1d()
    }
}

impl<A: infer::AsyncExt, R: InferenceRuntime> Inferer<A, R, SingingTeacherV2Domain> {
    /// モデル`predict_sing_f0_v2`を実行し、出力を`Array1`にsqueezeする。
    async fn predict_sing_f0_v2(
        &self,
        phoneme: Array1<i64>,
        note: Array1<i64>,
        initial_noise: Array1<f32>,
    ) -> crate::Result<Array1<f32>> {
        let singing_teacher_v2::PredictSingF0V2Output { f0s } = self
            .run(
                |inner_voice_id| singing_teacher_v2::PredictSingF0V2Input {
                    phonemes: phoneme.into_one_row(),
                    notes: note.into_one_row(),
                    speaker_id: inner_voice_id.to_speaker_id(),
                    initial_noises: initial_noise.into_one_row(),
                },
                A::LIGHT_INFERENCE_CANCELLABLE,
            )
            .await?;

        f0s.squeeze_into_1d()
    }

    /// モデル`predict_sing_volume_v2`を実行し、出力を`Array1`にsqueezeする。
    async fn predict_sing_volume_v2(
        &self,
        phoneme: Array1<i64>,
        note: Array1<i64>,
        f0: Array1<f32>,
        tension: Array1<f32>,
        initial_noise: Array1<f32>,
    ) -> crate::Result<Array1<f32>> {
        let singing_teacher_v2::PredictSingVolumeV2Output { volumes } = self
            .run(
                |inner_voice_id| singing_teacher_v2::PredictSingVolumeV2Input {
                    phonemes: phoneme.into_one_row(),
                    notes: note.into_one_row(),
                    frame_f0s: f0.into_one_row(),
                    speaker_id: inner_voice_id.to_speaker_id(),
                    frame_tensions: tension.into_one_row(),
                    initial_noises: initial_noise.into_one_row(),
                },
                A::LIGHT_INFERENCE_CANCELLABLE,
            )
            .await?;

        volumes.squeeze_into_1d()
    }
}

impl<A: infer::AsyncExt, R: InferenceRuntime> Inferer<A, R, FrameDecodeV1Domain> {
    /// モデル`sf_decode`を実行し、出力を`Array1`にsqueezeする。
    async fn sf_decode_v1(
        &self,
        phoneme: Array1<i64>,
        f0: Array1<f32>,
        volume: Array1<f32>,
        cancellable: A::Cancellable,
    ) -> crate::Result<Array1<f32>> {
        let frame_length = phoneme.len().max(f0.len()).max(volume.len());
        let Some(frame_length) = NonZero::new(frame_length) else {
            return Ok(Array1::zeros(0));
        };

        let frame_decode_v1::SfDecodeV1Output { wav } = self
            .run(
                |inner_voice_id| frame_decode_v1::SfDecodeV1Input {
                    frame_phonemes: phoneme.into_one_row(),
                    frame_f0s: f0.into_one_row(),
                    frame_volumes: volume.into_one_row(),
                    speaker_id: inner_voice_id.to_speaker_id(),
                },
                cancellable,
            )
            .await?;

        let wave = wav.squeeze_into_1d()?;
        check_actual_sampling_rate(wave.len(), frame_length, self.sampling_rate, "sf_decode")?;
        Ok(wave)
    }
}

impl<A: infer::AsyncExt, R: InferenceRuntime> Inferer<A, R, FrameDecodeV2Domain> {
    /// モデル`sf_decode_v2`を実行し、出力を`Array1`にsqueezeする。
    async fn sf_decode_v2(
        &self,
        phoneme: Array1<i64>,
        f0: Array1<f32>,
        volume: Array1<f32>,
        tension: Array1<f32>,
        cancellable: A::Cancellable,
    ) -> crate::Result<Array1<f32>> {
        let frame_length = phoneme
            .len()
            .max(f0.len())
            .max(volume.len())
            .max(tension.len());
        let Some(frame_length) = NonZero::new(frame_length) else {
            return Ok(Array1::zeros(0));
        };

        let frame_decode_v2::SfDecodeV2Output { wav } = self
            .run(
                |inner_voice_id| frame_decode_v2::SfDecodeV2Input {
                    frame_phonemes: phoneme.into_one_row(),
                    frame_f0s: f0.into_one_row(),
                    frame_volumes: volume.into_one_row(),
                    speaker_id: inner_voice_id.to_speaker_id(),
                    frame_tensions: tension.into_one_row(),
                },
                cancellable,
            )
            .await?;

        let wave = wav.squeeze_into_1d()?;
        check_actual_sampling_rate(wave.len(), frame_length, self.sampling_rate, "sf_decode_v2")?;
        Ok(wave)
    }
}

impl InnerVoiceId {
    /// 各[`InferenceInputSignature`]の`speaker_id`に適した形に変換する。
    ///
    /// [`InferenceInputSignature`]: crate::core::infer::InferenceInputSignature
    fn to_speaker_id(self) -> Array1<i64> {
        ndarray::array![self.raw_id().into()]
    }
}

#[cfg(windows)]
fn list_windows_video_cards() {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt as _};

    use humansize::BINARY;
    use tracing::{error, info};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory, DXGI_ADAPTER_DESC, DXGI_ERROR_NOT_FOUND, IDXGIFactory,
    };

    info!("検出されたGPU (DirectMLにはGPU 0が使われます):");
    match list_windows_video_cards() {
        Ok(descs) => {
            for (device_id, desc) in descs.into_iter().enumerate() {
                let description = OsString::from_wide(trim_nul(&desc.Description));
                let vram = humansize::format_size(desc.DedicatedVideoMemory, BINARY);
                info!("  GPU {device_id}: {description:?} ({vram})");
            }
        }
        Err(err) => error!("{err}"),
    }

    fn list_windows_video_cards() -> windows::core::Result<Vec<DXGI_ADAPTER_DESC>> {
        unsafe {
            let factory = CreateDXGIFactory::<IDXGIFactory>()?;
            (0..)
                .map(|i| factory.EnumAdapters(i)?.GetDesc())
                .take_while(|r| !matches!(r, Err(e) if e.code() == DXGI_ERROR_NOT_FOUND))
                .collect()
        }
    }

    fn trim_nul(s: &[u16]) -> &[u16] {
        &s[..s.iter().position(|&c| c == 0x0000).unwrap_or(s.len())]
    }
}

struct SynthesisStreamInner<'a, A> {
    inferer: Inferer<A, crate::blocking::Onnxruntime, StreamingTalkDomain>,
    audio_feature: Arc<AudioFeature>,
    cursor: iter::StepBy<std::ops::Range<usize>>,
    header: Option<Box<[u8; WAV_PREFIX_LEN]>>,
    pending_pcm: Option<BoxSyncFuture<'static, crate::Result<Vec<u8>>>>,
    // TODO: 次の破壊的変更リリースで消す
    _marker: PhantomData<&'a ()>,
}

type BoxSyncFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + Sync + 'a>>;

impl<'a, A: AsyncExt> SynthesisStreamInner<'a, A> {
    /// コンストラクトする。
    ///
    /// # Panics
    ///
    /// [総フレーム数]に対する[`AudioSegmentation::to_frames`]のパニックをそのまま返す。
    ///
    /// [総フレーム数]: AudioQuery::frame_length
    async fn new(
        synthesizer: InnerRefWithoutTextAnalyzer<'a, A>,
        audio_query: &'_ AudioQuery,
        style_id: StyleId,
        options: StreamingSynthesisOptions<A>,
    ) -> crate::Result<Self> {
        let Saturating(frame_length) = audio_query
            .frame_length()
            .enable_interrogative_upspeak(options.synthesis.enable_interrogative_upspeak)
            .calculate();
        let (offset_frames, segment_frames) = options.segmentation.to_frames(frame_length);
        let audio_query = audio_query.to_validated()?;
        let inferer = synthesizer.inferer::<StreamingTalkDomain>(style_id)?;
        let audio_feature = inferer
            .create_audio_feature(&audio_query, frame_length, style_id, &options.synthesis)
            .await?;
        let full_frames = audio_feature.len();
        let render_frames = full_frames - offset_frames;
        let render_wave_length = render_frames * TALK_WAVE_SAMPLES_PER_FRAME;
        let output_sampling_rate = audio_query.output_sampling_rate.get().get();
        let output_stereo = audio_query.output_stereo;
        let num_channels: u16 = if output_stereo { 2 } else { 1 };
        let repeat_count: u32 =
            (output_sampling_rate / inferer.sampling_rate) * num_channels as u32;
        let render_pcm_length = (render_wave_length as u32 * repeat_count * 2) as usize;
        Ok(Self {
            inferer,
            audio_feature: audio_feature.into(),
            cursor: (offset_frames..full_frames).step_by(segment_frames.get()),
            header: Some(Box::new(s16le_wav_prefix(
                render_pcm_length,
                output_sampling_rate,
                output_stereo,
            ))),
            pending_pcm: None,
            _marker: PhantomData,
        })
    }
}

impl<A> SynthesisStreamInner<'_, A> {
    fn into_static(self) -> SynthesisStreamInner<'static, A> {
        let Self {
            inferer,
            audio_feature,
            cursor,
            header,
            pending_pcm,
            _marker: _,
        } = self;
        SynthesisStreamInner {
            inferer,
            audio_feature,
            cursor,
            header,
            pending_pcm,
            _marker: PhantomData,
        }
    }

    fn num_oks(&self) -> usize {
        // ヘッダーが残っている場合はそれを含める
        usize::from(self.header.is_some()) + self.cursor.len()
    }

    fn is_empty(&self) -> bool {
        self.num_oks() == 0
    }
}

impl<A: Async> Debug for SynthesisStreamInner<'_, A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SynthesisStreamInner")
            .field("inferer", &self.inferer)
            .field("audio_feature", &self.audio_feature)
            .field("cursor", &self.cursor)
            .field("header", &self.header)
            .field(
                "pending_pcm",
                &self.pending_pcm.as_ref().map(|_| format_args!("_")),
            )
            .finish()
    }
}

impl<A: AsyncExt> Stream for SynthesisStreamInner<'_, A> {
    type Item = crate::Result<Vec<u8>>;

    fn size_hint(&self) -> (usize, Option<usize>) {
        // Errを返す場合も考慮して、上限は不明とする
        (self.num_oks(), None)
    }

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // まずヘッダーが残っていればそれを返す
        if let Some(header) = self.header.take() {
            return Poll::Ready(Some(Ok(<[_]>::into_vec(header))));
        }
        // 処理中のPCMデータがあればそれをpollする
        if let Some(pending) = &mut self.pending_pcm {
            let result = ready!(pending.poll(cx));
            // 処理が完了しているので結果を返す
            self.pending_pcm = None;
            let pcm = match result {
                Ok(pcm) => pcm,
                Err(err) => return Poll::Ready(Some(Err(err))),
            };
            // PCMデータの生成に成功したのでカーソルをひとつ進める
            self.cursor.next();
            return Poll::Ready(Some(Ok(pcm)));
        }
        // 終了するか次のPCMデータを生成する
        let mut tmp_cursor = self.cursor.clone();
        match tmp_cursor.next() {
            None => Poll::Ready(None),
            Some(start_frame) => {
                let end_frame = tmp_cursor
                    .next()
                    .unwrap_or_else(|| self.audio_feature.len());
                let inferer = self.inferer.clone();
                let audio_feature = self.audio_feature.clone();
                let range = start_frame..end_frame;
                self.pending_pcm = Some(Box::pin(SyncFuture::new(async move {
                    inferer.render(audio_feature.slice(range)).await
                })));
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }
}

impl<A: AsyncExt> FusedStream for SynthesisStreamInner<'_, A> {
    fn is_terminated(&self) -> bool {
        self.is_empty()
    }
}

impl AudioQuery {
    /// アクセント句の配列からAudioQueryを作る。
    #[cfg_attr(doc, doc(alias = "voicevox_audio_query_create_from_accent_phrases"))]
    pub fn from_accent_phrases(accent_phrases: Vec<AccentPhrase>) -> Self {
        let kana = create_kana_from_unvalidated(&accent_phrases);
        Self {
            accent_phrases,
            kana: Some(kana),
            ..Default::default()
        }
    }
}

#[ext(BlockingTextAnalyzerExt)]
impl<T: crate::blocking::TextAnalyzer> T {
    pub fn analyze_(&self, text: &str) -> crate::Result<Vec<AccentPhrase>> {
        self.analyze(text).map_err(|source| {
            ErrorRepr::AnalyzeText {
                text: text.to_owned(),
                source,
            }
            .into()
        })
    }
}

#[ext(NonblockingTextAnalyzerExt)]
impl<T: crate::nonblocking::TextAnalyzer> T {
    pub fn analyze_(
        &self,
        text: &str,
    ) -> impl Future<Output = crate::Result<Vec<AccentPhrase>>> + Send {
        self.analyze(text).map_err(|source| {
            ErrorRepr::AnalyzeText {
                text: text.to_owned(),
                source,
            }
            .into()
        })
    }
}

#[ext]
impl<T: crate::nonblocking::TextAnalyzer> T {
    async fn analyze_and_validate(
        &self,
        text: &str,
    ) -> crate::Result<Vec<ValidatedAccentPhrase<'static>>> {
        self.analyze_(text)
            .await?
            .iter()
            .map(|phrase| phrase.to_validated().map(ValidatedAccentPhrase::into_owned))
            .collect()
    }
}

impl Default for AudioQuery {
    fn default() -> Self {
        ValidatedAudioQuery::default().into()
    }
}

impl From<Vec<AccentPhrase>> for AudioQuery {
    fn from(accent_phrases: Vec<AccentPhrase>) -> Self {
        Self::from_accent_phrases(accent_phrases)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "`PerformInference::predict_intonation`用。compatible_engineでの`predict_intonation`の\
              形を考えると、ここの引数を構造体にまとめたりしても可読性に寄与しない"
)]
pub(crate) mod blocking {
    use std::{
        fmt::{self, Debug},
        iter::FusedIterator,
    };

    use easy_ext::ext;
    use futures_core::Stream as _;
    use futures_util::StreamExt as _;
    use ndarray::{Array1, Array2};
    use typed_floats::{NonNaNFinite, PositiveFinite};

    use crate::{
        __internal::interop::PeekIfEmpty,
        AccentPhrase, AudioFeatureSlice, AudioQuery, FrameAudioQuery, OnExistingVoiceModelId,
        Score, StyleId, VoiceModelId, VoiceModelMeta,
        assert::assert_send_sync,
        asyncs::SingleTasked,
        core::infer::domains::{
            FrameDecodeV1Domain, FrameDecodeV2Domain, SingingTeacherV1Domain,
            SingingTeacherV2Domain, StreamingTalkDomain, TalkDomain,
        },
        dim::AUDIO_FEATURE_BINS,
        future::FutureExt as _,
    };

    use super::{
        AccelerationMode, AsInner as _, AssumeSingleTasked, AudioFeature, InitializeOptions, Inner,
        InnerRefWithoutTextAnalyzer, LoadVoiceModelOptions, StreamingSynthesisOptions,
        SynthesisOptions, SynthesisStreamInner, TtsOptions,
    };

    /// 音声シンセサイザ。
    #[cfg_attr(doc, doc(alias = "VoicevoxSynthesizer"))]
    pub struct Synthesizer<T>(pub(super) Inner<AssumeSingleTasked<T>, SingleTasked>);

    impl self::Synthesizer<()> {
        /// `Synthesizer`のビルダーをコンストラクトする。
        ///
        /// # Example
        ///
        #[cfg_attr(feature = "load-onnxruntime", doc = "```")]
        #[cfg_attr(not(feature = "load-onnxruntime"), doc = "```compile_fail")]
        /// # fn main() -> anyhow::Result<()> {
        /// # use test_util::OPEN_JTALK_DIC_DIR;
        /// #
        /// # const ACCELERATION_MODE: AccelerationMode = AccelerationMode::Cpu;
        /// #
        /// use std::sync::Arc;
        ///
        /// use voicevox_core::{
        ///     blocking::{Onnxruntime, OpenJtalk, Synthesizer},
        ///     AccelerationMode,
        /// };
        ///
        /// # voicevox_core::blocking::Onnxruntime::load_once()
        /// #     .filename(test_util::ONNXRUNTIME_DYLIB_PATH)
        /// #     .perform()?;
        /// #
        /// let syntesizer = Synthesizer::builder(Onnxruntime::load_once().perform()?)
        ///     .text_analyzer(OpenJtalk::new(OPEN_JTALK_DIC_DIR).unwrap())
        ///     .acceleration_mode(ACCELERATION_MODE)
        ///     .build()?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_new"))]
        pub fn builder(onnxruntime: &'static crate::blocking::Onnxruntime) -> Builder<()> {
            Builder {
                onnxruntime,
                text_analyzer: (),
                options: Default::default(),
            }
        }
    }

    impl<T> self::Synthesizer<T> {
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_get_onnxruntime"))]
        pub fn onnxruntime(&self) -> &'static crate::blocking::Onnxruntime {
            self.0.onnxruntime()
        }

        /// テキスト解析器。
        pub fn text_analyzer(&self) -> &T {
            &self.0.text_analyzer().0
        }

        /// ハードウェアアクセラレーションがGPUモードか判定する。
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_is_gpu_mode"))]
        pub fn is_gpu_mode(&self) -> bool {
            self.0.is_gpu_mode()
        }

        /// 音声モデルを読み込む。
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_load_voice_model"))]
        pub fn load_voice_model<'a>(
            &'a self,
            model: &'a crate::blocking::VoiceModelFile,
        ) -> LoadVoiceModel<'a> {
            LoadVoiceModel {
                synthesizer: self.0.without_text_analyzer(),
                model,
                options: Default::default(),
            }
        }

        /// 指定された音声モデルをこの`Synthesizer`から取り除く。
        ///
        /// 音声モデルを取り除くことでメモリが解放される。ただし以下の条件を満たす場合、満たさなくなるまでメモリは解放されない。
        ///
        /// - 指定された音声モデルを使った処理が実行中。
        /// - 指定された音声モデルを使った[`SynthesisStream`]が存在している。
        ///
        /// # Errors
        ///
        /// 指定された音声モデルがこの`Synthesizer`になかった場合、[`ErrorKind::ModelNotFound`]を表すエラーを返す。
        ///
        /// [`ErrorKind::ModelNotFound`]: crate::ErrorKind::ModelNotFound
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_unload_voice_model"))]
        pub fn unload_voice_model(&self, voice_model_id: VoiceModelId) -> crate::Result<()> {
            self.0.unload_voice_model(voice_model_id)
        }

        /// 指定したIDの音声モデルが読み込まれているか判定する。
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_is_loaded_voice_model"))]
        pub fn is_loaded_voice_model(&self, voice_model_id: VoiceModelId) -> bool {
            self.0.is_loaded_voice_model(voice_model_id)
        }

        #[doc(hidden)]
        pub fn is_loaded_model_by_style_id(&self, style_id: StyleId) -> bool {
            self.0.is_loaded_model_by_style_id(style_id)
        }

        /// 今読み込んでいる音声モデルのメタ情報を返す。
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_create_metas_json"))]
        pub fn metas(&self) -> VoiceModelMeta {
            self.0.metas()
        }

        /// AudioQueryから音声合成用の中間表現を生成する。
        ///
        /// <div class="warning">
        ///   ストリーミング音声合成にはいくつか注意事項がある。ユーザーガイドの<a
        ///   href="https://github.com/VOICEVOX/voicevox_core/blob/main/docs/guide/user/usage.md#ストリーミング音声合成">ストリーミング音声合成</a>を参照。
        /// </div>
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_create_audio_feature"))]
        pub fn create_audio_feature<'a>(
            &'a self,
            audio_query: &'a AudioQuery,
            style_id: StyleId,
        ) -> CreateAudioFeature<'a> {
            CreateAudioFeature {
                synthesizer: self.0.without_text_analyzer(),
                audio_query,
                style_id,
                options: Default::default(),
            }
        }

        /// 中間表現から16bit PCMで音声波形を生成する。
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_render"))]
        pub fn render<'a>(
            &self,
            audio: impl Into<AudioFeatureSlice<'a>>,
        ) -> crate::Result<Vec<u8>> {
            self.0.render(audio.into()).block_on()
        }

        /// AudioQueryから直接WAVフォーマットで音声波形を生成する。
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_synthesis"))]
        pub fn synthesis<'a>(
            &'a self,
            audio_query: &'a AudioQuery,
            style_id: StyleId,
        ) -> Synthesis<'a> {
            Synthesis {
                synthesizer: self.0.without_text_analyzer(),
                audio_query,
                style_id,
                options: Default::default(),
            }
        }

        /// [AudioQuery]からストリーミングで音声合成する。
        ///
        /// このメソッド自体の実行は一瞬で終わる。
        ///
        /// このメソッドが返す[`SynthesisStream`]は最初に必ず、WAVデータの先頭部分を示す44バイトのデータを返す。このときエラーが返されることはない。[Rustの`waveadapter`クレート]や[Pythonの`wave`]のようなツールを利用するなどすれば情報を読み取ることができる。音声をリアルタイムに再生するだけなら多くの場合この44バイトのデータは不要。
        ///
        /// ２番目以降の要素からが`s16le`形式の音声波形。要素が要求されていない間は音声合成が行われない。そのため例えば再生バッファへの書き込みがスレッドを長時間ブロックする場合に、滞りなく音声合成し続けるためにFIFOキューなどを利用しなければならないことがある。このような対処を１行で行えるAPIを[#1467]で議論中。
        ///
        /// <div class="warning">
        ///   ストリーミング音声合成には他にもいくつか注意事項がある。ユーザーガイドの<a
        ///   href="https://github.com/VOICEVOX/voicevox_core/blob/main/docs/guide/user/usage.md#ストリーミング音声合成">ストリーミング音声合成</a>を参照。
        /// </div>
        ///
        /// # Errors
        ///
        /// - `audio_query`が[不正]な場合[`ErrorKind::InvalidQuery`]を表すエラーを返す。
        /// - `style_id`に対応する[`StyleType::StreamingTalk`]のスタイルが見つからなかった場合[`ErrorKind::StyleNotFound`]を表すエラーを返す。
        /// - 推論に失敗した、または推論結果が異常だった場合[`ErrorKind::RunModel`]を表すエラーを返す。
        ///
        /// # Examples
        ///
        /// ```
        /// # fn main() -> anyhow::Result<()> {
        /// # use pollster::FutureExt as _;
        /// # use voicevox_core::{__internal::doctest_fixtures::IntoBlocking as _, blocking::Synthesizer};
        /// #
        /// # let synth =
        /// #     &voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .block_on()?
        /// #     .into_blocking();
        /// #
        /// use voicevox_core::{AudioQuery, StyleId};
        ///
        /// # const STYLE_ID: StyleId = StyleId(302);
        /// # let query = &AudioQuery::from_accent_phrases(vec![]);
        /// #
        /// const _: StyleId = STYLE_ID;
        /// let _: &Synthesizer<_> = synth;
        /// let _: &AudioQuery = query;
        ///
        /// // ストリームの作成は一瞬。
        /// let mut stream = synth.streaming_synthesis(query, STYLE_ID).perform()?;
        ///
        /// let _wav_header = &*stream
        ///     .next()
        ///     .expect("`SynthesisStream` returns the pre-PCM part first")
        ///     .expect("getting the pre-PCM part is infallible");
        ///
        /// // 少しずつ音声合成。デフォルトでは28フレーム ≒ 0.3秒ずつ生成。
        /// for pcm in stream {
        ///     let pcm = pcm?;
        ///     // …
        /// }
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// ```
        /// # fn main() -> anyhow::Result<()> {
        /// # use pollster::FutureExt as _;
        /// # use voicevox_core::{__internal::doctest_fixtures::IntoBlocking as _, AudioQuery, StyleId};
        /// #
        /// # let synth =
        /// #     &voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .block_on()?
        /// #     .into_blocking();
        /// #
        /// # const STYLE_ID: StyleId = StyleId(302);
        /// # let query = &AudioQuery::from_accent_phrases(vec![]);
        /// #
        /// use voicevox_core::FRAME_RATE;
        ///
        /// let frame_length = query.frame_length().calculate().0;
        ///
        /// if frame_length < 2 {
        ///     unimplemented!();
        /// }
        ///
        /// let [_wav_header, segment1, segment2] = synth
        ///     .streaming_synthesis(query, STYLE_ID)
        ///     .segment_length((frame_length as f64 + 0.5) / FRAME_RATE / 2.) // ２分割
        ///     .perform()?
        ///     .collect::<Result<Vec<_>, _>>()?
        ///     .try_into()
        ///     .expect("the PCM must be divided into two parts");
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// ```should_panic
        /// # fn main() -> anyhow::Result<()> {
        /// # use pollster::FutureExt as _;
        /// # use voicevox_core::{
        /// #     __internal::doctest_fixtures::IntoBlocking as _, AudioFeature, AudioQuery, FRAME_RATE, StyleId,
        /// # };
        /// #
        /// # let synth =
        /// #     &voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .block_on()?
        /// #     .into_blocking();
        /// #
        /// # const STYLE_ID: StyleId = StyleId(302);
        /// # let query = &AudioQuery::from_accent_phrases(vec![]);
        /// #
        /// let _ = synth
        ///     .streaming_synthesis(query, STYLE_ID)
        ///     .segment_length(0.5 / FRAME_RATE) // 0.005333333333333333
        ///     .perform();
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// ```
        /// # fn main() -> anyhow::Result<()> {
        /// # use pollster::FutureExt as _;
        /// # use voicevox_core::{
        /// #    __internal::doctest_fixtures::IntoBlocking as _, AudioQuery, FRAME_RATE, StyleId,
        /// # };
        /// #
        /// # let synth =
        /// #     &voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .block_on()?
        /// #     .into_blocking();
        /// #
        /// # const STYLE_ID: StyleId = StyleId(302);
        /// # let query = &AudioQuery::from_accent_phrases(vec![]);
        /// #
        /// # let frame_length = query.frame_length().calculate().0;
        /// #
        /// # let mut stream = synth.streaming_synthesis(query, STYLE_ID).perform()?;
        /// #
        /// # let _wav_header = &*stream
        /// #     .next()
        /// #     .expect("`SynthesisStream` returns the pre-PCM part first")
        /// #     .expect("getting the pre-PCM part is infallible");
        /// #
        /// // WAVデータ先頭部分の中身を見る場合
        /// let wav_header = _wav_header;
        ///
        /// use std::{io::Cursor, mem};
        ///
        /// use waveadapter::WavParams;
        ///
        /// let WavParams { data_length, .. } =
        ///     waveadapter::header::read_wav_header(Cursor::new(wav_header))
        ///         .expect("the pre-PCM part has enough information for `waveadapter::WavParams`");
        ///
        /// if query.output_sampling_rate.get().get() == 24000 {
        ///     assert_eq!(
        ///         (frame_length
        ///             * (24000. / FRAME_RATE) as usize
        ///             * if query.output_stereo { 2 } else { 1 }
        ///             * mem::size_of::<i16>()) as u64,
        ///         data_length,
        ///     );
        /// }
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [Rustの`waveadapter`クレート]: https://docs.rs/crate/waveadapter
        /// [Pythonの`wave`]: https://docs.python.org/3/library/wave.html
        /// [#1467]: https://github.com/VOICEVOX/voicevox_core/issues/1467
        /// [不正]: AudioQuery::validate
        /// [`ErrorKind::InvalidQuery`]: crate::ErrorKind::InvalidQuery
        /// [`StyleType::StreamingTalk`]: crate::StyleType::StreamingTalk
        /// [`ErrorKind::StyleNotFound`]: crate::ErrorKind::StyleNotFound
        /// [`ErrorKind::RunModel`]: crate::ErrorKind::RunModel
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_streaming_synthesis"))]
        pub fn streaming_synthesis<'synthesizer, 'audio_query>(
            &'synthesizer self,
            audio_query: &'audio_query AudioQuery,
            style_id: StyleId,
        ) -> StreamingSynthesis<'synthesizer, 'audio_query> {
            StreamingSynthesis {
                synthesizer: self.0.without_text_analyzer(),
                audio_query,
                style_id,
                options: Default::default(),
            }
        }

        /// AquesTalk風記法からAccentPhrase (アクセント句)の配列を生成する。
        ///
        /// # Example
        ///
        /// ```
        /// # fn main() -> anyhow::Result<()> {
        /// # use pollster::FutureExt as _;
        /// # use voicevox_core::__internal::doctest_fixtures::IntoBlocking as _;
        /// #
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .block_on()?
        /// #     .into_blocking();
        /// #
        /// use voicevox_core::StyleId;
        ///
        /// let accent_phrases = synthesizer
        ///     .create_accent_phrases_from_kana("コンニチワ'", StyleId::new(302))?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        #[cfg_attr(
            doc,
            doc(alias = "voicevox_synthesizer_create_accent_phrases_from_kana")
        )]
        pub fn create_accent_phrases_from_kana(
            &self,
            kana: &str,
            style_id: StyleId,
        ) -> crate::Result<Vec<AccentPhrase>> {
            self.0
                .create_accent_phrases_from_kana(kana, style_id)
                .block_on()
        }

        /// AccentPhraseの配列の音高・音素長を、特定の声で生成しなおす。
        ///
        /// [`replace_phoneme_length`]と[`replace_mora_pitch`]が一体になったショートハンド。詳細は[音声の調整]の節。
        ///
        /// [`replace_phoneme_length`]: Self::replace_phoneme_length
        /// [`replace_mora_pitch`]: Self::replace_mora_pitch
        /// [音声の調整]: ../index.html#音声の調整
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_replace_mora_data"))]
        pub fn replace_mora_data(
            &self,
            accent_phrases: &[AccentPhrase],
            style_id: StyleId,
        ) -> crate::Result<Vec<AccentPhrase>> {
            self.0
                .replace_mora_data(accent_phrases, style_id)
                .block_on()
        }

        /// AccentPhraseの配列の音素長を、特定の声で生成しなおす。
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_replace_phoneme_length"))]
        pub fn replace_phoneme_length(
            &self,
            accent_phrases: &[AccentPhrase],
            style_id: StyleId,
        ) -> crate::Result<Vec<AccentPhrase>> {
            self.0
                .replace_phoneme_length(accent_phrases, style_id)
                .block_on()
        }

        /// AccentPhraseの配列の音高を、特定の声で生成しなおす。
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_replace_mora_pitch"))]
        pub fn replace_mora_pitch(
            &self,
            accent_phrases: &[AccentPhrase],
            style_id: StyleId,
        ) -> crate::Result<Vec<AccentPhrase>> {
            self.0
                .replace_mora_pitch(accent_phrases, style_id)
                .block_on()
        }

        /// AquesTalk風記法から[AudioQuery]を生成する。
        ///
        /// # Example
        ///
        /// ```
        /// # fn main() -> anyhow::Result<()> {
        /// # use pollster::FutureExt as _;
        /// # use voicevox_core::__internal::doctest_fixtures::IntoBlocking as _;
        /// #
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .block_on()?
        /// #     .into_blocking();
        /// #
        /// use voicevox_core::StyleId;
        ///
        /// let audio_query = synthesizer.create_audio_query_from_kana("コンニチワ'", StyleId::new(302))?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [AudioQuery]: crate::AudioQuery
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_create_audio_query_from_kana"))]
        pub fn create_audio_query_from_kana(
            &self,
            kana: &str,
            style_id: StyleId,
        ) -> crate::Result<AudioQuery> {
            self.0
                .create_audio_query_from_kana(kana, style_id)
                .block_on()
        }

        /// AquesTalk風記法から音声合成を行う。
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_tts_from_kana"))]
        pub fn tts_from_kana<'a>(&'a self, kana: &'a str, style_id: StyleId) -> TtsFromKana<'a> {
            TtsFromKana {
                synthesizer: self.0.without_text_analyzer(),
                kana,
                style_id,
                options: TtsOptions::default(),
            }
        }

        /// [楽譜]から[歌唱音声合成用のクエリ]を作成する。
        ///
        /// 詳細はユーザーガイド[歌唱音声合成]を参照。
        ///
        /// # Example
        ///
        /// ```
        /// # fn main() -> anyhow::Result<()> {
        /// # use pollster::FutureExt as _;
        /// # use voicevox_core::__internal::doctest_fixtures::IntoBlocking as _;
        /// #
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .block_on()?
        /// #     .into_blocking();
        /// #
        /// use voicevox_core::{Score, StyleId};
        ///
        /// const SINGING_TEACHER: StyleId = StyleId(6000);
        ///
        /// let score = &serde_json::from_str::<Score>(
        ///     r#"
        /// {
        ///   "notes": [
        ///     { "key": null, "frame_length": 15, "lyric": "" },
        ///     { "key": 60, "frame_length": 45, "lyric": "ド" },
        ///     { "key": 62, "frame_length": 45, "lyric": "レ" },
        ///     { "key": 64, "frame_length": 45, "lyric": "ミ" },
        ///     { "key": null, "frame_length": 15, "lyric": "" }
        ///   ]
        /// }
        ///     "#,
        /// )
        /// .unwrap();
        ///
        /// let frame_audio_query = synthesizer.create_sing_frame_audio_query(score, SINGING_TEACHER)?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [楽譜]: Score
        /// [歌唱音声合成用のクエリ]: FrameAudioQuery
        /// [歌唱音声合成]: https://github.com/VOICEVOX/voicevox_core/blob/main/docs/guide/user/song.md
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_create_sing_frame_audio_query"))]
        pub fn create_sing_frame_audio_query(
            &self,
            score: &Score,
            style_id: StyleId,
        ) -> crate::Result<FrameAudioQuery> {
            self.0
                .create_sing_frame_audio_query(score, style_id)
                .block_on()
        }

        // TODO: docs/guide/user/song-process.mdを作り、そこにリンクする。
        // https://github.com/VOICEVOX/voicevox_core/issues/1249#issuecomment-3691580447
        /// [楽譜]と[歌唱音声合成用のクエリ]から、フレームごとの基本周波数を生成する。
        ///
        /// 詳細はユーザーガイド[歌唱音声合成]を参照。
        ///
        /// # Example
        ///
        /// ```
        /// # fn main() -> anyhow::Result<()> {
        /// # use pollster::FutureExt as _;
        /// # use voicevox_core::__internal::doctest_fixtures::IntoBlocking as _;
        /// #
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .block_on()?
        /// #     .into_blocking();
        /// #
        /// use voicevox_core::{Note, StyleId};
        ///
        /// const SINGING_TEACHER: StyleId = StyleId(6000);
        ///
        /// # let mut score = serde_json::from_str::<voicevox_core::Score>(
        /// #     r#"
        /// # {
        /// #   "notes": [
        /// #     { "key": null, "frame_length": 15, "lyric": "" },
        /// #     { "key": 60, "frame_length": 45, "lyric": "ド" },
        /// #     { "key": 62, "frame_length": 45, "lyric": "レ" },
        /// #     { "key": 64, "frame_length": 45, "lyric": "ミ" },
        /// #     { "key": null, "frame_length": 15, "lyric": "" }
        /// #   ]
        /// # }
        /// #     "#,
        /// # )
        /// # .unwrap();
        /// #
        /// let mut frame_audio_query = synthesizer
        ///     .create_sing_frame_audio_query(&score, SINGING_TEACHER)?;
        ///
        /// // `Note.key`や`FramePhoneme.frame_length`を変更
        /// for Note { key, .. } in &mut score.notes {
        ///     if let Some(key) = key {
        ///         *key = key.saturating_add(1);
        ///     }
        /// }
        ///
        /// let new_f0 = synthesizer.create_sing_frame_f0(&score, &frame_audio_query, SINGING_TEACHER)?;
        /// frame_audio_query.f0 = new_f0;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [楽譜]: Score
        /// [歌唱音声合成用のクエリ]: FrameAudioQuery
        /// [歌唱音声合成]: https://github.com/VOICEVOX/voicevox_core/blob/main/docs/guide/user/song.md
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_create_sing_frame_f0"))]
        pub fn create_sing_frame_f0(
            &self,
            score: &Score,
            frame_audio_query: &FrameAudioQuery,
            style_id: StyleId,
        ) -> crate::Result<Vec<PositiveFinite<f32>>> {
            self.0
                .create_sing_frame_f0(score, frame_audio_query, style_id)
                .block_on()
        }

        // TODO: docs/guide/user/song-process.mdを作り、そこにリンクする。
        // https://github.com/VOICEVOX/voicevox_core/issues/1249#issuecomment-3691580447
        /// [楽譜]と[歌唱音声合成用のクエリ]から、フレームごとの音量を生成する。
        ///
        /// 詳細はユーザーガイド[歌唱音声合成]を参照。
        ///
        /// # Example
        ///
        /// ```
        /// # fn main() -> anyhow::Result<()> {
        /// # use pollster::FutureExt as _;
        /// # use voicevox_core::__internal::doctest_fixtures::IntoBlocking as _;
        /// #
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .block_on()?
        /// #     .into_blocking();
        /// #
        /// use voicevox_core::{Note, StyleId};
        ///
        /// const SINGING_TEACHER: StyleId = StyleId(6000);
        ///
        /// # let mut score = serde_json::from_str::<voicevox_core::Score>(
        /// #     r#"
        /// # {
        /// #   "notes": [
        /// #     { "key": null, "frame_length": 15, "lyric": "" },
        /// #     { "key": 60, "frame_length": 45, "lyric": "ド" },
        /// #     { "key": 62, "frame_length": 45, "lyric": "レ" },
        /// #     { "key": 64, "frame_length": 45, "lyric": "ミ" },
        /// #     { "key": null, "frame_length": 15, "lyric": "" }
        /// #   ]
        /// # }
        /// #     "#,
        /// # )
        /// # .unwrap();
        /// #
        /// let mut frame_audio_query = synthesizer
        ///     .create_sing_frame_audio_query(&score, SINGING_TEACHER)?;
        ///
        /// // `Note.key`や`FramePhoneme.frame_length`を変更
        /// for Note { key, .. } in &mut score.notes {
        ///     if let Some(key) = key {
        ///         *key = key.saturating_add(1);
        ///     }
        /// }
        ///
        /// let new_f0 = synthesizer.create_sing_frame_f0(&score, &frame_audio_query, SINGING_TEACHER)?;
        /// frame_audio_query.f0 = new_f0;
        ///
        /// let new_volume = synthesizer
        ///     .create_sing_frame_volume(&score, &frame_audio_query, SINGING_TEACHER)?;
        /// frame_audio_query.volume = new_volume;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [楽譜]: Score
        /// [歌唱音声合成用のクエリ]: FrameAudioQuery
        /// [歌唱音声合成]: https://github.com/VOICEVOX/voicevox_core/blob/main/docs/guide/user/song.md
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_create_sing_frame_volume"))]
        pub fn create_sing_frame_volume(
            &self,
            score: &Score,
            frame_audio_query: &FrameAudioQuery,
            style_id: StyleId,
        ) -> crate::Result<Vec<NonNaNFinite<f32>>> {
            self.0
                .create_sing_frame_volume(score, frame_audio_query, style_id)
                .block_on()
        }

        /// 歌唱音声合成を行う。
        ///
        /// 詳細はユーザーガイド[歌唱音声合成]を参照。
        ///
        /// # Example
        ///
        /// ```
        /// # fn main() -> anyhow::Result<()> {
        /// # use pollster::FutureExt as _;
        /// # use voicevox_core::__internal::doctest_fixtures::IntoBlocking as _;
        /// #
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .block_on()?
        /// #     .into_blocking();
        /// #
        /// use voicevox_core::StyleId;
        ///
        /// # const SINGING_TEACHER: StyleId = StyleId(6000);
        /// const SINGER: StyleId = StyleId(3000);
        ///
        /// # let score = &serde_json::from_str::<voicevox_core::Score>(
        /// #     r#"
        /// # {
        /// #   "notes": [
        /// #     { "key": null, "frame_length": 15, "lyric": "" },
        /// #     { "key": 60, "frame_length": 45, "lyric": "ド" },
        /// #     { "key": 62, "frame_length": 45, "lyric": "レ" },
        /// #     { "key": 64, "frame_length": 45, "lyric": "ミ" },
        /// #     { "key": null, "frame_length": 15, "lyric": "" }
        /// #   ]
        /// # }
        /// #     "#,
        /// # )
        /// # .unwrap();
        /// #
        /// # let frame_audio_query = &synthesizer.create_sing_frame_audio_query(score, SINGING_TEACHER)?;
        /// #
        /// let wav = synthesizer
        ///     .frame_synthesis(&frame_audio_query, SINGER)
        ///     .perform()?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [歌唱音声合成]: https://github.com/VOICEVOX/voicevox_core/blob/main/docs/guide/user/song.md
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_frame_synthesis"))]
        pub fn frame_synthesis<'a>(
            &'a self,
            frame_audio_query: &'a FrameAudioQuery,
            style_id: StyleId,
        ) -> FrameSynthesis<'a> {
            FrameSynthesis {
                synthesizer: self.0.without_text_analyzer(),
                frame_audio_query,
                style_id,
            }
        }
    }

    assert_send_sync!(for<T: ..> self::Synthesizer<T>);

    /// 音声合成を都度行うことで、WAVデータを分割で返す[`Iterator`]。
    ///
    /// [`Synthesizer::streaming_synthesis`]により作られる。
    ///
    /// ライフタイムパラメータはダミーであり、次の破壊的変更リリースで消される予定。現時点でも[`into_static`メソッド]で`'static`にできる。
    ///
    /// # Errors
    ///
    /// 推論に失敗した、または推論結果が異常だった場合[`ErrorKind::RunModel`]を表すエラーを返す。
    ///
    /// [`into_static`メソッド]: Self::into_static
    /// [`ErrorKind::RunModel`]: crate::ErrorKind::RunModel
    #[derive(Debug)]
    pub struct SynthesisStream<'a>(SynthesisStreamInner<'a, SingleTasked>);

    impl SynthesisStream<'_> {
        /// ライフタイムパラメータを`'static`に変換する。
        ///
        /// 次の破壊的変更リリースではライフタイムパラメータ自体が消えるため、このメソッドは[`std::convert::identity`]と同等になり`#[deprecated]`になる予定。
        pub fn into_static(self) -> SynthesisStream<'static> {
            SynthesisStream(self.0.into_static())
        }
    }

    impl Iterator for SynthesisStream<'_> {
        type Item = crate::Result<Vec<u8>>;

        fn size_hint(&self) -> (usize, Option<usize>) {
            self.0.size_hint()
        }

        fn next(&mut self) -> Option<Self::Item> {
            self.0.next().block_on()
        }
    }

    impl FusedIterator for SynthesisStream<'_> {}

    impl PeekIfEmpty for SynthesisStream<'_> {
        fn is_empty(&self) -> bool {
            self.0.is_empty()
        }
    }

    assert_send_sync!(SynthesisStream<'_>);

    impl<T: crate::blocking::TextAnalyzer> self::Synthesizer<T> {
        /// 日本語のテキストからAccentPhrase (アクセント句)の配列を生成する。
        ///
        /// [`TextAnalyzer::analyze`]と[`replace_mora_data`]が一体になったショートハンド。詳細は[音声の調整]の節。
        ///
        /// # Example
        ///
        /// ```
        /// # fn main() -> anyhow::Result<()> {
        /// # use pollster::FutureExt as _;
        /// # use voicevox_core::__internal::doctest_fixtures::IntoBlocking as _;
        /// #
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .block_on()?
        /// #     .into_blocking();
        /// #
        /// use voicevox_core::StyleId;
        ///
        /// let accent_phrases = synthesizer.create_accent_phrases("こんにちは", StyleId::new(302))?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [`TextAnalyzer::analyze`]: crate::blocking::TextAnalyzer::analyze
        /// [`replace_mora_data`]: Self::replace_mora_data
        /// [音声の調整]: ../index.html#音声の調整
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_create_accent_phrases"))]
        pub fn create_accent_phrases(
            &self,
            text: &str,
            style_id: StyleId,
        ) -> crate::Result<Vec<AccentPhrase>> {
            self.0.create_accent_phrases(text, style_id).block_on()
        }

        /// 日本語のテキストから[AudioQuery]を生成する。
        ///
        /// [`create_accent_phrases`]と[`AudioQuery::from_accent_phrases`]が一体になったショートハンド。詳細は[音声の調整]の節。
        ///
        /// # Examples
        ///
        /// ```
        /// # fn main() -> anyhow::Result<()> {
        /// # use pollster::FutureExt as _;
        /// # use voicevox_core::__internal::doctest_fixtures::IntoBlocking as _;
        /// #
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .block_on()?
        /// #     .into_blocking();
        /// #
        /// use voicevox_core::StyleId;
        ///
        /// let audio_query = synthesizer.create_audio_query("こんにちは", StyleId::new(302))?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [AudioQuery]: crate::AudioQuery
        /// [`create_accent_phrases`]: Self::create_accent_phrases
        /// [音声の調整]: ../index.html#音声の調整
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_create_audio_query"))]
        pub fn create_audio_query(
            &self,
            text: &str,
            style_id: StyleId,
        ) -> crate::Result<AudioQuery> {
            self.0.create_audio_query(text, style_id).block_on()
        }

        /// 日本語のテキストから音声合成を行う。
        ///
        /// [`create_audio_query`]と[`synthesis`]が一体になったショートハンド。詳細は[音声の調整]の節。
        ///
        /// [`create_audio_query`]: Self::create_audio_query
        /// [`synthesis`]: Self::synthesis
        /// [音声の調整]: ../index.html#音声の調整
        #[cfg_attr(doc, doc(alias = "voicevox_synthesizer_tts"))]
        pub fn tts<'a>(&'a self, text: &'a str, style_id: StyleId) -> Tts<'a, T> {
            Tts {
                synthesizer: &self.0,
                text,
                style_id,
                options: TtsOptions::default(),
            }
        }
    }

    impl<T: Debug> Debug for self::Synthesizer<T> {
        fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
            let fmt = fmt.debug_struct("Synthesizer");
            self.0.fill_debug_struct_body(fmt)
        }
    }

    #[ext(PerformInference)]
    impl self::Synthesizer<()> {
        pub fn predict_duration(
            &self,
            phoneme_vector: &[i64],
            style_id: StyleId,
        ) -> crate::Result<Vec<f32>> {
            // TODO: typed_floatsにissueかPRを出しに行き、スライス変換かbytemuck対応を入れてもらう
            self.0
                .inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)?
                .predict_duration(phoneme_vector.to_owned().into())
                .block_on()
                .map(|o| o.into_iter().map(Into::into).collect())
        }

        pub fn predict_intonation(
            &self,
            length: usize,
            vowel_phoneme_vector: &[i64],
            consonant_phoneme_vector: &[i64],
            start_accent_vector: &[i64],
            end_accent_vector: &[i64],
            start_accent_phrase_vector: &[i64],
            end_accent_phrase_vector: &[i64],
            style_id: StyleId,
        ) -> crate::Result<Vec<f32>> {
            // TODO: typed_floatsにissueかPRを出しに行き、スライス変換かbytemuck対応を入れてもらう
            self.0
                .inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)?
                .predict_intonation(
                    length,
                    vowel_phoneme_vector.to_owned().into(),
                    consonant_phoneme_vector.to_owned().into(),
                    start_accent_vector.to_owned().into(),
                    end_accent_vector.to_owned().into(),
                    start_accent_phrase_vector.to_owned().into(),
                    end_accent_phrase_vector.to_owned().into(),
                )
                .block_on()
                .map(|o| o.into_iter().map(Into::into).collect())
        }

        pub fn generate_full_intermediate(
            &self,
            length: usize,
            phoneme_size: usize,
            f0: &[f32],
            phoneme_vector: &[f32],
            style_id: StyleId,
        ) -> crate::Result<Box<[[f32; AUDIO_FEATURE_BINS]]>> {
            self.0
                .inferer::<StreamingTalkDomain>(style_id)?
                .generate_full_intermediate(
                    length,
                    phoneme_size,
                    f0.to_owned().into(),
                    phoneme_vector.to_owned().into(),
                )
                .block_on()
        }

        pub fn render_audio_segment(
            &self,
            spec: Array2<f32>,
            style_id: StyleId,
        ) -> crate::Result<Array1<f32>> {
            self.0
                .inferer::<StreamingTalkDomain>(style_id)?
                .render_audio_segment(spec)
                .block_on()
        }

        pub fn decode(
            &self,
            length: usize,
            phoneme_size: usize,
            f0: &[f32],
            phoneme_vector: &[f32],
            style_id: StyleId,
        ) -> crate::Result<Vec<f32>> {
            self.0
                .inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)?
                .decode(
                    length,
                    phoneme_size,
                    f0.to_owned().into(),
                    phoneme_vector.to_owned().into(),
                    (),
                )
                .block_on()
        }

        pub fn predict_sing_consonant_length(
            &self,
            consonant: Array1<i64>,
            vowel: Array1<i64>,
            note_duration: Array1<i64>,
            style_id: StyleId,
        ) -> crate::Result<Array1<i64>> {
            self.0
                .inferer::<(SingingTeacherV1Domain, SingingTeacherV2Domain)>(style_id)?
                .predict_sing_consonant_length(consonant, vowel, note_duration)
                .block_on()
        }

        // F0と音量の予測ではv2でv1を代替できないため、各バージョンのモデルを明示的に指定する。
        pub fn predict_sing_f0_v1(
            &self,
            phoneme: Array1<i64>,
            note: Array1<i64>,
            style_id: StyleId,
        ) -> crate::Result<Array1<f32>> {
            self.0
                .inferer::<SingingTeacherV1Domain>(style_id)?
                .predict_sing_f0_v1(phoneme, note)
                .block_on()
        }

        pub fn predict_sing_f0_v2(
            &self,
            phoneme: Array1<i64>,
            note: Array1<i64>,
            initial_noise: Array1<f32>,
            style_id: StyleId,
        ) -> crate::Result<Array1<f32>> {
            self.0
                .inferer::<SingingTeacherV2Domain>(style_id)?
                .predict_sing_f0_v2(phoneme, note, initial_noise)
                .block_on()
        }

        pub fn predict_sing_volume_v1(
            &self,
            phoneme: Array1<i64>,
            note: Array1<i64>,
            f0: Array1<f32>,
            style_id: StyleId,
        ) -> crate::Result<Array1<f32>> {
            self.0
                .inferer::<SingingTeacherV1Domain>(style_id)?
                .predict_sing_volume_v1(phoneme, note, f0)
                .block_on()
        }

        pub fn predict_sing_volume_v2(
            &self,
            phoneme: Array1<i64>,
            note: Array1<i64>,
            f0: Array1<f32>,
            tension: Array1<f32>,
            initial_noise: Array1<f32>,
            style_id: StyleId,
        ) -> crate::Result<Array1<f32>> {
            self.0
                .inferer::<SingingTeacherV2Domain>(style_id)?
                .predict_sing_volume_v2(phoneme, note, f0, tension, initial_noise)
                .block_on()
        }

        pub fn sf_decode(
            &self,
            phoneme: Array1<i64>,
            f0: Array1<f32>,
            volume: Array1<f32>,
            style_id: StyleId,
        ) -> crate::Result<Array1<f32>> {
            self.0
                .inferer::<FrameDecodeV1Domain>(style_id)?
                .sf_decode_v1(phoneme, f0, volume, ())
                .block_on()
        }

        pub fn sf_decode_v2(
            &self,
            phoneme: Array1<i64>,
            f0: Array1<f32>,
            volume: Array1<f32>,
            tension: Array1<f32>,
            style_id: StyleId,
        ) -> crate::Result<Array1<f32>> {
            self.0
                .inferer::<FrameDecodeV2Domain>(style_id)?
                .sf_decode_v2(phoneme, f0, volume, tension, ())
                .block_on()
        }
    }

    #[must_use]
    #[derive(Debug)]
    pub struct Builder<T> {
        onnxruntime: &'static crate::blocking::Onnxruntime,
        text_analyzer: T,
        options: InitializeOptions,
    }

    impl<T> Builder<T> {
        /// テキスト解析器。
        pub fn text_analyzer<T2>(self, text_analyzer: T2) -> Builder<T2> {
            Builder {
                text_analyzer,
                onnxruntime: self.onnxruntime,
                options: self.options,
            }
        }

        pub fn acceleration_mode(mut self, acceleration_mode: AccelerationMode) -> Self {
            self.options.acceleration_mode = acceleration_mode;
            self
        }

        /// CPU利用数を指定。0を指定すると環境に合わせたCPUが利用される。
        pub fn cpu_num_threads(mut self, cpu_num_threads: u16) -> Self {
            self.options.cpu_num_threads = cpu_num_threads;
            self
        }

        /// [`Synthesizer`]をコンストラクトする。
        pub fn build(self) -> crate::Result<Synthesizer<T>> {
            Inner::new(
                self.onnxruntime,
                AssumeSingleTasked(self.text_analyzer),
                &self.options,
            )
            .map(Synthesizer)
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct LoadVoiceModel<'a> {
        synthesizer: InnerRefWithoutTextAnalyzer<'a, SingleTasked>,
        model: &'a crate::blocking::VoiceModelFile,
        options: LoadVoiceModelOptions,
    }

    impl LoadVoiceModel<'_> {
        /// 同じ`id`の[`VoiceModelFile`]が既に読み込まれていたときのふるまい。
        ///
        /// [`VoiceModelFile`]: crate::blocking::VoiceModelFile
        pub fn on_existing(mut self, on_existing: OnExistingVoiceModelId) -> Self {
            self.options.on_existing = on_existing;
            self
        }

        /// 実行する。
        pub fn perform(self) -> crate::Result<()> {
            self.synthesizer
                .load_voice_model(self.model.inner(), self.options)
                .block_on()
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct CreateAudioFeature<'a> {
        synthesizer: InnerRefWithoutTextAnalyzer<'a, SingleTasked>,
        audio_query: &'a AudioQuery,
        style_id: StyleId,
        options: SynthesisOptions<SingleTasked>,
    }

    impl CreateAudioFeature<'_> {
        pub fn enable_interrogative_upspeak(mut self, enable_interrogative_upspeak: bool) -> Self {
            self.options.enable_interrogative_upspeak = enable_interrogative_upspeak;
            self
        }

        /// 実行する。
        pub fn perform(self) -> crate::Result<AudioFeature> {
            self.synthesizer
                .create_audio_feature(self.audio_query, self.style_id, &self.options)
                .block_on()
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct Synthesis<'a> {
        synthesizer: InnerRefWithoutTextAnalyzer<'a, SingleTasked>,
        audio_query: &'a AudioQuery,
        style_id: StyleId,
        options: SynthesisOptions<SingleTasked>,
    }

    impl Synthesis<'_> {
        pub fn enable_interrogative_upspeak(mut self, enable_interrogative_upspeak: bool) -> Self {
            self.options.enable_interrogative_upspeak = enable_interrogative_upspeak;
            self
        }

        /// 実行する。
        pub fn perform(self) -> crate::Result<Vec<u8>> {
            self.synthesizer
                .synthesis(self.audio_query, self.style_id, &self.options)
                .block_on()
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct StreamingSynthesis<'synthesizer, 'audio_query> {
        synthesizer: InnerRefWithoutTextAnalyzer<'synthesizer, SingleTasked>,
        audio_query: &'audio_query AudioQuery,
        style_id: StyleId,
        options: StreamingSynthesisOptions<SingleTasked>,
    }

    impl<'synthesizer> StreamingSynthesis<'synthesizer, '_> {
        /// 疑問文の調整を有効にするかどうか。
        ///
        /// 具体的には、[`AccentPhrase::is_interrogative`]を考慮するかどうか。
        ///
        /// この値を`false`にすることにより[総フレーム数]が<code>[start_offset] * [FRAME_RATE]</code>を下回る場合、[実行]時にパニックする。
        ///
        /// [総フレーム数]: AudioQuery::frame_length
        /// [start_offset]: Self::start_offset
        /// [FRAME_RATE]: crate::FRAME_RATE
        /// [実行]: Self::perform
        pub fn enable_interrogative_upspeak(mut self, enable_interrogative_upspeak: bool) -> Self {
            self.options.synthesis.enable_interrogative_upspeak = enable_interrogative_upspeak;
            self
        }

        /// 音声の開始位置。単位は秒。
        ///
        /// <code>[start_offset] * [FRAME_RATE]</code>が`0.0`以上[総フレーム数]以下でなければ[実行]時にパニックする。総フレーム数は[`enable_interrogative_upspeak`]により変わることに注意。
        ///
        /// [start_offset]: Self::start_offset
        /// [FRAME_RATE]: crate::FRAME_RATE
        /// [総フレーム数]: AudioQuery::frame_length
        /// [実行]: Self::perform
        /// [`enable_interrogative_upspeak`]: Self::enable_interrogative_upspeak
        pub fn start_offset(mut self, start_offset: f64) -> Self {
            self.options.segmentation.start_offset_in_secs = start_offset;
            self
        }

        /// 一度に合成する音声の長さ。単位は秒。
        ///
        /// <code>[segment_length] * [FRAME_RATE]</code>が`0.5`を超えていなければ[実行]時にパニックする。
        ///
        /// [FRAME_RATE]: crate::FRAME_RATE
        /// [segment_length]: Self::segment_length
        /// [実行]: Self::perform
        pub fn segment_length(mut self, segment_length: f64) -> Self {
            self.options.segmentation.segment_length_in_secs = segment_length;
            self
        }

        /// 実行する。
        ///
        /// 詳細は[`Synthesizer::streaming_synthesis`]を参照。
        ///
        /// # Panics
        ///
        /// - <code>[start_offset] * [FRAME_RATE]</code>が`0.0`以上[総フレーム数]以下でなければパニックする。
        /// - <code>[segment_length] * [FRAME_RATE]</code>が`0.5`を超えていなければパニックする。
        ///
        /// 総フレーム数は[`enable_interrogative_upspeak`]により変わることに注意。
        ///
        /// [start_offset]: Self::start_offset
        /// [FRAME_RATE]: crate::FRAME_RATE
        /// [総フレーム数]: AudioQuery::frame_length
        /// [segment_length]: Self::segment_length
        /// [`enable_interrogative_upspeak`]: Self::enable_interrogative_upspeak
        pub fn perform(self) -> crate::Result<SynthesisStream<'synthesizer>> {
            SynthesisStreamInner::new(
                self.synthesizer,
                self.audio_query,
                self.style_id,
                self.options,
            )
            .block_on()
            .map(SynthesisStream)
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct TtsFromKana<'a> {
        synthesizer: InnerRefWithoutTextAnalyzer<'a, SingleTasked>,
        kana: &'a str,
        style_id: StyleId,
        options: TtsOptions<SingleTasked>,
    }

    impl TtsFromKana<'_> {
        pub fn enable_interrogative_upspeak(mut self, enable_interrogative_upspeak: bool) -> Self {
            self.options.synthesis.enable_interrogative_upspeak = enable_interrogative_upspeak;
            self
        }

        /// 実行する。
        pub fn perform(self) -> crate::Result<Vec<u8>> {
            self.synthesizer
                .tts_from_kana(self.kana, self.style_id, &self.options)
                .block_on()
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct FrameSynthesis<'a> {
        synthesizer: InnerRefWithoutTextAnalyzer<'a, SingleTasked>,
        frame_audio_query: &'a FrameAudioQuery,
        style_id: StyleId,
    }

    impl FrameSynthesis<'_> {
        /// 実行する。
        pub fn perform(self) -> crate::Result<Vec<u8>> {
            self.synthesizer
                .frame_synthesis(self.frame_audio_query, self.style_id, &Default::default())
                .block_on()
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct Tts<'a, T> {
        synthesizer: &'a Inner<AssumeSingleTasked<T>, SingleTasked>,
        text: &'a str,
        style_id: StyleId,
        options: TtsOptions<SingleTasked>,
    }

    impl<T: crate::blocking::TextAnalyzer> Tts<'_, T> {
        pub fn enable_interrogative_upspeak(mut self, enable_interrogative_upspeak: bool) -> Self {
            self.options.synthesis.enable_interrogative_upspeak = enable_interrogative_upspeak;
            self
        }

        /// 実行する。
        pub fn perform(self) -> crate::Result<Vec<u8>> {
            self.synthesizer
                .tts(self.text, self.style_id, &self.options)
                .block_on()
        }
    }
}

pub(crate) mod nonblocking {
    use std::{
        fmt::{self, Debug},
        pin::Pin,
        task::{Context, Poll},
    };

    use easy_ext::ext;
    use futures_core::{FusedStream, Stream};
    use typed_floats::{NonNaNFinite, PositiveFinite};

    use crate::{
        __internal::interop::PeekIfEmpty, AccentPhrase, AudioFeatureSlice, AudioQuery,
        FrameAudioQuery, OnExistingVoiceModelId, Score, StyleId, VoiceModelId, VoiceModelMeta,
        assert::assert_send_sync, asyncs::BlockingThreadPool,
    };

    use super::{
        AccelerationMode, AsInner as _, AssumeBlockable, AudioFeature, FrameSynthesisOptions,
        InitializeOptions, Inner, InnerRefWithoutTextAnalyzer, LoadVoiceModelOptions,
        StreamingSynthesisOptions, SynthesisOptions, SynthesisStreamInner, TtsOptions,
    };

    /// 音声シンセサイザ。
    ///
    /// # Performance
    ///
    /// [blocking]クレートにより動いている。詳しくは[`nonblocking`モジュールのドキュメント]を参照。
    ///
    /// [blocking]: https://docs.rs/crate/blocking
    /// [`nonblocking`モジュールのドキュメント]: crate::nonblocking
    pub struct Synthesizer<T>(pub(super) Inner<T, BlockingThreadPool>);

    impl self::Synthesizer<()> {
        /// `Synthesizer`のビルダーをコンストラクトする。
        ///
        /// # Example
        ///
        #[cfg_attr(feature = "load-onnxruntime", doc = "```")]
        #[cfg_attr(not(feature = "load-onnxruntime"), doc = "```compile_fail")]
        /// # #[pollster::main]
        /// # async fn main() -> anyhow::Result<()> {
        /// # use test_util::OPEN_JTALK_DIC_DIR;
        /// #
        /// # const ACCELERATION_MODE: AccelerationMode = AccelerationMode::Cpu;
        /// #
        /// use std::sync::Arc;
        ///
        /// use voicevox_core::{
        ///     nonblocking::{Onnxruntime, OpenJtalk, Synthesizer},
        ///     AccelerationMode,
        /// };
        ///
        /// # voicevox_core::blocking::Onnxruntime::load_once()
        /// #     .filename(test_util::ONNXRUNTIME_DYLIB_PATH)
        /// #     .perform()?;
        /// #
        /// let syntesizer = Synthesizer::builder(Onnxruntime::load_once().perform().await?)
        ///     .text_analyzer(OpenJtalk::new(OPEN_JTALK_DIC_DIR).await.unwrap())
        ///     .acceleration_mode(ACCELERATION_MODE)
        ///     .build()?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        pub fn builder(onnxruntime: &'static crate::nonblocking::Onnxruntime) -> Builder<()> {
            Builder {
                onnxruntime,
                text_analyzer: (),
                options: Default::default(),
            }
        }
    }

    impl<T: Send + Sync + 'static> self::Synthesizer<T> {
        pub fn onnxruntime(&self) -> &'static crate::nonblocking::Onnxruntime {
            crate::nonblocking::Onnxruntime::from_blocking(self.0.onnxruntime())
        }

        /// テキスト解析器。
        pub fn text_analyzer(&self) -> &T {
            self.0.text_analyzer()
        }

        /// ハードウェアアクセラレーションがGPUモードか判定する。
        pub fn is_gpu_mode(&self) -> bool {
            self.0.is_gpu_mode()
        }

        /// 音声モデルを読み込む。
        pub fn load_voice_model<'a>(
            &'a self,
            model: &'a crate::nonblocking::VoiceModelFile,
        ) -> LoadVoiceModel<'a> {
            LoadVoiceModel {
                synthesizer: self.0.without_text_analyzer(),
                model,
                options: Default::default(),
            }
        }

        /// 指定された音声モデルをこの`Synthesizer`から取り除く。
        ///
        /// 音声モデルを取り除くことでメモリが解放される。ただし以下の条件を満たす場合、満たさなくなるまでメモリは解放されない。
        ///
        /// - 指定された音声モデルを使った処理が実行中。
        /// - 指定された音声モデルを使った[`SynthesisStream`]が存在している。
        ///
        /// # Errors
        ///
        /// 指定された音声モデルがこの`Synthesizer`になかった場合、[`ErrorKind::ModelNotFound`]を表すエラーを返す。
        ///
        /// [`ErrorKind::ModelNotFound`]: crate::ErrorKind::ModelNotFound
        pub fn unload_voice_model(&self, voice_model_id: VoiceModelId) -> crate::Result<()> {
            self.0.unload_voice_model(voice_model_id)
        }

        /// 指定したIDの音声モデルが読み込まれているか判定する。
        pub fn is_loaded_voice_model(&self, voice_model_id: VoiceModelId) -> bool {
            self.0.is_loaded_voice_model(voice_model_id)
        }

        #[doc(hidden)]
        pub fn is_loaded_model_by_style_id(&self, style_id: StyleId) -> bool {
            self.0.is_loaded_model_by_style_id(style_id)
        }

        /// 今読み込んでいる音声モデルのメタ情報を返す。
        pub fn metas(&self) -> VoiceModelMeta {
            self.0.metas()
        }

        /// AudioQueryから音声合成用の中間表現を生成する。
        ///
        /// <div class="warning">
        ///   ストリーミング音声合成にはいくつか注意事項がある。ユーザーガイドの<a
        ///   href="https://github.com/VOICEVOX/voicevox_core/blob/main/docs/guide/user/usage.md#ストリーミング音声合成">ストリーミング音声合成</a>を参照。
        /// </div>
        pub fn create_audio_feature<'a>(
            &'a self,
            audio_query: &'a AudioQuery,
            style_id: StyleId,
        ) -> CreateAudioFeature<'a> {
            CreateAudioFeature {
                synthesizer: self.0.without_text_analyzer(),
                audio_query,
                style_id,
                options: Default::default(),
            }
        }

        /// 中間表現から16bit PCMで音声波形を生成する。
        pub async fn render(
            &self,
            audio: impl Into<AudioFeatureSlice<'_>>,
        ) -> crate::Result<Vec<u8>> {
            self.0.render(audio.into()).await
        }

        /// AudioQueryから音声合成を行う。
        ///
        /// # Caveats
        ///
        /// [`cancellable`]を有効化しない限り、非同期タスクとしてキャンセルしても終わるまで停止しない。
        ///
        /// [`cancellable`]: Synthesis::cancellable
        pub fn synthesis<'a>(
            &'a self,
            audio_query: &'a AudioQuery,
            style_id: StyleId,
        ) -> Synthesis<'a> {
            Synthesis {
                synthesizer: self.0.without_text_analyzer(),
                audio_query,
                style_id,
                options: Default::default(),
            }
        }

        /// [AudioQuery]からストリーミングで音声合成する。
        ///
        /// このメソッド自体の実行は一瞬で終わる。
        ///
        /// このメソッドが返す[`SynthesisStream`]は最初に必ず、WAVデータの先頭部分を示す44バイトのデータを返す。このときエラーが返されることはない。[Rustの`waveadapter`クレート]や[Pythonの`wave`]のようなツールを利用するなどすれば情報を読み取ることができる。音声をリアルタイムに再生するだけなら多くの場合この44バイトのデータは不要。
        ///
        /// ２番目以降の要素からが`s16le`形式の音声波形。要素が要求されていない間は音声合成が行われない。そのため例えば再生バッファへの書き込みがスレッドを長時間ブロックする場合に、滞りなく音声合成し続けるためにFIFOキューなどを利用しなければならないことがある。このような対処を１行で行えるAPIを[#1467]で議論中。
        ///
        /// <div class="warning">
        ///   ストリーミング音声合成には他にもいくつか注意事項がある。ユーザーガイドの<a
        ///   href="https://github.com/VOICEVOX/voicevox_core/blob/main/docs/guide/user/usage.md#ストリーミング音声合成">ストリーミング音声合成</a>を参照。
        /// </div>
        ///
        /// # Errors
        ///
        /// - `audio_query`が[不正]な場合[`ErrorKind::InvalidQuery`]を表すエラーを返す。
        /// - `style_id`に対応する[`StyleType::StreamingTalk`]のスタイルが見つからなかった場合[`ErrorKind::StyleNotFound`]を表すエラーを返す。
        /// - 推論に失敗した、または推論結果が異常だった場合[`ErrorKind::RunModel`]を表すエラーを返す。
        ///
        /// # Examples
        ///
        /// ```
        /// # #[pollster::main]
        /// # async fn main() -> anyhow::Result<()> {
        /// # use voicevox_core::nonblocking::Synthesizer;
        /// #
        /// # let synth =
        /// #     &voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .await?;
        /// #
        /// use futures_util::{StreamExt as _, TryStreamExt as _};
        /// use voicevox_core::{AudioQuery, StyleId};
        ///
        /// # const STYLE_ID: StyleId = StyleId(302);
        /// # let query = &AudioQuery::from_accent_phrases(vec![]);
        /// #
        /// const _: StyleId = STYLE_ID;
        /// let _: &Synthesizer<_> = synth;
        /// let _: &AudioQuery = query;
        ///
        /// // ストリームの作成は一瞬。
        /// let mut stream = synth.streaming_synthesis(query, STYLE_ID).perform().await?;
        ///
        /// let _wav_header = &*stream
        ///     .next()
        ///     .await
        ///     .expect("`SynthesisStream` returns the pre-PCM part first")
        ///     .expect("getting the pre-PCM part is infallible");
        ///
        /// // 少しずつ音声合成。デフォルトでは28フレーム ≒ 0.3秒ずつ生成。
        /// while let Some(pcm) = stream.try_next().await? {
        ///     // …
        /// }
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// ```
        /// # #[pollster::main]
        /// # async fn main() -> anyhow::Result<()> {
        /// # use futures_util::TryStreamExt as _;
        /// # use voicevox_core::{AudioQuery, StyleId};
        /// #
        /// # let synth =
        /// #     &voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .await?;
        /// #
        /// # const STYLE_ID: StyleId = StyleId(302);
        /// # let query = &AudioQuery::from_accent_phrases(vec![]);
        /// #
        /// use voicevox_core::FRAME_RATE;
        ///
        /// let frame_length = query.frame_length().calculate().0;
        ///
        /// if frame_length < 2 {
        ///     unimplemented!();
        /// }
        ///
        /// let [_wav_header, segment1, segment2] = synth
        ///     .streaming_synthesis(query, STYLE_ID)
        ///     .segment_length((frame_length as f64 + 0.5) / FRAME_RATE / 2.) // ２分割
        ///     .perform()
        ///     .await?
        ///     .try_collect::<Vec<_>>()
        ///     .await?
        ///     .try_into()
        ///     .expect("the PCM must be divided into two parts");
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// ```should_panic
        /// # #[pollster::main]
        /// # async fn main() -> anyhow::Result<()> {
        /// # use voicevox_core::{AudioFeature, AudioQuery, FRAME_RATE, StyleId};
        /// #
        /// # let synth =
        /// #     &voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .await?;
        /// #
        /// # const STYLE_ID: StyleId = StyleId(302);
        /// # let query = &AudioQuery::from_accent_phrases(vec![]);
        /// #
        /// let _ = synth
        ///     .streaming_synthesis(query, STYLE_ID)
        ///     .segment_length(0.5 / FRAME_RATE) // 0.005333333333333333
        ///     .perform()
        ///     .await;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// ```
        /// # #[pollster::main]
        /// # async fn main() -> anyhow::Result<()> {
        /// # use futures_util::StreamExt as _;
        /// # use voicevox_core::{AudioQuery, FRAME_RATE, StyleId};
        /// #
        /// # let synth =
        /// #     &voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .await?;
        /// #
        /// # const STYLE_ID: StyleId = StyleId(302);
        /// # let query = &AudioQuery::from_accent_phrases(vec![]);
        /// #
        /// # let frame_length = query.frame_length().calculate().0;
        /// #
        /// # let mut stream = synth.streaming_synthesis(query, STYLE_ID).perform().await?;
        /// #
        /// # let _wav_header = &*stream
        /// #     .next()
        /// #     .await
        /// #     .expect("`SynthesisStream` returns the pre-PCM part first")
        /// #     .expect("getting the pre-PCM part is infallible");
        /// // WAVデータ先頭部分の中身を見る場合
        /// let wav_header = _wav_header;
        ///
        /// use std::{io::Cursor, mem};
        ///
        /// use waveadapter::WavParams;
        ///
        /// let WavParams { data_length, .. } =
        ///     waveadapter::header::read_wav_header(Cursor::new(wav_header))
        ///         .expect("the pre-PCM part has enough information for `waveadapter::WavParams`");
        ///
        /// if query.output_sampling_rate.get().get() == 24000 {
        ///     assert_eq!(
        ///         (frame_length
        ///             * (24000. / FRAME_RATE) as usize
        ///             * if query.output_stereo { 2 } else { 1 }
        ///             * mem::size_of::<i16>()) as u64,
        ///         data_length,
        ///     );
        /// }
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [Rustの`waveadapter`クレート]: https://docs.rs/crate/waveadapter
        /// [Pythonの`wave`]: https://docs.python.org/3/library/wave.html
        /// [#1467]: https://github.com/VOICEVOX/voicevox_core/issues/1467
        /// [不正]: AudioQuery::validate
        /// [`ErrorKind::InvalidQuery`]: crate::ErrorKind::InvalidQuery
        /// [`StyleType::StreamingTalk`]: crate::StyleType::StreamingTalk
        /// [`ErrorKind::StyleNotFound`]: crate::ErrorKind::StyleNotFound
        /// [`ErrorKind::RunModel`]: crate::ErrorKind::RunModel
        pub fn streaming_synthesis<'synthesizer, 'audio_query>(
            &'synthesizer self,
            audio_query: &'audio_query AudioQuery,
            style_id: StyleId,
        ) -> StreamingSynthesis<'synthesizer, 'audio_query> {
            StreamingSynthesis {
                synthesizer: self.0.without_text_analyzer(),
                audio_query,
                style_id,
                options: Default::default(),
            }
        }

        /// AquesTalk風記法からAccentPhrase (アクセント句)の配列を生成する。
        ///
        /// # Example
        ///
        /// ```
        /// # #[pollster::main]
        /// # async fn main() -> anyhow::Result<()> {
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .await?;
        /// #
        /// use voicevox_core::StyleId;
        ///
        /// let accent_phrases = synthesizer
        ///     .create_accent_phrases_from_kana("コンニチワ'", StyleId::new(302))
        ///     .await?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        pub async fn create_accent_phrases_from_kana(
            &self,
            kana: &str,
            style_id: StyleId,
        ) -> crate::Result<Vec<AccentPhrase>> {
            self.0.create_accent_phrases_from_kana(kana, style_id).await
        }

        /// AccentPhraseの配列の音高・音素長を、特定の声で生成しなおす。
        ///
        /// [`replace_phoneme_length`]と[`replace_mora_pitch`]が一体になったショートハンド。詳細は[音声の調整]の節。
        ///
        /// [`replace_phoneme_length`]: Self::replace_phoneme_length
        /// [`replace_mora_pitch`]: Self::replace_mora_pitch
        /// [音声の調整]: ../index.html#音声の調整
        pub async fn replace_mora_data(
            &self,
            accent_phrases: &[AccentPhrase],
            style_id: StyleId,
        ) -> crate::Result<Vec<AccentPhrase>> {
            self.0.replace_mora_data(accent_phrases, style_id).await
        }

        /// AccentPhraseの配列の音素長を、特定の声で生成しなおす。
        pub async fn replace_phoneme_length(
            &self,
            accent_phrases: &[AccentPhrase],
            style_id: StyleId,
        ) -> crate::Result<Vec<AccentPhrase>> {
            self.0
                .replace_phoneme_length(accent_phrases, style_id)
                .await
        }

        /// AccentPhraseの配列の音高を、特定の声で生成しなおす。
        pub async fn replace_mora_pitch(
            &self,
            accent_phrases: &[AccentPhrase],
            style_id: StyleId,
        ) -> crate::Result<Vec<AccentPhrase>> {
            self.0.replace_mora_pitch(accent_phrases, style_id).await
        }

        /// AquesTalk風記法から[AudioQuery]を生成する。
        ///
        /// # Example
        ///
        /// ```
        /// # #[pollster::main]
        /// # async fn main() -> anyhow::Result<()> {
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .await?;
        /// #
        /// use voicevox_core::StyleId;
        ///
        /// let audio_query = synthesizer
        ///     .create_audio_query_from_kana("コンニチワ'", StyleId::new(302))
        ///     .await?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [AudioQuery]: crate::AudioQuery
        pub async fn create_audio_query_from_kana(
            &self,
            kana: &str,
            style_id: StyleId,
        ) -> crate::Result<AudioQuery> {
            self.0.create_audio_query_from_kana(kana, style_id).await
        }

        /// AquesTalk風記法から音声合成を行う。
        ///
        /// # Caveats
        ///
        /// [`cancellable`]を有効化しない限り、非同期タスクとしてキャンセルしても終わるまで停止しない。
        ///
        /// [`cancellable`]: TtsFromKana::cancellable
        pub fn tts_from_kana<'a>(&'a self, kana: &'a str, style_id: StyleId) -> TtsFromKana<'a> {
            TtsFromKana {
                synthesizer: self.0.without_text_analyzer(),
                kana,
                style_id,
                options: Default::default(),
            }
        }

        /// [楽譜]から[歌唱音声合成用のクエリ]を作成する。
        ///
        /// 詳細はユーザーガイド[歌唱音声合成]を参照。
        ///
        /// # Example
        ///
        /// ```
        /// # #[pollster::main]
        /// # async fn main() -> anyhow::Result<()> {
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .await?;
        /// #
        /// use voicevox_core::{Score, StyleId};
        ///
        /// const SINGING_TEACHER: StyleId = StyleId(6000);
        ///
        /// let score = &serde_json::from_str::<Score>(
        ///     r#"
        /// {
        ///   "notes": [
        ///     { "key": null, "frame_length": 15, "lyric": "" },
        ///     { "key": 60, "frame_length": 45, "lyric": "ド" },
        ///     { "key": 62, "frame_length": 45, "lyric": "レ" },
        ///     { "key": 64, "frame_length": 45, "lyric": "ミ" },
        ///     { "key": null, "frame_length": 15, "lyric": "" }
        ///   ]
        /// }
        ///     "#,
        /// )
        /// .unwrap();
        ///
        /// let frame_audio_query = &synthesizer
        ///     .create_sing_frame_audio_query(score, SINGING_TEACHER)
        ///     .await?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [楽譜]: Score
        /// [歌唱音声合成用のクエリ]: FrameAudioQuery
        /// [歌唱音声合成]: https://github.com/VOICEVOX/voicevox_core/blob/main/docs/guide/user/song.md
        pub async fn create_sing_frame_audio_query(
            &self,
            score: &Score,
            style_id: StyleId,
        ) -> crate::Result<FrameAudioQuery> {
            self.0.create_sing_frame_audio_query(score, style_id).await
        }

        // TODO: docs/guide/user/song-process.mdを作り、そこにリンクする。
        // https://github.com/VOICEVOX/voicevox_core/issues/1249#issuecomment-3691580447
        /// [楽譜]と[歌唱音声合成用のクエリ]から、フレームごとの基本周波数を生成する。
        ///
        /// 詳細はユーザーガイド[歌唱音声合成]を参照。
        ///
        /// # Example
        ///
        /// ```
        /// # #[pollster::main]
        /// # async fn main() -> anyhow::Result<()> {
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .await?;
        /// #
        /// use voicevox_core::{Note, StyleId};
        ///
        /// const SINGING_TEACHER: StyleId = StyleId(6000);
        ///
        /// # let mut score = serde_json::from_str::<voicevox_core::Score>(
        /// #     r#"
        /// # {
        /// #   "notes": [
        /// #     { "key": null, "frame_length": 15, "lyric": "" },
        /// #     { "key": 60, "frame_length": 45, "lyric": "ド" },
        /// #     { "key": 62, "frame_length": 45, "lyric": "レ" },
        /// #     { "key": 64, "frame_length": 45, "lyric": "ミ" },
        /// #     { "key": null, "frame_length": 15, "lyric": "" }
        /// #   ]
        /// # }
        /// #     "#,
        /// # )
        /// # .unwrap();
        /// #
        /// let mut frame_audio_query = synthesizer
        ///     .create_sing_frame_audio_query(&score, SINGING_TEACHER)
        ///     .await?;
        ///
        /// // `Note.key`や`FramePhoneme.frame_length`を変更
        /// for Note { key, .. } in &mut score.notes {
        ///     if let Some(key) = key {
        ///         *key = key.saturating_add(1);
        ///     }
        /// }
        ///
        /// let new_f0 = synthesizer
        ///     .create_sing_frame_f0(&score, &frame_audio_query, SINGING_TEACHER)
        ///     .await?;
        /// frame_audio_query.f0 = new_f0;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [楽譜]: Score
        /// [歌唱音声合成用のクエリ]: FrameAudioQuery
        /// [歌唱音声合成]: https://github.com/VOICEVOX/voicevox_core/blob/main/docs/guide/user/song.md
        pub async fn create_sing_frame_f0(
            &self,
            score: &Score,
            frame_audio_query: &FrameAudioQuery,
            style_id: StyleId,
        ) -> crate::Result<Vec<PositiveFinite<f32>>> {
            self.0
                .create_sing_frame_f0(score, frame_audio_query, style_id)
                .await
        }

        // TODO: docs/guide/user/song-process.mdを作り、そこにリンクする。
        // https://github.com/VOICEVOX/voicevox_core/issues/1249#issuecomment-3691580447
        /// [楽譜]と[歌唱音声合成用のクエリ]から、フレームごとの音量を生成する。
        ///
        /// 詳細はユーザーガイド[歌唱音声合成]を参照。
        ///
        /// # Example
        ///
        /// ```
        /// # #[pollster::main]
        /// # async fn main() -> anyhow::Result<()> {
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .await?;
        /// #
        /// use voicevox_core::{Note, StyleId};
        ///
        /// const SINGING_TEACHER: StyleId = StyleId(6000);
        ///
        /// # let mut score = serde_json::from_str::<voicevox_core::Score>(
        /// #     r#"
        /// # {
        /// #   "notes": [
        /// #     { "key": null, "frame_length": 15, "lyric": "" },
        /// #     { "key": 60, "frame_length": 45, "lyric": "ド" },
        /// #     { "key": 62, "frame_length": 45, "lyric": "レ" },
        /// #     { "key": 64, "frame_length": 45, "lyric": "ミ" },
        /// #     { "key": null, "frame_length": 15, "lyric": "" }
        /// #   ]
        /// # }
        /// #     "#,
        /// # )
        /// # .unwrap();
        /// #
        /// let mut frame_audio_query = synthesizer
        ///     .create_sing_frame_audio_query(&score, SINGING_TEACHER)
        ///     .await?;
        ///
        /// // `Note.key`や`FramePhoneme.frame_length`を変更
        /// for Note { key, .. } in &mut score.notes {
        ///     if let Some(key) = key {
        ///         *key = key.saturating_add(1);
        ///     }
        /// }
        ///
        /// let new_f0 = synthesizer
        ///     .create_sing_frame_f0(&score, &frame_audio_query, SINGING_TEACHER)
        ///     .await?;
        /// frame_audio_query.f0 = new_f0;
        ///
        /// let new_volume = synthesizer
        ///     .create_sing_frame_volume(&score, &frame_audio_query, SINGING_TEACHER)
        ///     .await?;
        /// frame_audio_query.volume = new_volume;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [楽譜]: Score
        /// [歌唱音声合成用のクエリ]: FrameAudioQuery
        /// [歌唱音声合成]: https://github.com/VOICEVOX/voicevox_core/blob/main/docs/guide/user/song.md
        pub async fn create_sing_frame_volume(
            &self,
            score: &Score,
            frame_audio_query: &FrameAudioQuery,
            style_id: StyleId,
        ) -> crate::Result<Vec<NonNaNFinite<f32>>> {
            self.0
                .create_sing_frame_volume(score, frame_audio_query, style_id)
                .await
        }

        /// 歌唱音声合成を行う。
        ///
        /// 詳細はユーザーガイド[歌唱音声合成]を参照。
        ///
        /// # Caveats
        ///
        /// [`cancellable`]を有効化しない限り、非同期タスクとしてキャンセルしても終わるまで停止しない。
        ///
        /// # Example
        ///
        /// ```
        /// # #[pollster::main]
        /// # async fn main() -> anyhow::Result<()> {
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .await?;
        /// #
        /// use voicevox_core::StyleId;
        ///
        /// # const SINGING_TEACHER: StyleId = StyleId(6000);
        /// const SINGER: StyleId = StyleId(3000);
        ///
        /// # let score = &serde_json::from_str::<voicevox_core::Score>(
        /// #     r#"
        /// # {
        /// #   "notes": [
        /// #     { "key": null, "frame_length": 15, "lyric": "" },
        /// #     { "key": 60, "frame_length": 45, "lyric": "ド" },
        /// #     { "key": 62, "frame_length": 45, "lyric": "レ" },
        /// #     { "key": 64, "frame_length": 45, "lyric": "ミ" },
        /// #     { "key": null, "frame_length": 15, "lyric": "" }
        /// #   ]
        /// # }
        /// #     "#,
        /// # )
        /// # .unwrap();
        /// #
        /// # let frame_audio_query = &synthesizer
        /// #     .create_sing_frame_audio_query(score, SINGING_TEACHER)
        /// #     .await?;
        /// #
        /// let wav = synthesizer
        ///     .frame_synthesis(&frame_audio_query, SINGER)
        ///     .perform()
        ///     .await?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [`cancellable`]: FrameSynthesis::cancellable
        /// [歌唱音声合成]: https://github.com/VOICEVOX/voicevox_core/blob/main/docs/guide/user/song.md
        pub fn frame_synthesis<'a>(
            &'a self,
            frame_audio_query: &'a FrameAudioQuery,
            style_id: StyleId,
        ) -> FrameSynthesis<'a> {
            FrameSynthesis {
                synthesizer: self.0.without_text_analyzer(),
                frame_audio_query,
                style_id,
                options: Default::default(),
            }
        }
    }

    assert_send_sync!(for<T: ..> self::Synthesizer<T>);

    /// 音声合成を都度行うことで、WAVデータを分割で返す[`Stream`]。
    ///
    /// [`Synthesizer::streaming_synthesis`]により作られる。
    ///
    /// ライフタイムパラメータはダミーであり、次の破壊的変更リリースで消される予定。現時点でも[`into_static`メソッド]で`'static`にできる。
    ///
    /// # Errors
    ///
    /// 推論に失敗した、または推論結果が異常だった場合[`ErrorKind::RunModel`]を表すエラーを返す。
    ///
    /// [`into_static`メソッド]: Self::into_static
    /// [`ErrorKind::RunModel`]: crate::ErrorKind::RunModel
    #[derive(Debug)]
    pub struct SynthesisStream<'a>(SynthesisStreamInner<'a, BlockingThreadPool>);

    impl SynthesisStream<'_> {
        /// ライフタイムパラメータを`'static`に変換する。
        ///
        /// 次の破壊的変更リリースではライフタイムパラメータ自体が消えるため、このメソッドは[`std::convert::identity`]と同等になり`#[deprecated]`になる予定。
        pub fn into_static(self) -> SynthesisStream<'static> {
            SynthesisStream(self.0.into_static())
        }
    }

    impl Stream for SynthesisStream<'_> {
        type Item = crate::Result<Vec<u8>>;

        fn size_hint(&self) -> (usize, Option<usize>) {
            self.0.size_hint()
        }

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Pin::new(&mut self.0).poll_next(cx)
        }
    }

    impl FusedStream for SynthesisStream<'_> {
        fn is_terminated(&self) -> bool {
            self.0.is_terminated()
        }
    }

    impl PeekIfEmpty for SynthesisStream<'_> {
        fn is_empty(&self) -> bool {
            self.0.is_empty()
        }
    }

    assert_send_sync!(SynthesisStream<'_>);

    impl<T: crate::nonblocking::TextAnalyzer> self::Synthesizer<T> {
        /// 日本語のテキストからAccentPhrase (アクセント句)の配列を生成する。
        ///
        /// [`TextAnalyzer::analyze`]と[`replace_mora_data`]が一体になったショートハンド。詳細は[音声の調整]の節。
        ///
        /// # Example
        ///
        /// ```
        /// # #[pollster::main]
        /// # async fn main() -> anyhow::Result<()> {
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .await?;
        /// #
        /// use voicevox_core::StyleId;
        ///
        /// let accent_phrases = synthesizer
        ///     .create_accent_phrases("こんにちは", StyleId::new(302))
        ///     .await?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [`TextAnalyzer::analyze`]: crate::nonblocking::TextAnalyzer::analyze
        /// [`replace_mora_data`]: Self::replace_mora_data
        /// [音声の調整]: ../index.html#音声の調整
        pub async fn create_accent_phrases(
            &self,
            text: &str,
            style_id: StyleId,
        ) -> crate::Result<Vec<AccentPhrase>> {
            self.0.create_accent_phrases(text, style_id).await
        }

        /// 日本語のテキストから[AudioQuery]を生成する。
        ///
        /// [`create_accent_phrases`]と[`AudioQuery::from_accent_phrases`]が一体になったショートハンド。詳細は[音声の調整]の節。
        ///
        /// # Examples
        ///
        /// ```
        /// # #[pollster::main]
        /// # async fn main() -> anyhow::Result<()> {
        /// # let synthesizer =
        /// #     voicevox_core::__internal::doctest_fixtures::synthesizer_with_sample_voice_model(
        /// #         test_util::SAMPLE_VOICE_MODEL_FILE_PATH,
        /// #         test_util::ONNXRUNTIME_DYLIB_PATH,
        /// #         test_util::OPEN_JTALK_DIC_DIR,
        /// #     )
        /// #     .await?;
        /// #
        /// use voicevox_core::StyleId;
        ///
        /// let audio_query = synthesizer
        ///     .create_audio_query("こんにちは", StyleId::new(302))
        ///     .await?;
        /// #
        /// # Ok(())
        /// # }
        /// ```
        ///
        /// [AudioQuery]: crate::AudioQuery
        /// [`create_accent_phrases`]: Self::create_accent_phrases
        /// [音声の調整]: ../index.html#音声の調整
        pub async fn create_audio_query(
            &self,
            text: &str,
            style_id: StyleId,
        ) -> crate::Result<AudioQuery> {
            self.0.create_audio_query(text, style_id).await
        }

        /// 日本語のテキストから音声合成を行う。
        ///
        /// [`create_audio_query`]と[`synthesis`]が一体になったショートハンド。詳細は[音声の調整]の節。
        ///
        /// # Caveats
        ///
        /// [`cancellable`]を有効化しない限り、非同期タスクとしてキャンセルしても終わるまで停止しない。
        ///
        /// [`create_audio_query`]: Self::create_audio_query
        /// [`synthesis`]: Self::synthesis
        /// [音声の調整]: ../index.html#音声の調整
        /// [`cancellable`]: Tts::cancellable
        pub fn tts<'a>(&'a self, text: &'a str, style_id: StyleId) -> Tts<'a, T> {
            Tts {
                synthesizer: &self.0,
                text,
                style_id,
                options: Default::default(),
            }
        }
    }

    impl<T: Debug> Debug for self::Synthesizer<T> {
        fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
            let fmt = fmt.debug_struct("Synthesizer");
            self.0.fill_debug_struct_body(fmt)
        }
    }

    #[ext(IntoBlocking)]
    impl<T> self::Synthesizer<T> {
        pub fn into_blocking(self) -> super::blocking::Synthesizer<AssumeBlockable<T>> {
            let x = self.0;
            super::blocking::Synthesizer(x.into())
        }
    }

    #[must_use]
    #[derive(Debug)]
    pub struct Builder<T> {
        onnxruntime: &'static crate::nonblocking::Onnxruntime,
        text_analyzer: T,
        options: InitializeOptions,
    }

    impl<T> Builder<T> {
        /// テキスト解析器。
        pub fn text_analyzer<T2>(self, text_analyzer: T2) -> Builder<T2> {
            Builder {
                text_analyzer,
                onnxruntime: self.onnxruntime,
                options: self.options,
            }
        }

        pub fn acceleration_mode(mut self, acceleration_mode: AccelerationMode) -> Self {
            self.options.acceleration_mode = acceleration_mode;
            self
        }

        /// CPU利用数を指定。0を指定すると環境に合わせたCPUが利用される。
        ///
        /// # Performance
        ///
        /// 未調査ではあるが、物理コアの数+1とするのが適切な可能性がある
        /// ([VOICEVOX/voicevox_core#902])。
        ///
        /// [VOICEVOX/voicevox_core#902]: https://github.com/VOICEVOX/voicevox_core/issues/902
        pub fn cpu_num_threads(mut self, cpu_num_threads: u16) -> Self {
            self.options.cpu_num_threads = cpu_num_threads;
            self
        }

        /// [`Synthesizer`]をコンストラクトする。
        pub fn build(self) -> crate::Result<Synthesizer<T>> {
            Inner::new(&self.onnxruntime.0, self.text_analyzer, &self.options).map(Synthesizer)
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct LoadVoiceModel<'a> {
        synthesizer: InnerRefWithoutTextAnalyzer<'a, BlockingThreadPool>,
        model: &'a crate::nonblocking::VoiceModelFile,
        options: LoadVoiceModelOptions,
    }

    impl LoadVoiceModel<'_> {
        /// 同じ`id`の[`VoiceModelFile`]が既に読み込まれていたときのふるまい。
        ///
        /// [`VoiceModelFile`]: crate::nonblocking::VoiceModelFile
        pub fn on_existing(mut self, on_existing: OnExistingVoiceModelId) -> Self {
            self.options.on_existing = on_existing;
            self
        }

        /// 実行する。
        pub async fn perform(self) -> crate::Result<()> {
            self.synthesizer
                .load_voice_model(self.model.inner(), self.options)
                .await
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct CreateAudioFeature<'a> {
        synthesizer: InnerRefWithoutTextAnalyzer<'a, BlockingThreadPool>,
        audio_query: &'a AudioQuery,
        style_id: StyleId,
        options: SynthesisOptions<BlockingThreadPool>,
    }

    impl CreateAudioFeature<'_> {
        pub fn enable_interrogative_upspeak(mut self, enable_interrogative_upspeak: bool) -> Self {
            self.options.enable_interrogative_upspeak = enable_interrogative_upspeak;
            self
        }

        /// 実行する。
        pub async fn perform(self) -> crate::Result<AudioFeature> {
            self.synthesizer
                .create_audio_feature(self.audio_query, self.style_id, &self.options)
                .await
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct Synthesis<'a> {
        synthesizer: InnerRefWithoutTextAnalyzer<'a, BlockingThreadPool>,
        audio_query: &'a AudioQuery,
        style_id: StyleId,
        options: SynthesisOptions<BlockingThreadPool>,
    }

    impl Synthesis<'_> {
        pub fn enable_interrogative_upspeak(mut self, enable_interrogative_upspeak: bool) -> Self {
            self.options.enable_interrogative_upspeak = enable_interrogative_upspeak;
            self
        }

        /// 音声モデルの実行をキャンセル可能にするかどうか。
        ///
        /// このオプションを有効にすると、負荷がかかっている状況下でハングする可能性がある。そのためデフォルトでは無効化されている。[VOICEVOX/voicevox_core#968]を参照。
        ///
        /// [VOICEVOX/voicevox_core#968]: https://github.com/VOICEVOX/voicevox_core/issues/968
        pub fn cancellable(mut self, cancellable: bool) -> Self {
            self.options.cancellable = cancellable;
            self
        }

        /// 実行する。
        pub async fn perform(self) -> crate::Result<Vec<u8>> {
            self.synthesizer
                .synthesis(self.audio_query, self.style_id, &self.options)
                .await
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct StreamingSynthesis<'synthesizer, 'audio_query> {
        synthesizer: InnerRefWithoutTextAnalyzer<'synthesizer, BlockingThreadPool>,
        audio_query: &'audio_query AudioQuery,
        style_id: StyleId,
        options: StreamingSynthesisOptions<BlockingThreadPool>,
    }

    impl<'synthesizer> StreamingSynthesis<'synthesizer, '_> {
        /// 疑問文の調整を有効にするかどうか。
        ///
        /// 具体的には、[`AccentPhrase::is_interrogative`]を考慮するかどうか。
        ///
        /// この値を`false`にすることにより[総フレーム数]が<code>[start_offset] * [FRAME_RATE]</code>を下回る場合、[実行]時にパニックする。
        ///
        /// [総フレーム数]: AudioQuery::frame_length
        /// [start_offset]: Self::start_offset
        /// [FRAME_RATE]: crate::FRAME_RATE
        /// [実行]: Self::perform
        pub fn enable_interrogative_upspeak(mut self, enable_interrogative_upspeak: bool) -> Self {
            self.options.synthesis.enable_interrogative_upspeak = enable_interrogative_upspeak;
            self
        }

        /// 音声の開始位置。単位は秒。
        ///
        /// <code>[start_offset] * [FRAME_RATE]</code>が`0.0`以上[総フレーム数]以下でなければ[実行]時にパニックする。総フレーム数は[`enable_interrogative_upspeak`]により変わることに注意。
        ///
        /// [start_offset]: Self::start_offset
        /// [FRAME_RATE]: crate::FRAME_RATE
        /// [総フレーム数]: AudioQuery::frame_length
        /// [実行]: Self::perform
        /// [`enable_interrogative_upspeak`]: Self::enable_interrogative_upspeak
        pub fn start_offset(mut self, start_offset: f64) -> Self {
            self.options.segmentation.start_offset_in_secs = start_offset;
            self
        }

        /// 一度に合成する音声の長さ。単位は秒。
        ///
        /// <code>[segment_length] * [FRAME_RATE]</code>が`0.5`を超えていなければ[実行]時にパニックする。
        ///
        /// [FRAME_RATE]: crate::FRAME_RATE
        /// [segment_length]: Self::segment_length
        /// [実行]: Self::perform
        pub fn segment_length(mut self, segment_length: f64) -> Self {
            self.options.segmentation.segment_length_in_secs = segment_length;
            self
        }

        /// 実行する。
        ///
        /// 詳細は[`Synthesizer::streaming_synthesis`]を参照。
        ///
        /// # Panics
        ///
        /// - <code>[start_offset] * [FRAME_RATE]</code>が`0.0`以上[総フレーム数]以下でなければパニックする。
        /// - <code>[segment_length] * [FRAME_RATE]</code>が`0.5`を超えていなければパニックする。
        ///
        /// 総フレーム数は[`enable_interrogative_upspeak`]により変わることに注意。
        ///
        /// [start_offset]: Self::start_offset
        /// [FRAME_RATE]: crate::FRAME_RATE
        /// [総フレーム数]: AudioQuery::frame_length
        /// [segment_length]: Self::segment_length
        /// [`enable_interrogative_upspeak`]: Self::enable_interrogative_upspeak
        pub async fn perform(self) -> crate::Result<SynthesisStream<'synthesizer>> {
            SynthesisStreamInner::new(
                self.synthesizer,
                self.audio_query,
                self.style_id,
                self.options,
            )
            .await
            .map(SynthesisStream)
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct TtsFromKana<'a> {
        synthesizer: InnerRefWithoutTextAnalyzer<'a, BlockingThreadPool>,
        kana: &'a str,
        style_id: StyleId,
        options: TtsOptions<BlockingThreadPool>,
    }

    impl TtsFromKana<'_> {
        pub fn enable_interrogative_upspeak(mut self, enable_interrogative_upspeak: bool) -> Self {
            self.options.synthesis.enable_interrogative_upspeak = enable_interrogative_upspeak;
            self
        }

        /// 音声モデルの実行をキャンセル可能にするかどうか。
        ///
        /// このオプションを有効にすると、負荷がかかっている状況下でハングする可能性がある。そのためデフォルトでは無効化されている。[VOICEVOX/voicevox_core#968]を参照。
        ///
        /// [VOICEVOX/voicevox_core#968]: https://github.com/VOICEVOX/voicevox_core/issues/968
        pub fn cancellable(mut self, cancellable: bool) -> Self {
            self.options.synthesis.cancellable = cancellable;
            self
        }

        /// 実行する。
        pub async fn perform(self) -> crate::Result<Vec<u8>> {
            self.synthesizer
                .tts_from_kana(self.kana, self.style_id, &self.options)
                .await
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct FrameSynthesis<'a> {
        synthesizer: InnerRefWithoutTextAnalyzer<'a, BlockingThreadPool>,
        frame_audio_query: &'a FrameAudioQuery,
        style_id: StyleId,
        options: FrameSynthesisOptions<BlockingThreadPool>,
    }

    impl FrameSynthesis<'_> {
        /// 音声モデルの実行をキャンセル可能にするかどうか。
        ///
        /// このオプションを有効にすると、負荷がかかっている状況下でハングする可能性がある。そのためデフォルトでは無効化されている。[VOICEVOX/voicevox_core#968]を参照。
        ///
        /// [VOICEVOX/voicevox_core#968]: https://github.com/VOICEVOX/voicevox_core/issues/968
        pub fn cancellable(mut self, cancellable: bool) -> Self {
            self.options.cancellable = cancellable;
            self
        }

        /// 実行する。
        pub async fn perform(self) -> crate::Result<Vec<u8>> {
            self.synthesizer
                .frame_synthesis(self.frame_audio_query, self.style_id, &Default::default())
                .await
        }
    }

    #[must_use = "this is a builder. it does nothing until `perform`ed"]
    #[derive(Debug)]
    pub struct Tts<'a, T> {
        synthesizer: &'a Inner<T, BlockingThreadPool>,
        text: &'a str,
        style_id: StyleId,
        options: TtsOptions<BlockingThreadPool>,
    }

    impl<T: crate::nonblocking::TextAnalyzer> Tts<'_, T> {
        pub fn enable_interrogative_upspeak(mut self, enable_interrogative_upspeak: bool) -> Self {
            self.options.synthesis.enable_interrogative_upspeak = enable_interrogative_upspeak;
            self
        }

        /// 音声モデルの実行をキャンセル可能にするかどうか。
        ///
        /// このオプションを有効にすると、負荷がかかっている状況下でハングする可能性がある。そのためデフォルトでは無効化されている。[VOICEVOX/voicevox_core#968]を参照。
        ///
        /// [VOICEVOX/voicevox_core#968]: https://github.com/VOICEVOX/voicevox_core/issues/968
        pub fn cancellable(mut self, cancellable: bool) -> Self {
            self.options.synthesis.cancellable = cancellable;
            self
        }

        /// 実行する。
        pub async fn perform(self) -> crate::Result<Vec<u8>> {
            self.synthesizer
                .tts(self.text, self.style_id, &self.options)
                .await
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Cursor, mem, num::NonZero, sync::Arc};

    use super::{AccelerationMode, AsInner as _, DEFAULT_HEAVY_INFERENCE_CANCELLABLE};
    use crate::{
        AccentPhrase, FramePhoneme, Note, NoteId, Score, StyleId,
        core::{
            infer::domains::{
                FrameDecodeV1Domain, SingingTeacherV1Domain, StreamingTalkDomain, TalkDomain,
            },
            status::{Inferer, MaybeLegacyInferer},
        },
        engine::{WAV_PREFIX_LEN, talk::Mora},
        frame::TALK_WAVE_SAMPLES_PER_FRAME,
        macros::tests::assert_debug_fmt_eq,
        numerics::non_zero,
        test_util::EXPECTED_SONG_WAVE_SAMPLES_PER_FRAME,
        wav_from_s16le,
    };
    use ::test_util::OPEN_JTALK_DIC_DIR;
    use futures_core::Stream;
    use futures_lite::StreamExt;
    use itertools::Itertools as _;
    use rstest::rstest;
    use typed_floats::tf32;
    use waveadapter::header::{FmtChunk, WavParams};

    #[rstest]
    #[case(Ok(()))]
    #[tokio::test]
    async fn load_model_works(#[case] expected_result_at_initialized: crate::Result<()>) {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();

        let result = syntesizer
            .load_voice_model(&crate::nonblocking::VoiceModelFile::sample().await.unwrap())
            .perform()
            .await;

        assert_debug_fmt_eq!(
            expected_result_at_initialized,
            result,
            "got load_model result",
        );
    }

    #[rstest]
    #[tokio::test]
    async fn is_use_gpu_works() {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();
        assert!(!syntesizer.is_gpu_mode());
    }

    #[rstest]
    #[case(1, true)]
    #[tokio::test]
    async fn is_loaded_model_by_style_id_works(#[case] style_id: u32, #[case] expected: bool) {
        let style_id = StyleId::new(style_id);
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();
        assert!(
            !syntesizer.is_loaded_model_by_style_id(style_id),
            "expected is_model_loaded to return false, but got true",
        );
        syntesizer
            .load_voice_model(&crate::nonblocking::VoiceModelFile::sample().await.unwrap())
            .perform()
            .await
            .unwrap();

        assert_eq!(
            syntesizer.is_loaded_model_by_style_id(style_id),
            expected,
            "expected is_model_loaded return value against style_id `{style_id}` is `{expected}`, but got `{}`",
            !expected
        );
    }

    #[rstest]
    #[tokio::test]
    async fn predict_duration_works() {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();

        syntesizer
            .load_voice_model(&crate::nonblocking::VoiceModelFile::sample().await.unwrap())
            .perform()
            .await
            .unwrap();

        // 「こんにちは、音声合成の世界へようこそ」という文章を変換して得た phoneme_vector
        let phoneme_vector = [
            0, 23, 30, 4, 28, 21, 10, 21, 42, 7, 0, 30, 4, 35, 14, 14, 16, 30, 30, 35, 14, 14, 28,
            30, 35, 14, 23, 7, 21, 14, 43, 30, 30, 23, 30, 35, 30, 0,
        ];

        let output = syntesizer
            .0
            .inferer::<(TalkDomain, StreamingTalkDomain)>(StyleId(1))
            .unwrap()
            .predict_duration(phoneme_vector.to_vec().into())
            .await
            .unwrap();

        assert_eq!(output.len(), phoneme_vector.len());
    }

    #[rstest]
    #[tokio::test]
    async fn predict_intonation_works() {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();
        syntesizer
            .load_voice_model(&crate::nonblocking::VoiceModelFile::sample().await.unwrap())
            .perform()
            .await
            .unwrap();

        // 「テスト」という文章に対応する入力
        let vowel_phoneme_vector = [0, 14, 6, 30, 0];
        let consonant_phoneme_vector = [-1, 37, 35, 37, -1];
        let start_accent_vector = [0, 1, 0, 0, 0];
        let end_accent_vector = [0, 1, 0, 0, 0];
        let start_accent_phrase_vector = [0, 1, 0, 0, 0];
        let end_accent_phrase_vector = [0, 0, 0, 1, 0];

        let output = syntesizer
            .0
            .inferer::<(TalkDomain, StreamingTalkDomain)>(StyleId(1))
            .unwrap()
            .predict_intonation(
                vowel_phoneme_vector.len(),
                vowel_phoneme_vector.to_vec().into(),
                consonant_phoneme_vector.to_vec().into(),
                start_accent_vector.to_vec().into(),
                end_accent_vector.to_vec().into(),
                start_accent_phrase_vector.to_vec().into(),
                end_accent_phrase_vector.to_vec().into(),
            )
            .await
            .unwrap();

        assert_eq!(output.len(), vowel_phoneme_vector.len());
    }

    #[rstest]
    #[case::talk(StyleId(1), None)]
    #[case::streaming_talk(StyleId(302), None)]
    #[should_panic(expected = "must be 24000 Hz for now")]
    #[case::talk_48khz(StyleId(1), Some(non_zero!(48000u32)))]
    #[should_panic(expected = "must be 24000 Hz for now")]
    #[case::streaming_talk_48khz(StyleId(302), Some(non_zero!(48000u32)))]
    #[tokio::test]
    async fn decode_works(
        #[case] style_id: StyleId,
        #[case] sampling_rate_override: Option<NonZero<u32>>,
    ) {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();
        syntesizer
            .load_voice_model(&crate::nonblocking::VoiceModelFile::sample().await.unwrap())
            .perform()
            .await
            .unwrap();

        // 「テスト」という文章に対応する入力
        const F0_LENGTH: usize = 69;
        let mut f0 = [0.; F0_LENGTH];
        f0[9..24].fill(5.905218);
        f0[37..60].fill(5.565851);

        const PHONEME_SIZE: usize = 45;
        let mut phoneme = [0.; PHONEME_SIZE * F0_LENGTH];
        let mut set_one = |index, range| {
            for i in range {
                phoneme[i * PHONEME_SIZE + index] = 1.;
            }
        };
        set_one(0, 0..9);
        set_one(37, 9..13);
        set_one(14, 13..24);
        set_one(35, 24..30);
        set_one(6, 30..37);
        set_one(37, 37..45);
        set_one(30, 45..60);
        set_one(0, 60..69);

        let mut inferer = syntesizer
            .0
            .inferer::<(TalkDomain, StreamingTalkDomain)>(style_id)
            .unwrap();
        // 現行のVVMではトークのモデルは必ず24 kHzなので、他のレートはここで設定する。
        if let Some(rate) = sampling_rate_override {
            match &mut inferer {
                MaybeLegacyInferer::Legacy(Inferer { sampling_rate, .. })
                | MaybeLegacyInferer::Modern(Inferer { sampling_rate, .. }) => {
                    *sampling_rate = rate
                }
            }
            assert_eq!(inferer.sampling_rate(), rate);
        }
        let output = inferer
            .decode(
                F0_LENGTH,
                PHONEME_SIZE,
                f0.to_vec().into(),
                phoneme.to_vec().into(),
                DEFAULT_HEAVY_INFERENCE_CANCELLABLE,
            )
            .await
            .unwrap();

        assert_eq!(output.len(), F0_LENGTH * TALK_WAVE_SAMPLES_PER_FRAME);
    }

    #[rstest]
    #[tokio::test]
    async fn predict_sing_f0_works() {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();
        syntesizer
            .load_voice_model(&crate::nonblocking::VoiceModelFile::sample().await.unwrap())
            .perform()
            .await
            .unwrap();

        // 「テスト」という文章に対応する入力
        let phoneme_vector = ndarray::array![0, 37, 14, 35, 6, 37, 30, 0];
        let note_vector = ndarray::array![0, 30, 30, 40, 40, 50, 50, 0];

        let sing_teacher_style_id = StyleId::new(6000);
        let output = syntesizer
            .0
            .inferer::<SingingTeacherV1Domain>(sing_teacher_style_id)
            .unwrap()
            .predict_sing_f0_v1(phoneme_vector.clone(), note_vector)
            .await
            .unwrap();

        assert_eq!(output.len(), phoneme_vector.len());
    }

    #[rstest]
    #[tokio::test]
    async fn predict_sing_volume_works() {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();
        syntesizer
            .load_voice_model(&crate::nonblocking::VoiceModelFile::sample().await.unwrap())
            .perform()
            .await
            .unwrap();

        // 「テスト」という文章に対応する入力
        let phoneme_vector = ndarray::array![0, 37, 14, 35, 6, 37, 30, 0];
        let note_vector = ndarray::array![0, 30, 30, 40, 40, 50, 50, 0];
        let f0_vector = ndarray::array![0., 5.905218, 5.905218, 0., 0., 5.565851, 5.565851, 0.];

        let sing_teacher_style_id = StyleId::new(6000);
        let output = syntesizer
            .0
            .inferer::<SingingTeacherV1Domain>(sing_teacher_style_id)
            .unwrap()
            .predict_sing_volume_v1(phoneme_vector.clone(), note_vector, f0_vector)
            .await
            .unwrap();

        assert_eq!(output.len(), phoneme_vector.len());
    }

    #[rstest]
    #[tokio::test]
    async fn sf_decode_works() {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();
        syntesizer
            .load_voice_model(&crate::nonblocking::VoiceModelFile::sample().await.unwrap())
            .perform()
            .await
            .unwrap();

        // 「テスト」という文章に対応する入力
        const F0_LENGTH: usize = 69;
        let mut f0 = [0.; F0_LENGTH];
        f0[9..24].fill(5.905218);
        f0[37..60].fill(5.565851);

        let mut volume = [0.; F0_LENGTH];
        volume[9..24].fill(0.5);
        volume[24..37].fill(0.2);
        volume[37..60].fill(1.0);

        let mut phoneme = [0; F0_LENGTH];
        let mut set_one = |index, range| {
            for i in range {
                phoneme[i] = index;
            }
        };
        set_one(0, 0..9);
        set_one(37, 9..13);
        set_one(14, 13..24);
        set_one(35, 24..30);
        set_one(6, 30..37);
        set_one(37, 37..45);
        set_one(30, 45..60);
        set_one(0, 60..69);

        let sf_decode_style_id = StyleId::new(3000);
        let output = syntesizer
            .0
            .inferer::<FrameDecodeV1Domain>(sf_decode_style_id)
            .unwrap()
            .sf_decode_v1(
                ndarray::arr1(&phoneme),
                ndarray::arr1(&f0),
                ndarray::arr1(&volume),
                DEFAULT_HEAVY_INFERENCE_CANCELLABLE,
            )
            .await
            .unwrap();

        assert_eq!(
            output.len(),
            F0_LENGTH * EXPECTED_SONG_WAVE_SAMPLES_PER_FRAME
        );
    }

    type TextConsonantVowelData = [(
        &'static [(&'static str, &'static str, &'static str)],
        NonZero<usize>,
    )];

    // [([(テキスト, 母音, 子音), ...], アクセントの位置), ...] の形式
    const TEXT_CONSONANT_VOWEL_DATA1: &TextConsonantVowelData = &[
        (
            &[("コ", "k", "o"), ("レ", "r", "e"), ("ワ", "w", "a")],
            non_zero!(3usize),
        ),
        (
            &[
                ("テ", "t", "e"),
                ("ス", "s", "U"),
                ("ト", "t", "o"),
                ("デ", "d", "e"),
                ("ス", "s", "U"),
            ],
            non_zero!(1usize),
        ),
    ];

    const TEXT_CONSONANT_VOWEL_DATA2: &TextConsonantVowelData = &[
        (
            &[("コ", "k", "o"), ("レ", "r", "e"), ("ワ", "w", "a")],
            non_zero!(1usize),
        ),
        (
            &[
                ("テ", "t", "e"),
                ("ス", "s", "U"),
                ("ト", "t", "o"),
                ("デ", "d", "e"),
                ("ス", "s", "U"),
            ],
            non_zero!(3usize),
        ),
    ];

    #[rstest]
    #[case(
        Input::Japanese("これはテストです"),
        TEXT_CONSONANT_VOWEL_DATA1,
        "コレワ'/テ'_ストデ_ス"
    )]
    #[case(
        Input::Kana("コ'レワ/テ_スト'デ_ス"),
        TEXT_CONSONANT_VOWEL_DATA2,
        "コ'レワ/テ_スト'デ_ス"
    )]
    #[tokio::test]
    async fn create_audio_query_works(
        #[case] input: Input,
        #[case] expected_text_consonant_vowel_data: &TextConsonantVowelData,
        #[case] expected_kana_text: &str,
    ) {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .text_analyzer(
            crate::nonblocking::OpenJtalk::new(OPEN_JTALK_DIC_DIR)
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();

        let model = &crate::nonblocking::VoiceModelFile::sample().await.unwrap();
        syntesizer.load_voice_model(model).perform().await.unwrap();

        let query = match input {
            Input::Kana(input) => {
                syntesizer
                    .create_audio_query_from_kana(input, StyleId::new(0))
                    .await
            }
            Input::Japanese(input) => syntesizer.create_audio_query(input, StyleId::new(0)).await,
        }
        .unwrap();

        assert_eq!(
            query.accent_phrases.len(),
            expected_text_consonant_vowel_data.len()
        );

        for (accent_phrase, (text_consonant_vowel_slice, accent_pos)) in std::iter::zip(
            query.accent_phrases,
            expected_text_consonant_vowel_data.iter().copied(),
        ) {
            assert_eq!(accent_phrase.moras.len(), text_consonant_vowel_slice.len());
            assert_eq!(accent_phrase.accent, accent_pos);

            for (mora, (text, consonant, vowel)) in std::iter::zip(
                accent_phrase.moras,
                text_consonant_vowel_slice.iter().copied(),
            ) {
                assert_eq!(mora.text, text);
                // NOTE: 子音の長さが必ず非ゼロになるテストケースを想定している
                assert_ne!(
                    mora.consonant_length,
                    Some(tf32::ZERO),
                    "expected mora.consonant_length is not Some(0.0), but got Some(0.0)."
                );
                assert_eq!(mora.consonant, Some(consonant.parse().unwrap()));
                assert_eq!(mora.vowel, vowel.parse().unwrap());
                // NOTE: 母音の長さが必ず非ゼロになるテストケースを想定している
                assert_ne!(
                    mora.vowel_length, 0.,
                    "expected mora.vowel_length is not 0.0, but got 0.0."
                );
            }
        }

        assert_eq!(query.kana.as_deref(), Some(expected_kana_text));
    }

    #[rstest]
    #[case(Input::Japanese("これはテストです"), TEXT_CONSONANT_VOWEL_DATA1)]
    #[case(Input::Kana("コ'レワ/テ_スト'デ_ス"), TEXT_CONSONANT_VOWEL_DATA2)]
    #[tokio::test]
    async fn crate_accent_phrases_works(
        #[case] input: Input,
        #[case] expected_text_consonant_vowel_data: &TextConsonantVowelData,
    ) {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .text_analyzer(
            crate::nonblocking::OpenJtalk::new(OPEN_JTALK_DIC_DIR)
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();

        let model = &crate::nonblocking::VoiceModelFile::sample().await.unwrap();
        syntesizer.load_voice_model(model).perform().await.unwrap();

        let accent_phrases = match input {
            Input::Kana(input) => {
                syntesizer
                    .create_accent_phrases_from_kana(input, StyleId::new(0))
                    .await
            }
            Input::Japanese(input) => {
                syntesizer
                    .create_accent_phrases(input, StyleId::new(0))
                    .await
            }
        }
        .unwrap();

        assert_eq!(
            accent_phrases.len(),
            expected_text_consonant_vowel_data.len()
        );

        for (accent_phrase, (text_consonant_vowel_slice, accent_pos)) in std::iter::zip(
            accent_phrases,
            expected_text_consonant_vowel_data.iter().copied(),
        ) {
            assert_eq!(accent_phrase.moras.len(), text_consonant_vowel_slice.len());
            assert_eq!(accent_phrase.accent, accent_pos);

            for (mora, (text, consonant, vowel)) in std::iter::zip(
                accent_phrase.moras,
                text_consonant_vowel_slice.iter().copied(),
            ) {
                assert_eq!(mora.text, text);
                // NOTE: 子音の長さが必ず非ゼロになるテストケースを想定している
                assert_ne!(
                    mora.consonant_length,
                    Some(tf32::ZERO),
                    "expected mora.consonant_length is not Some(0.0), but got Some(0.0)."
                );
                assert_eq!(mora.consonant, Some(consonant.parse().unwrap()));
                assert_eq!(mora.vowel, vowel.parse().unwrap());
                // NOTE: 母音の長さが必ず非ゼロになるテストケースを想定している
                assert_ne!(
                    mora.vowel_length, 0.,
                    "expected mora.vowel_length is not 0.0, but got 0.0."
                );
            }
        }
    }

    #[rstest]
    #[tokio::test]
    async fn create_accent_phrases_works_for_japanese_commas_and_periods() {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .text_analyzer(
            crate::nonblocking::OpenJtalk::new(OPEN_JTALK_DIC_DIR)
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();

        let model = &crate::nonblocking::VoiceModelFile::sample().await.unwrap();
        syntesizer.load_voice_model(model).perform().await.unwrap();

        let accent_phrases = syntesizer
            .create_accent_phrases("同じ、文章、です。完全に、同一です。", StyleId::new(1))
            .await
            .unwrap();
        assert_eq!(accent_phrases.len(), 5);

        // 入力テキストに「、」や「。」などの句読点が含まれていたときに
        // AccentPhraseの pause_mora に期待する値をテスト

        assert!(
            accent_phrases[0].pause_mora.is_some(),
            "accent_phrases[0].pause_mora is None"
        );
        assert!(
            accent_phrases[1].pause_mora.is_some(),
            "accent_phrases[1].pause_mora is None"
        );
        assert!(
            accent_phrases[2].pause_mora.is_some(),
            "accent_phrases[2].pause_mora is None"
        );
        assert!(
            accent_phrases[3].pause_mora.is_some(),
            "accent_phrases[3].pause_mora is None"
        );
        assert!(
            accent_phrases[4].pause_mora.is_none(), // 文末の句読点は削除される
            "accent_phrases[4].pause_mora is not None"
        );

        for accent_phrase in accent_phrases.iter().take(4) {
            let pause_mora = accent_phrase.pause_mora.clone().unwrap();
            assert_eq!(pause_mora.text, "、");
            assert_eq!(pause_mora.consonant, None);
            assert_eq!(pause_mora.consonant_length, None);
            assert_eq!(pause_mora.vowel, "pau".parse().unwrap());
            assert_ne!(
                pause_mora.vowel_length, 0.0,
                "pause_mora.vowel_length should not be 0.0",
            );
        }
    }

    #[rstest]
    #[tokio::test]
    async fn mora_length_works() {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .text_analyzer(
            crate::nonblocking::OpenJtalk::new(OPEN_JTALK_DIC_DIR)
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();

        let model = &crate::nonblocking::VoiceModelFile::sample().await.unwrap();
        syntesizer.load_voice_model(model).perform().await.unwrap();

        let accent_phrases = syntesizer
            .create_accent_phrases("これはテストです", StyleId::new(0))
            .await
            .unwrap();

        let modified_accent_phrases = syntesizer
            .replace_phoneme_length(&accent_phrases, StyleId::new(1))
            .await
            .unwrap();

        // NOTE: 一つでも母音の長さが変わっていれば、動作しているとみなす
        assert!(
            any_mora_param_changed(
                &accent_phrases,
                &modified_accent_phrases,
                |Mora { vowel_length, .. }| vowel_length,
            ),
            "mora_length() does not work: mora.vowel_length is not changed.",
        );
    }

    #[rstest]
    #[tokio::test]
    async fn mora_pitch_works() {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .text_analyzer(
            crate::nonblocking::OpenJtalk::new(OPEN_JTALK_DIC_DIR)
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();

        let model = &crate::nonblocking::VoiceModelFile::sample().await.unwrap();
        syntesizer.load_voice_model(model).perform().await.unwrap();

        let accent_phrases = syntesizer
            .create_accent_phrases("これはテストです", StyleId::new(0))
            .await
            .unwrap();

        let modified_accent_phrases = syntesizer
            .replace_mora_pitch(&accent_phrases, StyleId::new(1))
            .await
            .unwrap();

        // NOTE: 一つでも音高が変わっていれば、動作しているとみなす
        assert!(
            any_mora_param_changed(
                &accent_phrases,
                &modified_accent_phrases,
                |Mora { pitch, .. }| pitch
            ),
            "mora_pitch() does not work: mora.pitch is not changed.",
        );
    }

    #[rstest]
    #[tokio::test]
    async fn mora_data_works() {
        let syntesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .text_analyzer(
            crate::nonblocking::OpenJtalk::new(OPEN_JTALK_DIC_DIR)
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();

        let model = &crate::nonblocking::VoiceModelFile::sample().await.unwrap();
        syntesizer.load_voice_model(model).perform().await.unwrap();

        let accent_phrases = syntesizer
            .create_accent_phrases("これはテストです", StyleId::new(0))
            .await
            .unwrap();

        let modified_accent_phrases = syntesizer
            .replace_mora_data(&accent_phrases, StyleId::new(1))
            .await
            .unwrap();

        // NOTE: 一つでも音高が変わっていれば、動作しているとみなす
        assert!(
            any_mora_param_changed(
                &accent_phrases,
                &modified_accent_phrases,
                |Mora { pitch, .. }| pitch,
            ),
            "mora_data() does not work: mora.pitch is not changed.",
        );
        // NOTE: 一つでも母音の長さが変わっていれば、動作しているとみなす
        assert!(
            any_mora_param_changed(
                &accent_phrases,
                &modified_accent_phrases,
                |Mora { vowel_length, .. }| vowel_length,
            ),
            "mora_data() does not work: mora.vowel_length is not changed.",
        );
    }

    #[test]
    fn replace_mora_data_with_consonant_in_pause_mora() -> anyhow::Result<()> {
        let synthesizer = super::blocking::Synthesizer::builder(
            crate::blocking::Onnxruntime::from_test_util_data()?,
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()?;
        synthesizer
            .load_voice_model(&crate::blocking::VoiceModelFile::sample()?)
            .perform()?;

        let mut phrases = super::parse_kana("ア'、カキ'ク")?
            .into_iter()
            .map(AccentPhrase::from)
            .collect::<Vec<_>>();
        let pause = phrases[0].pause_mora.as_mut().unwrap();
        pause.consonant = Some(crate::Consonant::K);
        pause.consonant_length = Some(tf32::ZERO);
        pause.pitch = 1.0f32.try_into()?;

        let phrases = synthesizer.replace_mora_data(&phrases, StyleId(0))?;
        let pause = phrases[0].pause_mora.as_ref().unwrap();
        assert!(pause.consonant_length.unwrap() > 0.);
        assert!(pause.vowel_length > 0.);
        assert_eq!(pause.pitch, 0.);
        assert!(phrases[1].moras[0].pitch > 0.);
        Ok(())
    }

    fn any_mora_param_changed<T: PartialEq>(
        before: &[AccentPhrase],
        after: &[AccentPhrase],
        param: fn(&Mora) -> &T,
    ) -> bool {
        std::iter::zip(before, after)
            .flat_map(|(before, after)| std::iter::zip(&before.moras, &after.moras))
            .any(|(before, after)| param(before) != param(after))
    }

    enum Input {
        Japanese(&'static str),
        Kana(&'static str),
    }

    #[tokio::test]
    async fn create_sing_methods_works() {
        let synthesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();

        let model = &crate::nonblocking::VoiceModelFile::sample().await.unwrap();
        synthesizer.load_voice_model(model).perform().await.unwrap();

        let score = &Score {
            notes: vec![
                note("①", None, 15, ""),
                note("②", Some(60), 45, "ド"),
                note("③", Some(62), 45, "レ"),
                note("④", Some(64), 45, "ミ"),
                note("⑤", None, 15, ""),
            ],
        };

        let num_total_frames = score
            .notes
            .iter()
            .map(|&Note { frame_length, .. }| typeshare::usize_from_u53_saturated(frame_length))
            .sum::<usize>();

        let frame_audio_query = synthesizer
            .create_sing_frame_audio_query(score, 6000.into())
            .await
            .unwrap();

        assert_eq!(24000, frame_audio_query.output_sampling_rate.get().get());
        assert!(!frame_audio_query.output_stereo);

        assert_eq!(
            ["pau", "d", "o", "r", "e", "m", "i", "pau"],
            *frame_audio_query
                .phonemes
                .iter()
                .map(|FramePhoneme { phoneme, .. }| phoneme.to_string())
                .collect::<Vec<_>>()
        );

        assert_eq!(
            ["①", "②", "②", "③", "③", "④", "④", "⑤"],
            *frame_audio_query
                .phonemes
                .iter()
                .map(|FramePhoneme { note_id, .. }| &*note_id.as_ref().unwrap().0)
                .collect::<Vec<_>>()
        );

        assert!(
            [
                num_total_frames,
                frame_audio_query
                    .phonemes
                    .iter()
                    .map(
                        |&FramePhoneme { frame_length, .. }| typeshare::usize_from_u53_saturated(
                            frame_length
                        )
                    )
                    .sum::<usize>(),
                frame_audio_query.f0.len(),
                frame_audio_query.volume.len(),
            ]
            .into_iter()
            .all_equal()
        );

        let f0s = synthesizer
            .create_sing_frame_f0(score, &frame_audio_query, 6000.into())
            .await
            .unwrap();

        assert_eq!(num_total_frames, f0s.len());

        let volumes = synthesizer
            .create_sing_frame_volume(score, &frame_audio_query, 6000.into())
            .await
            .unwrap();

        assert_eq!(num_total_frames, volumes.len());

        let wav = synthesizer
            .frame_synthesis(&frame_audio_query, 3000.into())
            .perform()
            .await
            .unwrap();

        let wav_params = waveadapter::header::read_wav_header(Cursor::new(&*wav)).unwrap();

        assert_eq!(
            WavParams {
                fmt: FmtChunk {
                    format_code: 1,
                    channels: 1,
                    sample_rate: 24000,
                    byte_rate: (24000 * mem::size_of::<i16>()) as _,
                    block_align: mem::align_of::<i16>() as _,
                    bits_per_sample: i16::BITS as _,
                    extension: None,
                },
                fact: None,
                ds64_sample_count: None,
                data_offset: WAV_PREFIX_LEN as _,
                data_length: (num_total_frames
                    * EXPECTED_SONG_WAVE_SAMPLES_PER_FRAME
                    * mem::size_of::<i16>()) as _,
                chunks_before: vec![],
                chunks_after: vec![],
            },
            wav_params,
        );
        assert_eq!(
            wav_params.data_offset + wav_params.data_length,
            wav.len() as u64,
        );

        let empty_query = crate::FrameAudioQuery {
            phonemes: vec![],
            f0: vec![],
            volume: vec![],
            ..frame_audio_query
        };
        let wav = synthesizer
            .frame_synthesis(&empty_query, 3000.into())
            .perform()
            .await
            .unwrap();
        assert_eq!(wav, wav_from_s16le(&[], 24000, false));

        let err = synthesizer
            .frame_synthesis(&empty_query, 6000.into())
            .perform()
            .await
            .unwrap_err();
        assert_eq!(err.kind(), crate::ErrorKind::StyleNotFound);

        fn note(id: &str, key: Option<u8>, frame_length: u32, lyric: &str) -> Note {
            Note {
                id: Some(NoteId(id.into())),
                key: key.map(|key| key.try_into().unwrap()),
                frame_length: frame_length.into(),
                lyric: lyric.parse().unwrap(),
            }
        }
    }

    #[rstest]
    #[tokio::test]
    async fn nonblocking_render_equivalent() {
        let synthesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .text_analyzer(
            crate::nonblocking::OpenJtalk::new(OPEN_JTALK_DIC_DIR)
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();
        let synthesizer = Arc::new(synthesizer);

        let model = &crate::nonblocking::VoiceModelFile::sample().await.unwrap();
        synthesizer.load_voice_model(model).perform().await.unwrap();

        let audio_query = synthesizer
            .create_audio_query("これはテストです", StyleId::new(302))
            .await
            .unwrap();

        let expected_wav = synthesizer
            .synthesis(&audio_query, StyleId::new(302))
            .perform()
            .await
            .unwrap();

        let feat = synthesizer
            .create_audio_feature(&audio_query, StyleId::new(302))
            .perform()
            .await
            .unwrap();
        let pcm = synthesizer.render(&feat).await.unwrap();
        let actual_wav = wav_from_s16le(
            &pcm,
            audio_query.output_sampling_rate.get().get(),
            audio_query.output_stereo,
        );

        assert_eq!(expected_wav, actual_wav);
    }

    #[rstest]
    #[tokio::test]
    async fn blocking_render_equivalent() {
        let synthesizer = super::blocking::Synthesizer::builder(
            crate::blocking::Onnxruntime::from_test_util_data().unwrap(),
        )
        .text_analyzer(crate::blocking::OpenJtalk::new(OPEN_JTALK_DIC_DIR).unwrap())
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();
        let synthesizer = Arc::new(synthesizer);

        let model = &crate::blocking::VoiceModelFile::sample().unwrap();
        synthesizer.load_voice_model(model).perform().unwrap();

        let audio_query = synthesizer
            .create_audio_query("これはテストです", StyleId::new(302))
            .unwrap();

        let expected_wav = synthesizer
            .synthesis(&audio_query, StyleId::new(302))
            .perform()
            .unwrap();

        let feat = synthesizer
            .create_audio_feature(&audio_query, StyleId::new(302))
            .perform()
            .unwrap();
        let pcm = synthesizer.render(&feat).unwrap();
        let actual_wav = wav_from_s16le(
            &pcm,
            audio_query.output_sampling_rate.get().get(),
            audio_query.output_stereo,
        );

        assert_eq!(expected_wav, actual_wav);
    }

    #[rstest]
    #[tokio::test]
    async fn nonblocking_streaming_synthesis_preserves_length_after_unload() {
        let synthesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .text_analyzer(
            crate::nonblocking::OpenJtalk::new(OPEN_JTALK_DIC_DIR)
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();
        let synthesizer = Arc::new(synthesizer);

        let model = &crate::nonblocking::VoiceModelFile::sample().await.unwrap();
        synthesizer.load_voice_model(model).perform().await.unwrap();

        let audio_query = synthesizer
            .create_audio_query("これはテストです", StyleId::new(302))
            .await
            .unwrap();

        let without_division = synthesizer
            .synthesis(&audio_query, StyleId::new(302))
            .perform()
            .await
            .unwrap();

        let stream = synthesizer
            .streaming_synthesis(&audio_query, StyleId::new(302))
            .perform()
            .await
            .unwrap();
        synthesizer.unload_voice_model(model.id()).unwrap();
        let with_division = stream
            .map(|chunk| chunk.unwrap())
            .collect::<Vec<_>>()
            .await
            .concat();

        assert_eq!(
            without_division[..WAV_PREFIX_LEN],
            with_division[..WAV_PREFIX_LEN],
        );
        assert_eq!(without_division.len(), with_division.len());
    }

    #[rstest]
    #[tokio::test]
    async fn blocking_streaming_synthesis_preserve_length() {
        let synthesizer = super::blocking::Synthesizer::builder(
            crate::blocking::Onnxruntime::from_test_util_data().unwrap(),
        )
        .text_analyzer(crate::blocking::OpenJtalk::new(OPEN_JTALK_DIC_DIR).unwrap())
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();
        let synthesizer = Arc::new(synthesizer);

        let model = &crate::blocking::VoiceModelFile::sample().unwrap();
        synthesizer.load_voice_model(model).perform().unwrap();

        let audio_query = synthesizer
            .create_audio_query("これはテストです", StyleId::new(302))
            .unwrap();

        let without_division = synthesizer
            .synthesis(&audio_query, StyleId::new(302))
            .perform()
            .unwrap();

        let with_division = synthesizer
            .streaming_synthesis(&audio_query, StyleId::new(302))
            .perform()
            .unwrap()
            .collect::<Vec<_>>()
            .into_iter()
            .map(|chunk| chunk.unwrap())
            .collect::<Vec<_>>()
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();

        assert_eq!(
            without_division[..WAV_PREFIX_LEN],
            with_division[..WAV_PREFIX_LEN],
        );
        assert_eq!(without_division.len(), with_division.len());
    }

    #[rstest]
    #[tokio::test]
    async fn nonblocking_streaming_synthesis_correct_hint() {
        let synthesizer = super::nonblocking::Synthesizer::builder(
            crate::nonblocking::Onnxruntime::from_test_util_data()
                .await
                .unwrap(),
        )
        .text_analyzer(
            crate::nonblocking::OpenJtalk::new(OPEN_JTALK_DIC_DIR)
                .await
                .unwrap(),
        )
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();
        let synthesizer = Arc::new(synthesizer);

        let model = &crate::nonblocking::VoiceModelFile::sample().await.unwrap();
        synthesizer.load_voice_model(model).perform().await.unwrap();

        let audio_query = synthesizer
            .create_audio_query("これはテストです", StyleId::new(302))
            .await
            .unwrap();

        let mut wav_stream = synthesizer
            .streaming_synthesis(&audio_query, StyleId::new(302))
            .perform()
            .await
            .unwrap();

        let size_hint = wav_stream.size_hint();

        let mut expected_count = size_hint.0 as i32;
        while let Some(Ok(_)) = wav_stream.next().await {
            expected_count -= 1;
            assert_eq!(expected_count, wav_stream.size_hint().0 as i32);
        }
        assert_eq!(expected_count, 0);
    }

    #[rstest]
    #[tokio::test]
    async fn blocking_streaming_synthesis_correct_hint() {
        let synthesizer = super::blocking::Synthesizer::builder(
            crate::blocking::Onnxruntime::from_test_util_data().unwrap(),
        )
        .text_analyzer(crate::blocking::OpenJtalk::new(OPEN_JTALK_DIC_DIR).unwrap())
        .acceleration_mode(AccelerationMode::Cpu)
        .build()
        .unwrap();

        let synthesizer = Arc::new(synthesizer);

        let model = &crate::blocking::VoiceModelFile::sample().unwrap();
        synthesizer.load_voice_model(model).perform().unwrap();

        let audio_query = synthesizer
            .create_audio_query("これはテストです", StyleId::new(302))
            .unwrap();

        let mut wav_stream = synthesizer
            .streaming_synthesis(&audio_query, StyleId::new(302))
            .perform()
            .unwrap();

        let size_hint = wav_stream.size_hint();

        let mut expected_count = size_hint.0 as i32;
        while let Some(Ok(_)) = wav_stream.next() {
            expected_count -= 1;
            assert_eq!(expected_count, wav_stream.size_hint().0 as i32);
        }
        assert_eq!(expected_count, 0);
    }
}
