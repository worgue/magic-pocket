//! 状態を持つ Secrets Manager と SSM Parameter Store の fake (pocket managed secret の保存先)。
//!
//! 実 AWS に合わせている挙動:
//! - Secrets Manager: 無い secret は `ResourceNotFoundException`。削除予約中の secret の読み書きは
//!   `InvalidRequestException` で、RestoreSecret で戻る。secret は名前でも ARN でも引ける
//! - SSM: 無い parameter は `ParameterNotFound`。GetParametersByPath は path の下を名前順で返す
//!   (`recursive` でなければ直下だけ)

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use aws_sdk_secretsmanager::operation::create_secret::{CreateSecretError, CreateSecretOutput};
use aws_sdk_secretsmanager::operation::delete_secret::{DeleteSecretError, DeleteSecretOutput};
use aws_sdk_secretsmanager::operation::describe_secret::{
    DescribeSecretError, DescribeSecretOutput,
};
use aws_sdk_secretsmanager::operation::get_secret_value::{
    GetSecretValueError, GetSecretValueOutput,
};
use aws_sdk_secretsmanager::operation::put_secret_value::{
    PutSecretValueError, PutSecretValueOutput,
};
use aws_sdk_secretsmanager::operation::restore_secret::{RestoreSecretError, RestoreSecretOutput};
use aws_sdk_ssm::operation::delete_parameter::{DeleteParameterError, DeleteParameterOutput};
use aws_sdk_ssm::operation::delete_parameters::DeleteParametersOutput;
use aws_sdk_ssm::operation::get_parameter::{GetParameterError, GetParameterOutput};
use aws_sdk_ssm::operation::get_parameters_by_path::GetParametersByPathOutput;
use aws_sdk_ssm::operation::put_parameter::{PutParameterError, PutParameterOutput};
use aws_sdk_ssm::types::{Parameter, ParameterType};
use aws_smithy_mocks::{mock, MockResponse, Rule};

type Sm = aws_sdk_secretsmanager::Client;
type Ssm = aws_sdk_ssm::Client;

/// Secrets Manager の secret
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmSecret {
    pub string: String,
    /// 削除予約中か
    pub deleted: bool,
}

/// SSM の parameter
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SsmParameter {
    pub value: String,
    /// `String` / `SecureString`
    pub kind: String,
}

#[derive(Default)]
struct State {
    sm: BTreeMap<String, SmSecret>,
    ssm: BTreeMap<String, SsmParameter>,
    calls: Vec<String>,
}

fn sm_arn(name: &str) -> String {
    format!("arn:aws:secretsmanager:region:123456789012:secret:{name}-AbCdEf")
}

impl State {
    /// 名前か ARN から secret の名前を引く
    fn sm_name(&self, id: &str) -> Option<String> {
        self.sm
            .keys()
            .find(|name| *name == id || sm_arn(name) == id)
            .cloned()
    }
}

fn sm_meta(code: &str) -> aws_sdk_secretsmanager::error::ErrorMetadata {
    aws_sdk_secretsmanager::error::ErrorMetadata::builder()
        .code(code)
        .message(code)
        .build()
}

fn ssm_meta(code: &str) -> aws_sdk_ssm::error::ErrorMetadata {
    aws_sdk_ssm::error::ErrorMetadata::builder()
        .code(code)
        .message(code)
        .build()
}

/// 状態を持つ Secrets Manager + SSM。clone は同じ状態を指す
#[derive(Clone, Default)]
pub struct FakeSecrets {
    state: Arc<Mutex<State>>,
}

impl FakeSecrets {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("FakeSecrets の lock")
    }

    // --- 準備 (API を通さずに状態を置く) ---

    /// Secrets Manager に secret を置く
    pub fn put_sm(&self, name: &str, string: &str) {
        let secret = SmSecret {
            string: string.to_string(),
            deleted: false,
        };
        self.lock().sm.insert(name.to_string(), secret);
    }

    /// SSM に SecureString の parameter を置く
    pub fn put_ssm(&self, name: &str, value: &str) {
        let parameter = SsmParameter {
            value: value.to_string(),
            kind: "SecureString".to_string(),
        };
        self.lock().ssm.insert(name.to_string(), parameter);
    }

    // --- 観測 ---

    /// Secrets Manager の全 secret (名前順。削除予約中のものを含む)
    pub fn sm(&self) -> BTreeMap<String, SmSecret> {
        self.lock().sm.clone()
    }

    /// SSM の全 parameter (名前順)
    pub fn ssm(&self) -> BTreeMap<String, SsmParameter> {
        self.lock().ssm.clone()
    }

    /// 書き込み (`PutParameter <name>` / `DeleteParameter <name>` / `DeleteParameters <a>,<b>` /
    /// `CreateSecret <name>` /
    /// `PutSecretValue <name>` / `DeleteSecret <name>` / `RestoreSecret <name>`) を、呼ばれた順に返す
    pub fn writes(&self) -> Vec<String> {
        self.lock().calls.clone()
    }

    pub fn clear_calls(&self) {
        self.lock().calls.clear();
    }

    // --- rule ---

    pub fn rules(&self) -> Vec<Rule> {
        vec![
            self.get_secret_value(),
            self.describe_secret(),
            self.create_secret(),
            self.put_secret_value(),
            self.delete_secret(),
            self.restore_secret(),
            self.get_parameters_by_path(),
            self.get_parameter(),
            self.put_parameter(),
            self.delete_parameter(),
            self.delete_parameters(),
        ]
    }

    fn get_secret_value(&self) -> Rule {
        let fake = self.clone();
        mock!(Sm::get_secret_value).then_compute_response(move |input| {
            let state = fake.lock();
            let Some(name) = state.sm_name(input.secret_id().expect("secret id")) else {
                return MockResponse::Error(GetSecretValueError::ResourceNotFoundException(
                    aws_sdk_secretsmanager::types::error::ResourceNotFoundException::builder()
                        .meta(sm_meta("ResourceNotFoundException"))
                        .build(),
                ));
            };
            let secret = &state.sm[&name];
            if secret.deleted {
                return MockResponse::Error(GetSecretValueError::InvalidRequestException(
                    aws_sdk_secretsmanager::types::error::InvalidRequestException::builder()
                        .meta(sm_meta("InvalidRequestException"))
                        .build(),
                ));
            }
            MockResponse::Output(
                GetSecretValueOutput::builder()
                    .name(&name)
                    .arn(sm_arn(&name))
                    .secret_string(&secret.string)
                    .build(),
            )
        })
    }

    fn describe_secret(&self) -> Rule {
        let fake = self.clone();
        mock!(Sm::describe_secret).then_compute_response(move |input| {
            let state = fake.lock();
            match state.sm_name(input.secret_id().expect("secret id")) {
                Some(name) => MockResponse::Output(
                    DescribeSecretOutput::builder()
                        .name(&name)
                        .arn(sm_arn(&name))
                        .build(),
                ),
                None => MockResponse::Error(DescribeSecretError::ResourceNotFoundException(
                    aws_sdk_secretsmanager::types::error::ResourceNotFoundException::builder()
                        .meta(sm_meta("ResourceNotFoundException"))
                        .build(),
                )),
            }
        })
    }

    fn create_secret(&self) -> Rule {
        let fake = self.clone();
        mock!(Sm::create_secret).then_compute_response(move |input| {
            let name = input.name().expect("name");
            let mut state = fake.lock();
            state.calls.push(format!("CreateSecret {name}"));
            if state.sm.contains_key(name) {
                return MockResponse::Error(CreateSecretError::ResourceExistsException(
                    aws_sdk_secretsmanager::types::error::ResourceExistsException::builder()
                        .meta(sm_meta("ResourceExistsException"))
                        .build(),
                ));
            }
            let secret = SmSecret {
                string: input.secret_string().unwrap_or_default().to_string(),
                deleted: false,
            };
            state.sm.insert(name.to_string(), secret);
            MockResponse::Output(
                CreateSecretOutput::builder()
                    .name(name)
                    .arn(sm_arn(name))
                    .build(),
            )
        })
    }

    fn put_secret_value(&self) -> Rule {
        let fake = self.clone();
        mock!(Sm::put_secret_value).then_compute_response(move |input| {
            let mut state = fake.lock();
            let Some(name) = state.sm_name(input.secret_id().expect("secret id")) else {
                return MockResponse::Error(PutSecretValueError::ResourceNotFoundException(
                    aws_sdk_secretsmanager::types::error::ResourceNotFoundException::builder()
                        .meta(sm_meta("ResourceNotFoundException"))
                        .build(),
                ));
            };
            state.calls.push(format!("PutSecretValue {name}"));
            let secret = state.sm.get_mut(&name).expect("secret");
            if secret.deleted {
                return MockResponse::Error(PutSecretValueError::InvalidRequestException(
                    aws_sdk_secretsmanager::types::error::InvalidRequestException::builder()
                        .meta(sm_meta("InvalidRequestException"))
                        .build(),
                ));
            }
            secret.string = input.secret_string().unwrap_or_default().to_string();
            MockResponse::Output(PutSecretValueOutput::builder().name(&name).build())
        })
    }

    fn delete_secret(&self) -> Rule {
        let fake = self.clone();
        mock!(Sm::delete_secret).then_compute_response(move |input| {
            let mut state = fake.lock();
            let Some(name) = state.sm_name(input.secret_id().expect("secret id")) else {
                return MockResponse::Error(DeleteSecretError::ResourceNotFoundException(
                    aws_sdk_secretsmanager::types::error::ResourceNotFoundException::builder()
                        .meta(sm_meta("ResourceNotFoundException"))
                        .build(),
                ));
            };
            // 記録に、復旧までの日数か即時削除かを残す
            let how = match (
                input.force_delete_without_recovery(),
                input.recovery_window_in_days(),
            ) {
                (Some(true), _) => " [force]".to_string(),
                (_, Some(days)) => format!(" [{days} days]"),
                _ => String::new(),
            };
            state.calls.push(format!("DeleteSecret {name}{how}"));
            if input.force_delete_without_recovery() == Some(true) {
                state.sm.remove(&name);
            } else {
                state.sm.get_mut(&name).expect("secret").deleted = true;
            }
            MockResponse::Output(DeleteSecretOutput::builder().name(&name).build())
        })
    }

    fn restore_secret(&self) -> Rule {
        let fake = self.clone();
        mock!(Sm::restore_secret).then_compute_response(move |input| {
            let mut state = fake.lock();
            let Some(name) = state.sm_name(input.secret_id().expect("secret id")) else {
                return MockResponse::Error(RestoreSecretError::ResourceNotFoundException(
                    aws_sdk_secretsmanager::types::error::ResourceNotFoundException::builder()
                        .meta(sm_meta("ResourceNotFoundException"))
                        .build(),
                ));
            };
            state.calls.push(format!("RestoreSecret {name}"));
            state.sm.get_mut(&name).expect("secret").deleted = false;
            MockResponse::Output(RestoreSecretOutput::builder().name(&name).build())
        })
    }

    fn get_parameters_by_path(&self) -> Rule {
        let fake = self.clone();
        mock!(Ssm::get_parameters_by_path).then_compute_output(move |input| {
            let path = input.path().expect("path");
            let prefix = format!("{}/", path.trim_end_matches('/'));
            let recursive = input.recursive() == Some(true);
            let state = fake.lock();
            let parameters: Vec<Parameter> = state
                .ssm
                .iter()
                .filter(|(name, _)| {
                    name.strip_prefix(&prefix)
                        .is_some_and(|rest| recursive || !rest.contains('/'))
                })
                .map(|(name, parameter)| {
                    Parameter::builder()
                        .name(name)
                        .value(&parameter.value)
                        .r#type(ParameterType::from(parameter.kind.as_str()))
                        .build()
                })
                .collect();
            GetParametersByPathOutput::builder()
                .set_parameters(Some(parameters))
                .build()
        })
    }

    fn get_parameter(&self) -> Rule {
        let fake = self.clone();
        mock!(Ssm::get_parameter).then_compute_response(move |input| {
            let name = input.name().expect("name");
            let state = fake.lock();
            match state.ssm.get(name) {
                Some(parameter) => MockResponse::Output(
                    GetParameterOutput::builder()
                        .parameter(
                            Parameter::builder()
                                .name(name)
                                .value(&parameter.value)
                                .r#type(ParameterType::from(parameter.kind.as_str()))
                                .build(),
                        )
                        .build(),
                ),
                None => MockResponse::Error(GetParameterError::ParameterNotFound(
                    aws_sdk_ssm::types::error::ParameterNotFound::builder()
                        .meta(ssm_meta("ParameterNotFound"))
                        .build(),
                )),
            }
        })
    }

    fn put_parameter(&self) -> Rule {
        let fake = self.clone();
        mock!(Ssm::put_parameter).then_compute_response(move |input| {
            let name = input.name().expect("name");
            let mut state = fake.lock();
            state.calls.push(format!("PutParameter {name}"));
            if state.ssm.contains_key(name) && input.overwrite() != Some(true) {
                return MockResponse::Error(PutParameterError::ParameterAlreadyExists(
                    aws_sdk_ssm::types::error::ParameterAlreadyExists::builder()
                        .meta(ssm_meta("ParameterAlreadyExists"))
                        .build(),
                ));
            }
            let parameter = SsmParameter {
                value: input.value().expect("value").to_string(),
                kind: input
                    .r#type()
                    .map(|kind| kind.as_str().to_string())
                    .unwrap_or_else(|| "String".to_string()),
            };
            state.ssm.insert(name.to_string(), parameter);
            MockResponse::Output(PutParameterOutput::builder().build())
        })
    }

    fn delete_parameter(&self) -> Rule {
        let fake = self.clone();
        mock!(Ssm::delete_parameter).then_compute_response(move |input| {
            let name = input.name().expect("name");
            let mut state = fake.lock();
            if state.ssm.remove(name).is_none() {
                return MockResponse::Error(DeleteParameterError::ParameterNotFound(
                    aws_sdk_ssm::types::error::ParameterNotFound::builder()
                        .meta(ssm_meta("ParameterNotFound"))
                        .build(),
                ));
            }
            state.calls.push(format!("DeleteParameter {name}"));
            MockResponse::Output(DeleteParameterOutput::builder().build())
        })
    }

    fn delete_parameters(&self) -> Rule {
        let fake = self.clone();
        mock!(Ssm::delete_parameters).then_compute_output(move |input| {
            let mut state = fake.lock();
            state
                .calls
                .push(format!("DeleteParameters {}", input.names().join(",")));
            let mut deleted = Vec::new();
            for name in input.names() {
                if state.ssm.remove(name).is_some() {
                    deleted.push(name.clone());
                }
            }
            DeleteParametersOutput::builder()
                .set_deleted_parameters(Some(deleted))
                .build()
        })
    }
}
