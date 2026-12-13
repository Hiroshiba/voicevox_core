use ::test_util::SAMPLE_VOICE_MODEL_FILE_PATH;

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
