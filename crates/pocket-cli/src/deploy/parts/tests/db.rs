//! vpc (EFS) / backup / rds の部品。
//!
//! EFS と backup は部品の入口 (`deploy-parts vpc-init` / `backup-post`) から通す。RDS は
//! security group の操作が EC2 (署名した HTTP。`ec2.rs` の単体テストが見る) を通るので、
//! [`RdsDeploy`] を、security group だけを差し替えた [`AwsRds`] で動かす ([`NoEc2`])。
//! 手順の分岐は `deploy::rds` / `deploy::backup` / `deploy::efs` の単体テストにあり、ここで
//! 見るのは AWS の API の呼び方 (引数・エラーの読み方) と、store に置く認証情報の形

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use aws_smithy_mocks::{mock, MockResponse, Rule};
use serde_json::{json, Map, Value as Json};

use super::container::{caller_identity, toml, Iam};
use super::{fail, ok};
use crate::cli_env::CliEnv;
use crate::context::load_context;
use crate::deploy::rds::{AwsRds, RdsAws, RdsDeploy, RdsWaits};
use crate::deploy::stacks::AwsStacks;
use crate::deploy::stored_value::AwsStoredValues;
use crate::stack::testing::{read_json, repo_root};
use crate::status::rds::ClusterState;
use crate::status::sink::Recorded;
use crate::testing::cfn::FakeCfn;
use crate::testing::secrets::FakeSecrets;
use crate::testing::{mock_sdk, Project};

const ACCOUNT: &str = "123456789012";

fn cli(prj: &Project, rules: &[Rule]) -> CliEnv {
    let mut all = rules.to_vec();
    all.push(caller_identity());
    prj.cli(mock_sdk(&all.iter().collect::<Vec<_>>()))
}

// ---- EFS ----

#[derive(Clone, Debug, PartialEq)]
struct FileSystem {
    id: String,
    name: String,
    encrypted: bool,
    backup: bool,
    policies: Vec<Json>,
}

/// file system の一覧と lifecycle の設定を持つ EFS
#[derive(Clone, Default)]
struct Efs {
    systems: Arc<Mutex<Vec<FileSystem>>>,
    calls: Arc<Mutex<Vec<String>>>,
}

fn python_policies() -> Vec<Json> {
    vec![
        json!({"TransitionToIA": "AFTER_30_DAYS"}),
        json!({"TransitionToPrimaryStorageClass": "AFTER_1_ACCESS"}),
    ]
}

impl Efs {
    fn systems(&self) -> Vec<FileSystem> {
        self.systems.lock().unwrap().clone()
    }

    /// 書き込みの記録 (`CreateFileSystem <name>` / `PutLifecycleConfiguration <id>`)
    fn writes(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn rules(&self) -> Vec<Rule> {
        use aws_sdk_efs::operation::create_file_system::CreateFileSystemOutput;
        use aws_sdk_efs::operation::describe_file_systems::DescribeFileSystemsOutput;
        use aws_sdk_efs::operation::describe_lifecycle_configuration::DescribeLifecycleConfigurationOutput;
        use aws_sdk_efs::operation::put_lifecycle_configuration::PutLifecycleConfigurationOutput;
        use aws_sdk_efs::types::{
            FileSystemDescription, FileSystemSize, LifeCycleState, LifecyclePolicy,
            PerformanceMode, Tag, TransitionToIaRules, TransitionToPrimaryStorageClassRules,
        };
        use aws_sdk_efs::Client;

        let efs = self.clone();
        let describe = mock!(Client::describe_file_systems).then_compute_output(move |_| {
            let systems = efs.systems.lock().unwrap();
            let described = systems.iter().map(|fs| {
                let size = FileSystemSize::builder().value(0).build();
                FileSystemDescription::builder()
                    .owner_id(ACCOUNT)
                    .creation_token("token")
                    .file_system_id(&fs.id)
                    .creation_time(aws_sdk_efs::primitives::DateTime::from_secs(0))
                    .life_cycle_state(LifeCycleState::Available)
                    .number_of_mount_targets(0)
                    .size_in_bytes(size)
                    .performance_mode(PerformanceMode::GeneralPurpose)
                    .tags(
                        Tag::builder()
                            .key("Name")
                            .value(&fs.name)
                            .build()
                            .expect("tag"),
                    )
                    .build()
                    .expect("file system")
            });
            DescribeFileSystemsOutput::builder()
                .set_file_systems(Some(described.collect()))
                .build()
        });
        let efs = self.clone();
        let create = mock!(Client::create_file_system).then_compute_output(move |input| {
            let name = input
                .tags()
                .iter()
                .find(|tag| tag.key() == "Name")
                .map(|tag| tag.value().to_string())
                .expect("Name tag");
            // 同じ token の作り直しは同じ file system になる。毎回違う token を渡す
            assert_eq!(input.creation_token().map(str::len), Some(32));
            let mut systems = efs.systems.lock().unwrap();
            let id = format!("fs-{:08}", systems.len() + 1);
            systems.push(FileSystem {
                id: id.clone(),
                name: name.clone(),
                encrypted: input.encrypted() == Some(true),
                backup: input.backup() == Some(true),
                policies: Vec::new(),
            });
            efs.calls
                .lock()
                .unwrap()
                .push(format!("CreateFileSystem {name}"));
            let size = FileSystemSize::builder().value(0).build();
            CreateFileSystemOutput::builder()
                .owner_id(ACCOUNT)
                .creation_token("token")
                .file_system_id(id)
                .creation_time(aws_sdk_efs::primitives::DateTime::from_secs(0))
                .life_cycle_state(LifeCycleState::Creating)
                .number_of_mount_targets(0)
                .size_in_bytes(size)
                .performance_mode(PerformanceMode::GeneralPurpose)
                .set_tags(Some(input.tags().to_vec()))
                .build()
                .expect("file system")
        });
        let efs = self.clone();
        let policies =
            mock!(Client::describe_lifecycle_configuration).then_compute_output(move |input| {
                let id = input.file_system_id().expect("id");
                let systems = efs.systems.lock().unwrap();
                let fs = systems.iter().find(|fs| fs.id == id).expect("file system");
                let built = fs.policies.iter().map(|policy| {
                    let ia = policy["TransitionToIA"].as_str();
                    let primary = policy["TransitionToPrimaryStorageClass"].as_str();
                    LifecyclePolicy::builder()
                        .set_transition_to_ia(ia.map(TransitionToIaRules::from))
                        .set_transition_to_primary_storage_class(
                            primary.map(TransitionToPrimaryStorageClassRules::from),
                        )
                        .build()
                });
                DescribeLifecycleConfigurationOutput::builder()
                    .set_lifecycle_policies(Some(built.collect()))
                    .build()
            });
        let efs = self.clone();
        let put = mock!(Client::put_lifecycle_configuration).then_compute_output(move |input| {
            let id = input.file_system_id().expect("id");
            let mut systems = efs.systems.lock().unwrap();
            let fs = systems
                .iter_mut()
                .find(|fs| fs.id == id)
                .expect("file system");
            fs.policies = input
                .lifecycle_policies()
                .iter()
                .map(|policy| {
                    let mut item = Map::new();
                    if let Some(rule) = policy.transition_to_ia() {
                        item.insert("TransitionToIA".to_string(), json!(rule.as_str()));
                    }
                    if let Some(rule) = policy.transition_to_primary_storage_class() {
                        let key = "TransitionToPrimaryStorageClass".to_string();
                        item.insert(key, json!(rule.as_str()));
                    }
                    Json::Object(item)
                })
                .collect();
            efs.calls
                .lock()
                .unwrap()
                .push(format!("PutLifecycleConfiguration {id}"));
            PutLifecycleConfigurationOutput::builder().build()
        });
        vec![describe, create, policies, put]
    }
}

fn efs_toml(project: &str) -> String {
    let body = format!(
        "[vpc]\nref = \"{project}\"\nzone_suffixes = [\"a\"]\nefs = {{}}\n\n\
         [container.main]\ndockerfile_path = \"Dockerfile\"\n"
    );
    toml(project, &body)
}

#[tokio::test(flavor = "multi_thread")]
async fn test_efs_is_created_once() {
    let prj = Project::new(&efs_toml("efsrs"));
    let efs = Efs::default();
    let cli = cli(&prj, &efs.rules());

    ok(&cli, &["vpc-init", "--stage", "prod"]).await;
    // 暗号化・自動 backup つきで作り、lifecycle の設定を入れる
    let created = efs.systems();
    assert_eq!(created.len(), 1);
    let fs = &created[0];
    assert!(fs.name.starts_with("efsrs"), "{}", fs.name);
    assert!(fs.encrypted && fs.backup, "{fs:?}");
    assert_eq!(fs.policies, python_policies());
    assert_eq!(
        efs.writes(),
        [
            format!("CreateFileSystem {}", fs.name),
            format!("PutLifecycleConfiguration {}", fs.id),
        ]
    );

    // 2 回目は作らない
    ok(&cli, &["vpc-init", "--stage", "prod"]).await;
    assert_eq!(efs.systems(), created);
    assert_eq!(efs.writes().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_efs_created_by_python_is_left_alone() {
    let prj = Project::new(&efs_toml("efspy"));
    let efs = Efs::default();
    // Python 版 CLI が作る EFS (Name タグ・暗号化・backup・lifecycle)
    let python = FileSystem {
        id: "fs-python".to_string(),
        name: "efspy-pocket".to_string(),
        encrypted: true,
        backup: true,
        policies: python_policies(),
    };
    efs.systems.lock().unwrap().push(python.clone());

    ok(&cli(&prj, &efs.rules()), &["vpc-init", "--stage", "prod"]).await;
    assert_eq!(efs.systems(), [python]);
    assert_eq!(efs.writes(), Vec::<String>::new());
}

// ---- RDS の API ----

const ENDPOINT: &str = "prod-rds.cluster-abc.ap-southeast-1.rds.amazonaws.com";

#[derive(Clone, Debug, PartialEq)]
struct Cluster {
    identifier: String,
    min_capacity: Option<f64>,
    max_capacity: Option<f64>,
    retention: Option<i32>,
    /// AWS 管理のパスワード (`ManageMasterUserPassword`)
    managed_password: bool,
    password: Option<String>,
    database: Option<String>,
    username: Option<String>,
    subnet_group: Option<String>,
    security_groups: Vec<String>,
}

#[derive(Default)]
struct RdsState {
    cluster: Option<Cluster>,
    instance: Option<String>,
    /// subnet group の名前 → subnet の id
    subnet_groups: BTreeMap<String, Vec<String>>,
    calls: Vec<String>,
}

/// cluster / instance / subnet group を持つ RDS。作成・変更の直後から available になる
#[derive(Clone, Default)]
struct Rds {
    state: Arc<Mutex<RdsState>>,
}

fn rds_meta(code: &str) -> aws_sdk_rds::error::ErrorMetadata {
    aws_sdk_rds::error::ErrorMetadata::builder()
        .code(code)
        .message(code)
        .build()
}

impl Rds {
    fn cluster(&self) -> Option<Cluster> {
        self.state.lock().unwrap().cluster.clone()
    }

    /// 書き込みの記録 (`CreateDBCluster <id>` 等) を、呼ばれた順に返す
    fn writes(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    fn clear_calls(&self) {
        self.state.lock().unwrap().calls.clear();
    }

    fn rules(&self) -> Vec<Rule> {
        use aws_sdk_rds::operation::create_db_cluster::CreateDbClusterOutput;
        use aws_sdk_rds::operation::create_db_instance::CreateDbInstanceOutput;
        use aws_sdk_rds::operation::create_db_subnet_group::{
            CreateDBSubnetGroupError, CreateDbSubnetGroupOutput,
        };
        use aws_sdk_rds::operation::delete_db_cluster::DeleteDbClusterOutput;
        use aws_sdk_rds::operation::delete_db_instance::DeleteDbInstanceOutput;
        use aws_sdk_rds::operation::delete_db_subnet_group::{
            DeleteDBSubnetGroupError, DeleteDbSubnetGroupOutput,
        };
        use aws_sdk_rds::operation::describe_db_clusters::{
            DescribeDBClustersError, DescribeDbClustersOutput,
        };
        use aws_sdk_rds::operation::describe_db_instances::{
            DescribeDBInstancesError, DescribeDbInstancesOutput,
        };
        use aws_sdk_rds::operation::modify_db_cluster::ModifyDbClusterOutput;
        use aws_sdk_rds::types::error::{
            DbClusterNotFoundFault, DbInstanceNotFoundFault, DbSubnetGroupAlreadyExistsFault,
            DbSubnetGroupNotFoundFault,
        };
        use aws_sdk_rds::types::{
            DbCluster, DbInstance, MasterUserSecret, ServerlessV2ScalingConfigurationInfo,
        };
        use aws_sdk_rds::Client;

        let rds = self.clone();
        let clusters = mock!(Client::describe_db_clusters).then_compute_response(move |input| {
            let state = rds.state.lock().unwrap();
            let id = input.db_cluster_identifier().expect("identifier");
            let Some(cluster) = state.cluster.as_ref().filter(|c| c.identifier == id) else {
                return MockResponse::Error(DescribeDBClustersError::DbClusterNotFoundFault(
                    DbClusterNotFoundFault::builder()
                        .meta(rds_meta("DBClusterNotFoundFault"))
                        .build(),
                ));
            };
            let scaling = ServerlessV2ScalingConfigurationInfo::builder()
                .set_min_capacity(cluster.min_capacity)
                .set_max_capacity(cluster.max_capacity)
                .build();
            let secret = cluster.managed_password.then(|| {
                let arn = format!("arn:aws:secretsmanager:region:{ACCOUNT}:secret:rds!cluster");
                MasterUserSecret::builder().secret_arn(arn).build()
            });
            let described = DbCluster::builder()
                .db_cluster_identifier(id)
                .status("available")
                .serverless_v2_scaling_configuration(scaling)
                .set_backup_retention_period(cluster.retention)
                .set_master_user_secret(secret)
                .endpoint(ENDPOINT)
                .port(5432)
                .db_cluster_arn(format!("arn:aws:rds:region:{ACCOUNT}:cluster:{id}"))
                .engine_version("16.6")
                .build();
            MockResponse::Output(
                DescribeDbClustersOutput::builder()
                    .db_clusters(described)
                    .build(),
            )
        });
        let rds = self.clone();
        let instances = mock!(Client::describe_db_instances).then_compute_response(move |input| {
            let state = rds.state.lock().unwrap();
            let id = input.db_instance_identifier().expect("identifier");
            if state.instance.as_deref() != Some(id) {
                // API が返す code は `DBInstanceNotFound` (model 上の名前は末尾に Fault)
                return MockResponse::Error(DescribeDBInstancesError::DbInstanceNotFoundFault(
                    DbInstanceNotFoundFault::builder()
                        .meta(rds_meta("DBInstanceNotFound"))
                        .build(),
                ));
            }
            let instance = DbInstance::builder()
                .db_instance_identifier(id)
                .db_instance_status("available")
                .build();
            MockResponse::Output(
                DescribeDbInstancesOutput::builder()
                    .db_instances(instance)
                    .build(),
            )
        });
        let rds = self.clone();
        let subnet_group =
            mock!(Client::create_db_subnet_group).then_compute_response(move |input| {
                let name = input.db_subnet_group_name().expect("name");
                let mut state = rds.state.lock().unwrap();
                if state.subnet_groups.contains_key(name) {
                    return MockResponse::Error(
                        CreateDBSubnetGroupError::DbSubnetGroupAlreadyExistsFault(
                            DbSubnetGroupAlreadyExistsFault::builder()
                                .meta(rds_meta("DBSubnetGroupAlreadyExists"))
                                .build(),
                        ),
                    );
                }
                let subnets = input.subnet_ids().to_vec();
                state.subnet_groups.insert(name.to_string(), subnets);
                state.calls.push(format!("CreateDBSubnetGroup {name}"));
                MockResponse::Output(CreateDbSubnetGroupOutput::builder().build())
            });
        let rds = self.clone();
        let delete_subnet_group =
            mock!(Client::delete_db_subnet_group).then_compute_response(move |input| {
                let name = input.db_subnet_group_name().expect("name");
                let mut state = rds.state.lock().unwrap();
                if state.subnet_groups.remove(name).is_none() {
                    return MockResponse::Error(
                        DeleteDBSubnetGroupError::DbSubnetGroupNotFoundFault(
                            DbSubnetGroupNotFoundFault::builder()
                                .meta(rds_meta("DBSubnetGroupNotFoundFault"))
                                .build(),
                        ),
                    );
                }
                state.calls.push(format!("DeleteDBSubnetGroup {name}"));
                MockResponse::Output(DeleteDbSubnetGroupOutput::builder().build())
            });
        let rds = self.clone();
        let create = mock!(Client::create_db_cluster).then_compute_output(move |input| {
            let id = input.db_cluster_identifier().expect("identifier");
            let mut state = rds.state.lock().unwrap();
            assert!(state.cluster.is_none(), "{id} は既に在る");
            assert_eq!(input.engine(), Some("aurora-postgresql"));
            assert_eq!(input.engine_mode(), Some("provisioned"));
            let scaling = input.serverless_v2_scaling_configuration();
            state.cluster = Some(Cluster {
                identifier: id.to_string(),
                min_capacity: scaling.and_then(|s| s.min_capacity()),
                max_capacity: scaling.and_then(|s| s.max_capacity()),
                retention: input.backup_retention_period(),
                managed_password: input.manage_master_user_password() == Some(true),
                password: input.master_user_password().map(str::to_string),
                database: input.database_name().map(str::to_string),
                username: input.master_username().map(str::to_string),
                subnet_group: input.db_subnet_group_name().map(str::to_string),
                security_groups: input.vpc_security_group_ids().to_vec(),
            });
            state.calls.push(format!("CreateDBCluster {id}"));
            CreateDbClusterOutput::builder().build()
        });
        let rds = self.clone();
        let create_instance = mock!(Client::create_db_instance).then_compute_output(move |input| {
            let id = input.db_instance_identifier().expect("identifier");
            let mut state = rds.state.lock().unwrap();
            let cluster = state.cluster.as_ref().expect("cluster").identifier.clone();
            assert_eq!(input.db_cluster_identifier(), Some(cluster.as_str()));
            assert_eq!(input.db_instance_class(), Some("db.serverless"));
            assert_eq!(input.engine(), Some("aurora-postgresql"));
            state.instance = Some(id.to_string());
            state.calls.push(format!("CreateDBInstance {id}"));
            CreateDbInstanceOutput::builder().build()
        });
        let rds = self.clone();
        let modify = mock!(Client::modify_db_cluster).then_compute_output(move |input| {
            let id = input.db_cluster_identifier().expect("identifier");
            let mut state = rds.state.lock().unwrap();
            let cluster = state.cluster.as_mut().expect("cluster");
            assert_eq!(input.apply_immediately(), Some(true));
            let mut changed = Vec::new();
            if let Some(scaling) = input.serverless_v2_scaling_configuration() {
                cluster.min_capacity = scaling.min_capacity();
                cluster.max_capacity = scaling.max_capacity();
                changed.push("scaling");
            }
            if let Some(days) = input.backup_retention_period() {
                cluster.retention = Some(days);
                changed.push("retention");
            }
            if let Some(managed) = input.manage_master_user_password() {
                cluster.managed_password = managed;
                changed.push("managed_password");
            }
            if let Some(password) = input.master_user_password() {
                cluster.password = Some(password.to_string());
                changed.push("password");
            }
            let call = format!("ModifyDBCluster {id} [{}]", changed.join(","));
            state.calls.push(call);
            ModifyDbClusterOutput::builder().build()
        });
        let rds = self.clone();
        let delete_instance = mock!(Client::delete_db_instance).then_compute_output(move |input| {
            let id = input.db_instance_identifier().expect("identifier");
            let mut state = rds.state.lock().unwrap();
            assert_eq!(state.instance.take().as_deref(), Some(id));
            state.calls.push(format!("DeleteDBInstance {id}"));
            DeleteDbInstanceOutput::builder().build()
        });
        let rds = self.clone();
        let delete = mock!(Client::delete_db_cluster).then_compute_output(move |input| {
            let id = input.db_cluster_identifier().expect("identifier");
            let mut state = rds.state.lock().unwrap();
            // 消す前に snapshot を残す
            assert_eq!(input.skip_final_snapshot(), Some(false));
            let snapshot = input.final_db_snapshot_identifier().expect("snapshot");
            assert!(snapshot.starts_with(&format!("{id}-final-")), "{snapshot}");
            assert!(state.instance.is_none(), "instance が残っている");
            state.cluster = None;
            state.calls.push(format!("DeleteDBCluster {id}"));
            DeleteDbClusterOutput::builder().build()
        });
        vec![
            clusters,
            instances,
            subnet_group,
            delete_subnet_group,
            create,
            create_instance,
            modify,
            delete_instance,
            delete,
        ]
    }
}

/// security group (EC2) だけを手元の状態に差し替えた [`AwsRds`]
struct NoEc2<'a> {
    aws: AwsRds<'a>,
    group: RefCell<Option<String>>,
}

impl RdsAws for NoEc2<'_> {
    async fn cluster(&self, identifier: &str) -> anyhow::Result<Option<ClusterState>> {
        self.aws.cluster(identifier).await
    }

    async fn instance_status(&self, identifier: &str) -> anyhow::Result<Option<String>> {
        self.aws.instance_status(identifier).await
    }

    async fn create_subnet_group(&self, args: &Json) -> anyhow::Result<bool> {
        self.aws.create_subnet_group(args).await
    }

    async fn delete_subnet_group(&self, name: &str) -> anyhow::Result<bool> {
        self.aws.delete_subnet_group(name).await
    }

    async fn security_group_id(&self, _name: &str) -> anyhow::Result<Option<String>> {
        Ok(self.group.borrow().clone())
    }

    async fn create_security_group(&self, _args: &Json) -> anyhow::Result<String> {
        *self.group.borrow_mut() = Some("sg-rds".to_string());
        Ok("sg-rds".to_string())
    }

    async fn delete_security_group(&self, _group_id: &str) -> anyhow::Result<()> {
        *self.group.borrow_mut() = None;
        Ok(())
    }

    async fn create_cluster(&self, args: &Json) -> anyhow::Result<()> {
        self.aws.create_cluster(args).await
    }

    async fn restore_cluster(&self, args: &Json) -> anyhow::Result<()> {
        self.aws.restore_cluster(args).await
    }

    async fn create_instance(&self, args: &Json) -> anyhow::Result<()> {
        self.aws.create_instance(args).await
    }

    async fn modify_cluster(&self, args: &Json) -> anyhow::Result<()> {
        self.aws.modify_cluster(args).await
    }

    async fn delete_instance(&self, identifier: &str) -> anyhow::Result<()> {
        self.aws.delete_instance(identifier).await
    }

    async fn delete_cluster(&self, identifier: &str, final_snapshot: &str) -> anyhow::Result<()> {
        self.aws.delete_cluster(identifier, final_snapshot).await
    }

    async fn static_secret_arn(&self, name: &str) -> anyhow::Result<Option<String>> {
        self.aws.static_secret_arn(name).await
    }

    async fn ssm_parameter_exists(&self, name: &str) -> anyhow::Result<bool> {
        self.aws.ssm_parameter_exists(name).await
    }

    async fn rotation_rules(&self, secret_arn: &str) -> anyhow::Result<Map<String, Json>> {
        self.aws.rotation_rules(secret_arn).await
    }

    async fn rotate_secret(
        &self,
        secret_arn: &str,
        rules: &Map<String, Json>,
    ) -> anyhow::Result<()> {
        self.aws.rotate_secret(secret_arn, rules).await
    }
}

/// RDS の手順 1 つ
#[derive(Clone, Copy)]
enum Op {
    Create,
    Update,
    Delete,
}

/// RDS のテスト 1 件分の AWS (RDS・secret の store・VPC の stack・security group)
struct RdsEnv {
    prj: Project,
    rds: Rds,
    secrets: FakeSecrets,
    cfn: FakeCfn,
    /// security group の id (在るときだけ)
    group: RefCell<Option<String>>,
}

const RDS_TOML: &str = "[vpc]\nref = \"{project}\"\nzone_suffixes = [\"a\", \"c\"]\n\n\
                        [container.main]\ndockerfile_path = \"Dockerfile\"\n\n[rds]\n";

impl RdsEnv {
    fn new(project: &str, rds_body: &str) -> Self {
        let env = Self {
            prj: Project::new(""),
            rds: Rds::default(),
            secrets: FakeSecrets::new(),
            cfn: FakeCfn::new(),
            group: RefCell::new(None),
        };
        env.write(project, rds_body);
        env
    }

    /// `[rds]` の中身を `rds_body` にした pocket.toml を書く
    fn write(&self, project: &str, rds_body: &str) {
        let body = format!("{}{rds_body}", RDS_TOML.replace("{project}", project));
        self.prj.write("pocket.toml", &toml(project, &body));
    }

    fn cli(&self) -> CliEnv {
        let mut rules = self.rds.rules();
        rules.extend(self.secrets.rules());
        rules.extend(self.cfn.rules());
        cli(&self.prj, &rules)
    }

    /// VPC の stack を、作成済みで subnet と VPC の id を output に持つ状態で置く
    fn place_vpc(&self) {
        let cli = self.cli();
        let (ctx, _) = load_context(&cli, "prod").expect("context");
        let vpc = ctx
            .rds
            .as_ref()
            .and_then(|rds| rds.vpc.as_ref())
            .expect("vpc");
        let stack = crate::stack::vpc::vpc_stack(vpc, None).expect("vpc stack");
        let export = |name: &str| stack.export[name].as_str().expect("export").to_string();
        // output は export 名でも引ける。fake の output の key に export 名を使う
        let (subnet, vpc_id) = (export("private_subnet_"), export("vpc_id"));
        let outputs = [
            (format!("{subnet}1"), "subnet-1".to_string()),
            (format!("{subnet}2"), "subnet-2".to_string()),
            (vpc_id, "vpc-1".to_string()),
        ];
        let outputs: Vec<(&str, &str)> = outputs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        self.cfn
            .put(&stack.name, "CREATE_COMPLETE", "hash", &outputs);
    }

    /// 手順を実行し、表示 (stderr) を返す
    async fn run(&self, op: Op) -> String {
        let cli = self.cli();
        let (ctx, _) = load_context(&cli, "prod").expect("context");
        let rds = ctx.rds.as_ref().expect("rds");
        let sdk = cli.sdk().await;
        let aws = NoEc2 {
            aws: AwsRds {
                sdk,
                region: &rds.region,
            },
            group: RefCell::new(self.group.borrow().clone()),
        };
        let (stacks, values) = (AwsStacks { sdk }, AwsStoredValues { sdk });
        let deploy = RdsDeploy {
            aws: &aws,
            stacks: &stacks,
            values: &values,
            waits: RdsWaits::default(),
        };
        let mut sink = Recorded::default();
        let result = match op {
            Op::Create => Box::pin(deploy.create(rds, &mut sink)).await,
            Op::Update => Box::pin(deploy.update(rds, &mut sink)).await,
            Op::Delete => Box::pin(deploy.delete(rds, &mut sink)).await,
        };
        result.unwrap_or_else(|e| panic!("失敗した: {e:#}\n{}", sink.stderr()));
        *self.group.borrow_mut() = aws.group.borrow().clone();
        sink.stderr()
    }

    /// `pocket resource rds status --stage prod` の `Status:` の値
    async fn status(&self) -> String {
        super::container::resource_line(&self.cli(), &["rds", "status"], "Status: ").await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_rds_create_update_and_delete() {
    let project = "rdsrs";
    let env = RdsEnv::new(project, "min_capacity = 1\nmax_capacity = 4\n");
    let cluster = "prod-rdsrs-pocket-aurora";
    env.place_vpc();

    let out = env.run(Op::Create).await;
    assert!(out.contains("Aurora cluster is now available."), "{out}");
    assert_eq!(
        env.rds.writes(),
        [
            format!("CreateDBSubnetGroup {cluster}"),
            format!("CreateDBCluster {cluster}"),
            format!("CreateDBInstance {cluster}-1"),
        ]
    );
    let created = env.rds.cluster().expect("cluster");
    assert_eq!(
        (created.min_capacity, created.max_capacity),
        (Some(1.0), Some(4.0))
    );
    assert_eq!(created.database.as_deref(), Some("prod_rdsrs"));
    assert_eq!(created.username.as_deref(), Some("postgres"));
    // パスワードは AWS 管理 (pocket は値を持たない)
    assert!(created.managed_password);
    assert_eq!(created.password, None);
    // VPC の stack の output から、private subnet と security group を渡す
    assert_eq!(created.subnet_group.as_deref(), Some(cluster));
    assert_eq!(created.security_groups, ["sg-rds"]);
    let subnets = env.rds.state.lock().unwrap().subnet_groups[cluster].clone();
    assert_eq!(subnets, ["subnet-1", "subnet-2"]);
    assert_eq!(env.status().await, "COMPLETED");

    // やり直しても作り直さない
    env.rds.clear_calls();
    let out = env.run(Op::Create).await;
    assert!(out.contains("already exists; skipping creation."), "{out}");
    assert_eq!(env.rds.writes(), Vec::<String>::new());

    // scaling と保持日数の変更は 1 回の modify で反映する
    let changed = "min_capacity = 1\nmax_capacity = 8\nbackup = { retention_days = 14 }\n";
    env.write(project, changed);
    assert_eq!(env.status().await, "REQUIRE_UPDATE");
    let out = env.run(Op::Update).await;
    assert_eq!(out.matches("RDS cluster configuration updated.").count(), 1);
    assert_eq!(
        env.rds.writes(),
        [format!("ModifyDBCluster {cluster} [scaling,retention]")]
    );
    let updated = env.rds.cluster().expect("cluster");
    assert_eq!(
        (updated.min_capacity, updated.max_capacity),
        (Some(1.0), Some(8.0))
    );
    assert_eq!(updated.retention, Some(14));
    assert_eq!(env.status().await, "COMPLETED");
    env.rds.clear_calls();
    let out = env.run(Op::Update).await;
    assert!(!out.contains("Updating RDS cluster configuration"), "{out}");
    assert_eq!(env.rds.writes(), Vec::<String>::new());

    // instance → cluster (最後の snapshot を残す) → security group → subnet group の順に消す
    env.run(Op::Delete).await;
    assert_eq!(
        env.rds.writes(),
        [
            format!("DeleteDBInstance {cluster}-1"),
            format!("DeleteDBCluster {cluster}"),
            format!("DeleteDBSubnetGroup {cluster}"),
        ]
    );
    assert_eq!(env.rds.cluster(), None);
    assert_eq!(*env.group.borrow(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_rds_static_credentials_are_stored_in_the_shape_runtime_reads() {
    let vector = read_json(&repo_root().join("tests/data/secret_store_vectors.json"));
    let expected: Json = serde_json::from_str(vector["stored"]["value"].as_str().unwrap()).unwrap();
    for store in ["sm", "ssm"] {
        let project = format!("rdsst{store}");
        let rds_body = "password_strategy = \"static\"\n";
        let env = RdsEnv::new(&project, rds_body);
        // 認証情報の置き場は container の secret の store に合わせる
        let secrets_body = format!("{rds_body}\n[container.main.secrets]\nstore = \"{store}\"\n");
        env.write(&project, &secrets_body);
        env.place_vpc();
        let name = format!("prod-{project}-pocket-aurora-credentials");

        env.run(Op::Create).await;
        assert_eq!(env.status().await, "COMPLETED");
        let cluster = env.rds.cluster().expect("cluster");
        assert!(!cluster.managed_password);
        let password = cluster.password.clone().expect("password");
        assert_eq!(password.len(), 32);

        // 名前 1 つに JSON の文字列を置く (runtime が読む形 = vector の stored と同じ key)
        let value = if store == "sm" {
            assert_eq!(env.secrets.ssm(), BTreeMap::new());
            env.secrets.sm()[&name].string.clone()
        } else {
            assert_eq!(env.secrets.sm(), BTreeMap::new());
            let parameter = env.secrets.ssm()[&name].clone();
            assert_eq!(parameter.kind, "SecureString");
            parameter.value
        };
        let credentials: Json = serde_json::from_str(&value).expect("JSON");
        let keys = |value: &Json| -> Vec<String> {
            let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        };
        assert_eq!(keys(&credentials), keys(&expected), "{credentials}");
        assert_eq!(credentials["username"], "postgres");
        assert_eq!(credentials["password"], json!(password));
        assert_eq!(credentials["engine"], "postgres");
        assert_eq!(credentials["host"], ENDPOINT);
        assert_eq!(credentials["port"], expected["port"]);
        let identifier = format!("prod-{project}-pocket-aurora");
        assert_eq!(credentials["dbClusterIdentifier"], json!(identifier));

        // 削除で認証情報も消える
        env.run(Op::Delete).await;
        assert_eq!(env.secrets.ssm(), BTreeMap::new());
        let left: Vec<_> = env
            .secrets
            .sm()
            .into_values()
            .filter(|s| !s.deleted)
            .collect();
        assert_eq!(left, []);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn test_rds_created_by_python_is_left_alone() {
    let env = RdsEnv::new("rdspy", "");
    let cluster = "prod-rdspy-pocket-aurora";
    env.place_vpc();
    // Python 版 CLI が `[rds]` の既定で作る cluster (同じ引数の API 呼び出しの結果)
    let python = Cluster {
        identifier: cluster.to_string(),
        min_capacity: Some(0.5),
        max_capacity: Some(2.0),
        retention: Some(35),
        managed_password: true,
        password: None,
        database: Some("prod_rdspy".to_string()),
        username: Some("postgres".to_string()),
        subnet_group: Some(cluster.to_string()),
        security_groups: vec!["sg-python".to_string()],
    };
    {
        let mut state = env.rds.state.lock().unwrap();
        state.cluster = Some(python.clone());
        state.instance = Some(format!("{cluster}-1"));
    }
    assert_eq!(env.status().await, "COMPLETED");

    let out = env.run(Op::Update).await;
    assert!(!out.contains("Updating RDS cluster configuration"), "{out}");
    assert!(!out.contains("Migrating master password"), "{out}");
    assert_eq!(env.rds.writes(), Vec::<String>::new());
    assert_eq!(env.rds.cluster(), Some(python));
    assert_eq!(env.secrets.writes(), Vec::<String>::new());
}

// ---- backup ----

#[derive(Default)]
struct BackupState {
    vaults: Vec<String>,
    /// plan の id → 文書
    plans: BTreeMap<String, aws_sdk_backup::types::BackupPlanInput>,
    /// plan の id → selection
    selections: BTreeMap<String, Vec<aws_sdk_backup::types::BackupSelection>>,
    calls: Vec<String>,
}

/// vault / plan / selection を持つ AWS Backup
#[derive(Clone, Default)]
struct Backup {
    state: Arc<Mutex<BackupState>>,
}

impl Backup {
    /// 書き込みの記録 (`CreateBackupVault <name>` 等)
    fn writes(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    fn rules(&self) -> Vec<Rule> {
        use aws_sdk_backup::operation::create_backup_plan::CreateBackupPlanOutput;
        use aws_sdk_backup::operation::create_backup_selection::CreateBackupSelectionOutput;
        use aws_sdk_backup::operation::create_backup_vault::{
            CreateBackupVaultError, CreateBackupVaultOutput,
        };
        use aws_sdk_backup::operation::get_backup_plan::GetBackupPlanOutput;
        use aws_sdk_backup::operation::get_backup_selection::GetBackupSelectionOutput;
        use aws_sdk_backup::operation::list_backup_plans::ListBackupPlansOutput;
        use aws_sdk_backup::operation::list_backup_selections::ListBackupSelectionsOutput;
        use aws_sdk_backup::types::error::AlreadyExistsException;
        use aws_sdk_backup::types::{
            BackupPlan, BackupPlansListMember, BackupRule, BackupSelectionsListMember,
        };
        use aws_sdk_backup::Client;

        let backup = self.clone();
        let list = mock!(Client::list_backup_plans).then_compute_output(move |_| {
            let state = backup.state.lock().unwrap();
            let members = state.plans.iter().map(|(id, plan)| {
                BackupPlansListMember::builder()
                    .backup_plan_id(id)
                    .backup_plan_name(plan.backup_plan_name())
                    .build()
            });
            ListBackupPlansOutput::builder()
                .set_backup_plans_list(Some(members.collect()))
                .build()
        });
        let backup = self.clone();
        let vault = mock!(Client::create_backup_vault).then_compute_response(move |input| {
            let name = input.backup_vault_name().expect("name").to_string();
            let mut state = backup.state.lock().unwrap();
            if state.vaults.contains(&name) {
                let meta = aws_sdk_backup::error::ErrorMetadata::builder()
                    .code("AlreadyExistsException")
                    .message("vault already exists")
                    .build();
                return MockResponse::Error(CreateBackupVaultError::AlreadyExistsException(
                    AlreadyExistsException::builder().meta(meta).build(),
                ));
            }
            state.calls.push(format!("CreateBackupVault {name}"));
            state.vaults.push(name);
            MockResponse::Output(CreateBackupVaultOutput::builder().build())
        });
        let backup = self.clone();
        let create = mock!(Client::create_backup_plan).then_compute_output(move |input| {
            let plan = input.backup_plan().expect("plan").clone();
            let mut state = backup.state.lock().unwrap();
            let id = format!("plan-{}", state.plans.len() + 1);
            state
                .calls
                .push(format!("CreateBackupPlan {}", plan.backup_plan_name()));
            state.plans.insert(id.clone(), plan);
            CreateBackupPlanOutput::builder().backup_plan_id(id).build()
        });
        let backup = self.clone();
        let get = mock!(Client::get_backup_plan).then_compute_output(move |input| {
            let id = input.backup_plan_id().expect("id");
            let state = backup.state.lock().unwrap();
            let plan = &state.plans[id];
            let mut built = BackupPlan::builder().backup_plan_name(plan.backup_plan_name());
            for rule in plan.rules() {
                // AWS は RuleId を足して返す
                let described = BackupRule::builder()
                    .rule_name(rule.rule_name())
                    .rule_id("rule-id")
                    .target_backup_vault_name(rule.target_backup_vault_name())
                    .set_schedule_expression(rule.schedule_expression().map(str::to_string))
                    .set_schedule_expression_timezone(
                        rule.schedule_expression_timezone().map(str::to_string),
                    )
                    .set_lifecycle(rule.lifecycle().cloned())
                    .build()
                    .expect("rule");
                built = built.rules(described);
            }
            GetBackupPlanOutput::builder()
                .backup_plan(built.build().expect("plan"))
                .build()
        });
        let backup = self.clone();
        let selections = mock!(Client::list_backup_selections).then_compute_output(move |input| {
            let id = input.backup_plan_id().expect("id");
            let state = backup.state.lock().unwrap();
            let members = state
                .selections
                .get(id)
                .into_iter()
                .flatten()
                .enumerate()
                .map(|(i, selection)| {
                    BackupSelectionsListMember::builder()
                        .selection_id(format!("selection-{i}"))
                        .selection_name(selection.selection_name())
                        .build()
                });
            ListBackupSelectionsOutput::builder()
                .set_backup_selections_list(Some(members.collect()))
                .build()
        });
        let backup = self.clone();
        let selection = mock!(Client::get_backup_selection).then_compute_output(move |input| {
            let id = input.backup_plan_id().expect("id");
            let index: usize = input
                .selection_id()
                .and_then(|id| id.strip_prefix("selection-"))
                .and_then(|i| i.parse().ok())
                .expect("selection id");
            let state = backup.state.lock().unwrap();
            GetBackupSelectionOutput::builder()
                .backup_selection(state.selections[id][index].clone())
                .build()
        });
        let backup = self.clone();
        let select = mock!(Client::create_backup_selection).then_compute_output(move |input| {
            let id = input.backup_plan_id().expect("id").to_string();
            let selection = input.backup_selection().expect("selection").clone();
            let mut state = backup.state.lock().unwrap();
            let call = format!("CreateBackupSelection {}", selection.selection_name());
            state.calls.push(call);
            state.selections.entry(id).or_default().push(selection);
            CreateBackupSelectionOutput::builder().build()
        });
        vec![list, vault, create, get, selections, selection, select]
    }
}

const BACKUP: &str = r#"[vpc]
ref = "bkrs"
zone_suffixes = ["a", "c"]

[container.main]
dockerfile_path = "Dockerfile"

[rds]

[backup]
timezone = "Asia/Tokyo"

[backup.rds]
weekly = { cron = "0 2 ? * 7 *", delete_after_days = 180 }
monthly = { cron = "0 2 1 * ? *", delete_after_days = 730 }
"#;

#[tokio::test(flavor = "multi_thread")]
async fn test_backup_vault_role_plan_and_selection_are_created() {
    let prj = Project::new(&toml("bkrs", BACKUP));
    let (backup, rds, iam) = (Backup::default(), Rds::default(), Iam::default());
    let mut rules = backup.rules();
    rules.extend(rds.rules());
    rules.extend(iam.rules());
    let cli = cli(&prj, &rules);
    let args = ["backup-post", "--stage", "prod"];

    // 対象の cluster が無いうちは何も作らない
    ok(&cli, &args).await;
    assert_eq!(backup.writes(), Vec::<String>::new());
    assert_eq!(iam.calls(), Vec::<String>::new());

    // backup の対象になる cluster (名前は pocket の命名)
    let cluster = "prod-bkrs-pocket-aurora";
    rds.state.lock().unwrap().cluster = Some(Cluster {
        identifier: cluster.to_string(),
        min_capacity: Some(0.5),
        max_capacity: Some(2.0),
        retention: Some(7),
        managed_password: true,
        password: None,
        database: None,
        username: None,
        subnet_group: None,
        security_groups: Vec::new(),
    });
    let out = ok(&cli, &args).await;
    let (vault, plan, role) = (
        "prod-bkrs-pocket-backup",
        "prod-bkrs-pocket-backup-rds",
        "prod-bkrs-pocket-backup-role",
    );
    assert!(
        out.stderr
            .contains(&format!("Created backup vault: {vault}")),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr
            .contains(&format!("Creating backup plan: {plan}")),
        "{}",
        out.stderr
    );
    let writes = backup.writes();
    assert_eq!(writes[0], format!("CreateBackupVault {vault}"));
    assert_eq!(writes[1], format!("CreateBackupPlan {plan}"));
    assert_eq!(writes.len(), 3, "{writes:?}");
    assert!(
        writes[2].starts_with("CreateBackupSelection "),
        "{writes:?}"
    );
    // service role は backup の service を信頼し、AWS 管理の policy を付ける
    assert_eq!(iam.calls()[0], format!("CreateRole {role}"));
    {
        let state = iam.state.lock().unwrap();
        let trust = state.trust.as_ref().expect("role");
        assert_eq!(
            trust["Statement"][0]["Principal"],
            json!({"Service": "backup.amazonaws.com"})
        );
        assert!(!state.attached.is_empty());
    }
    {
        let state = backup.state.lock().unwrap();
        let stored = &state.plans["plan-1"];
        let rules: Vec<Json> = stored
            .rules()
            .iter()
            .map(|rule| {
                json!({
                    "RuleName": rule.rule_name(),
                    "TargetBackupVaultName": rule.target_backup_vault_name(),
                    "ScheduleExpression": rule.schedule_expression(),
                    "ScheduleExpressionTimezone": rule.schedule_expression_timezone(),
                    "Lifecycle": {
                        "DeleteAfterDays": rule.lifecycle().and_then(|l| l.delete_after_days()),
                    },
                })
            })
            .collect();
        let rule = |name: &str, cron: &str, days: i64| {
            json!({
                "RuleName": name,
                "TargetBackupVaultName": vault,
                "ScheduleExpression": format!("cron({cron})"),
                "ScheduleExpressionTimezone": "Asia/Tokyo",
                "Lifecycle": {"DeleteAfterDays": days},
            })
        };
        assert_eq!(
            rules,
            [
                rule("weekly", "0 2 ? * 7 *", 180),
                rule("monthly", "0 2 1 * ? *", 730),
            ]
        );
        // selection は cluster の ARN を、作った role で選ぶ
        let selection = &state.selections["plan-1"][0];
        assert_eq!(
            selection.resources(),
            [format!("arn:aws:rds:region:{ACCOUNT}:cluster:{cluster}")]
        );
        assert_eq!(
            selection.iam_role_arn(),
            format!("arn:aws:iam::{ACCOUNT}:role/{role}")
        );
    }

    // plan が在る状態でもう一度: vault も plan も selection も作り直さない
    let (before, role_calls) = (backup.writes(), iam.calls());
    let out = ok(&cli, &args).await;
    for text in [
        "Created backup vault",
        "Creating backup plan",
        "Updating backup plan",
    ] {
        assert!(!out.stderr.contains(text), "{}", out.stderr);
    }
    assert_eq!(backup.writes(), before);
    assert_eq!(iam.calls(), role_calls);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_rds_create_needs_a_container_in_vpc() {
    // VPC 内の container が無い宣言では、AWS を呼ぶ前に止める
    let body = "[vpc]\nref = \"novpc\"\nzone_suffixes = [\"a\", \"c\"]\n\n[rds]\n";
    let prj = Project::new(&toml("novpc", body));
    fail(
        &cli(&prj, &[]),
        &["rds-create", "--stage", "prod"],
        "container",
    )
    .await;
}
