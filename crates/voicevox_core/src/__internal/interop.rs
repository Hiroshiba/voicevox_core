pub mod raii;

pub use crate::{
    audio_feature::{AudioFeatureOutOfBoundsError, AudioFeatureSliceExt},
    convert::ToJsonValue,
    core::adjust::MARGIN,
    core::metas::merge as merge_metas,
    core::noise::generate_initial_noises,
    dim::AUDIO_FEATURE_BINS,
    engine::audio_length::AudioSegmentation,
    engine::talk::{
        DEFAULT_ENABLE_INTERROGATIVE_UPSPEAK,
        user_dict::{DEFAULT_WORD_TYPE, InvalidWordError},
    },
    engine::validate::Validate,
    error::{ApiNameInErrorMessages, ApiNamesInErrorMessages},
    frame::TALK_WAVE_SAMPLES_PER_FRAME,
    synthesizer::{
        BlockingTextAnalyzerExt, DEFAULT_CPU_NUM_THREADS, DEFAULT_HEAVY_INFERENCE_CANCELLABLE,
        NonblockingTextAnalyzerExt, blocking::PerformInference,
    },
};

pub trait PeekIfEmpty {
    fn is_empty(&self) -> bool;
}
