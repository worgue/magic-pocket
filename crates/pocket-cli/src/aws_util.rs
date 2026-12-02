//! AWS SDK まわりの小さな共通処理 (設定の読み込み・client の生成・error の整形・
//! ファイルを body にする口)。

use std::path::Path;

use anyhow::anyhow;
use aws_config::{Region, SdkConfig};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::primitives::{ByteStream, ByteStreamError};

/// AWS の API が返した error (code が取れたもの)。
///
/// 表示は「操作名: code: message」。`anyhow::Error` に包んだ後も [`error_code`] で code を
/// 取り出せる (権限不足を警告に留める、といった分岐に使う)
#[derive(Debug)]
pub struct AwsError {
    pub operation: String,
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for AwsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}: {}", self.operation, self.code, self.message)
    }
}

impl std::error::Error for AwsError {}

/// [`sdk_error`] が作った error の code
pub fn error_code(error: &anyhow::Error) -> Option<&str> {
    error
        .downcast_ref::<AwsError>()
        .map(|aws| aws.code.as_str())
}

/// SDK の error を「操作名: code: message」の形にする
pub fn sdk_error<E, R>(operation: &str, error: &SdkError<E, R>) -> anyhow::Error
where
    E: ProvideErrorMetadata + std::fmt::Debug,
    R: std::fmt::Debug,
{
    match (error.code(), error.message()) {
        (Some(code), Some(message)) => anyhow::Error::new(AwsError {
            operation: operation.to_string(),
            code: code.to_string(),
            message: message.to_string(),
        }),
        _ => anyhow!("{operation}: {error:?}"),
    }
}

pub fn has_code<E: ProvideErrorMetadata, R>(error: &SdkError<E, R>, codes: &[&str]) -> bool {
    error.code().is_some_and(|code| codes.contains(&code))
}

/// AWS を呼ぶコマンド (deploy / destroy / build / status と、その context の組み立て) の
/// AWS の設定。service の client はここからだけ作る ([`Sdk::client`])。
///
/// client を作る場所を 1 か所にしているのは、テストで応答を差し替えるため
/// (`aws-smithy-mocks` の interceptor は service の client の設定にしか載せられない。
/// `crate::testing` が interceptor を持たせた `Sdk` を作る)
#[derive(Clone, Debug)]
pub struct Sdk {
    config: SdkConfig,
    /// S3 を path style で呼ぶか ([`Sdk::s3_client`])
    s3_path_style: bool,
    #[cfg(test)]
    mock: Option<aws_sdk_s3::config::SharedInterceptor>,
}

impl Sdk {
    /// 環境 (環境変数・profile) から設定を読む。
    ///
    /// 1 回の deploy は数百回 API を呼ぶ。SDK の既定 (接続の timeout 約 3 秒・3 回まで) だと、
    /// 一時的な接続の失敗 1 つで途中で止まりやすいので、boto3 の既定 (5 回まで) に寄せる
    pub async fn load(s3_path_style: bool) -> Self {
        let timeouts = aws_config::timeout::TimeoutConfig::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .build();
        let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .retry_config(aws_config::retry::RetryConfig::standard().with_max_attempts(5))
            .timeout_config(timeouts)
            .load()
            .await;
        Self::from_config(config, s3_path_style)
    }

    /// static 系 (`pocket static …`) の設定。retry と timeout は SDK の既定のまま
    /// (object の転送は呼び出し側が自分で再試行する) で、region は pocket.toml の値を使う
    /// (region を環境から探さない)
    pub async fn load_for_static(region: &str, s3_path_style: bool) -> Self {
        let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(Region::new(region.to_string()))
            .load()
            .await;
        Self::from_config(config, s3_path_style)
    }

    pub fn from_config(config: SdkConfig, s3_path_style: bool) -> Self {
        Self {
            config,
            s3_path_style,
            #[cfg(test)]
            mock: None,
        }
    }

    /// 応答を `aws-smithy-mocks` の rule で差し替える設定 (テスト用)
    #[cfg(test)]
    pub fn mocked(config: SdkConfig, mock: aws_sdk_s3::config::SharedInterceptor) -> Self {
        Self {
            config,
            s3_path_style: false,
            mock: Some(mock),
        }
    }

    /// `region` の service の client
    pub fn client<C: ServiceClient>(&self, region: &str) -> C {
        C::build(self, Some(region), |builder| builder)
    }

    /// 設定の region のままの client (region を持たない service や、認証情報の確認に使う)
    pub fn default_client<C: ServiceClient>(&self) -> C {
        C::build(self, None, |builder| builder)
    }

    /// `region` の client を、service の設定を足して作る (path style・retry の上書きなど)
    pub fn client_with<C: ServiceClient>(
        &self,
        region: &str,
        customize: impl FnOnce(C::Builder) -> C::Builder,
    ) -> C {
        C::build(self, Some(region), customize)
    }

    /// S3 の client。カスタム endpoint (`AWS_ENDPOINT_URL`) では path style で呼ぶ
    /// (virtual-hosted style の `<bucket>.localhost` は解決できない環境がある)。
    /// static 系と CodeBuild の source の upload が使う
    pub fn s3_client(&self, region: &str) -> aws_sdk_s3::Client {
        let path_style = self.s3_path_style;
        self.client_with::<aws_sdk_s3::Client>(region, |builder| {
            builder.force_path_style(path_style)
        })
    }

    /// 設定に region があるか
    pub fn has_region(&self) -> bool {
        self.config.region().is_some()
    }

    /// 署名した HTTP で呼ぶ API (EC2・CloudFront の invalidation) に渡す、`region` の設定。
    /// SDK の client はここから作らない ([`Sdk::client`] を使う)
    pub fn signing_config(&self, region: &str) -> SdkConfig {
        self.config
            .to_builder()
            .region(Region::new(region.to_string()))
            .build()
    }
}

/// [`Sdk`] から作れる service の client (下の `service_clients!` に並べたもの)
pub trait ServiceClient: Sized {
    type Builder;

    fn build(
        sdk: &Sdk,
        region: Option<&str>,
        customize: impl FnOnce(Self::Builder) -> Self::Builder,
    ) -> Self;
}

macro_rules! service_clients {
    ($($service:ident),* $(,)?) => {$(
        impl ServiceClient for $service::Client {
            type Builder = $service::config::Builder;

            fn build(
                sdk: &Sdk,
                region: Option<&str>,
                customize: impl FnOnce(Self::Builder) -> Self::Builder,
            ) -> Self {
                let mut builder = $service::config::Builder::from(&sdk.config);
                if let Some(region) = region {
                    builder = builder.region(Region::new(region.to_string()));
                }
                #[cfg(test)]
                if let Some(mock) = &sdk.mock {
                    builder.push_interceptor(mock.clone());
                }
                $service::Client::from_conf(customize(builder).build())
            }
        }
    )*};
}

service_clients!(
    aws_sdk_backup,
    aws_sdk_cloudformation,
    aws_sdk_cloudfrontkeyvaluestore,
    aws_sdk_cloudwatchlogs,
    aws_sdk_codebuild,
    aws_sdk_dsql,
    aws_sdk_ecr,
    aws_sdk_efs,
    aws_sdk_iam,
    aws_sdk_lambda,
    aws_sdk_rds,
    aws_sdk_resourcegroupstagging,
    aws_sdk_route53,
    aws_sdk_s3,
    aws_sdk_secretsmanager,
    aws_sdk_ses,
    aws_sdk_sesv2,
    aws_sdk_sns,
    aws_sdk_sqs,
    aws_sdk_ssm,
    aws_sdk_sts,
    aws_sdk_wafv2,
);

/// ファイルを PutObject などの body にする。
///
/// 本番はファイルからの stream ([`stream_file_body`])。test build ではファイルを読んでメモリの
/// body にする (`aws-smithy-mocks` の rule は送信の前の入力を同期で読むので、stream の中身は
/// 読めない。メモリの body なら `body.bytes()` で確かめられる)
pub async fn file_body(path: &Path) -> Result<ByteStream, ByteStreamError> {
    #[cfg(not(test))]
    {
        stream_file_body(path).await
    }
    #[cfg(test)]
    {
        Ok(ByteStream::from(std::fs::read(path)?))
    }
}

/// ファイルからの stream の body ([`file_body`] の本番の経路)
#[cfg_attr(test, allow(dead_code))]
pub async fn stream_file_body(path: &Path) -> Result<ByteStream, ByteStreamError> {
    ByteStream::from_path(path).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 本番の経路 (ファイルからの stream) は、集めた内容と長さがファイルと一致する
    #[tokio::test]
    async fn test_stream_file_body_matches_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body.bin");
        // 1 回の read に収まらない大きさ (stream が複数の chunk になる)
        let content: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &content).unwrap();

        let body = stream_file_body(&path).await.unwrap();
        assert_eq!(body.size_hint().1, Some(content.len() as u64));
        assert_eq!(body.collect().await.unwrap().into_bytes().as_ref(), content);
    }

    #[tokio::test]
    async fn test_stream_file_body_fails_for_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(stream_file_body(&dir.path().join("none")).await.is_err());
        assert!(file_body(&dir.path().join("none")).await.is_err());
    }

    /// test build の body は、内容をそのままメモリに持つ (mock の rule が読める)
    #[tokio::test]
    async fn test_file_body_is_readable_in_tests() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("body.txt");
        std::fs::write(&path, b"hello").unwrap();
        assert_eq!(file_body(&path).await.unwrap().bytes(), Some(&b"hello"[..]));
    }
}
