//! template vector (`tests/data/template_vectors`) との照合。
//!
//! 入力の toml から Context を組み、vector に同梱された外部入力 (`stack_external`) を
//! 渡して全 stack を描画する。template のテキスト・stack 名・region・capabilities・
//! tags・Export 名・template hash が固定の期待値と一致することを確かめる。期待値は
//! Python 版 CLI (0.49 まで) の出力で、deploy 済みの stack の template hash を変えない
//! ための固定。
//!
//! template や描画を意図して変えたときは `just vectors`
//! (`POCKET_UPDATE_VECTORS=1 cargo test …`) で期待値 (manifest の `stacks`・template の
//! テキスト・`*.input.json`・`roles.json`) を書き直し、差分を review する。manifest の
//! 入力側 (`input` / `stage` / `context` / `external` / `stack_external`) と
//! `documents.json` (API に直接書く文書の期待値) は手で書く。新しい入力を足すときは、
//! 入力側だけの manifest.json を置いて書き直しを実行する。

use std::collections::BTreeMap;
use std::path::Path;

use magic_pocket_settings::context::Context;
use serde_json::Value as Json;

use super::cloudfront::{self, CloudFrontInputs};
use super::container::{self, ContainerInputs, RdsState};
use super::render::{render_template, sort_keys, LAST_VARIABLES};
use super::testing::{
    context, pretty, read_json, read_text, repo_root, update_vectors, vector_dirs, write_text,
};
use super::{inbound, vpc, StackOutputs, StackTemplate};
use crate::deploy::template_secrets::{self, ORIGIN_VERIFY_SECRET_KEY};

fn string_map(value: &Json) -> BTreeMap<String, String> {
    value
        .as_object()
        .map(|map| {
            map.iter()
                .map(|(k, v)| (k.clone(), v.as_str().expect("文字列").to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn stack_output(external: &Json, name: &str) -> Option<StackOutputs> {
    let output = &external["stack_outputs"][name];
    output.is_object().then(|| string_map(output))
}

/// container の authorizer に渡す sha256。vector は secret を cloudfront の名前ごとに持つので、
/// その container を lambda route に載せた cloudfront の値から計算する。専用にしていない
/// cloudfront の値はどれも同じなので、載っていない container では最初の 1 つを使う
fn origin_verify_sha256(ctx: &Context, container: &str, secrets: &Json) -> String {
    let secrets = &secrets["origin_verify_secret"];
    let secret = ctx
        .cloudfront
        .values()
        .find(|cf| {
            cf.routes.iter().any(|r| {
                let handler = r.handler.as_deref().unwrap_or_default();
                r.is_lambda && handler.split('.').next() == Some(container)
            })
        })
        .and_then(|cf| secrets.get(&cf.name))
        .or_else(|| secrets.as_object().and_then(|map| map.values().next()))
        .and_then(Json::as_str);
    let stored = match secret {
        Some(secret) => serde_json::json!({ORIGIN_VERIFY_SECRET_KEY: secret}),
        None => serde_json::json!({}),
    };
    template_secrets::origin_verify_sha256(stored.as_object().expect("object")).unwrap_or_default()
}

fn opt_string(value: &Json) -> Option<String> {
    value.as_str().map(str::to_string)
}

/// 描画した stack (種別・stack・template に渡した変数)。inbound 系は template を使わない
struct Built {
    kind: &'static str,
    stack: StackTemplate,
    variables: Option<Json>,
}

#[derive(Default)]
struct Stacks(Vec<Built>);

impl Stacks {
    fn push(&mut self, (kind, stack): (&'static str, StackTemplate)) {
        let variables = LAST_VARIABLES.take();
        self.0.push(Built {
            kind,
            stack,
            variables,
        });
    }
}

/// deploy が作る stack を deploy の順 (種別, stack) で組む
fn build_stacks(ctx: &Context, external: &Json) -> Stacks {
    let secrets = &external["secrets"];
    let mut stacks = Stacks::default();
    LAST_VARIABLES.take(); // 前の描画の変数を、template を使わない stack のものにしない
    for cf in ctx.cloudfront.values() {
        if cf.domain.as_deref().is_some_and(|d| !d.is_empty()) {
            stacks.push(("acm", cloudfront::acm_stack(cf).expect("acm")));
        }
    }
    for cf in ctx.cloudfront.values() {
        if cf.waf.is_some() {
            let values = string_map(&secrets["waf_allow_secret_values"][&cf.name]);
            stacks.push(("waf", cloudfront::waf_stack(cf, &values).expect("waf")));
        }
    }
    for domain in ctx.inbound_domain.values() {
        let zone = external["inbound_domain_hosted_zone_ids"][&domain.stack_name].as_str();
        stacks.push((
            "inbound_domain",
            inbound::inbound_domain_stack(domain, zone),
        ));
    }
    let mut vpc_names: Vec<&str> = Vec::new();
    for c in ctx.container.values() {
        let Some(v) = c.vpc.as_ref().filter(|v| v.manage) else {
            continue;
        };
        if vpc_names.contains(&v.name.as_str()) {
            continue;
        }
        vpc_names.push(&v.name);
        let efs = external["efs_filesystem_id"].as_str();
        stacks.push(("vpc", vpc::vpc_stack(v, efs).expect("vpc")));
    }
    for cf in ctx.cloudfront.values() {
        if cf.signing_key.as_deref().is_some_and(|k| !k.is_empty()) {
            let pem = secrets["signing_public_key_pem"][&cf.name]
                .as_str()
                .unwrap_or_default();
            stacks.push((
                "cloudfront_keys",
                cloudfront::keys_stack(cf, pem).expect("keys"),
            ));
        }
    }
    let mut names: Vec<&String> = ctx.container.keys().collect();
    names.sort();
    for name in names {
        let c = ctx.container.get(name).expect("container");
        let rds = &external["rds"];
        let inputs = ContainerInputs {
            rds: RdsState {
                security_group_id: opt_string(&rds["security_group_id"]),
                endpoint: opt_string(&rds["cluster"]["Endpoint"]),
                port: rds["cluster"]["Port"].as_i64(),
                master_user_secret_arn: opt_string(
                    &rds["cluster"]["MasterUserSecret"]["SecretArn"],
                ),
                static_secret_arn: opt_string(&rds["static_secret_arn"]),
            },
            dsql_identifier: opt_string(&external["dsql_identifier"]),
            vpc_output: c
                .vpc
                .as_ref()
                .and_then(|v| stack_output(external, &vpc::stack_name(v))),
            origin_verify_sha256: origin_verify_sha256(ctx, name, secrets),
            image_digest: opt_string(&external["image_digest"]),
        };
        let stack = container::container_stack(
            c,
            ctx.rds.as_ref(),
            ctx.dsql.as_ref(),
            ctx.scheduler.get(name),
            &inputs,
        )
        .expect("container");
        stacks.push(("container", stack));
    }
    for inlet in ctx.inbound.values() {
        let binding = &external["inbound_bindings"][&inlet.resource_name];
        let rule_set = binding["rule_set"].as_str().expect("rule_set");
        let stack = inbound::inbound_stack(inlet, rule_set, binding["after"].as_str());
        stacks.push(("inbound", stack));
    }
    for cf in ctx.cloudfront.values() {
        let inputs = CloudFrontInputs {
            acm_output: stack_output(external, &cloudfront::acm_stack_name(cf)),
            waf_output: stack_output(external, &cloudfront::waf_stack_name(cf)),
            origin_verify_secret: secrets["origin_verify_secret"][&cf.name]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        };
        stacks.push((
            "cloudfront",
            cloudfront::cloudfront_stack(cf, &inputs).expect("cloudfront"),
        ));
    }
    stacks
}

/// manifest の `stacks` の要素
fn entry(built: &Built) -> Json {
    let Built {
        kind,
        stack,
        variables,
    } = built;
    let base = format!("{kind}.{}", stack.name);
    let ext = if variables.is_some() { "yaml" } else { "json" };
    let mut entry = serde_json::json!({
        "kind": kind,
        "name": stack.name,
        "region": stack.region,
        "capabilities": stack.capabilities,
        "tags": tags(stack),
        "export": stack.export,
        "template_hash": stack.template_hash(),
        "file": format!("{base}.{ext}"),
    });
    if variables.is_some() {
        entry["input_file"] = Json::from(format!("{base}.input.json"));
    }
    entry
}

fn tags(stack: &StackTemplate) -> Vec<Json> {
    stack
        .tags
        .iter()
        .map(|(k, v)| serde_json::json!({"Key": k, "Value": v}))
        .collect()
}

/// 1 入力の期待値を書き直す
fn update(dir: &Path, manifest: &Json, stacks: &Stacks) {
    let mut manifest = manifest.clone();
    let entries: Vec<Json> = stacks.0.iter().map(entry).collect();
    for (built, entry) in stacks.0.iter().zip(&entries) {
        let body = built.stack.body.clone() + "\n";
        write_text(&dir.join(entry["file"].as_str().unwrap()), &body);
        let Some(variables) = &built.variables else {
            continue;
        };
        // 今の変数で同じテキストになるなら、変数のファイルは変えない
        let path = dir.join(entry["input_file"].as_str().unwrap());
        let same = path.is_file()
            && render_template(template_name(built.kind), &read_json(&path))
                .is_ok_and(|text| text == built.stack.body);
        if !same {
            write_text(&path, &pretty(variables));
        }
    }
    manifest["stacks"] = Json::from(entries);
    let manifest = sort_keys(manifest);
    for path in unlisted_files(dir, &manifest) {
        std::fs::remove_file(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    }
    write_text(&dir.join("manifest.json"), &pretty(&manifest));
}

fn template_name(kind: &str) -> &str {
    match kind {
        "acm" => "cloudfront_acm",
        "waf" => "cloudfront_waf",
        other => other,
    }
}

/// ディレクトリにあって manifest が参照しないファイル
fn unlisted_files(dir: &Path, manifest: &Json) -> Vec<std::path::PathBuf> {
    let mut listed = vec!["manifest.json", "roles.json", "documents.json"];
    for stack in manifest["stacks"].as_array().expect("stacks") {
        listed.extend(stack["file"].as_str());
        listed.extend(stack["input_file"].as_str());
    }
    std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .filter(|path| !listed.iter().any(|name| path.ends_with(name)))
        .collect()
}

/// 1 件の stack を manifest の要素と比べ、違いを返す
fn compare(dir: &Path, want: &Json, got: &StackTemplate) -> Vec<String> {
    let mut problems = Vec::new();
    let file = dir.join(want["file"].as_str().expect("file"));
    let want_body = read_text(&file);
    if got.body.clone() + "\n" != want_body {
        problems.push(format!(
            "template が違います: {}",
            first_difference(&got.body, &want_body)
        ));
    }
    for (label, got_value, want_value) in [
        ("region", Json::from(got.region.clone()), &want["region"]),
        (
            "capabilities",
            Json::from(got.capabilities.clone()),
            &want["capabilities"],
        ),
        ("tags", Json::from(tags(got)), &want["tags"]),
        ("export", Json::Object(got.export.clone()), &want["export"]),
        (
            "template_hash",
            Json::from(got.template_hash()),
            &want["template_hash"],
        ),
    ] {
        if &got_value != want_value {
            problems.push(format!(
                "{label} が違います (rust {got_value} / vector {want_value})"
            ));
        }
    }
    problems
}

fn first_difference(got: &str, want: &str) -> String {
    for (i, (g, w)) in got.lines().zip(want.lines()).enumerate() {
        if g != w {
            return format!("{} 行目\n    rust:   {g:?}\n    vector: {w:?}", i + 1);
        }
    }
    format!(
        "行数が違います (rust {} / vector {})",
        got.lines().count(),
        want.lines().count()
    )
}

#[test]
fn test_stacks_match_vectors() {
    let root = repo_root();
    let mut failures = Vec::new();
    let mut count = 0;
    for dir in vector_dirs() {
        let manifest = read_json(&dir.join("manifest.json"));
        let ctx = context(&root, &manifest);
        let stacks = build_stacks(&ctx, &manifest["stack_external"]);
        if update_vectors() {
            update(&dir, &manifest, &stacks);
            continue;
        }
        for path in unlisted_files(&dir, &manifest) {
            failures.push(format!("{}: manifest に無いファイルです", path.display()));
        }
        let wanted: Vec<&Json> = manifest["stacks"]
            .as_array()
            .expect("stacks")
            .iter()
            .collect();
        let got_names: Vec<(&str, &str)> = stacks
            .0
            .iter()
            .map(|b| (b.kind, b.stack.name.as_str()))
            .collect();
        let want_names: Vec<(&str, &str)> = wanted
            .iter()
            .map(|s| (s["kind"].as_str().unwrap(), s["name"].as_str().unwrap()))
            .collect();
        if got_names != want_names {
            failures.push(format!(
                "{}: stack の並びが違います\n  rust:   {got_names:?}\n  vector: {want_names:?}",
                dir.display()
            ));
            continue;
        }
        for (want, built) in wanted.iter().zip(&stacks.0) {
            let got = &built.stack;
            count += 1;
            for problem in compare(&dir, want, got) {
                failures.push(format!("{} {}: {problem}", dir.display(), got.name));
            }
        }
    }
    if update_vectors() {
        return;
    }
    assert!(
        failures.is_empty(),
        "{} 件の違い ({count} stack 中):\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert!(count > 100, "vector が少なすぎます: {count}");
}
