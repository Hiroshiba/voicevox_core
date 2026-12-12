pub(crate) mod frame_decode_v1;
pub(crate) mod frame_decode_v2;
pub(crate) mod singing_teacher_v1;
pub(crate) mod singing_teacher_v2;
pub(crate) mod streaming_talk;
pub(crate) mod talk;

use educe::Educe;
use serde::{Deserialize, Deserializer};

pub(crate) use self::{
    frame_decode_v1::{FrameDecodeV1Domain, FrameDecodeV1Operation},
    frame_decode_v2::{FrameDecodeV2Domain, FrameDecodeV2Operation},
    singing_teacher_v1::{SingingTeacherV1Domain, SingingTeacherV1Operation},
    singing_teacher_v2::{SingingTeacherV2Domain, SingingTeacherV2Operation},
    streaming_talk::{
        GenerateFullIntermediateInput, GenerateFullIntermediateOutput, RenderAudioSegmentInput,
        RenderAudioSegmentOutput, StreamingTalkDomain, StreamingTalkOperation,
    },
    talk::{DecodeInput, DecodeOutput, TalkDomain, TalkOperation},
};

#[derive(Educe)]
#[educe(Clone, Debug)]
pub(crate) struct InferenceDomainMap<V: InferenceDomainMapValues + ?Sized> {
    pub(crate) talk: V::Talk,
    pub(crate) streaming_talk: V::StreamingTalk,
    pub(crate) singing_teacher_v1: V::SingingTeacherV1,
    pub(crate) singing_teacher_v2: V::SingingTeacherV2,
    pub(crate) frame_decode_v1: V::FrameDecodeV1,
    pub(crate) frame_decode_v2: V::FrameDecodeV2,
}

impl<T, X, S1, S2, F1, F2> InferenceDomainMap<(T, X, S1, S2, F1, F2)> {
    pub(in super::super) fn each_ref(&self) -> InferenceDomainMap<(&T, &X, &S1, &S2, &F1, &F2)> {
        let talk = &self.talk;
        let streaming_talk = &self.streaming_talk;
        let singing_teacher_v1 = &self.singing_teacher_v1;
        let singing_teacher_v2 = &self.singing_teacher_v2;
        let frame_decode_v1 = &self.frame_decode_v1;
        let frame_decode_v2 = &self.frame_decode_v2;
        InferenceDomainMap {
            talk,
            streaming_talk,
            singing_teacher_v1,
            singing_teacher_v2,
            frame_decode_v1,
            frame_decode_v2,
        }
    }

    pub(in super::super) fn map<
        T2,
        X2,
        S1_2,
        S2_2,
        F1_2,
        F2_2,
        Ft: FnOnce(T) -> T2,
        Fx: FnOnce(X) -> X2,
        Fs1: FnOnce(S1) -> S1_2,
        Fs2: FnOnce(S2) -> S2_2,
        Ff1: FnOnce(F1) -> F1_2,
        Ff2: FnOnce(F2) -> F2_2,
    >(
        self,
        fs: InferenceDomainMap<(Ft, Fx, Fs1, Fs2, Ff1, Ff2)>,
    ) -> InferenceDomainMap<(T2, X2, S1_2, S2_2, F1_2, F2_2)> {
        let talk = (fs.talk)(self.talk);
        let streaming_talk = (fs.streaming_talk)(self.streaming_talk);
        let singing_teacher_v1 = (fs.singing_teacher_v1)(self.singing_teacher_v1);
        let singing_teacher_v2 = (fs.singing_teacher_v2)(self.singing_teacher_v2);
        let frame_decode_v1 = (fs.frame_decode_v1)(self.frame_decode_v1);
        let frame_decode_v2 = (fs.frame_decode_v2)(self.frame_decode_v2);
        InferenceDomainMap {
            talk,
            streaming_talk,
            singing_teacher_v1,
            singing_teacher_v2,
            frame_decode_v1,
            frame_decode_v2,
        }
    }
}

impl<T, X, S1, S2, F1, F2, E>
    InferenceDomainMap<(
        Result<T, E>,
        Result<X, E>,
        Result<S1, E>,
        Result<S2, E>,
        Result<F1, E>,
        Result<F2, E>,
    )>
{
    #[expect(
        clippy::type_complexity,
        reason = "Clippy is just complaining about the 6-element tuple"
    )]
    pub(in super::super) fn collect(self) -> Result<InferenceDomainMap<(T, X, S1, S2, F1, F2)>, E> {
        let talk = self.talk?;
        let streaming_talk = self.streaming_talk?;
        let singing_teacher_v1 = self.singing_teacher_v1?;
        let singing_teacher_v2 = self.singing_teacher_v2?;
        let frame_decode_v1 = self.frame_decode_v1?;
        let frame_decode_v2 = self.frame_decode_v2?;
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

impl<'de, V: InferenceDomainMapValues + ?Sized> Deserialize<'de> for InferenceDomainMap<V>
where
    V::Talk: Deserialize<'de>,
    V::StreamingTalk: Deserialize<'de>,
    V::SingingTeacherV1: Deserialize<'de>,
    V::SingingTeacherV2: Deserialize<'de>,
    V::FrameDecodeV1: Deserialize<'de>,
    V::FrameDecodeV2: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let Repr {
            talk,
            streaming_talk,
            singing_teacher_v1,
            singing_teacher_v2,
            frame_decode_v1,
            frame_decode_v2,
        } = Repr::deserialize(deserializer)?;
        return Ok(Self {
            talk,
            streaming_talk,
            singing_teacher_v1,
            singing_teacher_v2,
            frame_decode_v1,
            frame_decode_v2,
        });

        #[derive(Deserialize)]
        struct Repr<T, E, S1, S2, F1, F2> {
            talk: T,
            streaming_talk: E,
            singing_teacher_v1: S1,
            singing_teacher_v2: S2,
            frame_decode_v1: F1,
            frame_decode_v2: F2,
        }
    }
}

macro_rules! inference_domain_map {
    ($elem:expr $(,)?) => {
        crate::core::infer::domains::InferenceDomainMap {
            talk: $elem,
            streaming_talk: $elem,
            singing_teacher_v1: $elem,
            singing_teacher_v2: $elem,
            frame_decode_v1: $elem,
            frame_decode_v2: $elem,
        }
    };
}
pub(crate) use inference_domain_map;

pub(crate) trait InferenceDomainMapValues {
    type Talk;
    type StreamingTalk;
    type SingingTeacherV1;
    type SingingTeacherV2;
    type FrameDecodeV1;
    type FrameDecodeV2;
}

impl<T, X, S1, S2, F1, F2> InferenceDomainMapValues for (T, X, S1, S2, F1, F2) {
    type Talk = T;
    type StreamingTalk = X;
    type SingingTeacherV1 = S1;
    type SingingTeacherV2 = S2;
    type FrameDecodeV1 = F1;
    type FrameDecodeV2 = F2;
}

macro_rules! inference_domain_map_values {
    (for<$arg:ident> $body:ty) => {
        (
            ::macros::substitute_type!(
                $body
                where $arg = crate::core::infer::domains::TalkDomain as crate::core::infer::InferenceDomain
            ),
            ::macros::substitute_type!(
                $body
                where $arg = crate::core::infer::domains::StreamingTalkDomain as crate::core::infer::InferenceDomain
            ),
            ::macros::substitute_type!(
                $body
                where $arg = crate::core::infer::domains::SingingTeacherV1Domain as crate::core::infer::InferenceDomain
            ),
            ::macros::substitute_type!(
                $body
                where $arg = crate::core::infer::domains::SingingTeacherV2Domain as crate::core::infer::InferenceDomain
            ),
            ::macros::substitute_type!(
                $body
                where $arg = crate::core::infer::domains::FrameDecodeV1Domain as crate::core::infer::InferenceDomain
            ),
            ::macros::substitute_type!(
                $body
                where $arg = crate::core::infer::domains::FrameDecodeV2Domain as crate::core::infer::InferenceDomain
            ),
        )
    };
}
pub(crate) use inference_domain_map_values;
