use std::collections::HashMap;

use aws_sdk_sqs::error::ProvideErrorMetadata;
use tracing::{info, warn};

use crate::config::{HandlerConfig, PocketConfig};
use crate::error::{PocketError, Result};

/// AWS リソース情報を取得して環境変数にセットする
///
/// Python の runtime.py:set_envs_from_aws_resources() に相当。
/// 自 container の handler は非修飾名 (POCKET_<HANDLER>_HOST 等) と修飾名の両方、
/// 他 container は POCKET_<CONTAINER>_<HANDLER>_* の修飾名のみ注入する。
pub async fn set_envs_from_resources(config: &PocketConfig) -> Result<()> {
    // SAFETY: Lambda はシングルスレッドで起動時に1回のみ呼ばれる
    unsafe {
        std::env::set_var("POCKET_PROJECT_NAME", &config.project_name);
        std::env::set_var("POCKET_REGION", &config.region);
    }

    let mut all_hosts = Vec::new();
    let mut container_names: Vec<&String> = config.containers.keys().collect();
    container_names.sort();
    for c_name in container_names {
        let handlers = &config.containers[c_name];
        let is_own = *c_name == config.container_name;
        let hosts_map = get_hosts(config, c_name, handlers).await?;

        for (lambda_key, host) in &hosts_map {
            if let Some(host) = host {
                all_hosts.push(host.clone());
                let qualified = format!("{}_{}", c_name.to_uppercase(), lambda_key.to_uppercase());
                unsafe {
                    std::env::set_var(format!("POCKET_{}_HOST", qualified), host);
                    std::env::set_var(
                        format!("POCKET_{}_ENDPOINT", qualified),
                        format!("https://{}", host),
                    );
                    if is_own {
                        let upper_key = lambda_key.to_uppercase();
                        std::env::set_var(format!("POCKET_{}_HOST", upper_key), host);
                        std::env::set_var(
                            format!("POCKET_{}_ENDPOINT", upper_key),
                            format!("https://{}", host),
                        );
                    }
                }
            }
        }

        let queueurls_map = get_queueurls(config, c_name, handlers, is_own).await?;
        for (lambda_key, queueurl) in &queueurls_map {
            if let Some(url) = queueurl {
                let qualified = format!("{}_{}", c_name.to_uppercase(), lambda_key.to_uppercase());
                unsafe {
                    std::env::set_var(format!("POCKET_{}_QUEUEURL", qualified), url);
                    if is_own {
                        std::env::set_var(
                            format!("POCKET_{}_QUEUEURL", lambda_key.to_uppercase()),
                            url,
                        );
                    }
                }
            }
        }
    }

    unsafe {
        // カンマ区切り (Python 版 runtime.py と同じ形式)
        std::env::set_var("POCKET_HOSTS", all_hosts.join(","));
    }

    // handler の有無に関わらず実行する (Python の set_envs_from_aws_resources は
    // container が無くても cloudfront domain を注入する)
    set_cloudfront_domains(config).await;

    Ok(())
}

/// CloudFront distribution のドメインを POCKET_CLOUDFRONT_<NAME>_DOMAIN にセットする
///
/// Python の runtime.py:_get_cloudfront_domains() に相当。stack 未作成や権限不足でも
/// boot 自体は続行させる (Python 側も describe_stacks の ClientError を握りつぶす。
/// cloudfront stack より先に container stack を deploy する順序があるため)。
async fn set_cloudfront_domains(config: &PocketConfig) {
    for name in &config.cloudfront_names {
        let stack_name = format!("{}-{}-cloudfront", config.slug, name);
        let outputs = match get_cfn_outputs(&config.region, &stack_name).await {
            Ok(outputs) => outputs,
            Err(e) => {
                warn!("Could not read CloudFront stack {}: {}", stack_name, e);
                continue;
            }
        };
        match outputs.get("DistributionDomainName") {
            Some(domain) => {
                let env_key = format!("POCKET_CLOUDFRONT_{}_DOMAIN", name.to_uppercase());
                info!("{} = {}", env_key, domain);
                // SAFETY: Lambda はシングルプロセス環境で起動時に1回のみ呼ばれる
                unsafe {
                    std::env::set_var(env_key, domain);
                }
            }
            None => {
                warn!(
                    "CloudFront stack {} has no DistributionDomainName output",
                    stack_name
                );
            }
        }
    }
}

/// CFn stack output と handler config から container 1 つ分の handler host を取得する
///
/// Python の runtime.py:_get_hosts() + _get_host() に相当
async fn get_hosts(
    config: &PocketConfig,
    container_name: &str,
    handlers: &HashMap<String, HandlerConfig>,
) -> Result<HashMap<String, Option<String>>> {
    let mut result = HashMap::new();

    // apigateway を持つ handler を収集
    let handlers_with_apigw: Vec<_> = handlers
        .iter()
        .filter(|(_, h)| h.apigateway.is_some())
        .collect();

    if handlers_with_apigw.is_empty() {
        return Ok(result);
    }

    // domain が明示されている handler はそのまま使う
    // CFn が必要な handler があれば stack output を取得
    let mut need_cfn = false;
    for (key, handler) in &handlers_with_apigw {
        if let Some(ag) = &handler.apigateway {
            if let Some(domain) = &ag.domain {
                result.insert(key.to_string(), Some(domain.clone()));
            } else {
                need_cfn = true;
            }
        }
    }

    if need_cfn {
        let stack_name = format!("{}-container-{}", config.slug, container_name);
        let outputs = get_cfn_outputs(&config.region, &stack_name).await;

        for (key, handler) in &handlers_with_apigw {
            if result.contains_key(*key) {
                continue; // domain 指定済み
            }
            if handler.apigateway.is_some() {
                let output_key = format!("{}ApiEndpoint", capitalize(key));
                let host = outputs.as_ref().ok().and_then(|outs| {
                    outs.get(&output_key).map(|endpoint| {
                        // "https://xxx.execute-api.region.amazonaws.com" から "https://" を除去
                        endpoint
                            .strip_prefix("https://")
                            .unwrap_or(endpoint)
                            .to_string()
                    })
                });
                result.insert(key.to_string(), host);
            }
        }
    }

    Ok(result)
}

/// SQS get_queue_url で queue URL を取得する
///
/// Python の runtime.py:_get_queueurls() に相当
async fn get_queueurls(
    config: &PocketConfig,
    container_name: &str,
    handlers: &HashMap<String, HandlerConfig>,
    is_own: bool,
) -> Result<HashMap<String, Option<String>>> {
    let mut result = HashMap::new();

    let handlers_with_sqs: Vec<_> = handlers.iter().filter(|(_, h)| h.sqs.is_some()).collect();

    if handlers_with_sqs.is_empty() {
        return Ok(result);
    }

    let sdk_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(config.region.clone()))
        .load()
        .await;
    let sqs_client = aws_sdk_sqs::Client::new(&sdk_config);

    for (key, handler) in &handlers_with_sqs {
        if let Some(sqs) = &handler.sqs {
            match sqs_client
                .get_queue_url()
                .queue_name(&sqs.name)
                .send()
                .await
            {
                Ok(resp) => {
                    result.insert(key.to_string(), resp.queue_url().map(|s| s.to_string()));
                }
                Err(e) => {
                    let service_error = e.as_service_error();
                    let missing = QueueUrlError {
                        does_not_exist: service_error
                            .is_some_and(|se| se.is_queue_does_not_exist()),
                        code: service_error.and_then(|se| se.code()),
                        detail: aws_sdk_sqs::error::DisplayErrorContext(&e).to_string(),
                    };
                    result.insert(
                        key.to_string(),
                        missing_queueurl(container_name, &sqs.name, is_own, &missing)?,
                    );
                }
            }
        }
    }

    Ok(result)
}

/// `GetQueueUrl` の失敗のうち、続行か停止かの判定に使う部分
struct QueueUrlError<'a> {
    does_not_exist: bool,
    code: Option<&'a str>,
    detail: String,
}

/// queue の URL を引けなかったときの扱い (Python の `_get_queueurls` と同じ)。
/// `Ok(None)` = URL の env を入れずに起動を続ける / `Err` = 起動を止める
///
/// - queue が無い: 続ける
/// - 他 container の queue の権限不足: 警告して続ける (container ごとに role を絞ると、
///   使わない queue の権限が無いのは正常)
/// - 自 container の queue の権限不足・他のエラー: 設定の誤りを顕在化させるため止める
fn missing_queueurl(
    container_name: &str,
    queue_name: &str,
    is_own: bool,
    error: &QueueUrlError,
) -> Result<Option<String>> {
    if error.does_not_exist {
        warn!("Queue does not exist: {}", queue_name);
        return Ok(None);
    }
    // 旧 query protocol と JSON protocol の 2 表記
    let access_denied = matches!(error.code, Some("AccessDenied" | "AccessDeniedException"));
    if !is_own && access_denied {
        warn!(
            "container '{}' の queue '{}' の URL を引く権限がありません ({})。\
             この queue の URL の環境変数は設定しません。",
            container_name,
            queue_name,
            error.code.unwrap_or_default()
        );
        return Ok(None);
    }
    Err(PocketError::Sqs(format!(
        "get_queue_url failed for {}: {}",
        queue_name, error.detail
    )))
}

/// CFn stack の Outputs を HashMap<OutputKey, OutputValue> として取得する
async fn get_cfn_outputs(region: &str, stack_name: &str) -> Result<HashMap<String, String>> {
    let sdk_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(region.to_string()))
        .load()
        .await;
    let cfn_client = aws_sdk_cloudformation::Client::new(&sdk_config);

    let resp = cfn_client
        .describe_stacks()
        .stack_name(stack_name)
        .send()
        .await
        .map_err(|e| {
            PocketError::CloudFormation(
                aws_sdk_cloudformation::error::DisplayErrorContext(&e).to_string(),
            )
        })?;

    let mut outputs = HashMap::new();
    if let Some(stack) = resp.stacks().first() {
        for output in stack.outputs() {
            if let (Some(key), Some(value)) = (output.output_key(), output.output_value()) {
                outputs.insert(key.to_string(), value.to_string());
            }
        }
    }

    info!("CFn stack {} outputs: {:?}", stack_name, outputs.keys());
    Ok(outputs)
}

fn capitalize(s: &str) -> String {
    // Python の str.capitalize / Jinja の |capitalize と同じく残りは小文字化する
    // (CFn Output key の導出が CLI 側と食い違うと POCKET_*_HOST が silent 欠落する)
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => {
            let upper: String = first.to_uppercase().collect();
            upper + &chars.as_str().to_lowercase()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_capitalize() {
        assert_eq!(capitalize("wsgi"), "Wsgi");
        assert_eq!(capitalize("worker"), "Worker");
        assert_eq!(capitalize(""), "");
        assert_eq!(capitalize("a"), "A");
        // Python str.capitalize と同じく残りは小文字化 (myWorker -> Myworker)
        assert_eq!(capitalize("myWorker"), "Myworker");
    }

    fn queue_error(does_not_exist: bool, code: Option<&str>) -> QueueUrlError<'_> {
        QueueUrlError {
            does_not_exist,
            code,
            detail: "detail".to_string(),
        }
    }

    #[test]
    fn test_missing_queueurl_continues_or_stops() {
        let judge = |is_own: bool, error: QueueUrlError| {
            missing_queueurl("web", "dev-prj-web-worker", is_own, &error)
        };
        for code in ["AccessDenied", "AccessDeniedException"] {
            // 他 container の queue の権限不足だけ、env を入れずに続ける
            assert_eq!(judge(false, queue_error(false, Some(code))).unwrap(), None);
            let error = judge(true, queue_error(false, Some(code))).unwrap_err();
            assert!(error.to_string().contains("dev-prj-web-worker"), "{error}");
        }
        for is_own in [true, false] {
            let gone = queue_error(true, Some("AWS.SimpleQueueService.NonExistentQueue"));
            assert_eq!(judge(is_own, gone).unwrap(), None);
            // 他のエラーと、応答を読めないエラー (code なし) は止める
            assert!(judge(is_own, queue_error(false, Some("RequestThrottled"))).is_err());
            assert!(judge(is_own, queue_error(false, None)).is_err());
        }
    }
}
