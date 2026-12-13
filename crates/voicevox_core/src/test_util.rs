use ::test_util::SAMPLE_VOICE_MODEL_FILE_PATH;

use crate::FRAME_RATE;

pub(crate) const EXPECTED_SONG_WAVE_SAMPLES_PER_FRAME: usize = (24000. / FRAME_RATE) as _;

impl crate::blocking::VoiceModelFile {
    pub(crate) fn sample() -> crate::Result<Self> {
        Self::open(SAMPLE_VOICE_MODEL_FILE_PATH)
    }
}

impl crate::nonblocking::VoiceModelFile {
    pub(crate) async fn sample() -> crate::Result<Self> {
        Self::open(SAMPLE_VOICE_MODEL_FILE_PATH).await
    }
}
