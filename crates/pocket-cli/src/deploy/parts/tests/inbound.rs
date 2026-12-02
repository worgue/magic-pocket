//! inbound / inbound-domain の部品と、`pocket resource inbound` の redrive / copy。
//!
//! stack の作成・更新・削除、配送猶予の経過、queue の滞留、検証待ちは `deploy::inbound` /
//! `deploy::inbound_domain` / `resource::inbound_ops` の単体テスト (trait の fake) にある。
//! ここでは、deploy 済みと同じ名前・同じ output の stack ([`FakeCfn`]) と SES の rule を置き、
//! 検査の部品が AWS の API (SES / CloudFormation / SESv2 / SQS / S3) を正しく読むことを確かめる

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use aws_smithy_mocks::{mock, MockResponse, Rule};
use clap::Parser as _;
use serde_json::{json, Value as Json};
use sha2::Digest as _;

use super::{fail, ok, Out};
use crate::cli_env::CliEnv;
use crate::context::load_context;
use crate::status::sink::Recorded;
use crate::testing::cfn::FakeCfn;
use crate::testing::s3::FakeS3;
use crate::testing::{mock_sdk, Project};

const REGION: &str = "ap-southeast-1";
const DOMAIN: &str = "mail.example.com";
const RULE_SET: &str = "default-rule-set";

fn toml(project: &str, inbound: &str) -> String {
    format!(
        "[general]\nregion = \"{REGION}\"\nproject_name = \"{project}\"\nstages = [\"prod\"]\n\n\
         [container.web]\ndockerfile_path = \"Dockerfile\"\n\n\
         [container.web.handlers.mail]\ncommand = \"handler.mail\"\n\
         sqs = {{ dead_letter_alert = {{ enabled = false }} }}\n\n{inbound}"
    )
}

fn inbound(name: &str, extra: &str) -> String {
    format!(
        "[inbound.{name}]\ndomain = \"{DOMAIN}\"\nmanage_dns = false\n\
         recipients = [\"{name}@{DOMAIN}\"]\nhandler = \"web.mail\"\nretention_days = 30\n\
         delivery_alert = {{ email = \"ops@example.com\" }}\n{extra}"
    )
}

/// SES の受信 rule 1 つ (テストが書き換える項目)
#[derive(Clone, Debug)]
struct SesRule {
    name: String,
    enabled: bool,
    scan_enabled: bool,
    recipients: Vec<String>,
    bucket: String,
    prefix: Option<String>,
    topic: Option<String>,
}

#[derive(Default)]
struct AwsState {
    /// active な rule set の名前
    active: Option<String>,
    rules: Vec<SesRule>,
    /// SES の identity の検証状態 (identity が在るときだけ)
    identity: Option<String>,
    /// queue の URL → message (receipt handle, 本文)
    queues: BTreeMap<String, VecDeque<(String, String)>>,
    /// 受け取り済みで見えない message の receipt handle
    taken: Vec<String>,
    /// ReceiveMessage の待ち時間 (秒) を、呼ばれた順に
    receive_waits: Vec<i32>,
    next_handle: usize,
}

/// SES (v1 の rule set・v2 の identity) と SQS の状態
#[derive(Clone, Default)]
struct Aws {
    state: Arc<Mutex<AwsState>>,
}

impl Aws {
    fn lock(&self) -> std::sync::MutexGuard<'_, AwsState> {
        self.state.lock().unwrap()
    }

    fn activate_rule_set(&self) {
        self.lock().active = Some(RULE_SET.to_string());
    }

    /// 同名の rule を置き換える (無ければ足す)
    fn put_rule(&self, rule: &SesRule) {
        let mut state = self.lock();
        state.rules.retain(|known| known.name != rule.name);
        state.rules.push(rule.clone());
    }

    fn send(&self, queue: &str, body: &str) {
        let mut state = self.lock();
        state.next_handle += 1;
        let handle = format!("handle-{}", state.next_handle);
        let queue = state.queues.entry(queue.to_string()).or_default();
        queue.push_back((handle, body.to_string()));
    }

    fn bodies(&self, queue: &str) -> Vec<String> {
        let state = self.lock();
        let messages = state.queues.get(queue).into_iter().flatten();
        messages.map(|(_, body)| body.clone()).collect()
    }

    fn purge(&self) {
        let mut state = self.lock();
        state.queues.clear();
        state.taken.clear();
    }

    fn receive_waits(&self) -> Vec<i32> {
        std::mem::take(&mut self.lock().receive_waits)
    }

    fn rules(&self) -> Vec<Rule> {
        let mut rules = self.ses_rules();
        rules.extend(self.sqs_rules());
        rules
    }

    fn ses_rules(&self) -> Vec<Rule> {
        use aws_sdk_ses::operation::describe_active_receipt_rule_set::DescribeActiveReceiptRuleSetOutput;
        use aws_sdk_ses::operation::describe_receipt_rule::{
            DescribeReceiptRuleError, DescribeReceiptRuleOutput,
        };
        use aws_sdk_ses::types::error::RuleDoesNotExistException;
        use aws_sdk_ses::types::{
            ReceiptAction, ReceiptRule, ReceiptRuleSetMetadata, S3Action, TlsPolicy,
        };
        use aws_sdk_sesv2::operation::get_email_identity::{
            GetEmailIdentityError, GetEmailIdentityOutput,
        };
        use aws_sdk_sesv2::types::error::NotFoundException;
        use aws_sdk_sesv2::types::VerificationStatus;

        fn built(rule: &SesRule) -> ReceiptRule {
            let action = S3Action::builder()
                .bucket_name(&rule.bucket)
                .set_object_key_prefix(rule.prefix.clone())
                .set_topic_arn(rule.topic.clone())
                .build()
                .expect("s3 action");
            ReceiptRule::builder()
                .name(&rule.name)
                .enabled(rule.enabled)
                .tls_policy(TlsPolicy::Require)
                .scan_enabled(rule.scan_enabled)
                .set_recipients(Some(rule.recipients.clone()))
                .actions(ReceiptAction::builder().s3_action(action).build())
                .build()
                .expect("rule")
        }

        let aws = self.clone();
        let active = mock!(aws_sdk_ses::Client::describe_active_receipt_rule_set)
            .then_compute_output(move |_| {
                let state = aws.lock();
                // active な rule set が無いとき、実 AWS は Metadata も Rules も無い応答を返す
                let Some(name) = &state.active else {
                    return DescribeActiveReceiptRuleSetOutput::builder().build();
                };
                DescribeActiveReceiptRuleSetOutput::builder()
                    .metadata(ReceiptRuleSetMetadata::builder().name(name).build())
                    .set_rules(Some(state.rules.iter().map(built).collect()))
                    .build()
            });
        let aws = self.clone();
        let rule =
            mock!(aws_sdk_ses::Client::describe_receipt_rule).then_compute_response(move |input| {
                let state = aws.lock();
                assert_eq!(input.rule_set_name(), state.active.as_deref());
                let name = input.rule_name().expect("rule name");
                let Some(rule) = state.rules.iter().find(|rule| rule.name == name) else {
                    let meta = aws_sdk_ses::error::ErrorMetadata::builder()
                        .code("RuleDoesNotExist")
                        .message("rule does not exist")
                        .build();
                    return MockResponse::Error(
                        DescribeReceiptRuleError::RuleDoesNotExistException(
                            RuleDoesNotExistException::builder().meta(meta).build(),
                        ),
                    );
                };
                MockResponse::Output(
                    DescribeReceiptRuleOutput::builder()
                        .rule(built(rule))
                        .build(),
                )
            });
        let aws = self.clone();
        let identity =
            mock!(aws_sdk_sesv2::Client::get_email_identity).then_compute_response(move |input| {
                assert_eq!(input.email_identity(), Some(DOMAIN));
                let Some(status) = aws.lock().identity.clone() else {
                    let meta = aws_sdk_sesv2::error::ErrorMetadata::builder()
                        .code("NotFoundException")
                        .message("identity not found")
                        .build();
                    return MockResponse::Error(GetEmailIdentityError::NotFoundException(
                        NotFoundException::builder().meta(meta).build(),
                    ));
                };
                MockResponse::Output(
                    GetEmailIdentityOutput::builder()
                        .verification_status(VerificationStatus::from(status.as_str()))
                        .build(),
                )
            });
        vec![active, rule, identity]
    }

    fn sqs_rules(&self) -> Vec<Rule> {
        use aws_sdk_sqs::operation::delete_message::DeleteMessageOutput;
        use aws_sdk_sqs::operation::get_queue_attributes::GetQueueAttributesOutput;
        use aws_sdk_sqs::operation::receive_message::ReceiveMessageOutput;
        use aws_sdk_sqs::operation::send_message::SendMessageOutput;
        use aws_sdk_sqs::types::{Message, QueueAttributeName};
        use aws_sdk_sqs::Client;

        let aws = self.clone();
        let attributes = mock!(Client::get_queue_attributes).then_compute_output(move |input| {
            let state = aws.lock();
            let url = input.queue_url().expect("queue url");
            let total = state.queues.get(url).map_or(0, VecDeque::len);
            let hidden = state
                .queues
                .get(url)
                .into_iter()
                .flatten()
                .filter(|(handle, _)| state.taken.contains(handle))
                .count();
            GetQueueAttributesOutput::builder()
                .attributes(
                    QueueAttributeName::ApproximateNumberOfMessages,
                    (total - hidden).to_string(),
                )
                .attributes(
                    QueueAttributeName::ApproximateNumberOfMessagesNotVisible,
                    hidden.to_string(),
                )
                .attributes(QueueAttributeName::ApproximateNumberOfMessagesDelayed, "0")
                .build()
        });
        let aws = self.clone();
        let receive = mock!(Client::receive_message).then_compute_output(move |input| {
            let mut state = aws.lock();
            let url = input.queue_url().expect("queue url");
            // 1 件ずつ、処理の間は見えなくして受け取る
            assert_eq!(input.max_number_of_messages(), Some(1));
            assert_eq!(input.visibility_timeout(), Some(60));
            state
                .receive_waits
                .push(input.wait_time_seconds().unwrap_or(0));
            let visible = state
                .queues
                .get(url)
                .into_iter()
                .flatten()
                .find(|(handle, _)| !state.taken.contains(handle))
                .cloned();
            let Some((handle, body)) = visible else {
                return ReceiveMessageOutput::builder().build();
            };
            state.taken.push(handle.clone());
            let message = Message::builder()
                .message_id(format!("id-{handle}"))
                .receipt_handle(handle)
                .body(body);
            ReceiveMessageOutput::builder()
                .messages(message.build())
                .build()
        });
        let aws = self.clone();
        let send = mock!(Client::send_message).then_compute_output(move |input| {
            let url = input.queue_url().expect("queue url").to_string();
            let body = input.message_body().expect("body").to_string();
            let mut state = aws.lock();
            state.next_handle += 1;
            let handle = format!("handle-{}", state.next_handle);
            state
                .queues
                .entry(url)
                .or_default()
                .push_back((handle, body));
            SendMessageOutput::builder().message_id("sent").build()
        });
        let aws = self.clone();
        let delete = mock!(Client::delete_message).then_compute_output(move |input| {
            let url = input.queue_url().expect("queue url");
            let handle = input.receipt_handle().expect("handle");
            let mut state = aws.lock();
            let queue = state.queues.get_mut(url).expect("queue");
            let before = queue.len();
            queue.retain(|(known, _)| known != handle);
            assert_eq!(queue.len() + 1, before, "{handle} が {url} に無い");
            DeleteMessageOutput::builder().build()
        });
        vec![attributes, receive, send, delete]
    }
}

/// テスト 1 件分の project と AWS
struct Env {
    prj: Project,
    aws: Aws,
    cfn: FakeCfn,
    s3: FakeS3,
}

impl Env {
    fn new(project: &str, inbound: &str) -> Self {
        Self {
            prj: Project::new(&toml(project, inbound)),
            aws: Aws::default(),
            cfn: FakeCfn::new(),
            s3: FakeS3::new(),
        }
    }

    fn cli(&self) -> CliEnv {
        self.cli_with(&[])
    }

    /// `first` を先に試す [`CliEnv`]
    fn cli_with(&self, first: &[Rule]) -> CliEnv {
        let mut rules = first.to_vec();
        rules.extend(self.aws.rules());
        rules.extend(self.cfn.rules());
        rules.extend(self.s3.rules());
        self.prj.cli(mock_sdk(&rules.iter().collect::<Vec<_>>()))
    }

    /// 受信口 `name` の stack の名前
    fn inbound_stack(&self, name: &str) -> String {
        let (ctx, _) = load_context(&self.cli(), "prod").expect("context");
        ctx.inbound
            .get(name)
            .expect("inbound")
            .resource_name
            .clone()
    }

    /// 受信ドメインの stack の名前
    fn domain_stack(&self) -> String {
        let (ctx, _) = load_context(&self.cli(), "prod").expect("context");
        ctx.inbound_domain
            .get(DOMAIN)
            .expect("domain")
            .stack_name
            .clone()
    }

    /// 宣言どおりに deploy した状態を置く (SES の rule と、output・template を持つ stack)。
    /// template は、deploy 前の検査が読む部分 (bucket の名前と rule) だけを本物と同じ形にする
    fn place_deployed(&self, stack: &str, enabled: bool) -> SesRule {
        let bucket = format!("{stack}-123456789012");
        let topic = format!("arn:aws:sns:{REGION}:123456789012:{stack}");
        let rule = SesRule {
            name: stack.to_string(),
            enabled,
            scan_enabled: true,
            recipients: vec![format!("support@{DOMAIN}")],
            bucket: bucket.clone(),
            prefix: Some("raw/".to_string()),
            topic: Some(topic.clone()),
        };
        let queue =
            |key: &str| format!("https://sqs.{REGION}.amazonaws.com/123456789012/{stack}-{key}");
        let outputs = [
            ("RuleSet", RULE_SET.to_string()),
            ("RuleName", stack.to_string()),
            ("Bucket", bucket),
            ("TopicArn", topic),
            ("Enabled", enabled.to_string()),
            ("Handler", "web.mail".to_string()),
            ("RawPrefix", "raw/".to_string()),
            ("MetadataPrefix", "metadata/".to_string()),
            ("ImportPrefix", "imports/".to_string()),
            ("QueueUrl", queue("QueueUrl")),
            ("WorkerDLQUrl", queue("WorkerDLQUrl")),
            ("DeliveryDLQUrl", queue("DeliveryDLQUrl")),
        ];
        let outputs: Vec<(&str, &str)> = outputs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        self.cfn.put(stack, "CREATE_COMPLETE", "hash", &outputs);
        let template = json!({
            "Resources": {
                "Bucket": {
                    "Type": "AWS::S3::Bucket",
                    "Properties": {
                        "BucketName": {"Fn::Sub": format!("{stack}-${{AWS::AccountId}}")},
                    },
                },
                "ReceiptRule": {
                    "Type": "AWS::SES::ReceiptRule",
                    "Properties": {
                        "RuleSetName": RULE_SET,
                        "Rule": {
                            "Name": stack,
                            "Enabled": enabled,
                            "Recipients": rule.recipients,
                        },
                    },
                },
            },
        });
        self.cfn.set_body(stack, &template.to_string());
        self.aws.put_rule(&rule);
        rule
    }

    fn output(&self, stack: &str, key: &str) -> String {
        format!("https://sqs.{REGION}.amazonaws.com/123456789012/{stack}-{key}")
    }

    /// state の JSON を project dir に書き、path を返す
    fn write_state(&self, state: &Json) -> String {
        self.prj.write("state.json", &state.to_string());
        self.prj.root.join("state.json").display().to_string()
    }
}

// ---- inbound ----

#[tokio::test(flavor = "multi_thread")]
async fn test_inbound_prepare_resolves_rule_set() {
    let env = Env::new("inbprep", &inbound("support", ""));
    let args = ["inbound-prepare", "--stage", "prod"];
    // active な rule set が無ければ、作り方を案内して止まる (pocket は作らない)
    let error = fail(&env.cli(), &args, "active な receipt rule set がありません").await;
    let hint = format!("--rule-set-name {RULE_SET} --region {REGION}");
    assert!(error.contains(&hint), "{error}");

    env.aws.activate_rule_set();
    ok(&env.cli(), &args).await;

    // 同じ宛先を受ける既存の rule があれば止まる
    env.aws.put_rule(&SesRule {
        name: "other".to_string(),
        enabled: true,
        scan_enabled: false,
        recipients: vec![DOMAIN.to_string()],
        bucket: "other-inbound-bucket".to_string(),
        prefix: None,
        topic: None,
    });
    fail(&env.cli(), &args, "既存ルール other と競合します").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_inbound_post_checks_receipt_rule() {
    let env = Env::new("inbpost", &inbound("support", ""));
    let stack = env.inbound_stack("support");
    env.aws.activate_rule_set();
    let post = ["inbound-post", "--stage", "prod"];
    // stack が無いうちは確認できない
    fail(&env.cli(), &post, "受信スタックの出力を確認できません").await;

    let rule = env.place_deployed(&stack, true);
    ok(&env.cli(), &post).await;
    // deploy 済みの受信口は、次の deploy の前の検査も通る
    ok(&env.cli(), &["inbound-prepare", "--stage", "prod"]).await;

    // stack の外で rule を書き換えると、不一致で止まる
    let message = "SES受信ルールがdeployした宣言と一致しません";
    let both = vec![format!("support@{DOMAIN}"), format!("extra@{DOMAIN}")];
    let changes = [
        SesRule {
            enabled: false,
            ..rule.clone()
        },
        SesRule {
            recipients: both,
            ..rule.clone()
        },
        SesRule {
            scan_enabled: false,
            ..rule.clone()
        },
        SesRule {
            prefix: Some("elsewhere/".to_string()),
            ..rule.clone()
        },
    ];
    for changed in changes {
        env.aws.put_rule(&changed);
        fail(&env.cli(), &post, message).await;
    }
    env.aws.put_rule(&rule);
    ok(&env.cli(), &post).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_inbound_prepare_rejects_pinned_setting_change() {
    let env = Env::new("inbpin", &inbound("support", ""));
    let stack = env.inbound_stack("support");
    env.aws.activate_rule_set();
    env.place_deployed(&stack, true);
    let args = ["inbound-prepare", "--stage", "prod"];
    ok(&env.cli(), &args).await;
    // 受信済みの object の置き場所は、deploy 済みの受信口では変えられない
    let changed = inbound("support", "raw_prefix = \"raw2/\"\n");
    env.prj.write("pocket.toml", &toml("inbpin", &changed));
    fail(
        &env.cli(),
        &args,
        "RawPrefixの変更は新しいinbound名で移行してください",
    )
    .await;
    // 受信が有効なまま宛先を変えない (deploy 済みの template の rule と比べる)
    let changed = inbound("support", "").replace("\"support@", "\"other@");
    env.prj.write("pocket.toml", &toml("inbpin", &changed));
    fail(&env.cli(), &args, "宛先変更前に enabled = false でdeployし").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_inbound_delete_guards() {
    let env = Env::new("inbdel", &inbound("support", ""));
    let stack = env.inbound_stack("support");
    env.aws.activate_rule_set();
    let args = ["inbound-delete", "--stage", "prod", "--name", "support"];
    // stack が無ければ何もしない
    ok(&env.cli(), &args).await;

    // 受信が有効なままでは消さない
    let rule = env.place_deployed(&stack, true);
    fail(&env.cli(), &args, "先に inbound.enabled = false でdeployし").await;

    // rule だけ止めても、stack の output が止まっていなければ消さない
    env.aws.put_rule(&SesRule {
        enabled: false,
        ..rule
    });
    fail(&env.cli(), &args, "先に inbound.enabled = false でdeployし").await;
    assert!(env.cfn.exists(&stack));
    assert_eq!(env.cfn.writes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_inbound_delete_requires_grace_period() {
    let env = Env::new("inbgrace", &inbound("support", "enabled = false\n"));
    let stack = env.inbound_stack("support");
    env.aws.activate_rule_set();
    env.place_deployed(&stack, false);
    ok(&env.cli(), &["inbound-post", "--stage", "prod"]).await;
    let args = ["inbound-delete", "--stage", "prod", "--name", "support"];

    // 受信を止めた直後 (stack を作った直後) は、配送猶予が足りない
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    env.cfn.set_created(&stack, i64::try_from(now).unwrap());
    fail(
        &env.cli(),
        &args,
        "最後のスタック更新から36時間の配送猶予が必要です",
    )
    .await;
    assert!(env.cfn.exists(&stack));

    // 猶予が過ぎていても、queue に message が残っていれば消さない
    env.cfn.set_created(&stack, 0);
    env.aws.send(&env.output(&stack, "QueueUrl"), "{}");
    fail(&env.cli(), &args, "QueueUrl に滞留があります").await;
    assert!(env.cfn.exists(&stack));

    // 猶予が過ぎ、queue が空なら消す
    env.aws.purge();
    ok(&env.cli(), &args).await;
    assert_eq!(env.cfn.writes(), [format!("DeleteStack {stack}")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_inbound_check_removed() {
    let env = Env::new("inbgone", &inbound("support", ""));
    let stack = env.inbound_stack("support");
    env.cfn
        .put(&stack, "CREATE_COMPLETE", "hash", &[("RuleSet", RULE_SET)]);
    let old = [("RuleSet", RULE_SET)];
    env.cfn
        .put("old-inbound-stack", "CREATE_COMPLETE", "hash", &old);
    let saved = json!({
        "support": {"stack_name": stack},
        "old": {"stack_name": "old-inbound-stack"},
        "never": {"stack_name": "never-created-stack"},
    });
    let state = env.write_state(&json!({"resources": {"inbound": saved}}));
    let args = [
        "inbound-check-removed",
        "--stage",
        "prod",
        "--state",
        &state,
    ];
    // 宣言から消した受信口の stack が残っていれば止まる
    fail(&env.cli(), &args, "inbound.oldがAWS上に残っています").await;
    env.cfn.remove("old-inbound-stack");
    ok(&env.cli(), &args).await;
    // 記録が無い state (初回の deploy)
    env.write_state(&json!({"resources": {}}));
    ok(&env.cli(), &args).await;
    assert_eq!(env.cfn.writes(), Vec::<String>::new());
}

// ---- inbound-domain ----

#[tokio::test(flavor = "multi_thread")]
async fn test_inbound_domain_prepare_rejects_existing_identity() {
    let env = Env::new("inbdom", &inbound("support", ""));
    let stack = env.domain_stack();
    let args = ["inbound-domain-prepare", "--stage", "prod"];
    ok(&env.cli(), &args).await;

    // pocket が作っていない identity は取り込まない
    env.aws.lock().identity = Some("SUCCESS".to_string());
    let needle = format!("{DOMAIN} のSES identityが既に存在します。");
    let error = fail(&env.cli(), &args, &needle).await;
    let command =
        format!("aws sesv2 delete-email-identity --email-identity {DOMAIN} --region {REGION}");
    assert!(error.contains(&command), "{error}");

    // stack が在れば、identity は pocket のもの
    let outputs = [("MxValue", "10 inbound-smtp")];
    env.cfn.put(&stack, "CREATE_COMPLETE", "hash", &outputs);
    ok(&env.cli(), &args).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn test_inbound_domain_confirm_and_delete() {
    let env = Env::new("inbconf", &inbound("support", ""));
    let stack = env.domain_stack();
    let mx = format!("10 inbound-smtp.{REGION}.amazonaws.com");
    let mut outputs = vec![("MxValue".to_string(), mx.clone())];
    for i in 1..=3 {
        outputs.push((
            format!("DkimName{i}"),
            format!("token{i}._domainkey.{DOMAIN}"),
        ));
        outputs.push((
            format!("DkimValue{i}"),
            format!("token{i}.dkim.amazonses.com"),
        ));
    }
    let outputs: Vec<(&str, &str)> = outputs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    env.cfn.put(&stack, "CREATE_COMPLETE", "hash", &outputs);
    let confirm = ["inbound-domain-confirm", "--stage", "prod"];

    // 外部 DNS で未検証 (identity が無い): 待たずに、登録すべき record を示す
    let out = ok(&env.cli(), &confirm).await;
    let needle = format!("inbound domain {DOMAIN}: verification=None");
    assert!(out.stderr.contains(&needle), "{}", out.stderr);
    assert_eq!(
        out.stdout.lines().collect::<Vec<_>>(),
        [
            format!("  CNAME token1._domainkey.{DOMAIN} token1.dkim.amazonses.com"),
            format!("  CNAME token2._domainkey.{DOMAIN} token2.dkim.amazonses.com"),
            format!("  CNAME token3._domainkey.{DOMAIN} token3.dkim.amazonses.com"),
            format!("  MX {DOMAIN} {mx}"),
        ]
    );

    // 検証済み
    env.aws.lock().identity = Some("SUCCESS".to_string());
    let out = ok(&env.cli(), &confirm).await;
    let needle = format!("inbound domain {DOMAIN}: verification=SUCCESS (manage_dns = false)");
    assert!(out.stderr.contains(&needle), "{}", out.stderr);
    assert_eq!(out.stdout, "");

    let delete = ["inbound-domain-delete", "--stage", "prod"];
    ok(&env.cli(), &delete).await;
    assert!(!env.cfn.exists(&stack));
    assert_eq!(env.cfn.writes(), [format!("DeleteStack {stack}")]);
    // 無い stack の削除は何もしない
    ok(&env.cli(), &delete).await;
    assert_eq!(env.cfn.writes().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_inbound_domain_cleanup() {
    let env = Env::new("inbclean", &inbound("support", ""));
    let stack = env.domain_stack();
    for name in [stack.as_str(), "old-domain-stack"] {
        env.cfn
            .put(name, "CREATE_COMPLETE", "hash", &[("MxValue", "x")]);
    }
    let saved = json!({
        DOMAIN: {"stack_name": stack},
        "old.example.com": {"stack_name": "old-domain-stack"},
        "gone.example.com": {"stack_name": "gone-domain-stack"},
    });
    let state = env.write_state(&json!({"resources": {"inbound_domain": saved}}));
    let args = [
        "inbound-domain-cleanup",
        "--stage",
        "prod",
        "--state",
        &state,
    ];
    let out = ok(&env.cli(), &args).await;
    let needle = "Deleting unused inbound domain old.example.com...";
    assert!(out.stderr.contains(needle), "{}", out.stderr);
    assert!(!out.stderr.contains("gone.example.com"), "{}", out.stderr);
    // 宣言に残るドメインの stack は消さない
    assert!(env.cfn.exists(&stack));
    assert_eq!(env.cfn.writes(), ["DeleteStack old-domain-stack"]);
}

// ---- pocket resource inbound ----

#[derive(clap::Parser)]
#[command(name = "resource")]
struct ResourceArgs {
    #[command(subcommand)]
    command: crate::resource::ResourceCommand,
}

/// `pocket resource inbound --stage prod --name <name> <args>`
async fn inbound_command(cli: &CliEnv, name: &str, args: &[&str]) -> Result<Out, String> {
    let head = ["resource", "inbound", "--stage", "prod", "--name", name];
    let argv = head.iter().chain(args.iter()).copied();
    let parsed = ResourceArgs::try_parse_from(argv).map_err(|e| e.to_string())?;
    let mut sink = Recorded::default();
    let result = Box::pin(crate::resource::run(cli, parsed.command, &mut sink)).await;
    let out = Out {
        stdout: sink.stdout(),
        stderr: sink.stderr(),
    };
    match result {
        Ok(()) => Ok(out),
        Err(e) => Err(format!("Error: {e:#}\n{}", out.stderr)),
    }
}

fn ses_notification(topic: &str, bucket: &str, key: &str) -> String {
    let message = json!({
        "notificationType": "Received",
        "receipt": {"action": {"type": "S3", "bucketName": bucket, "objectKey": key}},
    });
    json!({"Type": "Notification", "TopicArn": topic, "Message": message.to_string()}).to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_inbound_redrive_moves_only_valid_messages() {
    let env = Env::new("inbredrive", &inbound("support", ""));
    let stack = env.inbound_stack("support");
    let redrive = ["redrive", "--queue", "delivery"];
    // 受信スタックが無ければ止まる
    let error = inbound_command(&env.cli(), "support", &redrive)
        .await
        .unwrap_err();
    assert!(error.contains("受信スタックがありません"), "{error}");

    env.aws.activate_rule_set();
    let rule = env.place_deployed(&stack, true);
    let topic = rule.topic.clone().unwrap();
    let (dlq, main) = (
        env.output(&stack, "DeliveryDLQUrl"),
        env.output(&stack, "QueueUrl"),
    );
    // 空の DLQ では何も動かさない (最後の受け取りは long polling)
    let out = inbound_command(&env.cli(), "support", &redrive)
        .await
        .unwrap();
    assert!(
        out.stdout.starts_with("0件を受信queueへ再投入しました。"),
        "{}",
        out.stdout
    );
    assert_eq!(env.aws.receive_waits(), [2]);

    let valid: Vec<String> = (0..3)
        .map(|i| ses_notification(&topic, &rule.bucket, &format!("raw/m{i}")))
        .collect();
    for body in &valid {
        env.aws.send(&dlq, body);
    }
    let limited = ["redrive", "--queue", "delivery", "--limit", "2"];
    let out = inbound_command(&env.cli(), "support", &limited)
        .await
        .unwrap();
    assert!(
        out.stdout.starts_with("2件を受信queueへ再投入しました。"),
        "{}",
        out.stdout
    );
    assert_eq!(env.aws.receive_waits(), [2, 2]);
    // 本文を変えずに受信 queue へ送り、送ったものだけを DLQ から消す
    assert_eq!(env.aws.bodies(&main), valid[..2]);
    assert_eq!(env.aws.bodies(&dlq), valid[2..]);

    // 保存先が受信口と違う message は送らず、DLQ から消さない
    env.aws.purge();
    let foreign = ses_notification(&topic, "someone-else", "raw/x");
    env.aws.send(&dlq, &foreign);
    let error = inbound_command(&env.cli(), "support", &redrive)
        .await
        .unwrap_err();
    let needle = "想定外のSES保存先です。DLQから削除せず中止します";
    assert!(error.contains(needle), "{error}");
    assert_eq!(env.aws.bodies(&main), Vec::<String>::new());
    assert_eq!(env.aws.bodies(&dlq), [foreign]);
}

#[tokio::test(flavor = "multi_thread")]
async fn test_inbound_copy_writes_import_set_and_keeps_source() {
    // 受信口ごとに handler を分ける (同じ handler は 2 つの受信口に使えない)
    let archive = inbound("archive", "").replace("\"web.mail\"", "\"web.archive\"");
    let handler = "\n[container.web.handlers.archive]\ncommand = \"handler.archive\"\n\
                   sqs = { dead_letter_alert = { enabled = false } }\n";
    let body = format!("{}\n{archive}{handler}", inbound("support", ""));
    let env = Env::new("inbcopy", &body);
    let bucket = |name: &str| format!("{}-bucket", env.inbound_stack(name));
    let (source, target) = (bucket("support"), bucket("archive"));
    for (name, bucket) in [("support", &source), ("archive", &target)] {
        env.s3.create_bucket(bucket);
        let outputs = [("Bucket", bucket.as_str())];
        env.cfn.put(
            &env.inbound_stack(name),
            "CREATE_COMPLETE",
            "hash",
            &outputs,
        );
    }
    let raw = b"From: a@example.com\r\n\r\nhello";
    let raw_key = "raw/abc";
    let identifier = magic_pocket_rs::inbound::receipt_id(&source, raw_key);
    let metadata_key = format!("metadata/{identifier}.json");
    let metadata = json!({
        "receipt_id": identifier,
        "source": {
            "bucket": source,
            "key": raw_key,
            "version_id": "v-received",
            "sha256": hex::encode(sha2::Sha256::digest(raw)),
        },
    });
    env.s3
        .put(&source, &metadata_key, metadata.to_string().as_bytes());
    // 原本は書き換わっている。受信時の版 (受信情報の version_id) を読めば内容が一致する
    env.s3.put(&source, raw_key, b"overwritten");
    let received = {
        use aws_sdk_s3::operation::get_object::GetObjectOutput;
        use aws_sdk_s3::primitives::ByteStream;

        let source = source.clone();
        mock!(aws_sdk_s3::Client::get_object)
            .match_requests(move |request| {
                request.bucket() == Some(source.as_str())
                    && request.key() == Some(raw_key)
                    && request.version_id() == Some("v-received")
            })
            .then_output(|| {
                GetObjectOutput::builder()
                    .body(ByteStream::from_static(raw))
                    .build()
            })
    };
    let cli = env.cli_with(std::slice::from_ref(&received));
    let copy = |identifier: &str| {
        let args = [
            "copy",
            "--to-stage",
            "prod",
            "--to-name",
            "archive",
            "--receipt-id",
        ];
        [&args[..], &[identifier]]
            .concat()
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
    };
    let run = |args: Vec<String>| {
        let cli = &cli;
        async move {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            inbound_command(cli, "support", &args).await
        }
    };

    // 受信 ID の形が違えば何も読まずに止まる
    let error = run(copy("short")).await.unwrap_err();
    assert!(error.contains("受信IDは64桁のSHA256です"), "{error}");
    assert_eq!(env.s3.all_calls(), Vec::<String>::new());

    let out = run(copy(&identifier)).await.unwrap();
    let prefix = format!("imports/{identifier}/");
    assert_eq!(
        out.stdout.lines().next(),
        Some(format!("{prefix}manifest.json").as_str())
    );
    assert_eq!(received.num_calls(), 1);
    let expected: std::collections::BTreeSet<String> =
        ["raw.eml", "metadata.json", "manifest.json"]
            .iter()
            .map(|file| format!("{prefix}{file}"))
            .collect();
    assert_eq!(env.s3.keys(&target), expected);
    let copied = env.s3.object(&target, &format!("{prefix}raw.eml")).unwrap();
    assert_eq!(copied.body, raw);
    assert_eq!(copied.content_type.as_deref(), Some("message/rfc822"));
    let manifest = env.s3.body(&target, &format!("{prefix}manifest.json"));
    assert_eq!(
        serde_json::from_slice::<Json>(&manifest).unwrap(),
        json!({"schema_version": 1, "receipt_id": identifier})
    );
    // manifest は最後に書く (途中で止まった copy を、取り込める状態に見せない)
    let writes = env.s3.writes();
    assert_eq!(writes.len(), 3, "{writes:?}");
    assert_eq!(
        writes[2],
        format!("PutObject {target}/{prefix}manifest.json")
    );
    // コピー元は減らない
    let source_keys = [raw_key.to_string(), metadata_key.clone()];
    assert_eq!(env.s3.keys(&source), source_keys.into_iter().collect());

    // 受信情報の参照先が設定と違えば、何も書かずに止まる
    env.s3.remove(&target, &format!("{prefix}manifest.json"));
    env.s3.clear_calls();
    let mut tampered = metadata.clone();
    tampered["source"]["bucket"] = json!("elsewhere");
    env.s3
        .put(&source, &metadata_key, tampered.to_string().as_bytes());
    let error = run(copy(&identifier)).await.unwrap_err();
    assert!(
        error.contains("原本の参照先が設定と一致しません"),
        "{error}"
    );
    assert_eq!(env.s3.writes(), Vec::<String>::new());
}
