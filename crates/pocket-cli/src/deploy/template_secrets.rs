//! template と KVS に入る値を managed secret から取り出す (Python 版の各 resource の
//! `_prepare_*`)。
//!
//! store を読んだ後の取り出しだけを持つ (読むのは呼び手)。status と deploy が同じ
//! 取り出しと警告を使う。

use std::collections::BTreeMap;

use anyhow::{anyhow, Result};
use base64::Engine as _;
use magic_pocket_settings::context::{
    CloudFrontContext, ContainerContext, Context, SecretsContext,
};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};

use super::secret_store::ManagedSecrets;
use crate::status::sink::Sink;

/// origin verify の secret を入れる managed secret の key (Python の `ORIGIN_VERIFY_SECRET_KEY`)
pub const ORIGIN_VERIFY_SECRET_KEY: &str = "POCKET_ORIGIN_VERIFY_SECRET";

/// managed secret の key を持つ store view (shared → 名前順の container)。
/// Python の `Context.managed_secret_view`
pub fn managed_secret_view<'c>(ctx: &'c Context, key: &str) -> Option<&'c SecretsContext> {
    if let Some(shared) = ctx.secrets.as_ref() {
        if shared.managed.contains_key(key) {
            return Some(shared);
        }
    }
    let mut names: Vec<&String> = ctx.container.keys().collect();
    names.sort();
    names.into_iter().find_map(|name| {
        ctx.container
            .get(name)
            .and_then(|c| c.secrets.as_ref())
            .filter(|view| view.managed.contains_key(key))
    })
}

/// container の origin verify の secret を持つ store view。cloudfront の
/// `dedicated_origin_verify_secret` で専用にした container は container store、
/// 他は project 共有の store
pub fn container_origin_verify_view<'c>(
    ctx: &'c Context,
    container: &'c ContainerContext,
) -> Option<&'c SecretsContext> {
    if container.dedicated_origin_verify {
        container.secrets.as_ref()
    } else {
        ctx.secrets.as_ref()
    }
}

/// cloudfront の lambda route の origin に付ける secret を持つ store view
/// (lambda route が無ければ `None`)。
///
/// 専用の secret の cloudfront は lambda route の container が 1 つだけで、共有の cloudfront
/// の container はどれも共有の store を使うので、先頭の lambda route の container から決まる
pub fn cloudfront_origin_verify_view<'c>(
    ctx: &'c Context,
    cf: &CloudFrontContext,
) -> Option<&'c SecretsContext> {
    let handler = cf.routes.iter().find(|r| r.is_lambda)?.handler.as_deref()?;
    let (container, _) = handler.split_once('.')?;
    container_origin_verify_view(ctx, ctx.container.get(container)?)
}

/// 署名用の公開鍵 (PEM)。無ければ空文字
pub fn signing_public_key_pem(
    key: &str,
    secrets: &ManagedSecrets,
    sink: &mut dyn Sink,
) -> Result<String> {
    let Some(data) = secrets.get(key) else {
        sink.warning(&format!(
            "signing_key '{key}' not found in managed secrets. \
             Deploy the container first to generate the key."
        ));
        return Ok(String::new());
    };
    let Some(public) = data.get("pub").and_then(Json::as_str) else {
        return Ok(String::new());
    };
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(public)
        .map_err(|e| anyhow!("signing_key '{key}' の公開鍵を base64 として読めません: {e}"))?;
    Ok(String::from_utf8(decoded)?)
}

/// WAF の allow rule が照合する header secret (文字列のものだけ)
pub fn waf_allow_secret_values(
    keys: &[String],
    secrets: &ManagedSecrets,
) -> BTreeMap<String, String> {
    keys.iter()
        .filter_map(|key| {
            let value = secrets.get(key).and_then(Json::as_str)?;
            Some((key.clone(), value.to_string()))
        })
        .collect()
}

/// origin verify の secret。無ければ警告して空文字
pub fn origin_verify_secret(secrets: &ManagedSecrets, sink: &mut dyn Sink) -> String {
    match secrets.get(ORIGIN_VERIFY_SECRET_KEY).and_then(Json::as_str) {
        Some(value) => value.to_string(),
        None => {
            sink.warning(&format!(
                "origin verify secret '{ORIGIN_VERIFY_SECRET_KEY}' が managed secrets に見つかりません"
            ));
            String::new()
        }
    }
}

/// origin verify の secret の sha256 (hex)。store に無ければ `None`。
/// container の authorizer の Lambda には、secret そのものではなくこの値を渡す
pub fn origin_verify_sha256(secrets: &ManagedSecrets) -> Option<String> {
    let secret = secrets
        .get(ORIGIN_VERIFY_SECRET_KEY)
        .and_then(Json::as_str)?;
    Some(hex::encode(Sha256::digest(secret.as_bytes())))
}

/// KVS に書く token_secret の値。無い・文字列でないときは警告して `None`
pub fn token_secret_value(
    key: &str,
    secrets: &ManagedSecrets,
    sink: &mut dyn Sink,
) -> Option<String> {
    match secrets.get(key) {
        Some(Json::String(value)) => Some(value.clone()),
        Some(_) => {
            sink.warning(&format!("token_secret の値が文字列ではありません: {key}"));
            None
        }
        None => {
            sink.warning(&format!(
                "token_secret '{key}' が managed secrets に見つかりません"
            ));
            None
        }
    }
}

/// KVS に書く basic 認証の期待値 (`Basic <base64(user:pass)>`)。
/// 値が `user:pass` の形でなければ警告して `None`
pub fn basic_auth_expected(
    key: &str,
    secrets: &ManagedSecrets,
    sink: &mut dyn Sink,
) -> Option<String> {
    match secrets.get(key).and_then(Json::as_str) {
        Some(value) if value.contains(':') => Some(format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(value)
        )),
        _ => {
            sink.warning(&format!(
                "basic_auth '{key}' の値が 'user:pass' 形式ではありません"
            ));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::stack::testing::vector_context;
    use crate::status::sink::Recorded;

    fn secrets(value: Json) -> ManagedSecrets {
        value.as_object().expect("object").clone()
    }

    #[test]
    fn test_basic_auth_expected_encodes_user_and_password() {
        let mut sink = Recorded::default();
        let stored = secrets(json!({"AUTH": "user:pass", "BAD": "nocolon"}));
        assert_eq!(
            basic_auth_expected("AUTH", &stored, &mut sink).as_deref(),
            Some("Basic dXNlcjpwYXNz")
        );
        assert!(sink.0.is_empty());
        assert_eq!(basic_auth_expected("BAD", &stored, &mut sink), None);
        assert_eq!(basic_auth_expected("NONE", &stored, &mut sink), None);
        assert_eq!(sink.0.len(), 2);
    }

    #[test]
    fn test_token_secret_value_requires_string() {
        let mut sink = Recorded::default();
        let stored = secrets(json!({"TOKEN": "abc", "PAIR": {"pem": "x"}}));
        assert_eq!(
            token_secret_value("TOKEN", &stored, &mut sink).as_deref(),
            Some("abc")
        );
        assert_eq!(token_secret_value("PAIR", &stored, &mut sink), None);
        assert_eq!(token_secret_value("NONE", &stored, &mut sink), None);
        assert_eq!(sink.0.len(), 2);
    }

    #[test]
    fn test_signing_public_key_pem_decodes_pub() {
        let mut sink = Recorded::default();
        let pem = "-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----\n";
        let encoded = base64::engine::general_purpose::STANDARD.encode(pem);
        let stored = secrets(json!({"KEY": {"pem": "x", "pub": encoded}}));
        assert_eq!(
            signing_public_key_pem("KEY", &stored, &mut sink).expect("pem"),
            pem
        );
        assert_eq!(
            signing_public_key_pem("NONE", &stored, &mut sink).expect("空"),
            ""
        );
        assert_eq!(sink.0.len(), 1);
    }

    #[test]
    fn test_origin_verify_sha256_is_hash_of_secret() {
        let stored = secrets(json!({ORIGIN_VERIFY_SECRET_KEY: "abc"}));
        assert_eq!(
            origin_verify_sha256(&stored).as_deref(),
            // `printf abc | sha256sum`
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(origin_verify_sha256(&secrets(json!({}))), None);
    }

    #[test]
    fn test_waf_allow_secret_values_keeps_strings_only() {
        let stored = secrets(json!({"A": "1", "B": {"x": "y"}}));
        let keys = ["A".to_string(), "B".to_string(), "C".to_string()];
        let values = waf_allow_secret_values(&keys, &stored);
        assert_eq!(values.len(), 1);
        assert_eq!(values["A"], "1");
    }

    /// 専用の cloudfront と container は同じ container store を指し、専用どうしも、
    /// 宣言しない側 (共有の store) とも別になる
    #[test]
    fn test_origin_verify_view_follows_dedicated_declaration() {
        let ctx = vector_context("toml_vectors/container_isolation.prod");
        for (name, want) in [
            ("mcp", "prod-iso-mcp-pocket"),
            ("api", "prod-iso-api-pocket"),
            ("web", "prod-iso-pocket"),
        ] {
            let container = ctx.container.get(name).expect("container");
            let cf = ctx.cloudfront.get(name).expect("cloudfront");
            let from_container = container_origin_verify_view(&ctx, container).expect("view");
            let from_cloudfront = cloudfront_origin_verify_view(&ctx, cf).expect("view");
            for view in [from_container, from_cloudfront] {
                assert_eq!(view.pocket_key, want);
                assert!(view.managed.contains_key(ORIGIN_VERIFY_SECRET_KEY));
            }
        }
        // lambda route の無い cloudfront は secret を使わない
        let ctx = vector_context("toml_vectors/cloudfront_full.dev");
        let admin = ctx.cloudfront.get("admin").expect("admin");
        assert!(cloudfront_origin_verify_view(&ctx, admin).is_none());
    }
}
