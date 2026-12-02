//! CloudFormation の stack の応答 (describe と delete が連動するだけの小さな状態)。
//!
//! stack の作成・更新の中身 (template・parameter) は持たない。作成・更新を確かめるテストは、
//! 応答の rule を別に並べる

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use aws_sdk_cloudformation::error::ErrorMetadata;
use aws_sdk_cloudformation::operation::delete_stack::DeleteStackOutput;
use aws_sdk_cloudformation::operation::describe_stacks::{
    DescribeStacksError, DescribeStacksOutput,
};
use aws_sdk_cloudformation::operation::list_stacks::ListStacksOutput;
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
        };
        self.lock().stacks.insert(name.to_string(), stack);
    }

    pub fn exists(&self, name: &str) -> bool {
        self.lock().stacks.contains_key(name)
    }

    /// 書き込み (`DeleteStack <name>`) を、呼ばれた順に返す
    pub fn writes(&self) -> Vec<String> {
        self.lock()
            .calls
            .iter()
            .filter(|call| call.starts_with("DeleteStack "))
            .cloned()
            .collect()
    }

    pub fn rules(&self) -> Vec<Rule> {
        vec![
            self.describe_stacks(),
            self.list_stacks(),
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
                .creation_time(DateTime::from_secs(0));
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
