//! CloudFormation の stack の応答 (作成・更新・削除と describe が連動するだけの小さな状態)。
//!
//! 作成・更新は直後に完了した状態 (`CREATE_COMPLETE` / `UPDATE_COMPLETE`) になり、渡された
//! tag と template のテキストを持つ。resource や output は作らない (output は [`FakeCfn::put`] で置く)

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use aws_sdk_cloudformation::error::ErrorMetadata;
use aws_sdk_cloudformation::operation::create_stack::CreateStackOutput;
use aws_sdk_cloudformation::operation::delete_stack::DeleteStackOutput;
use aws_sdk_cloudformation::operation::describe_stacks::{
    DescribeStacksError, DescribeStacksOutput,
};
use aws_sdk_cloudformation::operation::get_template::{GetTemplateError, GetTemplateOutput};
use aws_sdk_cloudformation::operation::list_stacks::ListStacksOutput;
use aws_sdk_cloudformation::operation::update_stack::UpdateStackOutput;
use aws_sdk_cloudformation::primitives::DateTime;
use aws_sdk_cloudformation::types::{Output, Stack, StackStatus, StackSummary, Tag};
use aws_sdk_cloudformation::Client;
use aws_smithy_mocks::{mock, MockResponse, Rule};

/// template の hash を入れる tag (deploy 済みと判定される印)
pub const TEMPLATE_HASH_TAG: &str = "pocket:template_hash";

#[derive(Clone, Debug)]
struct StackState {
    status: String,
    tags: Vec<(String, String)>,
    outputs: Vec<(String, String)>,
    body: String,
    /// 作成の時刻 (epoch 秒)
    created: i64,
}

#[derive(Default)]
struct State {
    stacks: BTreeMap<String, StackState>,
    calls: Vec<String>,
}

/// stack の有無・状態・tag・output を持つ CloudFormation。clone は同じ状態を指す
#[derive(Clone, Default)]
pub struct FakeCfn {
    state: Arc<Mutex<State>>,
}

impl FakeCfn {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("FakeCfn の lock")
    }

    /// stack を置く (`template_hash` は `pocket:template_hash` の tag)
    pub fn put(&self, name: &str, status: &str, template_hash: &str, outputs: &[(&str, &str)]) {
        let stack = StackState {
            status: status.to_string(),
            tags: vec![(TEMPLATE_HASH_TAG.to_string(), template_hash.to_string())],
            outputs: outputs
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            body: String::new(),
            created: 0,
        };
        self.lock().stacks.insert(name.to_string(), stack);
    }

    /// 置いた stack の template のテキストを決める (deploy 済みの template として読まれる)
    pub fn set_body(&self, name: &str, body: &str) {
        self.lock().stacks.get_mut(name).expect("stack").body = body.to_string();
    }

    /// 置いた stack の作成の時刻 (epoch 秒) を決める (既定は 0)
    pub fn set_created(&self, name: &str, epoch_secs: i64) {
        self.lock().stacks.get_mut(name).expect("stack").created = epoch_secs;
    }

    /// stack を API を通さずに消す
    pub fn remove(&self, name: &str) {
        self.lock().stacks.remove(name);
    }

    pub fn exists(&self, name: &str) -> bool {
        self.lock().stacks.contains_key(name)
    }

    /// stack の状態 (`CREATE_COMPLETE` 等)。無ければ `None`
    pub fn status(&self, name: &str) -> Option<String> {
        self.lock().stacks.get(name).map(|s| s.status.clone())
    }

    /// stack の tag の値
    pub fn tag(&self, name: &str, key: &str) -> Option<String> {
        let state = self.lock();
        let tags = &state.stacks.get(name)?.tags;
        tags.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    /// 作成・更新で渡された template のテキスト
    pub fn body(&self, name: &str) -> Option<String> {
        self.lock().stacks.get(name).map(|s| s.body.clone())
    }

    /// 書き込み (`CreateStack <name>` / `UpdateStack <name>` / `DeleteStack <name>`) を、
    /// 呼ばれた順に返す
    pub fn writes(&self) -> Vec<String> {
        self.lock()
            .calls
            .iter()
            .filter(|call| !call.starts_with("DescribeStacks "))
            .cloned()
            .collect()
    }

    pub fn clear_calls(&self) {
        self.lock().calls.clear();
    }

    pub fn rules(&self) -> Vec<Rule> {
        vec![
            self.describe_stacks(),
            self.list_stacks(),
            self.get_template(),
            self.create_stack(),
            self.update_stack(),
            self.delete_stack(),
        ]
    }

    fn describe_stacks(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::describe_stacks).then_compute_response(move |input| {
            let name = input.stack_name().expect("stack name");
            let mut state = fake.lock();
            state.calls.push(format!("DescribeStacks {name}"));
            let Some(stack) = state.stacks.get(name) else {
                // 実 AWS の「stack が無い」応答
                return MockResponse::Error(DescribeStacksError::generic(
                    ErrorMetadata::builder()
                        .code("ValidationError")
                        .message(format!("Stack with id {name} does not exist"))
                        .build(),
                ));
            };
            let mut built = Stack::builder()
                .stack_name(name)
                .stack_id(format!(
                    "arn:aws:cloudformation:region:123456789012:stack/{name}/id"
                ))
                .stack_status(StackStatus::from(stack.status.as_str()))
                .creation_time(DateTime::from_secs(stack.created));
            for (key, value) in &stack.tags {
                built = built.tags(Tag::builder().key(key).value(value).build());
            }
            for (key, value) in &stack.outputs {
                built = built.outputs(
                    Output::builder()
                        .output_key(key)
                        .output_value(value)
                        .build(),
                );
            }
            MockResponse::Output(
                DescribeStacksOutput::builder()
                    .stacks(built.build())
                    .build(),
            )
        })
    }

    /// 今ある stack の一覧 (1 回の応答に全部を入れる)
    fn list_stacks(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::list_stacks).then_compute_output(move |_| {
            let state = fake.lock();
            let summaries = state
                .stacks
                .iter()
                .map(|(name, stack)| {
                    StackSummary::builder()
                        .stack_name(name)
                        .stack_status(StackStatus::from(stack.status.as_str()))
                        .creation_time(DateTime::from_secs(0))
                        .build()
                })
                .collect();
            ListStacksOutput::builder()
                .set_stack_summaries(Some(summaries))
                .build()
        })
    }

    fn get_template(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::get_template).then_compute_response(move |input| {
            let name = input.stack_name().expect("stack name");
            let state = fake.lock();
            let Some(stack) = state.stacks.get(name) else {
                return MockResponse::Error(GetTemplateError::generic(
                    ErrorMetadata::builder()
                        .code("ValidationError")
                        .message(format!("Stack with id {name} does not exist"))
                        .build(),
                ));
            };
            MockResponse::Output(
                GetTemplateOutput::builder()
                    .template_body(&stack.body)
                    .build(),
            )
        })
    }

    fn create_stack(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::create_stack).then_compute_output(move |input| {
            let name = input.stack_name().expect("stack name");
            let mut state = fake.lock();
            assert!(!state.stacks.contains_key(name), "{name} は既に在る");
            state.calls.push(format!("CreateStack {name}"));
            let stack = StackState {
                status: "CREATE_COMPLETE".to_string(),
                tags: request_tags(input.tags()),
                outputs: Vec::new(),
                body: input.template_body().unwrap_or_default().to_string(),
                created: 0,
            };
            state.stacks.insert(name.to_string(), stack);
            CreateStackOutput::builder().build()
        })
    }

    fn update_stack(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::update_stack).then_compute_output(move |input| {
            let name = input.stack_name().expect("stack name");
            let mut state = fake.lock();
            state.calls.push(format!("UpdateStack {name}"));
            let stack = state.stacks.get_mut(name).expect("更新する stack が無い");
            stack.status = "UPDATE_COMPLETE".to_string();
            stack.tags = request_tags(input.tags());
            stack.body = input.template_body().unwrap_or_default().to_string();
            UpdateStackOutput::builder().build()
        })
    }

    fn delete_stack(&self) -> Rule {
        let fake = self.clone();
        mock!(Client::delete_stack).then_compute_output(move |input| {
            let name = input.stack_name().expect("stack name");
            let mut state = fake.lock();
            state.calls.push(format!("DeleteStack {name}"));
            state.stacks.remove(name);
            DeleteStackOutput::builder().build()
        })
    }
}

fn request_tags(tags: &[Tag]) -> Vec<(String, String)> {
    tags.iter()
        .map(|tag| {
            (
                tag.key().unwrap_or_default().to_string(),
                tag.value().unwrap_or_default().to_string(),
            )
        })
        .collect()
}
