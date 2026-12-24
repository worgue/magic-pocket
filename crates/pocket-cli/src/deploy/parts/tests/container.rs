//! container 系の部品: managed secret の用意、stage tag の昇格 (promote)、container の stack の
//! 作成・更新・削除、Lambda の image と環境変数の更新、API で作る IAM role。
//!
//! managed secret は [`FakeSecrets`]、stack は [`FakeCfn`]、ECR / Lambda / IAM は応答の rule で
//! 受ける。secret が store に置かれる形は `tests/data/secret_store_vectors.json` で固定し、
//! runtime (Python) が同じ形を読めることは `tests/test_secret_store_vectors.py` が確かめる

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aws_sdk_ecr::operation::batch_get_image::{BatchGetImageError, BatchGetImageOutput};
use aws_sdk_ecr::operation::delete_repository::DeleteRepositoryOutput;
use aws_sdk_ecr::operation::describe_images::{DescribeImagesError, DescribeImagesOutput};
use aws_sdk_ecr::operation::describe_repositories::{
    DescribeRepositoriesError, DescribeRepositoriesOutput,
};
use aws_sdk_ecr::operation::put_image::{PutImageError, PutImageOutput};
use aws_sdk_ecr::types::error::{
    ImageAlreadyExistsException, ImageNotFoundException, RepositoryNotFoundException,
};
use aws_sdk_ecr::types::{Image, ImageDetail, Repository};
use aws_sdk_iam::operation::attach_role_policy::AttachRolePolicyOutput;
use aws_sdk_iam::operation::create_role::CreateRoleOutput;
use aws_sdk_iam::operation::delete_role::DeleteRoleOutput;
use aws_sdk_iam::operation::delete_role_policy::DeleteRolePolicyOutput;
use aws_sdk_iam::operation::detach_role_policy::{DetachRolePolicyError, DetachRolePolicyOutput};
use aws_sdk_iam::operation::get_role::{GetRoleError, GetRoleOutput};
use aws_sdk_iam::operation::list_role_policies::{ListRolePoliciesError, ListRolePoliciesOutput};
use aws_sdk_iam::operation::put_role_policy::PutRolePolicyOutput;
use aws_sdk_iam::types::error::NoSuchEntityException;
use aws_sdk_iam::types::Role;
use aws_sdk_sts::operation::get_caller_identity::GetCallerIdentityOutput;
use aws_smithy_mocks::{mock, MockResponse, Rule};
use base64::Engine as _;
use serde_json::{json, Map, Value as Json};

use super::{fail, ok};
use crate::cli_env::CliEnv;
use crate::context::load_context;
use crate::stack::testing::{read_json, repo_root};
use crate::status::sink::Recorded;
use crate::testing::cfn::{FakeCfn, TEMPLATE_HASH_TAG};
use crate::testing::secrets::FakeSecrets;
use crate::testing::{cli_env, mock_sdk, Project};

const REGION: &str = "ap-southeast-1";
const ACCOUNT: &str = "123456789012";

pub(super) fn toml(project: &str, body: &str) -> String {
    format!(
        "[general]\nregion = \"{REGION}\"\nproject_name = \"{project}\"\nstages = [\"prod\"]\n\n{body}"
    )
}

pub(super) fn caller_identity() -> Rule {
    mock!(aws_sdk_sts::Client::get_caller_identity)
        .then_output(|| GetCallerIdentityOutput::builder().account(ACCOUNT).build())
}

/// rule を先に、fake を後ろに並べた [`CliEnv`] (環境変数 `vars`)
fn cli_with(
    prj: &Project,
    secrets: &FakeSecrets,
    cfn: &FakeCfn,
    rules: &[Rule],
    vars: &[(&str, &str)],
) -> CliEnv {
    let mut all = rules.to_vec();
    all.push(caller_identity());
    all.extend(secrets.rules());
    all.extend(cfn.rules());
    cli_env(&prj.root, vars, mock_sdk(&all.iter().collect::<Vec<_>>()))
}

fn cli(prj: &Project, secrets: &FakeSecrets, rules: &[Rule]) -> CliEnv {
    cli_with(prj, secrets, &FakeCfn::new(), rules, &[])
}

/// container `main` の ECR の repository 名
fn ecr_name(cli: &CliEnv) -> String {
    let (ctx, _) = load_context(cli, "prod").expect("context");
    ctx.container.get("main").expect("main").ecr_name.clone()
}

// ---- managed secret ----

fn vector() -> Json {
    read_json(&repo_root().join("tests/data/secret_store_vectors.json"))
}

fn vector_toml(vector: &Json, store: &str) -> String {
    vector["toml"].as_str().unwrap().replace("{store}", store)
}

/// store に置かれている managed secret を、vector の `sm` / `ssm` と同じ形にする
/// (`sm`: secret 名 → JSON、`ssm`: parameter 名 → 値)
fn stored(secrets: &FakeSecrets, store: &str) -> Json {
    let mut out = Map::new();
    if store == "sm" {
        for (name, secret) in secrets.sm() {
            assert!(!secret.deleted, "{name} は削除予約中");
            out.insert(name, serde_json::from_str(&secret.string).expect("JSON"));
        }
    } else {
        for (name, parameter) in secrets.ssm() {
            assert_eq!(parameter.kind, "SecureString", "{name}");
            out.insert(name, Json::String(parameter.value));
        }
    }
    Json::Object(out)
}

/// 値を消して形だけにする (文字列の葉を空文字にする)
fn shape(value: &Json) -> Json {
    match value {
        Json::Object(map) => Json::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), shape(value)))
                .collect(),
        ),
        _ => Json::String(String::new()),
    }
}

/// vector の形を store に置く (Python 版 CLI が書いた managed secret と同じ形)
fn place_vector(secrets: &FakeSecrets, vector: &Json, store: &str) {
    for (name, value) in vector[store].as_object().unwrap() {
        if store == "sm" {
            secrets.put_sm(name, &value.to_string());
        } else {
            secrets.put_ssm(name, value.as_str().unwrap());
        }
    }
}

/// `store[<名前>]` の文字列 (`path` は sm なら JSON の中の位置、ssm なら名前の続き)
fn secret_value(stored: &Json, store: &str, name: &str, path: &[&str]) -> String {
    let value = if store == "sm" {
        let mut value = &stored[name]["prod"]["secvec"];
        for key in path {
            value = &value[*key];
        }
        value
    } else {
        &stored[format!("/{name}/{}", path.join("/"))]
    };
    value
        .as_str()
        .unwrap_or_else(|| panic!("{name} {path:?} が無い: {stored}"))
        .to_string()
}

fn pem_text(base64_text: &str) -> String {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64_text)
        .expect("base64");
    String::from_utf8(bytes).expect("utf-8")
}

#[tokio::test(flavor = "multi_thread")]
async fn test_secrets_are_written_in_the_shape_runtime_reads() {
    let vector = vector();
    let (shared, main) = ("prod-secvec-pocket", "prod-secvec-main-pocket");
    for store in ["sm", "ssm"] {
        let prj = Project::new(&vector_toml(&vector, store));
        let secrets = FakeSecrets::new();
        let args = ["secrets", "--stage", "prod"];

        ok(&cli(&prj, &secrets, &[]), &args).await;
        // 置かれる場所と入れ子は、runtime が読む形 (vector) と同じ
        let created = stored(&secrets, store);
        assert_eq!(shape(&created), shape(&vector[store]), "{store}");
        // 値は宣言した種類・長さで生成される
        let value = |name: &str, path: &[&str]| secret_value(&created, store, name, path);
        assert_eq!(value(shared, &["SHARED_TOKEN"]).len(), 64);
        assert_eq!(value(main, &["SECRET_KEY"]).len(), 50);
        assert_eq!(value(main, &["EXTRA"]).len(), 16);
        let pem = pem_text(&value(main, &["SIGNING", "pem"]));
        let public = pem_text(&value(main, &["SIGNING", "pub"]));
        assert!(
            pem.starts_with("-----BEGIN RSA PRIVATE KEY-----\n"),
            "{pem}"
        );
        assert!(
            public.starts_with("-----BEGIN PUBLIC KEY-----\n"),
            "{public}"
        );

        // もう一度実行しても何も書かない (値は変わらない)
        secrets.clear_calls();
        ok(&cli(&prj, &secrets, &[]), &args).await;
        assert_eq!(secrets.writes(), Vec::<String>::new(), "{store}");
        assert_eq!(stored(&secrets, store), created, "{store}");

        // 定義から外した key だけが消える
        let without_extra =
            vector_toml(&vector, store).replace("EXTRA = { type = \"password\" }\n", "");
        prj.write("pocket.toml", &without_extra);
        ok(&cli(&prj, &secrets, &[]), &args).await;
        let expected_write = if store == "sm" {
            format!("PutSecretValue {main}")
        } else {
            format!("DeleteParameters /{main}/EXTRA")
        };
        assert_eq!(secrets.writes(), [expected_write], "{store}");
        let mut expected = created.clone();
        if store == "sm" {
            let entry = expected[main]["prod"]["secvec"].as_object_mut().unwrap();
            entry.remove("EXTRA").expect("EXTRA");
        } else {
            let all = expected.as_object_mut().unwrap();
            all.remove(&format!("/{main}/EXTRA")).expect("EXTRA");
        }
        assert_eq!(stored(&secrets, store), expected, "{store}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_secrets_created_by_python_are_kept() {
    let vector = vector();
    for store in ["sm", "ssm"] {
        let prj = Project::new(&vector_toml(&vector, store));
        let secrets = FakeSecrets::new();
        place_vector(&secrets, &vector, store);
        assert_eq!(stored(&secrets, store), vector[store], "{store}");

        ok(&cli(&prj, &secrets, &[]), &["secrets", "--stage", "prod"]).await;
        assert_eq!(secrets.writes(), Vec::<String>::new(), "{store}");
        assert_eq!(stored(&secrets, store), vector[store], "{store}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_user_secret_must_exist_before_deploy() {
    let body = "[neon]\nproject_name = \"p\"\n\n\
                [container.main]\ndockerfile_path = \"Dockerfile\"\n\n\
                [container.main.secrets.user]\n\
                DATABASE_URL = { type = \"neon_database_url\" }\n";
    let prj = Project::new(&toml("usersecret", body));
    let secrets = FakeSecrets::new();
    let cli = cli_with(
        &prj,
        &secrets,
        &FakeCfn::new(),
        &[],
        &[("NEON_API_KEY", "dummy")],
    );
    fail(
        &cli,
        &["secrets", "--stage", "prod"],
        "stored mode の user secret が見つかりません。",
    )
    .await;
    assert_eq!(secrets.writes(), Vec::<String>::new());
}

// ---- promote ----

/// repository と、その中の image (tag → manifest) を持つ ECR
#[derive(Clone, Default)]
struct Ecr {
    /// repository 名 → (tag → manifest)。repository が無ければ `None`
    images: Arc<Mutex<Option<BTreeMap<String, String>>>>,
    puts: Arc<Mutex<Vec<String>>>,
    deleted: Arc<Mutex<Vec<String>>>,
}

impl Ecr {
    fn create_repository(&self) {
        *self.images.lock().unwrap() = Some(BTreeMap::new());
    }

    fn put(&self, tag: &str, manifest: &str) {
        let mut images = self.images.lock().unwrap();
        let images = images.as_mut().expect("repository");
        images.insert(tag.to_string(), manifest.to_string());
    }

    fn manifest(&self, tag: &str) -> Option<String> {
        self.images.lock().unwrap().as_ref()?.get(tag).cloned()
    }

    fn exists(&self) -> bool {
        self.images.lock().unwrap().is_some()
    }

    /// DeleteRepository の記録 (repository 名)
    fn deleted(&self) -> Vec<String> {
        self.deleted.lock().unwrap().clone()
    }

    /// PutImage の記録 (`<repository>:<tag>`)
    fn puts(&self) -> Vec<String> {
        self.puts.lock().unwrap().clone()
    }

    fn rules(&self) -> Vec<Rule> {
        let not_found = || {
            let meta = aws_sdk_ecr::error::ErrorMetadata::builder()
                .code("RepositoryNotFoundException")
                .message("repository not found")
                .build();
            RepositoryNotFoundException::builder().meta(meta).build()
        };
        let ecr = self.clone();
        let get = mock!(aws_sdk_ecr::Client::batch_get_image).then_compute_response(move |input| {
            let images = ecr.images.lock().unwrap();
            let Some(images) = images.as_ref() else {
                return MockResponse::Error(BatchGetImageError::RepositoryNotFoundException(
                    not_found(),
                ));
            };
            let tag = input.image_ids()[0].image_tag().expect("tag");
            let found = images
                .get(tag)
                .map(|manifest| Image::builder().image_manifest(manifest).build());
            MockResponse::Output(
                BatchGetImageOutput::builder()
                    .set_images(Some(found.into_iter().collect()))
                    .build(),
            )
        });
        let ecr = self.clone();
        let put = mock!(aws_sdk_ecr::Client::put_image).then_compute_response(move |input| {
            let (repository, tag) = (
                input.repository_name().expect("repository"),
                input.image_tag().expect("tag"),
            );
            let manifest = input.image_manifest().expect("manifest");
            ecr.puts.lock().unwrap().push(format!("{repository}:{tag}"));
            let mut images = ecr.images.lock().unwrap();
            let images = images.as_mut().expect("repository");
            // 同じ image を指す tag の付け直しは、実 AWS では ImageAlreadyExistsException
            if images.get(tag).map(String::as_str) == Some(manifest) {
                let meta = aws_sdk_ecr::error::ErrorMetadata::builder()
                    .code("ImageAlreadyExistsException")
                    .message("image already exists")
                    .build();
                return MockResponse::Error(PutImageError::ImageAlreadyExistsException(
                    ImageAlreadyExistsException::builder().meta(meta).build(),
                ));
            }
            images.insert(tag.to_string(), manifest.to_string());
            MockResponse::Output(PutImageOutput::builder().build())
        });
        let ecr = self.clone();
        let images =
            mock!(aws_sdk_ecr::Client::describe_images).then_compute_response(move |input| {
                let images = ecr.images.lock().unwrap();
                let Some(images) = images.as_ref() else {
                    return MockResponse::Error(DescribeImagesError::RepositoryNotFoundException(
                        not_found(),
                    ));
                };
                let tag = input.image_ids()[0].image_tag().expect("tag");
                let Some(manifest) = images.get(tag) else {
                    let meta = aws_sdk_ecr::error::ErrorMetadata::builder()
                        .code("ImageNotFoundException")
                        .message("image not found")
                        .build();
                    return MockResponse::Error(DescribeImagesError::ImageNotFoundException(
                        ImageNotFoundException::builder().meta(meta).build(),
                    ));
                };
                let detail = ImageDetail::builder()
                    .image_digest(digest(manifest))
                    .build();
                MockResponse::Output(
                    DescribeImagesOutput::builder()
                        .image_details(detail)
                        .build(),
                )
            });
        let ecr = self.clone();
        let repositories =
            mock!(aws_sdk_ecr::Client::describe_repositories).then_compute_response(move |input| {
                if ecr.images.lock().unwrap().is_none() {
                    return MockResponse::Error(
                        DescribeRepositoriesError::RepositoryNotFoundException(not_found()),
                    );
                }
                let name = &input.repository_names()[0];
                let repository = Repository::builder()
                    .repository_name(name)
                    .repository_uri(repository_uri(name))
                    .build();
                MockResponse::Output(
                    DescribeRepositoriesOutput::builder()
                        .repositories(repository)
                        .build(),
                )
            });
        let ecr = self.clone();
        let delete =
            mock!(aws_sdk_ecr::Client::delete_repository).then_compute_output(move |input| {
                let name = input.repository_name().expect("repository");
                // image が残っている repository は force でないと消せない
                assert_eq!(input.force(), Some(true));
                let removed = ecr.images.lock().unwrap().take();
                assert!(removed.is_some(), "{name} は無い");
                ecr.deleted.lock().unwrap().push(name.to_string());
                DeleteRepositoryOutput::builder().build()
            });
        vec![get, put, images, repositories, delete]
    }
}

fn repository_uri(name: &str) -> String {
    format!("{ACCOUNT}.dkr.ecr.{REGION}.amazonaws.com/{name}")
}

/// manifest から決まる image の digest
fn digest(manifest: &str) -> String {
    use sha2::Digest as _;

    format!("sha256:{}", hex::encode(sha2::Sha256::digest(manifest)))
}

#[tokio::test(flavor = "multi_thread")]
async fn test_promote_moves_stage_tag_without_build() {
    let body = "[container.main]\ndockerfile_path = \"Dockerfile\"\n";
    let prj = Project::new(&toml("promote", body));
    let ecr = Ecr::default();
    let cli = cli(&prj, &FakeSecrets::new(), &ecr.rules());
    let repository = ecr_name(&cli);
    let args = [
        "container-init",
        "--stage",
        "prod",
        "--container",
        "main",
        "--promote",
        "abc1234",
    ];

    let needle = format!("ECR repository '{repository}' が存在しません。");
    fail(&cli, &args, &needle).await;

    ecr.create_repository();
    let needle = format!("image :abc1234 が ECR repository '{repository}' に存在しません。");
    fail(&cli, &args, &needle).await;
    assert_eq!(ecr.puts(), Vec::<String>::new());

    // commit hash の image の manifest を、stage の tag に付ける (build はしない)
    ecr.put("abc1234", "manifest of abc1234");
    ok(&cli, &args).await;
    assert_eq!(ecr.manifest("prod").as_deref(), Some("manifest of abc1234"));
    assert_eq!(ecr.puts(), [format!("{repository}:prod")]);
    // 2 回目は tag が同じ image を指している (拒まれても成功にする)
    ok(&cli, &args).await;
    assert_eq!(ecr.manifest("prod").as_deref(), Some("manifest of abc1234"));
    assert_eq!(ecr.puts().len(), 2);
}

// ---- API で作る role ----

#[derive(Default)]
pub(super) struct RoleState {
    /// 信頼ポリシー (role が在るときだけ)
    pub(super) trust: Option<Json>,
    boundary: Option<String>,
    inline: BTreeMap<String, Json>,
    pub(super) attached: Vec<String>,
    calls: Vec<String>,
}

/// role 1 つ分の IAM (作成・policy・削除が連動する)
#[derive(Clone, Default)]
pub(super) struct Iam {
    pub(super) state: Arc<Mutex<RoleState>>,
}

fn no_such_entity() -> NoSuchEntityException {
    let meta = aws_sdk_iam::error::ErrorMetadata::builder()
        .code("NoSuchEntity")
        .message("not found")
        .build();
    NoSuchEntityException::builder().meta(meta).build()
}

fn role(name: &str) -> Role {
    Role::builder()
        .role_name(name)
        .arn(format!("arn:aws:iam::{ACCOUNT}:role/{name}"))
        .path("/")
        .role_id("AROATEST")
        .create_date(aws_sdk_iam::primitives::DateTime::from_secs(0))
        .build()
        .expect("role")
}

impl Iam {
    pub(super) fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    pub(super) fn rules(&self) -> Vec<Rule> {
        use aws_sdk_iam::Client;

        let iam = self.clone();
        let get = mock!(Client::get_role).then_compute_response(move |input| {
            let name = input.role_name().expect("name");
            if iam.state.lock().unwrap().trust.is_none() {
                return MockResponse::Error(GetRoleError::NoSuchEntityException(no_such_entity()));
            }
            MockResponse::Output(GetRoleOutput::builder().role(role(name)).build())
        });
        let iam = self.clone();
        let create = mock!(Client::create_role).then_compute_output(move |input| {
            let name = input.role_name().expect("name");
            let mut state = iam.state.lock().unwrap();
            assert!(state.trust.is_none(), "{name} は既に在る");
            let document = input.assume_role_policy_document().expect("trust");
            state.trust = Some(serde_json::from_str(document).expect("JSON"));
            state.boundary = input.permissions_boundary().map(str::to_string);
            state.calls.push(format!("CreateRole {name}"));
            CreateRoleOutput::builder().role(role(name)).build()
        });
        let iam = self.clone();
        let put = mock!(Client::put_role_policy).then_compute_output(move |input| {
            let policy = input.policy_name().expect("policy name");
            let document = input.policy_document().expect("document");
            let mut state = iam.state.lock().unwrap();
            let document = serde_json::from_str(document).expect("JSON");
            state.inline.insert(policy.to_string(), document);
            state.calls.push(format!("PutRolePolicy {policy}"));
            PutRolePolicyOutput::builder().build()
        });
        let iam = self.clone();
        let attach = mock!(Client::attach_role_policy).then_compute_output(move |input| {
            let arn = input.policy_arn().expect("arn").to_string();
            let mut state = iam.state.lock().unwrap();
            state.calls.push(format!("AttachRolePolicy {arn}"));
            state.attached.push(arn);
            AttachRolePolicyOutput::builder().build()
        });
        let iam = self.clone();
        let detach = mock!(Client::detach_role_policy).then_compute_response(move |input| {
            let arn = input.policy_arn().expect("arn");
            let mut state = iam.state.lock().unwrap();
            if state.trust.is_none() {
                return MockResponse::Error(DetachRolePolicyError::NoSuchEntityException(
                    no_such_entity(),
                ));
            }
            state.attached.retain(|attached| attached != arn);
            state.calls.push(format!("DetachRolePolicy {arn}"));
            MockResponse::Output(DetachRolePolicyOutput::builder().build())
        });
        let iam = self.clone();
        let list = mock!(Client::list_role_policies).then_compute_response(move |_| {
            let state = iam.state.lock().unwrap();
            if state.trust.is_none() {
                return MockResponse::Error(ListRolePoliciesError::NoSuchEntityException(
                    no_such_entity(),
                ));
            }
            let names = state.inline.keys().cloned().collect();
            let output = ListRolePoliciesOutput::builder().set_policy_names(Some(names));
            MockResponse::Output(output.build().unwrap())
        });
        let iam = self.clone();
        let delete_policy = mock!(Client::delete_role_policy).then_compute_output(move |input| {
            let policy = input.policy_name().expect("policy name");
            let mut state = iam.state.lock().unwrap();
            state.inline.remove(policy).expect("inline policy");
            state.calls.push(format!("DeleteRolePolicy {policy}"));
            DeleteRolePolicyOutput::builder().build()
        });
        let iam = self.clone();
        let delete = mock!(Client::delete_role).then_compute_output(move |input| {
            let name = input.role_name().expect("name");
            let mut state = iam.state.lock().unwrap();
            // 実 AWS は policy が残っている role を消せない
            assert!(state.inline.is_empty() && state.attached.is_empty());
            state.trust = None;
            state.calls.push(format!("DeleteRole {name}"));
            DeleteRoleOutput::builder().build()
        });
        vec![
            get,
            create,
            put,
            attach,
            detach,
            list,
            delete_policy,
            delete,
        ]
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_api_roles_are_created_and_deleted() {
    let body = "[container.main]\ndockerfile_path = \"Dockerfile\"\nbuild = \"codebuild\"\n";
    let prj = Project::new(&toml("roleprj", body));
    let iam = Iam::default();
    let cli = cli(&prj, &FakeSecrets::new(), &iam.rules());

    let out = ok(&cli, &["roles", "--stage", "prod"]).await;
    let lines: Vec<&str> = out.stdout.lines().collect();
    assert_eq!(lines.len(), 1, "{}", out.stdout);
    let (name, arn) = lines[0].split_once(": ").expect("name: arn");
    assert_eq!(arn, format!("arn:aws:iam::{ACCOUNT}:role/{name}"));
    {
        let state = iam.state.lock().unwrap();
        let trust = state.trust.as_ref().expect("role");
        assert_eq!(
            trust["Statement"][0]["Principal"],
            json!({"Service": "codebuild.amazonaws.com"})
        );
        assert_eq!(state.boundary, None);
        assert!(!state.inline.is_empty());
    }
    let created = iam.calls();
    assert_eq!(created[0], format!("CreateRole {name}"));
    assert!(created[1..]
        .iter()
        .all(|call| call.starts_with("PutRolePolicy ")));

    // 在る role はそのまま使う
    let again = ok(&cli, &["roles", "--stage", "prod"]).await;
    assert_eq!(again.stdout, out.stdout);
    assert_eq!(iam.calls(), created);

    let deleted = ok(&cli, &["roles", "--stage", "prod", "--delete"]).await;
    assert_eq!(deleted.stdout.trim(), format!("{name}: deleted"));
    assert!(iam.state.lock().unwrap().trust.is_none());
    assert_eq!(iam.calls().last().unwrap(), &format!("DeleteRole {name}"));
    let missing = ok(&cli, &["roles", "--stage", "prod", "--delete"]).await;
    assert_eq!(missing.stdout.trim(), format!("{name}: not found"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_api_role_gets_permissions_boundary_from_env() {
    let body = "[container.main]\ndockerfile_path = \"Dockerfile\"\nbuild = \"codebuild\"\n";
    let prj = Project::new(&toml("roleprj", body));
    let iam = Iam::default();
    let boundary = format!("arn:aws:iam::{ACCOUNT}:policy/boundary");
    let cli = cli_with(
        &prj,
        &FakeSecrets::new(),
        &FakeCfn::new(),
        &iam.rules(),
        &[("CODEBUILD_PERMISSIONS_BOUNDARY", &boundary)],
    );
    ok(&cli, &["roles", "--stage", "prod"]).await;
    assert_eq!(iam.state.lock().unwrap().boundary, Some(boundary));
}

// ---- container の stack ----

#[derive(clap::Parser)]
#[command(name = "resource")]
struct ResourceArgs {
    #[command(subcommand)]
    command: crate::resource::ResourceCommand,
}

/// `pocket resource <args> --stage prod` の表示 (stderr) のうち、`prefix` で始まる行の続き
pub(super) async fn resource_line(cli: &CliEnv, args: &[&str], prefix: &str) -> String {
    use clap::Parser as _;

    let argv = std::iter::once("resource")
        .chain(args.iter().copied())
        .chain(["--stage", "prod"]);
    let parsed = ResourceArgs::try_parse_from(argv).expect("args");
    let mut sink = crate::status::sink::Recorded::default();
    Box::pin(crate::resource::run(cli, parsed.command, &mut sink))
        .await
        .unwrap_or_else(|e| panic!("{args:?} が失敗した: {e:#}"));
    let stderr = sink.stderr();
    let line = stderr.lines().find(|line| line.starts_with(prefix));
    let line = line.unwrap_or_else(|| panic!("{prefix} の行が無い:\n{stderr}"));
    line[prefix.len()..].to_string()
}

/// `pocket resource container status --stage prod` の最後の行
async fn container_status(cli: &CliEnv) -> String {
    let line = resource_line(cli, &["container", "status"], "Container ").await;
    format!("Container {line}")
}

/// `container-template` の出力の hash (stack の `pocket:template_hash` の tag に入る値)
async fn template_hash(cli: &CliEnv) -> String {
    use sha2::Digest as _;

    let args = [
        "container-template",
        "--stage",
        "prod",
        "--container",
        "main",
    ];
    let out = ok(cli, &args).await;
    hex::encode(sha2::Sha256::digest(out.stdout.as_bytes()))[..16].to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_container_stack_create_and_update() {
    let body = "[container.main]\ndockerfile_path = \"Dockerfile\"\n";
    let managed = "\n[container.main.secrets.managed]\nSECRET_KEY = { type = \"password\" }\n";
    let prj = Project::new(&toml("stackprj", &format!("{body}{managed}")));
    let (secrets, cfn) = (FakeSecrets::new(), FakeCfn::new());
    // image は build 済み (status が `:prod` の image を見る)
    let ecr = Ecr::default();
    ecr.create_repository();
    ecr.put("prod", "manifest of prod");
    let cli = cli_with(&prj, &secrets, &cfn, &ecr.rules(), &[]);
    let name = "prod-stackprj-container-main";
    let target = ["--stage", "prod", "--container", "main"];

    ok(&cli, &[&["container-create"], &target[..]].concat()).await;
    assert_eq!(cfn.writes(), [format!("CreateStack {name}")]);
    assert_eq!(cfn.status(name).as_deref(), Some("CREATE_COMPLETE"));
    let created = cfn.tag(name, TEMPLATE_HASH_TAG).expect("tag");
    assert_eq!(created, template_hash(&cli).await);
    // secret は stack の前に用意されている (template が secret の場所を参照する)
    let keys: Vec<String> = secrets
        .sm()
        .into_keys()
        .chain(secrets.ssm().into_keys())
        .collect();
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert!(keys[0].contains("prod-stackprj-main-pocket"), "{keys:?}");
    assert_eq!(container_status(&cli).await, "Container is working!!!");

    // template が同じなら stack を更新しない
    cfn.clear_calls();
    ok(&cli, &[&["container-update"], &target[..]].concat()).await;
    assert_eq!(cfn.writes(), Vec::<String>::new());

    // 設定を変えると stack を更新し、タグの hash も変わる
    let policy = "arn:aws:iam::aws:policy/AmazonS3ReadOnlyAccess";
    let iam = format!("\n[container.main.iam]\nmanaged_policy_arns = [\"{policy}\"]\n");
    prj.write(
        "pocket.toml",
        &toml("stackprj", &format!("{body}{iam}{managed}")),
    );
    assert_eq!(
        container_status(&cli).await,
        "Container stack status: REQUIRE_UPDATE"
    );
    ok(&cli, &[&["container-update"], &target[..]].concat()).await;
    assert_eq!(cfn.writes(), [format!("UpdateStack {name}")]);
    let updated = cfn.tag(name, TEMPLATE_HASH_TAG).expect("tag");
    assert_ne!(updated, created);
    assert_eq!(updated, template_hash(&cli).await);
    assert!(cfn.body(name).unwrap().contains(policy));
    assert_eq!(container_status(&cli).await, "Container is working!!!");
}

/// function 1 つ分の (image の URI, 環境変数)
type Function = (String, BTreeMap<String, String>);

/// 環境変数と image を持つ Lambda の function (在るものだけ)
#[derive(Clone, Default)]
struct Lambda {
    /// function 名 → function
    functions: Arc<Mutex<BTreeMap<String, Function>>>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl Lambda {
    fn put(&self, name: &str, image_uri: &str, env: &[(&str, &str)]) {
        let env = env.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        let function = (image_uri.to_string(), env.collect());
        self.functions
            .lock()
            .unwrap()
            .insert(name.to_string(), function);
    }

    fn get(&self, name: &str) -> Function {
        self.functions.lock().unwrap()[name].clone()
    }

    /// 書き込みの記録 (`UpdateFunctionCode <name>` / `UpdateFunctionConfiguration <name>`)
    fn writes(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn rules(&self) -> Vec<Rule> {
        use aws_sdk_lambda::operation::get_function::{GetFunctionError, GetFunctionOutput};
        use aws_sdk_lambda::operation::get_function_configuration::{
            GetFunctionConfigurationError, GetFunctionConfigurationOutput,
        };
        use aws_sdk_lambda::operation::update_function_code::UpdateFunctionCodeOutput;
        use aws_sdk_lambda::operation::update_function_configuration::UpdateFunctionConfigurationOutput;
        use aws_sdk_lambda::types::error::ResourceNotFoundException;
        use aws_sdk_lambda::types::{
            EnvironmentResponse, FunctionConfiguration, LastUpdateStatus, State,
        };
        use aws_sdk_lambda::Client;

        let not_found = || {
            let meta = aws_sdk_lambda::error::ErrorMetadata::builder()
                .code("ResourceNotFoundException")
                .message("function not found")
                .build();
            ResourceNotFoundException::builder().meta(meta).build()
        };
        let environment = |env: &BTreeMap<String, String>| {
            let variables = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            EnvironmentResponse::builder()
                .set_variables(Some(variables))
                .build()
        };
        let lambda = self.clone();
        let get = mock!(Client::get_function).then_compute_response(move |input| {
            let name = input.function_name().expect("name");
            if !lambda.functions.lock().unwrap().contains_key(name) {
                return MockResponse::Error(GetFunctionError::ResourceNotFoundException(
                    not_found(),
                ));
            }
            // digest の URI の image だけが、その digest を CodeSha256 に持つ
            let (image_uri, _) = &lambda.functions.lock().unwrap()[name];
            let code_sha256 = match image_uri.split_once("@sha256:") {
                Some((_, hex)) => hex.to_string(),
                None => "sha".to_string(),
            };
            let configuration = FunctionConfiguration::builder()
                .function_name(name)
                .state(State::Active)
                .last_update_status(LastUpdateStatus::Successful)
                .code_sha256(code_sha256)
                .build();
            MockResponse::Output(
                GetFunctionOutput::builder()
                    .configuration(configuration)
                    .build(),
            )
        });
        let lambda = self.clone();
        let code = mock!(Client::update_function_code).then_compute_output(move |input| {
            let name = input.function_name().expect("name");
            let mut functions = lambda.functions.lock().unwrap();
            let function = functions.get_mut(name).expect("function");
            function.0 = input.image_uri().expect("image uri").to_string();
            lambda
                .calls
                .lock()
                .unwrap()
                .push(format!("UpdateFunctionCode {name}"));
            UpdateFunctionCodeOutput::builder()
                .function_name(name)
                .environment(environment(&function.1))
                .build()
        });
        let lambda = self.clone();
        let configuration =
            mock!(Client::get_function_configuration).then_compute_response(move |input| {
                let name = input.function_name().expect("name");
                let functions = lambda.functions.lock().unwrap();
                let Some(function) = functions.get(name) else {
                    return MockResponse::Error(
                        GetFunctionConfigurationError::ResourceNotFoundException(not_found()),
                    );
                };
                MockResponse::Output(
                    GetFunctionConfigurationOutput::builder()
                        .environment(environment(&function.1))
                        .state(State::Active)
                        .last_update_status(LastUpdateStatus::Successful)
                        .build(),
                )
            });
        let lambda = self.clone();
        let update =
            mock!(Client::update_function_configuration).then_compute_output(move |input| {
                let name = input.function_name().expect("name");
                let variables = input
                    .environment()
                    .and_then(|environment| environment.variables())
                    .expect("variables");
                let mut functions = lambda.functions.lock().unwrap();
                let function = functions.get_mut(name).expect("function");
                function.1 = variables
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let call = format!("UpdateFunctionConfiguration {name}");
                lambda.calls.lock().unwrap().push(call);
                UpdateFunctionConfigurationOutput::builder().build()
            });
        vec![get, code, configuration, update]
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_container_update_repairs_image_and_syncs_deploy_hash() {
    let body = "[container.main]\ndockerfile_path = \"Dockerfile\"\n\n\
                [container.main.handlers.wsgi]\ncommand = \"app.wsgi\"\n\n\
                [container.main.handlers.worker]\ncommand = \"app.worker\"\n";
    let prj = Project::new(&toml("lambdaprj", body));
    let (cfn, ecr, lambda) = (FakeCfn::new(), Ecr::default(), Lambda::default());
    let mut rules = ecr.rules();
    rules.extend(lambda.rules());
    let vars = [("DEPLOY_HASH", "newhash")];
    let cli = cli_with(&prj, &FakeSecrets::new(), &cfn, &rules, &vars);
    let (ctx, _) = load_context(&cli, "prod").expect("context");
    let container = ctx.container.get("main").expect("main");
    let wsgi = container
        .handlers
        .get("wsgi")
        .expect("wsgi")
        .function_name
        .clone();
    let uri = repository_uri(&container.ecr_name);

    ecr.create_repository();
    ecr.put("prod", "manifest of prod");
    // wsgi だけが在る (worker は「無いので飛ばす」経路)
    let old_env = [("DEPLOY_HASH", "oldhash"), ("KEEP", "1")];
    lambda.put(&wsgi, &format!("{uri}:old"), &old_env);
    // stack は最新と判定される印 (template の hash) を付けて置く
    let stack = "prod-lambdaprj-container-main";
    cfn.put(stack, "CREATE_COMPLETE", &template_hash(&cli).await, &[]);

    // template の ImageUri は、ECR の `:prod` の image の digest を持つ (tag ではない)
    let target = ["--stage", "prod", "--container", "main"];
    let template = ok(&cli, &[&["container-template"], &target[..]].concat()).await;
    let image = format!("/{}@{}\"", container.ecr_name, digest("manifest of prod"));
    assert_eq!(template.stdout.matches(&image).count(), 2, "{image}");
    assert!(!template
        .stdout
        .contains(&format!("{}:prod", container.ecr_name)));

    let args = ["container-update", "--stage", "prod", "--container", "main"];
    let out = ok(&cli, &args).await;
    assert!(
        out.stdout
            .contains("function worker was not found and skipped."),
        "{}",
        out.stdout
    );
    let updated = format!("lambda function {wsgi} was updated.");
    assert!(out.stdout.contains(&updated), "{}", out.stdout);
    let synced = "[wsgi] Lambda env DEPLOY_HASH を同期します (oldhash → newhash)";
    assert!(out.stderr.contains(synced), "{}", out.stderr);
    assert_eq!(cfn.writes(), Vec::<String>::new());
    let (image, env) = lambda.get(&wsgi);
    // stack の外で差し替えられた image は、ECR の `:prod` の image の digest へ戻す
    assert_eq!(image, format!("{uri}@{}", digest("manifest of prod")));
    let expected = [("DEPLOY_HASH", "newhash"), ("KEEP", "1")];
    let expected = expected.iter().map(|(k, v)| (k.to_string(), v.to_string()));
    assert_eq!(env, expected.collect());
    assert_eq!(
        lambda.writes(),
        [
            format!("UpdateFunctionCode {wsgi}"),
            format!("UpdateFunctionConfiguration {wsgi}"),
        ]
    );

    // 揃っていれば image も環境変数も触らない
    let out = ok(&cli, &args).await;
    assert_eq!(lambda.writes().len(), 2, "{:?}", lambda.writes());
    assert!(
        !out.stderr.contains("DEPLOY_HASH を同期します"),
        "{}",
        out.stderr
    );
    let configuration_updates = lambda
        .writes()
        .iter()
        .filter(|call| call.starts_with("UpdateFunctionConfiguration "))
        .count();
    assert_eq!(configuration_updates, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_container_delete_removes_stack_repository_and_secrets() {
    for store in ["sm", "ssm"] {
        let project = format!("delprj{store}");
        let body = format!(
            "[container.main]\ndockerfile_path = \"Dockerfile\"\n\n\
             [container.main.secrets]\nstore = \"{store}\"\n\n\
             [container.main.secrets.managed]\nSECRET_KEY = {{ type = \"password\" }}\n"
        );
        let prj = Project::new(&toml(&project, &body));
        let (secrets, cfn, ecr) = (FakeSecrets::new(), FakeCfn::new(), Ecr::default());
        let cli = cli_with(&prj, &secrets, &cfn, &ecr.rules(), &[]);
        let stack = format!("prod-{project}-container-main");
        let key = format!("prod-{project}-main-pocket");
        let repository = ecr_name(&cli);
        let target = ["--stage", "prod", "--container", "main"];
        ecr.create_repository();
        ecr.put("prod", "manifest of prod");
        ok(&cli, &[&["container-create"], &target[..]].concat()).await;
        assert!(cfn.exists(&stack));
        let secret_key = |secrets: &FakeSecrets| {
            let stored = stored(secrets, store);
            if store == "sm" {
                stored[&key]["prod"][&project]["SECRET_KEY"].clone()
            } else {
                stored[format!("/{key}/SECRET_KEY")].clone()
            }
        };
        let first = secret_key(&secrets);
        assert_eq!(first.as_str().map(str::len), Some(16), "{first}");

        cfn.clear_calls();
        secrets.clear_calls();
        ok(&cli, &[&["container-delete"], &target[..]].concat()).await;
        assert_eq!(cfn.writes(), [format!("DeleteStack {stack}")]);
        assert!(!cfn.exists(&stack));
        assert_eq!(ecr.deleted(), std::slice::from_ref(&repository));
        assert!(!ecr.exists());
        // SM は自分の entry を外してから secret を復旧期間つきで削除予約する (ほかの stage /
        // project の entry が無いとき)。SSM は parameter を消す
        let expected = if store == "sm" {
            vec![
                format!("PutSecretValue {key}"),
                format!("DeleteSecret {key} [30 days]"),
            ]
        } else {
            vec![format!("DeleteParameters /{key}/SECRET_KEY")]
        };
        assert_eq!(secrets.writes(), expected, "{store}");

        // 2 回目は消すものが無い
        cfn.clear_calls();
        secrets.clear_calls();
        ok(&cli, &[&["container-delete"], &target[..]].concat()).await;
        assert_eq!(cfn.writes(), Vec::<String>::new());
        assert_eq!(ecr.deleted().len(), 1);
        // SM の secret は、読むときに削除予約から復元される (中身は空のまま残る)
        let expected: &[String] = if store == "sm" {
            &[format!("RestoreSecret {key}")]
        } else {
            &[]
        };
        assert_eq!(secrets.writes(), expected, "{store}");

        // 消した後に用意し直すと、新しい値が入る
        ok(&cli, &["secrets", "--stage", "prod"]).await;
        let second = secret_key(&secrets);
        assert_eq!(second.as_str().map(str::len), Some(16), "{second}");
        assert_ne!(second, first);
    }
}

/// `pocket resource container destroy --with-secrets` は、専用の origin verify の secret を持つ
/// container store と、専用にする前の値が残る共有の store の両方を空にする
#[tokio::test(flavor = "multi_thread")]
async fn test_container_destroy_deletes_dedicated_origin_verify_secret() {
    use aws_sdk_cloudwatchlogs::operation::delete_log_group::DeleteLogGroupOutput;

    let body = "[s3]\n\n[container.main]\ndockerfile_path = \"Dockerfile\"\nbuild = \"docker\"\n\n\
                [container.main.secrets]\nstore = \"ssm\"\n\n\
                [container.main.handlers.wsgi]\ncommand = \"app.wsgi\"\napigateway = {}\n\n\
                [cloudfront.web]\ndedicated_origin_verify_secret = true\n\
                routes = [{ is_default = true, type = \"lambda\", handler = \"main.wsgi\" }]\n";
    let prj = Project::new(&toml("dedprj", body));
    let (secrets, ecr, iam) = (FakeSecrets::new(), Ecr::default(), Iam::default());
    let own = "/prod-dedprj-main-pocket/POCKET_ORIGIN_VERIFY_SECRET";
    let shared = "/prod-dedprj-pocket/POCKET_ORIGIN_VERIFY_SECRET";
    let other = "/prod-otherprj-pocket/POCKET_ORIGIN_VERIFY_SECRET";
    for name in [own, shared, other] {
        secrets.put_ssm(name, "value");
    }
    let mut rules = vec![mock!(aws_sdk_cloudwatchlogs::Client::delete_log_group)
        .then_output(|| DeleteLogGroupOutput::builder().build())];
    rules.extend(codebuild_absent());
    rules.extend(iam.rules());
    rules.extend(ecr.rules());
    let cli = cli_with(&prj, &secrets, &FakeCfn::new(), &rules, &[]);
    let mut sink = Recorded::default();
    Box::pin(crate::deploy::destroy_run::destroy_containers(
        &cli, "prod", None, true, true, &mut sink,
    ))
    .await
    .unwrap_or_else(|e| panic!("削除が失敗した: {e:#}\n{}", sink.stderr()));
    let left: Vec<String> = secrets.ssm().into_keys().collect();
    assert_eq!(left, [other]);
}

/// CodeBuild の project が無い
fn codebuild_absent() -> Option<Rule> {
    use aws_sdk_codebuild::operation::batch_get_projects::BatchGetProjectsOutput;
    Some(
        mock!(aws_sdk_codebuild::Client::batch_get_projects)
            .then_output(|| BatchGetProjectsOutput::builder().build()),
    )
}

// ---- CodeBuild の log group の削除 ----

/// `pocket resource container destroy` の 1 回分の前提 (在るもの) と、消す対象
struct CodeBuildCase {
    project: bool,
    role: bool,
    log_group: bool,
    container: Option<&'static str>,
}

/// [`destroy_with_codebuild`] の結果
struct CodeBuildDestroyed {
    /// CodeBuild が build のときに作る log group の名前
    log_group: String,
    output: String,
    /// DeleteLogGroup が受けた名前 (受けた順)
    log_group_deletes: Vec<String>,
    log_group_calls: usize,
    project_lookups: usize,
    /// DeleteProject が受けた名前
    project_deletes: Vec<String>,
    project_delete_calls: usize,
    iam_calls: Vec<String>,
}

/// build = codebuild の container `main` (handler は `wsgi`) を、入口
/// (`destroy_run::destroy_containers`) から消す。stack と ECR は無い状態から始める
async fn destroy_with_codebuild(case: CodeBuildCase) -> CodeBuildDestroyed {
    use aws_sdk_cloudwatchlogs::operation::delete_log_group::{
        DeleteLogGroupError, DeleteLogGroupOutput,
    };
    use aws_sdk_cloudwatchlogs::types::error::ResourceNotFoundException;
    use aws_sdk_codebuild::operation::batch_get_projects::BatchGetProjectsOutput;
    use aws_sdk_codebuild::operation::delete_project::DeleteProjectOutput;

    let body = "[container.main]\ndockerfile_path = \"Dockerfile\"\nbuild = \"codebuild\"\n\n\
                [container.main.handlers.wsgi]\ncommand = \"app.wsgi\"\n";
    let prj = Project::new(&toml("cbprj", body));
    let (iam, ecr) = (Iam::default(), Ecr::default());
    if case.role {
        iam.state.lock().unwrap().trust = Some(json!({}));
    }

    let exists = case.project;
    let lookup =
        mock!(aws_sdk_codebuild::Client::batch_get_projects).then_compute_output(move |input| {
            let found = exists.then(|| {
                aws_sdk_codebuild::types::Project::builder()
                    .name(&input.names()[0])
                    .build()
            });
            BatchGetProjectsOutput::builder()
                .set_projects(Some(found.into_iter().collect()))
                .build()
        });
    let project_deletes = Arc::new(Mutex::new(Vec::new()));
    let record = project_deletes.clone();
    let delete_project =
        mock!(aws_sdk_codebuild::Client::delete_project).then_compute_output(move |input| {
            let name = input.name().expect("name").to_string();
            record.lock().unwrap().push(name);
            DeleteProjectOutput::builder().build()
        });
    // 在る log group は、CodeBuild のものだけ (handler の log group は無い)
    let log_group_deletes = Arc::new(Mutex::new(Vec::new()));
    let record = log_group_deletes.clone();
    let codebuild_log_group = case.log_group;
    let delete_log_group = mock!(aws_sdk_cloudwatchlogs::Client::delete_log_group)
        .then_compute_response(move |input| {
            let name = input.log_group_name().expect("name").to_string();
            let found = codebuild_log_group && name.starts_with("/aws/codebuild/");
            record.lock().unwrap().push(name);
            if found {
                return MockResponse::Output(DeleteLogGroupOutput::builder().build());
            }
            let meta = aws_sdk_cloudwatchlogs::error::ErrorMetadata::builder()
                .code("ResourceNotFoundException")
                .message("log group not found")
                .build();
            MockResponse::Error(DeleteLogGroupError::ResourceNotFoundException(
                ResourceNotFoundException::builder().meta(meta).build(),
            ))
        });

    let mut rules = vec![
        lookup.clone(),
        delete_project.clone(),
        delete_log_group.clone(),
    ];
    rules.extend(iam.rules());
    rules.extend(ecr.rules());
    let cli = cli_with(&prj, &FakeSecrets::new(), &FakeCfn::new(), &rules, &[]);
    let (ctx, _) = load_context(&cli, "prod").expect("context");
    let prefix = crate::deploy::migrations::resource_prefix(&ctx).expect("prefix");
    let names = crate::image_build::codebuild::Names::new(&prefix, false, "");
    assert!(names.project.contains("cbprj"), "{}", names.project);

    let mut sink = Recorded::default();
    Box::pin(crate::deploy::destroy_run::destroy_containers(
        &cli,
        "prod",
        case.container,
        false,
        true,
        &mut sink,
    ))
    .await
    .unwrap_or_else(|e| panic!("削除が失敗した: {e:#}\n{}", sink.stderr()));
    let deleted_projects = project_deletes.lock().unwrap().clone();
    let deleted_log_groups = log_group_deletes.lock().unwrap().clone();
    CodeBuildDestroyed {
        log_group: format!("/aws/codebuild/{}", names.project),
        output: format!("{}{}", sink.stdout(), sink.stderr()),
        log_group_deletes: deleted_log_groups,
        log_group_calls: delete_log_group.num_calls(),
        project_lookups: lookup.num_calls(),
        project_deletes: deleted_projects,
        project_delete_calls: delete_project.num_calls(),
        iam_calls: iam.calls(),
    }
}

/// `names` のうち、CodeBuild の log group の名前
fn codebuild_log_groups(names: &[String]) -> Vec<&String> {
    let prefix = "/aws/codebuild/";
    names.iter().filter(|n| n.starts_with(prefix)).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_container_destroy_deletes_codebuild_log_group() {
    let done = destroy_with_codebuild(CodeBuildCase {
        project: true,
        role: true,
        log_group: true,
        container: None,
    })
    .await;
    let project = done.log_group.trim_start_matches("/aws/codebuild/");
    assert_eq!(done.project_deletes, [project]);
    assert_eq!(done.project_delete_calls, 1);
    let role = format!("DeleteRole {project}-role");
    assert_eq!(done.iam_calls, [role]);
    // 旧命名の handler・CodeBuild・handler の順に 1 回ずつ
    assert_eq!(done.log_group_calls, 3, "{:?}", done.log_group_deletes);
    assert_eq!(done.log_group_deletes[1], done.log_group);
    assert_eq!(
        codebuild_log_groups(&done.log_group_deletes),
        [&done.log_group]
    );
    let line = format!("Deleted log group: {}", done.log_group);
    assert_eq!(done.output.matches(&line).count(), 1, "{}", done.output);
    let deleted_at = done.output.find("CodeBuild resources were deleted.");
    assert!(deleted_at.expect("CodeBuild の削除の表示") < done.output.find(&line).unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_container_destroy_deletes_leftover_codebuild_log_group() {
    // 前の版の destroy の後: project も role も無く、log group だけが残っている
    let done = destroy_with_codebuild(CodeBuildCase {
        project: false,
        role: false,
        log_group: true,
        container: None,
    })
    .await;
    assert_eq!(done.project_delete_calls, 0);
    assert_eq!(done.iam_calls, Vec::<String>::new());
    assert_eq!(done.log_group_calls, 3, "{:?}", done.log_group_deletes);
    assert_eq!(
        codebuild_log_groups(&done.log_group_deletes),
        [&done.log_group]
    );
    let line = format!("Deleted log group: {}", done.log_group);
    assert_eq!(done.output.matches(&line).count(), 1, "{}", done.output);
    assert!(!done.output.contains("CodeBuild resources were deleted."));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_container_destroy_passes_when_codebuild_log_group_is_missing() {
    let done = destroy_with_codebuild(CodeBuildCase {
        project: false,
        role: false,
        log_group: false,
        container: None,
    })
    .await;
    assert_eq!(done.project_delete_calls, 0);
    // 在否を先に調べず、削除を 1 回だけ試みる (無ければ表示しない)
    assert_eq!(
        codebuild_log_groups(&done.log_group_deletes),
        [&done.log_group]
    );
    assert!(
        !done.output.contains("Deleted log group:"),
        "{}",
        done.output
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_single_container_destroy_keeps_codebuild_log_group() {
    let done = destroy_with_codebuild(CodeBuildCase {
        project: true,
        role: true,
        log_group: true,
        container: Some("main"),
    })
    .await;
    // CodeBuild は他の container と共有なので、project・role・log group に触らない
    assert_eq!(done.project_lookups, 0);
    assert_eq!(done.project_delete_calls, 0);
    assert_eq!(done.iam_calls, Vec::<String>::new());
    // handler の log group だけ
    assert_eq!(done.log_group_calls, 1, "{:?}", done.log_group_deletes);
    assert!(done.log_group_deletes[0].starts_with("/aws/lambda/"));
    assert!(codebuild_log_groups(&done.log_group_deletes).is_empty());
    assert!(!done.output.contains("/aws/codebuild/"), "{}", done.output);
}
