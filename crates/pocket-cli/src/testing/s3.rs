//! 状態を持つ S3 の fake。
//!
//! 「書いたものを読み戻す・一覧する・競合する」という状態の連動そのものを確かめるテスト用。
//! 持つのは object (Put / Get / Head / List / Delete / Copy) と bucket の有無だけで、bucket の
//! 設定 (PAB / CORS / versioning / lifecycle / policy) は持たない (設定の get / put は、
//! テストが応答の rule を [`FakeS3::sdk_with`] に並べる)。
//!
//! 実 S3 に合わせている挙動:
//! - ETag は本文の MD5 (単一 part の PUT)
//! - `If-None-Match: *` / `If-Match` が合わない PutObject と、`x-amz-copy-source-if-match` が
//!   合わない CopyObject は HTTP 412 (`PreconditionFailed`)
//! - PutObject に付けた SHA-256 の checksum と、CopyObject の `ChecksumAlgorithm` で計算した
//!   checksum は、HeadObject (`ChecksumMode=ENABLED`) が FULL_OBJECT として返す。
//!   [`FakeS3::put`] で直接置いた object は checksum を持たない (checksum 無しで上げた object)
//! - ListObjectsV2 は key 順で、[`FakeS3::set_page_size`] 件ごとに続きの token を返す

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};

use aws_sdk_s3::config::http::HttpResponse;
use aws_sdk_s3::error::ErrorMetadata;
use aws_sdk_s3::operation::copy_object::{CopyObjectError, CopyObjectOutput};
use aws_sdk_s3::operation::create_bucket::{CreateBucketError, CreateBucketOutput};
use aws_sdk_s3::operation::delete_bucket::{DeleteBucketError, DeleteBucketOutput};
use aws_sdk_s3::operation::delete_object::DeleteObjectOutput;
use aws_sdk_s3::operation::delete_objects::DeleteObjectsOutput;
use aws_sdk_s3::operation::get_object::{GetObjectError, GetObjectOutput};
use aws_sdk_s3::operation::head_bucket::HeadBucketOutput;
use aws_sdk_s3::operation::head_object::{HeadObjectError, HeadObjectOutput};
use aws_sdk_s3::operation::list_object_versions::ListObjectVersionsOutput;
use aws_sdk_s3::operation::list_objects_v2::{ListObjectsV2Error, ListObjectsV2Output};
use aws_sdk_s3::operation::put_object::{PutObjectError, PutObjectOutput};
use aws_sdk_s3::primitives::{ByteStream, SdkBody};
use aws_sdk_s3::types::error::{NoSuchKey, NotFound};
use aws_sdk_s3::types::{
    BucketVersioningStatus, ChecksumAlgorithm, ChecksumMode, ChecksumType, CorsRule,
    DeleteMarkerEntry, DeletedObject, LifecycleRule, MetadataDirective, Object, ObjectVersion,
    PublicAccessBlockConfiguration,
};
use aws_sdk_s3::Client;
use aws_smithy_mocks::{mock, MockResponse, Rule};
use base64::Engine as _;
use md5::Md5;
use sha2::{Digest, Sha256};

use crate::aws_util::Sdk;

/// fake が持つ object
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredObject {
    pub body: Vec<u8>,
    pub content_type: Option<String>,
    pub cache_control: Option<String>,
    pub content_encoding: Option<String>,
    /// SHA-256 の checksum (base64)。checksum 無しで置いた object は None
    pub checksum_sha256: Option<String>,
}

impl StoredObject {
    fn plain(body: &[u8]) -> Self {
        Self {
            body: body.to_vec(),
            content_type: None,
            cache_control: None,
            content_encoding: None,
            checksum_sha256: None,
        }
    }

    /// ETag (引用符つき。本文の MD5)
    pub fn etag(&self) -> String {
        format!("\"{}\"", hex::encode(Md5::digest(&self.body)))
    }
}

type Action = Box<dyn FnOnce(&mut State) + Send>;

struct Hook {
    operation: &'static str,
    key: Option<String>,
    action: Action,
}

/// fake の中身 ([`FakeS3::before_next`] の処理が書き換える)
#[derive(Default)]
pub struct State {
    buckets: BTreeMap<String, BTreeMap<String, StoredObject>>,
    /// 今の object 以外の version と delete marker (bucket → (key, version id, marker か))
    versions: BTreeMap<String, Vec<(String, String, bool)>>,
    calls: Vec<(&'static str, String)>,
    hooks: Vec<Hook>,
    page_size: usize,
}

impl State {
    /// object を直接置く (checksum 無し。bucket が無ければ作る)
    pub fn put(&mut self, bucket: &str, key: &str, body: &[u8]) {
        self.buckets
            .entry(bucket.to_string())
            .or_default()
            .insert(key.to_string(), StoredObject::plain(body));
    }

    /// 呼び出しを記録し、その operation を待っていた処理 ([`FakeS3::before_next`]) を走らせる
    fn begin(&mut self, operation: &'static str, target: String, key: Option<&str>) {
        let waiting = self.hooks.iter().position(|hook| {
            hook.operation == operation && (hook.key.is_none() || hook.key.as_deref() == key)
        });
        if let Some(index) = waiting {
            (self.hooks.remove(index).action)(self);
        }
        self.calls.push((operation, target));
    }
}

fn metadata(code: &str) -> ErrorMetadata {
    ErrorMetadata::builder().code(code).message(code).build()
}

/// HTTP 412 の応答 (実 S3 の条件付き書き込みの失敗と同じ形)
fn precondition_failed<O, E>() -> MockResponse<O, E> {
    let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>PreconditionFailed</Code>\
                <Message>At least one of the pre-conditions you specified did not hold</Message>\
                </Error>";
    MockResponse::Http(HttpResponse::new(
        412u16.try_into().expect("status"),
        SdkBody::from(body),
    ))
}

fn sha256_base64(body: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(Sha256::digest(body))
}

/// `x-amz-copy-source` (`bucket/url-encode した key`) を bucket と key に分ける
fn parse_copy_source(source: &str) -> (String, String) {
    let (bucket, key) = source
        .trim_start_matches('/')
        .split_once('/')
        .expect("copy source は bucket/key");
    let key = percent_encoding::percent_decode_str(key)
        .decode_utf8()
        .expect("copy source の key は UTF-8");
    (bucket.to_string(), key.into_owned())
}

/// 状態を持つ S3 の fake。clone は同じ状態を指す
#[derive(Clone)]
pub struct FakeS3 {
    state: Arc<Mutex<State>>,
}

impl FakeS3 {
    /// bucket が 1 つも無い S3
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                page_size: 1000,
                ..State::default()
            })),
        }
    }

    /// 空の bucket が 1 つある S3
    pub fn with_bucket(bucket: &str) -> Self {
        let fake = Self::new();
        fake.create_bucket(bucket);
        fake
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("FakeS3 の lock")
    }

    // --- 準備 (API を通さずに状態を置く) ---

    pub fn create_bucket(&self, bucket: &str) {
        self.lock().buckets.entry(bucket.to_string()).or_default();
    }

    /// object を直接置く (checksum 無し)
    pub fn put(&self, bucket: &str, key: &str, body: &[u8]) {
        self.lock().put(bucket, key, body);
    }

    pub fn remove(&self, bucket: &str, key: &str) {
        if let Some(objects) = self.lock().buckets.get_mut(bucket) {
            objects.remove(key);
        }
    }

    /// 今の object 以外の version (`delete_marker` なら delete marker) を置く
    pub fn add_version(&self, bucket: &str, key: &str, version_id: &str, delete_marker: bool) {
        self.lock()
            .versions
            .entry(bucket.to_string())
            .or_default()
            .push((key.to_string(), version_id.to_string(), delete_marker));
    }

    /// ListObjectsV2 / ListObjectVersions の 1 回の応答の件数 (既定 1000)
    pub fn set_page_size(&self, page_size: usize) {
        self.lock().page_size = page_size;
    }

    /// 次の `operation` (key を指定したら、その key への `operation`) を処理する直前に、
    /// 1 回だけ `action` を走らせる (並行する別の処理が、その瞬間に状態を書き換えた状況を作る)
    pub fn before_next(
        &self,
        operation: &'static str,
        key: Option<&str>,
        action: impl FnOnce(&mut State) + Send + 'static,
    ) {
        self.lock().hooks.push(Hook {
            operation,
            key: key.map(str::to_string),
            action: Box::new(action),
        });
    }

    // --- 観測 ---

    pub fn bucket_exists(&self, bucket: &str) -> bool {
        self.lock().buckets.contains_key(bucket)
    }

    /// 今ある bucket の名前
    pub fn buckets(&self) -> BTreeSet<String> {
        self.lock().buckets.keys().cloned().collect()
    }

    pub fn keys(&self, bucket: &str) -> BTreeSet<String> {
        self.lock()
            .buckets
            .get(bucket)
            .map(|objects| objects.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn object(&self, bucket: &str, key: &str) -> Option<StoredObject> {
        self.lock().buckets.get(bucket)?.get(key).cloned()
    }

    /// object の本文 (無ければ panic)
    pub fn body(&self, bucket: &str, key: &str) -> Vec<u8> {
        self.object(bucket, key)
            .unwrap_or_else(|| panic!("s3://{bucket}/{key} がありません"))
            .body
    }

    /// `operation` の呼び出しの対象 (`bucket/key`。一覧は `bucket/prefix`。条件付きの PutObject は
    /// 末尾に ` [If-None-Match]` / ` [If-Match]`) を、呼ばれた順に返す
    pub fn calls(&self, operation: &str) -> Vec<String> {
        self.lock()
            .calls
            .iter()
            .filter(|(name, _)| *name == operation)
            .map(|(_, target)| target.clone())
            .collect()
    }

    /// 全部の呼び出しを `operation 対象` の形で、呼ばれた順に返す
    pub fn all_calls(&self) -> Vec<String> {
        self.lock()
            .calls
            .iter()
            .map(|(name, target)| format!("{name} {target}"))
            .collect()
    }

    /// 書き込み (Put / Copy / Delete と bucket の作成・削除) の呼び出しを
    /// `operation bucket/key` の形で、呼ばれた順に返す
    pub fn writes(&self) -> Vec<String> {
        const WRITES: [&str; 6] = [
            "PutObject",
            "CopyObject",
            "DeleteObject",
            "DeleteObjects",
            "CreateBucket",
            "DeleteBucket",
        ];
        self.lock()
            .calls
            .iter()
            .filter(|(name, _)| WRITES.contains(name))
            .map(|(name, target)| format!("{name} {target}"))
            .collect()
    }

    /// 呼び出しの記録を消す (準備の後、確かめる操作の前に呼ぶ)
    pub fn clear_calls(&self) {
        self.lock().calls.clear();
    }

    // --- rule ---

    /// この fake だけを相手にする [`Sdk`]
    pub fn sdk(&self) -> Sdk {
        self.sdk_with(&[])
    }

    /// この fake に、ほかの API の応答の rule を足した [`Sdk`]
    pub fn sdk_with(&self, extra: &[&Rule]) -> Sdk {
        let rules = self.rules();
        let mut all: Vec<&Rule> = extra.to_vec();
        all.extend(rules.iter());
        super::mock_sdk(&all)
    }

    /// この fake の rule (ほかの rule と並べて [`super::mock_sdk`] などに渡す)
    pub fn rules(&self) -> Vec<Rule> {
        vec![
            self.put_object(),
            self.get_object(),
            self.head_object(),
            self.list_objects_v2(),
            self.delete_object(),
            self.delete_objects(),
            self.copy_object(),
            self.list_object_versions(),
            self.head_bucket(),
            self.create_bucket_rule(),
            self.delete_bucket(),
        ]
    }

    fn put_object(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::put_object).then_compute_response(move |input| {
            let (bucket, key) = (input.bucket().expect("bucket"), input.key().expect("key"));
            let mut state = fake.lock();
            // 条件付きの PUT は、条件の種類を記録に残す
            let condition = match (input.if_none_match(), input.if_match()) {
                (Some(_), _) => " [If-None-Match]",
                (None, Some(_)) => " [If-Match]",
                (None, None) => "",
            };
            state.begin("PutObject", format!("{bucket}/{key}{condition}"), Some(key));
            let Some(objects) = state.buckets.get_mut(bucket) else {
                return MockResponse::Error(PutObjectError::generic(metadata("NoSuchBucket")));
            };
            let existing = objects.get(key).map(StoredObject::etag);
            if input.if_none_match() == Some("*") && existing.is_some() {
                return precondition_failed();
            }
            if input
                .if_match()
                .is_some_and(|etag| existing.as_deref() != Some(etag))
            {
                return precondition_failed();
            }
            let body = input
                .body()
                .bytes()
                .expect("PutObject の body はメモリにある (file_body を通す)")
                .to_vec();
            if let Some(checksum) = input.checksum_sha256() {
                assert_eq!(
                    checksum,
                    sha256_base64(&body),
                    "checksum が本文と違う: {key}"
                );
            }
            let object = StoredObject {
                body,
                content_type: input.content_type().map(str::to_string),
                cache_control: input.cache_control().map(str::to_string),
                content_encoding: input.content_encoding().map(str::to_string),
                checksum_sha256: input.checksum_sha256().map(str::to_string),
            };
            let etag = object.etag();
            objects.insert(key.to_string(), object);
            MockResponse::Output(PutObjectOutput::builder().e_tag(etag).build())
        })
    }

    fn get_object(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::get_object).then_compute_response(move |input| {
            let (bucket, key) = (input.bucket().expect("bucket"), input.key().expect("key"));
            let mut state = fake.lock();
            state.begin("GetObject", format!("{bucket}/{key}"), Some(key));
            let Some(object) = state.buckets.get(bucket).and_then(|o| o.get(key)) else {
                return MockResponse::Error(GetObjectError::NoSuchKey(
                    NoSuchKey::builder().meta(metadata("NoSuchKey")).build(),
                ));
            };
            MockResponse::Output(
                GetObjectOutput::builder()
                    .body(ByteStream::from(object.body.clone()))
                    .content_length(object.body.len() as i64)
                    .e_tag(object.etag())
                    .set_content_type(object.content_type.clone())
                    .set_cache_control(object.cache_control.clone())
                    .set_content_encoding(object.content_encoding.clone())
                    .build(),
            )
        })
    }

    fn head_object(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::head_object).then_compute_response(move |input| {
            let (bucket, key) = (input.bucket().expect("bucket"), input.key().expect("key"));
            let mut state = fake.lock();
            state.begin("HeadObject", format!("{bucket}/{key}"), Some(key));
            let Some(object) = state.buckets.get(bucket).and_then(|o| o.get(key)) else {
                return MockResponse::Error(HeadObjectError::NotFound(
                    NotFound::builder().meta(metadata("NotFound")).build(),
                ));
            };
            let checksum = object
                .checksum_sha256
                .clone()
                .filter(|_| input.checksum_mode() == Some(&ChecksumMode::Enabled));
            MockResponse::Output(
                HeadObjectOutput::builder()
                    .content_length(object.body.len() as i64)
                    .e_tag(object.etag())
                    .set_content_type(object.content_type.clone())
                    .set_cache_control(object.cache_control.clone())
                    .set_content_encoding(object.content_encoding.clone())
                    .set_checksum_type(checksum.as_ref().map(|_| ChecksumType::FullObject))
                    .set_checksum_sha256(checksum)
                    .build(),
            )
        })
    }

    fn list_objects_v2(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::list_objects_v2).then_compute_response(move |input| {
            let bucket = input.bucket().expect("bucket");
            let prefix = input.prefix().unwrap_or_default();
            let mut state = fake.lock();
            state.begin("ListObjectsV2", format!("{bucket}/{prefix}"), None);
            let page_size = state.page_size;
            let Some(objects) = state.buckets.get(bucket) else {
                return MockResponse::Error(ListObjectsV2Error::generic(metadata("NoSuchBucket")));
            };
            // 続きの token は、前の page の最後の key
            let after = input.continuation_token().unwrap_or_default();
            let mut matched = objects
                .iter()
                .filter(|(key, _)| key.starts_with(prefix) && key.as_str() > after);
            let page: Vec<Object> = matched
                .by_ref()
                .take(page_size)
                .map(|(key, object)| {
                    Object::builder()
                        .key(key)
                        .e_tag(object.etag())
                        .size(object.body.len() as i64)
                        .build()
                })
                .collect();
            let truncated = matched.next().is_some();
            let next = page
                .last()
                .filter(|_| truncated)
                .and_then(|object| object.key().map(str::to_string));
            MockResponse::Output(
                ListObjectsV2Output::builder()
                    .key_count(page.len() as i32)
                    .set_contents(Some(page))
                    .is_truncated(truncated)
                    .set_next_continuation_token(next)
                    .build(),
            )
        })
    }

    fn delete_object(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::delete_object).then_compute_output(move |input| {
            let (bucket, key) = (input.bucket().expect("bucket"), input.key().expect("key"));
            let mut state = fake.lock();
            state.begin("DeleteObject", format!("{bucket}/{key}"), Some(key));
            if let Some(objects) = state.buckets.get_mut(bucket) {
                objects.remove(key);
            }
            DeleteObjectOutput::builder().build()
        })
    }

    fn delete_objects(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::delete_objects).then_compute_output(move |input| {
            let bucket = input.bucket().expect("bucket");
            let delete = input.delete().expect("delete");
            // 記録の名前は key (version を指定した削除は `key@version`)
            let names: Vec<String> = delete
                .objects()
                .iter()
                .map(|object| match object.version_id() {
                    Some(version) => format!("{}@{version}", object.key()),
                    None => object.key().to_string(),
                })
                .collect();
            let target = match names.as_slice() {
                [first, .., last] if names.len() > 20 => {
                    format!("{bucket}/{first}..{last} ({} 件)", names.len())
                }
                _ => format!("{bucket}/{}", names.join(",")),
            };
            let mut state = fake.lock();
            state.begin("DeleteObjects", target, None);
            for object in delete.objects() {
                let (key, version) = (object.key(), object.version_id());
                if let Some(version) = version {
                    if let Some(versions) = state.versions.get_mut(bucket) {
                        versions.retain(|(k, v, _)| !(k == key && v == version));
                    }
                }
                if matches!(version, None | Some("null")) {
                    if let Some(objects) = state.buckets.get_mut(bucket) {
                        objects.remove(key);
                    }
                }
            }
            let deleted: Vec<DeletedObject> = match delete.quiet() {
                Some(true) => Vec::new(),
                _ => delete
                    .objects()
                    .iter()
                    .map(|object| DeletedObject::builder().key(object.key()).build())
                    .collect(),
            };
            DeleteObjectsOutput::builder()
                .set_deleted(Some(deleted))
                .build()
        })
    }

    fn copy_object(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::copy_object).then_compute_response(move |input| {
            let (bucket, key) = (input.bucket().expect("bucket"), input.key().expect("key"));
            let (source_bucket, source_key) =
                parse_copy_source(input.copy_source().expect("copy source"));
            let mut state = fake.lock();
            state.begin("CopyObject", format!("{bucket}/{key}"), Some(key));
            let Some(source) = state
                .buckets
                .get(&source_bucket)
                .and_then(|objects| objects.get(&source_key))
                .cloned()
            else {
                return MockResponse::Error(CopyObjectError::generic(metadata("NoSuchKey")));
            };
            if input
                .copy_source_if_match()
                .is_some_and(|etag| etag != source.etag())
            {
                return precondition_failed();
            }
            let mut object = source;
            if input.metadata_directive() == Some(&MetadataDirective::Replace) {
                object.content_type = input.content_type().map(str::to_string);
                object.cache_control = input.cache_control().map(str::to_string);
                object.content_encoding = input.content_encoding().map(str::to_string);
            }
            if input.checksum_algorithm() == Some(&ChecksumAlgorithm::Sha256) {
                object.checksum_sha256 = Some(sha256_base64(&object.body));
            }
            let Some(objects) = state.buckets.get_mut(bucket) else {
                return MockResponse::Error(CopyObjectError::generic(metadata("NoSuchBucket")));
            };
            objects.insert(key.to_string(), object);
            MockResponse::Output(CopyObjectOutput::builder().build())
        })
    }

    /// 今ある object を 1 件 1 version (`null`) として、[`FakeS3::add_version`] で置いた
    /// version・delete marker と一緒に返す。1 回の応答は version と delete marker を合わせて
    /// page の件数まで (続きがあれば `IsTruncated`。続きの marker は返さない = 呼ぶ側は
    /// 消してから先頭を取り直す)
    fn list_object_versions(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::list_object_versions).then_compute_output(move |input| {
            let bucket = input.bucket().expect("bucket");
            let mut state = fake.lock();
            state.begin("ListObjectVersions", bucket.to_string(), None);
            let version =
                |key: &str, id: &str| ObjectVersion::builder().key(key).version_id(id).build();
            let mut versions: Vec<ObjectVersion> = state
                .buckets
                .get(bucket)
                .map(|objects| objects.keys().map(|key| version(key, "null")).collect())
                .unwrap_or_default();
            let mut markers = Vec::new();
            for (key, id, delete_marker) in state.versions.get(bucket).into_iter().flatten() {
                if *delete_marker {
                    markers.push(DeleteMarkerEntry::builder().key(key).version_id(id).build());
                } else {
                    versions.push(version(key, id));
                }
            }
            let total = versions.len() + markers.len();
            versions.truncate(state.page_size);
            markers.truncate(state.page_size - versions.len());
            ListObjectVersionsOutput::builder()
                .set_versions(Some(versions))
                .set_delete_markers(Some(markers))
                .is_truncated(total > state.page_size)
                .build()
        })
    }

    fn head_bucket(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::head_bucket).then_compute_response(move |input| {
            let bucket = input.bucket().expect("bucket");
            let mut state = fake.lock();
            state.begin("HeadBucket", bucket.to_string(), None);
            if state.buckets.contains_key(bucket) {
                MockResponse::Output(HeadBucketOutput::builder().build())
            } else {
                // 実 S3 の HEAD は、本文の無い 404 を返す
                MockResponse::Http(HttpResponse::new(
                    404u16.try_into().expect("status"),
                    SdkBody::empty(),
                ))
            }
        })
    }

    fn create_bucket_rule(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::create_bucket).then_compute_response(move |input| {
            let bucket = input.bucket().expect("bucket");
            let mut state = fake.lock();
            // 記録に LocationConstraint を残す (us-east-1 は指定しない)
            let location = input
                .create_bucket_configuration()
                .and_then(|configuration| configuration.location_constraint())
                .map(|location| format!(" [{}]", location.as_str()))
                .unwrap_or_default();
            state.begin("CreateBucket", format!("{bucket}{location}"), None);
            if state.buckets.contains_key(bucket) {
                return MockResponse::Error(CreateBucketError::generic(metadata(
                    "BucketAlreadyOwnedByYou",
                )));
            }
            state.buckets.insert(bucket.to_string(), BTreeMap::new());
            MockResponse::Output(CreateBucketOutput::builder().build())
        })
    }

    fn delete_bucket(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::delete_bucket).then_compute_response(move |input| {
            let bucket = input.bucket().expect("bucket");
            let mut state = fake.lock();
            state.begin("DeleteBucket", bucket.to_string(), None);
            let has_versions = state.versions.get(bucket).is_some_and(|v| !v.is_empty());
            match state.buckets.get(bucket) {
                None => MockResponse::Error(DeleteBucketError::generic(metadata("NoSuchBucket"))),
                Some(_) if has_versions => {
                    MockResponse::Error(DeleteBucketError::generic(metadata("BucketNotEmpty")))
                }
                Some(objects) if !objects.is_empty() => {
                    MockResponse::Error(DeleteBucketError::generic(metadata("BucketNotEmpty")))
                }
                Some(_) => {
                    state.buckets.remove(bucket);
                    MockResponse::Output(DeleteBucketOutput::builder().build())
                }
            }
        })
    }
}

/// bucket の設定 (public access block / CORS / versioning / lifecycle / policy) の今の値。
/// `None` は未設定。読み取りの応答の rule を作る ([`BucketSettings::get_rules`])。
/// 書き込みは持たない (テストが、request の値を確かめる rule を並べる)
#[derive(Clone, Debug, Default)]
pub struct BucketSettings {
    pub public_access_block: Option<PublicAccessBlockConfiguration>,
    pub cors: Option<Vec<CorsRule>>,
    pub versioning: Option<BucketVersioningStatus>,
    pub lifecycle: Option<Vec<LifecycleRule>>,
    /// policy の JSON
    pub policy: Option<String>,
}

impl BucketSettings {
    /// 5 つの設定の読み取りの rule (未設定は、実 S3 と同じ code のエラー)
    pub fn get_rules(&self) -> Vec<Rule> {
        use aws_sdk_s3::operation::get_bucket_cors::{GetBucketCorsError, GetBucketCorsOutput};
        use aws_sdk_s3::operation::get_bucket_lifecycle_configuration::{
            GetBucketLifecycleConfigurationError, GetBucketLifecycleConfigurationOutput,
        };
        use aws_sdk_s3::operation::get_bucket_policy::{
            GetBucketPolicyError, GetBucketPolicyOutput,
        };
        use aws_sdk_s3::operation::get_bucket_versioning::GetBucketVersioningOutput;
        use aws_sdk_s3::operation::get_public_access_block::{
            GetPublicAccessBlockError, GetPublicAccessBlockOutput,
        };

        let settings = self.clone();
        let block = mock!(Client::get_public_access_block).then_compute_response(move |_| {
            match settings.public_access_block.clone() {
                Some(block) => MockResponse::Output(
                    GetPublicAccessBlockOutput::builder()
                        .public_access_block_configuration(block)
                        .build(),
                ),
                None => MockResponse::Error(GetPublicAccessBlockError::generic(metadata(
                    "NoSuchPublicAccessBlockConfiguration",
                ))),
            }
        });
        let settings = self.clone();
        let cors =
            mock!(Client::get_bucket_cors).then_compute_response(move |_| match &settings.cors {
                Some(rules) => MockResponse::Output(
                    GetBucketCorsOutput::builder()
                        .set_cors_rules(Some(rules.clone()))
                        .build(),
                ),
                None => MockResponse::Error(GetBucketCorsError::generic(metadata(
                    "NoSuchCORSConfiguration",
                ))),
            });
        let settings = self.clone();
        let versioning = mock!(Client::get_bucket_versioning).then_compute_output(move |_| {
            GetBucketVersioningOutput::builder()
                .set_status(settings.versioning.clone())
                .build()
        });
        let settings = self.clone();
        let lifecycle =
            mock!(Client::get_bucket_lifecycle_configuration).then_compute_response(move |_| {
                match &settings.lifecycle {
                    Some(rules) => MockResponse::Output(
                        GetBucketLifecycleConfigurationOutput::builder()
                            .set_rules(Some(rules.clone()))
                            .build(),
                    ),
                    None => MockResponse::Error(GetBucketLifecycleConfigurationError::generic(
                        metadata("NoSuchLifecycleConfiguration"),
                    )),
                }
            });
        let settings = self.clone();
        let policy =
            mock!(Client::get_bucket_policy).then_compute_response(move |_| {
                match &settings.policy {
                    Some(policy) => MockResponse::Output(
                        GetBucketPolicyOutput::builder().policy(policy).build(),
                    ),
                    None => MockResponse::Error(GetBucketPolicyError::generic(metadata(
                        "NoSuchBucketPolicy",
                    ))),
                }
            });
        vec![block, cors, versioning, lifecycle, policy]
    }
}

/// public access を全部ふさぐ設定 (pocket が bucket に必ず入れる)
pub fn all_blocked() -> PublicAccessBlockConfiguration {
    PublicAccessBlockConfiguration::builder()
        .block_public_acls(true)
        .ignore_public_acls(true)
        .block_public_policy(true)
        .restrict_public_buckets(true)
        .build()
}

/// [`all_blocked`] の PutPublicAccessBlock だけを受け、書いた bucket を記録する rule
pub fn put_all_blocked() -> (Rule, Arc<Mutex<Vec<String>>>) {
    use aws_sdk_s3::operation::put_public_access_block::PutPublicAccessBlockOutput;

    let written = Arc::new(Mutex::new(Vec::new()));
    let record = written.clone();
    let rule = mock!(Client::put_public_access_block)
        .match_requests(|request| {
            request.public_access_block_configuration() == Some(&all_blocked())
        })
        .then_compute_output(move |request| {
            let bucket = request.bucket().expect("bucket").to_string();
            record.lock().expect("lock").push(bucket);
            PutPublicAccessBlockOutput::builder().build()
        });
    (rule, written)
}
