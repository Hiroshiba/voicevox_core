//! 音声モデル（ VVM ファイル）。
//!
//! VVM ファイルの定義と形式は[ドキュメント](../../../docs/guide/dev/vvm.md)を参照。

pub(crate) mod manifest;
pub(super) mod versions;

use std::{
    collections::HashMap,
    fmt::{self, Debug},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, anyhow};
use derive_more::From;
use duplicate::duplicate;
use easy_ext::ext;
use enum_map::{Enum, EnumMap};
use futures_io::{AsyncBufRead, AsyncRead, AsyncSeek};
use futures_util::future::{OptionFuture, TryFutureExt as _};
use itertools::Itertools as _;
use ouroboros::self_referencing;
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    CharacterMeta, StyleMeta, StyleType, VoiceModelMeta,
    asyncs::{Async, Mutex as _},
    error::{LoadModelError, LoadModelErrorKind, LoadModelResult},
};

use super::{
    infer::{
        InferenceDomain,
        domains::{InferenceDomainMap, inference_domain_map, inference_domain_map_values},
    },
    metas::ExtendedCharacter,
};

use self::{
    manifest::{
        FormatVersion, Manifest, ManifestBody, ManifestDomain, ManifestDomains, ModelFile,
        ModelFileType, StyleIdToInnerVoiceId,
    },
    versions::{v1::VoiceModelMetaV1, v2::VoiceModelMetaV2},
};

pub(super) type ModelBytesWithInnerVoiceIdsByDomain = inference_domain_map_values!(
    for<D> Option<(StyleIdToInnerVoiceId, EnumMap<D::Operation, ModelBytes>)>
);

/// 音声モデルID。
///
/// `Synthesizer`はこのIDをキーとして、音声モデルの挿入・削除を行う。
///
/// 同じIDを持つ複数のVVMファイルがあるときは、ファイルとして新しい方を常に使うことが推奨される。[VOICEVOX/voicevox_vvm]で管理されているVVMでは、次の方針が取られている。
///
/// - VVMに含まれる声が変化せず、軽微な修正のみのときはIDを使い回してリリースする。
/// - VVMに含まれる声が明確に変化するかもしくは削除されるような実質的な変更のときは、新しいIDを割り振ってリリースする。
///
/// これ以外は未定であり、更なるルールについては[VOICEVOX/voicevox_vvm#19]で議論される予定。
///
/// [VOICEVOX/voicevox_vvm]: https://github.com/VOICEVOX/voicevox_vvm
/// [VOICEVOX/voicevox_vvm#19]: https://github.com/VOICEVOX/voicevox_vvm/issues/19
#[cfg_attr(doc, doc(alias = "VoicevoxVoiceModelId"))]
#[derive(
    PartialEq,
    Eq,
    Clone,
    Copy,
    Ord,
    Hash,
    PartialOrd,
    Deserialize,
    derive_more::Display,
    Debug,
    From,
)]
pub struct VoiceModelId(pub Uuid);

#[self_referencing]
pub(crate) struct Inner<A: Async> {
    header: Arc<VoiceModelHeader>,

    #[borrows(header)]
    #[not_covariant]
    inference_model_entries: InferenceDomainMap<InferenceModelEntries<'this>>,

    zip: A::Mutex<A::RoFile>,
}

impl<A: Async> Inner<A> {
    async fn open(path: impl AsRef<Path>) -> crate::Result<Self> {
        const MANIFEST_FILENAME: &str = "manifest.json";

        let path = path.as_ref();

        let error = |context, source| LoadModelError {
            path: path.to_owned(),
            context,
            source: Some(source),
        };

        let mut zip = A::open_zip(path)
            .await
            .map_err(|source| error(LoadModelErrorKind::OpenZipFile, source))?;

        let indices = zip.entry_indices_by_utf8_filenames();
        let find_entry_index = |filename: &str| {
            indices
                .get(filename)
                .with_context(|| "could not find `{filename}`")
                .copied()
        };

        let manifest = &async {
            let idx = find_entry_index(MANIFEST_FILENAME)?;
            zip.read_file(idx).await
        }
        .await
        .map_err(|source| {
            error(
                LoadModelErrorKind::ReadZipEntry {
                    filename: MANIFEST_FILENAME.to_owned(),
                },
                source,
            )
        })?;

        // TODO: `Manifest`への`Deserialize`実装をやめ、serde_ignoredを使いながらデシリアライズを
        // 繰り返す方式にすることで知らないフィールドに対して警告を出す
        let manifest = serde_json::from_slice::<Manifest>(manifest)
            .map_err(|source| error(LoadModelErrorKind::InvalidModelFormat, source.into()))?;

        let metas = &async {
            let idx = find_entry_index(&manifest.body.metas_filename)?;
            zip.read_file(idx).await
        }
        .await
        .map_err(|source| {
            error(
                LoadModelErrorKind::ReadZipEntry {
                    filename: manifest.body.metas_filename.clone(),
                },
                source,
            )
        })?;

        let header = VoiceModelHeader::new(manifest, metas, path)?.into();

        return InnerTryBuilder {
            header,
            inference_model_entries_builder: |header| {
                let VoiceModelHeader { manifest, .. } = &**header;
                manifest
                    .domains
                    .each_ref()
                    .map(inference_domain_map!(|manifest| find_entry_indices(
                        manifest,
                        find_entry_index,
                    )))
                    .collect()
                    .map_err(move |source| {
                        error(
                            LoadModelErrorKind::ReadZipEntry {
                                filename: MANIFEST_FILENAME.to_owned(),
                            },
                            source,
                        )
                        .into()
                    })
            },
            zip: zip.into_inner().into_inner().into(),
        }
        .try_build();

        fn find_entry_indices<D: InferenceDomain>(
            manifest: &Option<ManifestDomain<D>>,
            find_entry_index: impl Fn(&str) -> anyhow::Result<usize>,
        ) -> anyhow::Result<Option<InferenceModelEntry<'_, D>>> {
            manifest
                .as_ref()
                .map(|manifest| {
                    let indices = EnumMap::from_fn(|k| &manifest[k])
                        .try_map(|_, ModelFile { filename, .. }| find_entry_index(filename))?;
                    Ok(InferenceModelEntry { indices, manifest })
                })
                .transpose()
        }

        #[ext]
        impl<K: Enum, V> EnumMap<K, V> {
            fn try_map<V2, E>(
                self,
                f: impl FnMut(K, V) -> Result<V2, E>,
            ) -> Result<EnumMap<K, V2>, E> {
                let mut elems = self
                    .map(f)
                    .into_iter()
                    .map(|(_, r)| r.map(Some))
                    .collect::<Result<Vec<_>, _>>()?;

                Ok(EnumMap::<K, _>::from_fn(|key| {
                    let key = key.into_usize();
                    elems[key].take().expect("each `key` should be distinct")
                }))
            }
        }
    }

    pub(crate) fn id(&self) -> VoiceModelId {
        self.borrow_header().manifest.id
    }

    fn metas(&self) -> &VoiceModelMeta {
        &self.borrow_header().metas
    }

    pub(crate) fn header(&self) -> &Arc<VoiceModelHeader> {
        self.borrow_header()
    }

    pub(crate) async fn read_inference_models(
        &self,
    ) -> LoadModelResult<InferenceDomainMap<ModelBytesWithInnerVoiceIdsByDomain>> {
        let path = &self.borrow_header().path;

        let error = |context, source| LoadModelError {
            path: path.to_owned(),
            context,
            source: Some(source),
        };

        let zip = &mut *self.borrow_zip().lock().await;
        let mut zip = async_zip::base::read::seek::ZipFileReader::with_bufreader(zip)
            .await
            .map_err(|source| error(LoadModelErrorKind::OpenZipFile, source.into()))?;

        macro_rules! read_file {
            ($entry:expr $(,)?) => {{
                let (index, ModelFile { r#type, filename }): (usize, ModelFile) = $entry;
                let bytes = zip
                    .read_file(index)
                    .map_err(move |source| {
                        error(
                            LoadModelErrorKind::ReadZipEntry {
                                filename: (*filename).to_owned(),
                            },
                            source,
                        )
                    })
                    .await?;
                ModelBytes::new(r#type, bytes)
            }};
        }

        let InferenceDomainMap {
            talk,
            streaming_talk,
            singing_teacher_v1,
            singing_teacher_v2,
            frame_decode_v1,
            frame_decode_v2,
        } = self.with_inference_model_entries(|inference_model_entries| {
            inference_model_entries
                .each_ref()
                .map(inference_domain_map!(|e| e.as_ref().map(Into::into)))
        });

        let talk = OptionFuture::from(talk.map(async |(entries, style_id_to_inner_voice_id)| {
            let [predict_duration, predict_intonation, decode] = entries.into_array();

            let predict_duration = read_file!(predict_duration);
            let predict_intonation = read_file!(predict_intonation);
            let decode = read_file!(decode);

            let model_bytes = EnumMap::from_array([predict_duration, predict_intonation, decode]);

            Ok((style_id_to_inner_voice_id, model_bytes))
        }))
        .await
        .transpose()?;

        let streaming_talk = OptionFuture::from(streaming_talk.map(
            async |(entries, style_id_to_inner_voice_id)| {
                let [
                    predict_duration,
                    predict_intonation,
                    predict_spectrogram,
                    run_vocoder,
                ] = entries.into_array();

                let predict_duration = read_file!(predict_duration);
                let predict_intonation = read_file!(predict_intonation);
                let predict_spectrogram = read_file!(predict_spectrogram);
                let run_vocoder = read_file!(run_vocoder);

                let model_bytes = EnumMap::from_array([
                    predict_duration,
                    predict_intonation,
                    predict_spectrogram,
                    run_vocoder,
                ]);

                Ok((style_id_to_inner_voice_id, model_bytes))
            },
        ))
        .await
        .transpose()?;

        let singing_teacher_v1 = OptionFuture::from(singing_teacher_v1.map(
            async |(entries, style_id_to_inner_voice_id)| {
                let [
                    predict_sing_consonant_length,
                    predict_sing_f0,
                    predict_sing_volume,
                ] = entries.into_array();

                let predict_sing_consonant_length = read_file!(predict_sing_consonant_length);
                let predict_sing_f0 = read_file!(predict_sing_f0);
                let predict_sing_volume = read_file!(predict_sing_volume);

                let model_bytes = EnumMap::from_array([
                    predict_sing_consonant_length,
                    predict_sing_f0,
                    predict_sing_volume,
                ]);

                Ok((style_id_to_inner_voice_id, model_bytes))
            },
        ))
        .await
        .transpose()?;

        let singing_teacher_v2 = OptionFuture::from(singing_teacher_v2.map(
            async |(entries, style_id_to_inner_voice_id)| {
                let [
                    predict_sing_consonant_length,
                    predict_sing_f0,
                    predict_sing_volume,
                ] = entries.into_array();

                let predict_sing_consonant_length = read_file!(predict_sing_consonant_length);
                let predict_sing_f0 = read_file!(predict_sing_f0);
                let predict_sing_volume = read_file!(predict_sing_volume);

                let model_bytes = EnumMap::from_array([
                    predict_sing_consonant_length,
                    predict_sing_f0,
                    predict_sing_volume,
                ]);

                Ok((style_id_to_inner_voice_id, model_bytes))
            },
        ))
        .await
        .transpose()?;

        duplicate! {
            [
                field;
                [ frame_decode_v1 ];
                [ frame_decode_v2 ];
            ]
            let field = OptionFuture::from(field.map(
                async |(entries, style_id_to_inner_voice_id)| {
                    let [sf_decode] = entries.into_array();
                    let model_bytes = EnumMap::from_array([read_file!(sf_decode)]);
                    Ok((style_id_to_inner_voice_id, model_bytes))
                },
            ))
            .await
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

impl<A: Async> Inner<A> {
    fn fill_debug_struct_body(&self, mut fmt: fmt::DebugStruct<'_, '_>) -> fmt::Result
    where
        A::Mutex<A::RoFile>: Debug,
    {
        fmt.field("header", self.header());
        self.with_inference_model_entries(|inference_model_entries| {
            fmt.field("inference_model_entries", inference_model_entries)
        });
        self.with_zip(|zip| fmt.field("zip", zip));
        fmt.finish()
    }
}

type InferenceModelEntries<'manifest> =
    inference_domain_map_values!(for<D> Option<InferenceModelEntry<'manifest, D>>);

#[derive(derive_more::Debug)]
#[debug(bound(D::Operation: Debug))]
struct InferenceModelEntry<'manifest, D: InferenceDomain> {
    indices: EnumMap<D::Operation, usize>,
    manifest: &'manifest ManifestDomain<D>,
}

impl<D> From<&'_ InferenceModelEntry<'_, D>>
    for (
        EnumMap<D::Operation, (usize, ModelFile)>,
        StyleIdToInnerVoiceId,
    )
where
    D: InferenceDomain,
    <D::Operation as Enum>::Array<usize>: Copy,
{
    fn from(InferenceModelEntry { indices, manifest }: &'_ InferenceModelEntry<'_, D>) -> Self {
        (
            indices.map(|op, i| (i, manifest[op].clone())),
            manifest.style_id_to_inner_voice_id.clone(),
        )
    }
}

#[ext]
impl<A: Async> A {
    async fn open_zip(
        path: &Path,
    ) -> anyhow::Result<
        async_zip::base::read::seek::ZipFileReader<futures_util::io::BufReader<A::RoFile>>,
    > {
        let zip = Self::open_file_ro(path).await.with_context(|| {
            // fs-errのと同じにする
            format!("failed to open file `{}`", path.display())
        })?;
        let zip = async_zip::base::read::seek::ZipFileReader::with_bufreader(zip).await?;
        Ok(zip)
    }
}

// `BufReader`はasync_zip v0.0.16では不要、v0.0.17では必要
#[ext]
impl<R: AsyncRead + AsyncSeek + Unpin>
    async_zip::base::read::seek::ZipFileReader<futures_util::io::BufReader<R>>
{
    async fn with_bufreader(rdr: R) -> async_zip::error::Result<Self>
    where
        Self: Sized, // trivial
    {
        Self::new(futures_util::io::BufReader::new(rdr)).await
    }
}

#[ext]
impl<R: AsyncBufRead + AsyncSeek + Unpin> async_zip::base::read::seek::ZipFileReader<R> {
    fn entry_indices_by_utf8_filenames(&self) -> HashMap<String, usize> {
        self.file()
            .entries()
            .iter()
            .enumerate()
            .flat_map(|(i, e)| e.filename().as_str().map(|s| (s.to_owned(), i)))
            .collect()
    }

    async fn read_file(&mut self, index: usize) -> anyhow::Result<Vec<u8>> {
        let mut rdr = self.reader_with_entry(index).await?;
        let mut buf = Vec::with_capacity(rdr.entry().uncompressed_size() as usize);
        rdr.read_to_end_checked(&mut buf).await?;
        Ok(buf)
    }
}

// FIXME: "header"といいつつ、VVMのファイルパスを持っている状態になっている。
/// 音声モデルが持つ、各モデルファイルの実体を除く情報。
///
/// モデルの`[u8]`と分けて`Status`に渡す。
#[derive(Debug)]
pub(crate) struct VoiceModelHeader {
    pub(super) manifest: ManifestBody,
    /// メタ情報。
    ///
    /// `manifest`が対応していない`StyleType`のスタイルは含まれるべきではない。
    pub(super) metas: VoiceModelMeta,
    pub(super) path: PathBuf,
}

impl VoiceModelHeader {
    fn new(manifest: Manifest, metas: &[u8], path: &Path) -> LoadModelResult<Self> {
        let error = |context, source| LoadModelError {
            path: path.to_owned(),
            context,
            source: Some(source),
        };

        let metas = {
            let error = |source| {
                error(
                    LoadModelErrorKind::InvalidModelFormat,
                    anyhow::Error::from(source)
                        .context(format!("{}が不正です", manifest.body.metas_filename)),
                )
            };

            match manifest.vvm_format_version {
                FormatVersion::V1 => serde_json::from_slice::<VoiceModelMetaV1>(metas)
                    .map_err(error)?
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                FormatVersion::V2 => {
                    // VoiceModelMetaV2 == VoiceModelMeta
                    serde_json::from_slice::<VoiceModelMetaV2>(metas).map_err(error)?
                }
                FormatVersion::LATEST => {
                    serde_json::from_slice::<VoiceModelMeta>(metas).map_err(error)?
                }
            }
        };

        let manifest = manifest.body;

        manifest
            .domains
            .check_acceptable(&metas)
            .map_err(|style_type| {
                error(
                    LoadModelErrorKind::InvalidModelFormat,
                    anyhow!(
                        "{metas_filename}には`{style_type}`のスタイルが存在しますが、manifest.json\
                         での対応がありません",
                        metas_filename = manifest.metas_filename,
                    ),
                )
            })?;

        Ok(Self {
            manifest,
            metas,
            path: path.to_owned(),
        })
    }

    pub(super) fn extended_metas(&self) -> Vec<ExtendedCharacter> {
        self.metas
            .iter()
            .cloned()
            .map(|meta| ExtendedCharacter {
                meta,
                high_sampling_rate: self.manifest.high_sampling_rate,
            })
            .collect()
    }
}

pub(crate) enum ModelBytes {
    Onnx(Vec<u8>),
    VvBin(Vec<u8>),
}

impl ModelBytes {
    fn new(kind: ModelFileType, bytes: Vec<u8>) -> Self {
        (match kind {
            ModelFileType::Onnx => Self::Onnx,
            ModelFileType::VvBin => Self::VvBin,
        })(bytes)
    }
}

impl InferenceDomainMap<ManifestDomains> {
    /// manifestとして対応していない`StyleType`に対してエラーを返す。
    ///
    /// `Status`はこのバリデーションを信頼し、`InferenceDomain`の不足時に[`StyleNotFoundError`]を出す。
    ///
    /// [`StyleNotFoundError`]: super::status::StyleNotFoundError
    fn check_acceptable(&self, metas: &[CharacterMeta]) -> Result<(), StyleType> {
        let err = metas
            .iter()
            .flat_map(|CharacterMeta { styles, .. }| styles)
            .map(|StyleMeta { r#type, .. }| *r#type)
            .unique()
            .find(|&style_type| !self.accepts(style_type));

        match err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// メタ情報にタイプが`style_type`のスタイルが含まれることを許容するかどうか。
    ///
    /// 例えば`self.singing_teacher_v{1,2}`が`None`のとき、`StyleType::Sing`に対して`false`を返す。
    fn accepts(&self, style_type: StyleType) -> bool {
        let Self {
            talk,
            streaming_talk,
            singing_teacher_v1,
            singing_teacher_v2,
            frame_decode_v1,
            frame_decode_v2,
        } = self;

        // FIXME: VOICEVOX/voicevox_project#102 をやるときに、
        // visitor patternとかを活用してでもどうにかして`InferenceDomain::style_types`も置き換える

        let any_version_of_singing_teacher =
            singing_teacher_v1.is_some() || singing_teacher_v2.is_some();
        let any_version_of_frame_decode = frame_decode_v1.is_some() || frame_decode_v2.is_some();

        match style_type {
            StyleType::Talk => talk.is_some(),
            StyleType::SingingTeacher => any_version_of_singing_teacher,
            StyleType::FrameDecode => any_version_of_frame_decode,
            StyleType::Sing => any_version_of_singing_teacher && any_version_of_frame_decode,
            StyleType::StreamingTalk => streaming_talk.is_some(),
        }
    }
}

pub(crate) mod blocking {
    use std::{
        fmt::{self, Debug},
        path::Path,
    };

    use crate::{
        VoiceModelMeta, assert::assert_send_sync, asyncs::SingleTasked, future::FutureExt as _,
    };

    use super::{Inner, VoiceModelId};

    /// 音声モデルファイル。
    ///
    /// VVMファイルと対応する。
    #[cfg_attr(doc, doc(alias = "VoicevoxVoiceModelFile"))]
    pub struct VoiceModelFile(Inner<SingleTasked>);

    impl self::VoiceModelFile {
        /// VVMファイルを開く。
        #[cfg_attr(doc, doc(alias = "voicevox_voice_model_file_open"))]
        pub fn open(path: impl AsRef<Path>) -> crate::Result<Self> {
            Inner::open(path).block_on().map(Self)
        }

        /// VVMファイルを閉じる。
        pub fn close(self) -> (VoiceModelId, VoiceModelMeta) {
            let heads = self.0.into_heads();
            (heads.header.manifest.id, heads.header.metas.clone())
        }

        pub(crate) fn inner(&self) -> &Inner<SingleTasked> {
            &self.0
        }

        /// ID。
        ///
        /// 詳細は[`VoiceModelId`]を参照。
        #[cfg_attr(doc, doc(alias = "voicevox_voice_model_file_id"))]
        pub fn id(&self) -> VoiceModelId {
            self.0.id()
        }

        /// メタ情報。
        #[cfg_attr(doc, doc(alias = "voicevox_voice_model_file_create_metas_json"))]
        pub fn metas(&self) -> &VoiceModelMeta {
            self.0.metas()
        }
    }

    impl Debug for VoiceModelFile {
        fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
            let fmt = fmt.debug_struct("VoiceModelFile");
            self.0.fill_debug_struct_body(fmt)
        }
    }

    assert_send_sync!(VoiceModelFile);
}

pub(crate) mod nonblocking {
    use std::{
        fmt::{self, Debug},
        path::Path,
    };

    use crate::{VoiceModelMeta, assert::assert_send_sync, asyncs::BlockingThreadPool};

    use super::{Inner, VoiceModelId};

    /// 音声モデルファイル。
    ///
    /// VVMファイルと対応する。
    ///
    /// # Performance
    ///
    /// [blocking]クレートにより動いている。詳しくは[`nonblocking`モジュールのドキュメント]を参照。
    ///
    /// [blocking]: https://docs.rs/crate/blocking
    /// [`nonblocking`モジュールのドキュメント]: crate::nonblocking
    pub struct VoiceModelFile(Inner<BlockingThreadPool>);

    impl self::VoiceModelFile {
        /// VVMファイルを開く。
        pub async fn open(path: impl AsRef<Path>) -> crate::Result<Self> {
            Inner::open(path).await.map(Self)
        }

        /// VVMファイルを閉じる。
        pub async fn close(self) -> (VoiceModelId, VoiceModelMeta) {
            let heads = self.0.into_heads();
            heads.zip.into_inner().close().await;
            (heads.header.manifest.id, heads.header.metas.clone())
        }

        pub(crate) fn inner(&self) -> &Inner<BlockingThreadPool> {
            &self.0
        }

        /// ID。
        ///
        /// 詳細は[`VoiceModelId`]を参照。
        pub fn id(&self) -> VoiceModelId {
            self.0.id()
        }

        /// メタ情報。
        pub fn metas(&self) -> &VoiceModelMeta {
            self.0.metas()
        }
    }

    impl Debug for VoiceModelFile {
        fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
            let fmt = fmt.debug_struct("VoiceModelFile");
            self.0.fill_debug_struct_body(fmt)
        }
    }

    assert_send_sync!(VoiceModelFile);
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use crate::{CharacterMeta, StyleType};

    use super::{
        super::infer::domains::{InferenceDomainMap, inference_domain_map},
        VoiceModelHeader,
        manifest::ManifestDomains,
    };

    #[rstest]
    #[case("frame_decode_v1", "sf_decode", 24000)]
    #[case("frame_decode_v2", "sf_decode_v2", 48000)]
    fn extended_metas_use_manifest_high_sampling_rate(
        #[case] domain: &str,
        #[case] operation: &str,
        #[case] expected: u32,
    ) {
        let file = json!({ "type": "onnx", "filename": "model.onnx" });
        let manifest = serde_json::from_value(json!({
            "vvm_format_version": 3,
            "id": uuid::Uuid::nil().to_string(),
            "metas_filename": "metas.json",
            "singing_teacher_v2": {
                "predict_sing_consonant_length": file,
                "predict_sing_f0_v2": file,
                "predict_sing_volume_v2": file
            },
            (domain): { (operation): file }
        }))
        .unwrap();
        let metas = serde_json::to_vec(&[character(&[
            StyleType::SingingTeacher,
            StyleType::FrameDecode,
            StyleType::Sing,
        ])])
        .unwrap();
        let header = VoiceModelHeader::new(manifest, &metas, "test.vvm".as_ref()).unwrap();

        let rates: [_; _] = header.extended_metas()[0]
            .styles()
            .map(|style| style.high_sampling_rate.get())
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        assert_eq!([expected; 3], rates);
    }

    #[rstest]
    #[case(
        &inference_domain_map!(None),
        &[],
        Ok(())
    )]
    #[case(
        &inference_domain_map!(Some(Default::default())),
        &[character(&[StyleType::Talk])],
        Ok(())
    )]
    #[case(
        &inference_domain_map!(Some(Default::default())),
        &[character(&[StyleType::Talk, StyleType::Sing])],
        Ok(())
    )]
    #[case(
        &InferenceDomainMap {
            singing_teacher_v2: Some(Default::default()),
            frame_decode_v2: Some(Default::default()),
            ..inference_domain_map!(None)
        },
        &[character(&[StyleType::Sing])],
        Ok(())
    )]
    #[case(
        &inference_domain_map!(None),
        &[character(&[StyleType::Talk])],
        Err(())
    )]
    fn check_acceptable_works(
        #[case] manifest: &InferenceDomainMap<ManifestDomains>,
        #[case] metas: &[CharacterMeta],
        #[case] expected: Result<(), ()>,
    ) {
        let actual = manifest.check_acceptable(metas).map_err(|_| ());
        assert_eq!(expected, actual);
    }

    fn character(style_types: &'static [StyleType]) -> CharacterMeta {
        let styles = style_types
            .iter()
            .map(|style_type| {
                json!({
                    "id": 0,
                    "name": "style1",
                    "type": style_type,
                    "order": null
                })
            })
            .collect::<Vec<_>>();

        serde_json::from_value(json!({
            "name": "dummy",
            "styles": styles,
            "version": "0.0.1",
            "speaker_uuid": "574bc678-8370-44be-b941-08e46e7b47d7",
            "order": null
        }))
        .unwrap()
    }
}
