//! Context の外部入力 (Route53 の hosted zone・Secrets Manager の managed secret・git の
//! short hash・managed_assets のファイル) を、共有 test vector の `external` の値で置く。
//!
//! `external` は vector を作るときに runtime (Python) が実際に引いた値
//! (`tests/vectors/generate_settings_vectors.py`)

use std::os::unix::fs::PermissionsExt as _;

use aws_sdk_route53::operation::list_hosted_zones::ListHostedZonesOutput;
use aws_sdk_route53::types::HostedZone as Zone;
use aws_sdk_secretsmanager::operation::get_secret_value::{
    GetSecretValueError, GetSecretValueOutput,
};
use aws_sdk_secretsmanager::types::error::ResourceNotFoundException;
use aws_smithy_mocks::{mock, MockResponse, Rule};
use serde_json::Value as Json;

use super::Project;

/// vector の `external` (Python が引いた値) を返す Route53 と Secrets Manager
pub fn external_rules(external: &Json) -> Vec<Rule> {
    vec![hosted_zones_rule(external), secrets_rule(external)]
}

/// `external` の hosted zone を返す Route53
pub fn hosted_zones_rule(external: &Json) -> Rule {
    let zones: Vec<Zone> = external["hosted_zones"]
        .as_array()
        .expect("hosted_zones")
        .iter()
        .map(|zone| {
            Zone::builder()
                .id(zone["Id"].as_str().expect("Id"))
                .name(zone["Name"].as_str().expect("Name"))
                .caller_reference("vector")
                .build()
                .expect("zone")
        })
        .collect();
    mock!(aws_sdk_route53::Client::list_hosted_zones).then_compute_output(move |_| {
        ListHostedZonesOutput::builder()
            .set_hosted_zones(Some(zones.clone()))
            .marker("")
            .is_truncated(false)
            .max_items(100)
            .build()
            .expect("zones")
    })
}

/// `external` の managed secret (ARN が null のものは未作成) を返す Secrets Manager
fn secrets_rule(external: &Json) -> Rule {
    let arns = external["secret_arns"].clone();
    mock!(aws_sdk_secretsmanager::Client::get_secret_value).then_compute_response(move |input| {
        let key = input.secret_id().expect("secret id");
        // vector に無い secret を引いたら、Python と違う読み方をしている
        let arn = arns
            .get(key)
            .unwrap_or_else(|| panic!("{key} は vector に無い"));
        match arn.as_str() {
            Some(arn) => MockResponse::Output(
                GetSecretValueOutput::builder()
                    .arn(arn)
                    .secret_string("{}")
                    .build(),
            ),
            None => {
                let meta = aws_sdk_secretsmanager::error::ErrorMetadata::builder()
                    .code("ResourceNotFoundException")
                    .message("secret not found")
                    .build();
                MockResponse::Error(GetSecretValueError::ResourceNotFoundException(
                    ResourceNotFoundException::builder().meta(meta).build(),
                ))
            }
        }
    })
}

/// `external` の `dir_files` と、`git_short_hash` を返す偽の git を project に置く。
/// 戻り値は偽の git を置いた dir (`PATH` に渡す)
pub fn place_external(prj: &Project, external: &Json) -> String {
    for (dir, files) in external["dir_files"].as_object().expect("dir_files") {
        for file in files.as_array().expect("files") {
            prj.write(&format!("{dir}/{}", file.as_str().expect("file")), "x");
        }
    }
    let hash = external["git_short_hash"].as_str().expect("hash");
    prj.write("bin/git", &format!("#!/bin/sh\necho {hash}\n"));
    let git = prj.root.join("bin/git");
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    prj.root.join("bin").display().to_string()
}
