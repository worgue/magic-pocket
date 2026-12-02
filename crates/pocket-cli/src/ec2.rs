//! EC2 の API 呼び出し (署名した HTTP)。
//!
//! 使う API は 5 つだけで、EC2 の SDK crate はコンパイルに 3GB 以上を使う (メモリ上限の小さい
//! 開発用 VM ではビルドできず、release ビルドでも最も時間がかかる)。SDK を足さずに、EC2 の
//! Query API を aws-sigv4 + reqwest で呼ぶ。EC2 を呼ぶコードはこの module に集める。
//!
//! SDK の client と違う点:
//!
//! - endpoint は `AWS_ENDPOINT_URL` (SDK の設定) か `https://ec2.<region>.amazonaws.com`
//!   (FIPS・dualstack・`AWS_ENDPOINT_URL_EC2`・aws 以外の partition は見ない)
//! - 再試行は初回を含めて 3 回まで。throttling と 5xx だけを再試行し、接続の失敗は再試行しない
//! - timeout は接続 10 秒・応答の待ち (受信が止まってから) 60 秒 (`SdkConfig` の retry / timeout の
//!   設定は読まない)

use std::time::{Duration, SystemTime};

use anyhow::{anyhow, Context as _, Result};
use aws_config::SdkConfig;
use aws_sdk_sts::config::ProvideCredentials;
use aws_sigv4::http_request::{sign, SignableBody, SignableRequest, SigningSettings};
use aws_sigv4::sign::v4;
use aws_smithy_xml::decode::{try_data, Document, ScopedDecoder, XmlDecodeError};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

use crate::aws_util::AwsError;

const API_VERSION: &str = "2016-11-15";
const CONTENT_TYPE: &str = "application/x-www-form-urlencoded; charset=utf-8";
/// 初回を含めた試行の回数 (SDK の既定と同じ)
const MAX_ATTEMPTS: u32 = 3;
/// 再試行する error code (SDK が throttling として扱うもの)
const THROTTLING_CODES: &[&str] = &[
    "RequestLimitExceeded",
    "Throttling",
    "ThrottlingException",
    "ThrottledException",
    "RequestThrottled",
    "RequestThrottledException",
    "TooManyRequestsException",
    "SlowDown",
    "EC2ThrottledException",
];
/// form の名前と値で、そのまま送る文字 (RFC 3986 の unreserved)。SigV4 は本文の hash を
/// 署名するだけなので encode の流儀は署名に影響しないが、AWS の Query API の慣例に合わせる
const FORM_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// 再試行の待ち (`backoff` → その 2 倍) と、応答の受信が止まってから諦めるまでの時間。
/// テストは短くする
struct Policy {
    backoff: Duration,
    read_timeout: Duration,
}

const STANDARD: Policy = Policy {
    backoff: Duration::from_secs(1),
    read_timeout: Duration::from_secs(60),
};

fn param(name: &str, value: &str) -> (String, String) {
    (name.to_string(), value.to_string())
}

/// `Name` タグが `name` の security group の id。無ければ `None`。
pub async fn security_group_id(config: &SdkConfig, name: &str) -> Result<Option<String>> {
    let operation = "ec2 describe_security_groups";
    let params = vec![
        param("Filter.1.Name", "tag:Name"),
        param("Filter.1.Value.1", name),
    ];
    let body = match call(
        config,
        operation,
        "DescribeSecurityGroups",
        &params,
        &STANDARD,
    )
    .await
    {
        Ok(body) => body,
        Err(error) if is_group_not_found(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let page = security_groups_page(operation, &body)?;
    Ok(page.items.into_iter().next().map(|group| group.id))
}

/// security group を作る (`Name` タグ付き)。戻り値は group の id
pub async fn create_security_group(
    config: &SdkConfig,
    name: &str,
    description: &str,
    vpc_id: &str,
) -> Result<String> {
    let operation = "ec2 create_security_group";
    let params = vec![
        param("GroupName", name),
        param("GroupDescription", description),
        param("VpcId", vpc_id),
        param("TagSpecification.1.ResourceType", "security-group"),
        param("TagSpecification.1.Tag.1.Key", "Name"),
        param("TagSpecification.1.Tag.1.Value", name),
    ];
    let body = call(config, operation, "CreateSecurityGroup", &params, &STANDARD).await?;
    let group_id = read_xml(operation, &body, "CreateSecurityGroupResponse", |root| {
        let mut group_id = None;
        while let Some(mut tag) = root.next_tag() {
            if tag.start_el().local() == "groupId" {
                group_id = Some(text(&mut tag)?);
            }
        }
        Ok(group_id)
    })?;
    group_id
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow!("ec2 create_security_group が group id を返しませんでした"))
}

/// security group を消す。既に無ければ何もしない
pub async fn delete_security_group(config: &SdkConfig, group_id: &str) -> Result<()> {
    let operation = "ec2 delete_security_group";
    let params = vec![param("GroupId", group_id)];
    match call(config, operation, "DeleteSecurityGroup", &params, &STANDARD).await {
        // 2xx でも、削除の応答でない本文 (proxy の HTML など) は成功にしない
        Ok(body) => read_xml(operation, &body, "DeleteSecurityGroupResponse", |_| Ok(())),
        Err(error) if is_group_not_found(&error) => Ok(()),
        Err(error) => Err(error),
    }
}

fn is_group_not_found(error: &anyhow::Error) -> bool {
    crate::aws_util::error_code(error) == Some("InvalidGroup.NotFound")
}

/// VPC の中にあるもの (VPC を消す前の依存の調査に使う)
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VpcContents {
    pub network_interfaces: Vec<NetworkInterface>,
    pub security_groups: Vec<SecurityGroup>,
    pub nat_gateways: Vec<NatGateway>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NetworkInterface {
    pub id: String,
    pub interface_type: Option<String>,
    pub status: Option<String>,
    pub subnet_id: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SecurityGroup {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NatGateway {
    pub id: String,
    pub network_interface_ids: Vec<String>,
}

/// `vpc_ids` の VPC にある ENI・security group・NAT gateway (全ページ)
pub async fn vpc_contents(config: &SdkConfig, vpc_ids: &[String]) -> Result<VpcContents> {
    let mut filter = vec![param("Filter.1.Name", "vpc-id")];
    for (index, vpc_id) in vpc_ids.iter().enumerate() {
        filter.push(param(&format!("Filter.1.Value.{}", index + 1), vpc_id));
    }
    Ok(VpcContents {
        network_interfaces: paginate(
            config,
            "ec2 describe_network_interfaces",
            "DescribeNetworkInterfaces",
            &filter,
            network_interfaces_page,
        )
        .await?,
        security_groups: paginate(
            config,
            "ec2 describe_security_groups",
            "DescribeSecurityGroups",
            &filter,
            security_groups_page,
        )
        .await?,
        nat_gateways: paginate(
            config,
            "ec2 describe_nat_gateways",
            "DescribeNatGateways",
            &filter,
            nat_gateways_page,
        )
        .await?,
    })
}

/// describe の応答の 1 ページ
struct Page<T> {
    items: Vec<T>,
    next_token: Option<String>,
}

/// `nextToken` が無くなるまで呼び、全ページの中身をつなぐ
async fn paginate<T>(
    config: &SdkConfig,
    operation: &str,
    action: &str,
    params: &[(String, String)],
    read_page: fn(&str, &str) -> Result<Page<T>>,
) -> Result<Vec<T>> {
    let mut items = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let mut request = params.to_vec();
        if let Some(token) = &token {
            request.push(param("NextToken", token));
        }
        let body = call(config, operation, action, &request, &STANDARD).await?;
        let page = read_page(operation, &body)?;
        items.extend(page.items);
        // 同じ token が続けて返ったら止める (SDK の paginator と同じ。回り続けない)
        if page.next_token.is_none() || page.next_token == token {
            return Ok(items);
        }
        token = page.next_token;
    }
}

/// EC2 の Query API を 1 つ呼び、成功した応答の本文を返す。
///
/// 失敗は、応答から code と message が読めれば [`AwsError`] (表示は SDK のときと同じ
/// 「操作名: code: message」)、読めなければ「操作名: HTTP status: 本文」
async fn call(
    config: &SdkConfig,
    operation: &str,
    action: &str,
    params: &[(String, String)],
    policy: &Policy,
) -> Result<String> {
    let region = config
        .region()
        .with_context(|| format!("{operation}: region が決まっていません"))?
        .as_ref();
    let url = match config.endpoint_url() {
        Some(endpoint) => format!("{}/", endpoint.trim_end_matches('/')),
        None => format!("https://ec2.{region}.amazonaws.com/"),
    };
    let body = form_body(action, params);
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        // 接続したまま応答が止まったときに、待ち続けない
        .read_timeout(policy.read_timeout)
        .build()
        .map_err(|e| anyhow!("{operation}: HTTP client を作れません: {e}"))?;
    let mut attempt = 1;
    loop {
        // 署名は時刻を含むので、試行ごとに作り直す
        let mut request = client.post(&url).header("content-type", CONTENT_TYPE);
        for (name, value) in signature_headers(config, region, &url, &body).await? {
            request = request.header(name, value);
        }
        let response = request
            .body(body.clone())
            .send()
            .await
            .map_err(|e| anyhow!("{operation}: {e}"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| anyhow!("{operation}: {e}"))?;
        if status.is_success() {
            return Ok(text);
        }
        let error = error_code_and_message(&text);
        let throttled = error
            .as_ref()
            .is_some_and(|(code, _)| THROTTLING_CODES.contains(&code.as_str()));
        if (status.is_server_error() || throttled) && attempt < MAX_ATTEMPTS {
            tokio::time::sleep(policy.backoff * 2u32.pow(attempt - 1)).await;
            attempt += 1;
            continue;
        }
        return Err(match error {
            Some((code, message)) => anyhow::Error::new(AwsError {
                operation: operation.to_string(),
                code,
                message,
            }),
            None => anyhow!("{operation}: {status}: {text}"),
        });
    }
}

/// `Action=…&Version=…&名前=値…` (application/x-www-form-urlencoded)
fn form_body(action: &str, params: &[(String, String)]) -> String {
    let mut body = format!("Action={action}&Version={API_VERSION}");
    for (name, value) in params {
        body.push_str(&format!(
            "&{}={}",
            utf8_percent_encode(name, FORM_ENCODE_SET),
            utf8_percent_encode(value, FORM_ENCODE_SET)
        ));
    }
    body
}

/// SigV4 の署名が足す header (`x-amz-date` / `authorization`、一時的な認証情報なら
/// `x-amz-security-token`)。署名の対象は、送るのと同じ URL・content-type・本文
async fn signature_headers(
    config: &SdkConfig,
    region: &str,
    url: &str,
    body: &str,
) -> Result<Vec<(String, String)>> {
    let credentials = config
        .credentials_provider()
        .context("AWS の認証情報がありません")?
        .provide_credentials()
        .await
        .map_err(|e| anyhow!("AWS の認証情報を取得できません: {e}"))?;
    let identity = credentials.into();
    let params = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name("ec2")
        .time(SystemTime::now())
        .settings(SigningSettings::default())
        .build()
        .map_err(|e| anyhow!("署名の設定を組めません: {e}"))?
        .into();
    let signable = SignableRequest::new(
        "POST",
        url,
        [("content-type", CONTENT_TYPE)].into_iter(),
        SignableBody::Bytes(body.as_bytes()),
    )
    .map_err(|e| anyhow!("署名する request を組めません: {e}"))?;
    let (instructions, _signature) = sign(signable, &params)
        .map_err(|e| anyhow!("request に署名できません: {e}"))?
        .into_parts();
    Ok(instructions
        .headers()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect())
}

/// エラーの応答 (`Response/Errors/Error`) の code と message。読めなければ `None`
fn error_code_and_message(body: &str) -> Option<(String, String)> {
    read_xml("", body, "Response", |root| {
        let (mut code, mut message) = (None, None);
        while let Some(mut errors) = root.next_tag() {
            if errors.start_el().local() != "Errors" {
                continue;
            }
            while let Some(mut error) = errors.next_tag() {
                if error.start_el().local() != "Error" {
                    continue;
                }
                while let Some(mut tag) = error.next_tag() {
                    let name = tag.start_el().local().to_string();
                    match name.as_str() {
                        "Code" if code.is_none() => code = Some(text(&mut tag)?),
                        "Message" if message.is_none() => message = Some(text(&mut tag)?),
                        _ => {}
                    }
                }
            }
        }
        Ok(code.zip(message))
    })
    .ok()
    .flatten()
}

/// 応答の XML の root (`root`) の中を `read` で読む。XML でない・途中で切れている・root が
/// 違う本文はエラーにする (空の結果として扱わない)
fn read_xml<T>(
    operation: &str,
    body: &str,
    root: &str,
    read: impl FnOnce(&mut ScopedDecoder<'_, '_>) -> Result<T, XmlDecodeError>,
) -> Result<T> {
    let fail = |detail: String| anyhow!("{operation}: 応答の XML を読めません: {detail}");
    // decoder は途中で切れた XML をエラーにせず読み終えるので、先に全体をなぞって、
    // 最後の token で root が閉じていること (深さ 0) を確かめる
    let mut depth = None;
    for token in Document::new(body) {
        depth = Some(token.map_err(|e| fail(e.to_string()))?.1);
    }
    if depth != Some(0) {
        return Err(fail("要素が閉じていません".to_string()));
    }
    let mut document = Document::new(body);
    let mut scope = document.root_element().map_err(|e| fail(e.to_string()))?;
    if scope.start_el().local() != root {
        return Err(fail(format!(
            "root が {root} ではなく {} です",
            scope.start_el().local()
        )));
    }
    read(&mut scope).map_err(|e| fail(e.to_string()))
}

/// 要素の text (空の要素は空文字)
fn text(tag: &mut ScopedDecoder<'_, '_>) -> Result<String, XmlDecodeError> {
    Ok(try_data(tag)?.into_owned())
}

/// 集合の要素の直下にある `item` を 1 つずつ `read` で読む
fn items<T>(
    set: &mut ScopedDecoder<'_, '_>,
    read: fn(&mut ScopedDecoder<'_, '_>) -> Result<T, XmlDecodeError>,
) -> Result<Vec<T>, XmlDecodeError> {
    let mut items = Vec::new();
    while let Some(mut item) = set.next_tag() {
        if item.start_el().local() == "item" {
            items.push(read(&mut item)?);
        }
    }
    Ok(items)
}

/// describe の応答: root の直下の集合 (`set`) と `nextToken`
fn page<T>(
    operation: &str,
    body: &str,
    root: &str,
    set: &str,
    read: fn(&mut ScopedDecoder<'_, '_>) -> Result<T, XmlDecodeError>,
) -> Result<Page<T>> {
    read_xml(operation, body, root, |scope| {
        let mut page = Page {
            items: Vec::new(),
            next_token: None,
        };
        while let Some(mut tag) = scope.next_tag() {
            let name = tag.start_el().local().to_string();
            if name == set {
                page.items.extend(items(&mut tag, read)?);
            } else if name == "nextToken" {
                page.next_token = Some(text(&mut tag)?).filter(|token| !token.is_empty());
            }
        }
        Ok(page)
    })
}

fn security_groups_page(operation: &str, body: &str) -> Result<Page<SecurityGroup>> {
    page(
        operation,
        body,
        "DescribeSecurityGroupsResponse",
        "securityGroupInfo",
        |item| {
            let mut group = SecurityGroup::default();
            while let Some(mut tag) = item.next_tag() {
                let name = tag.start_el().local().to_string();
                match name.as_str() {
                    "groupId" => group.id = text(&mut tag)?,
                    "groupName" => group.name = text(&mut tag)?,
                    "groupDescription" => group.description = Some(text(&mut tag)?),
                    _ => {}
                }
            }
            Ok(group)
        },
    )
}

fn network_interfaces_page(operation: &str, body: &str) -> Result<Page<NetworkInterface>> {
    page(
        operation,
        body,
        "DescribeNetworkInterfacesResponse",
        "networkInterfaceSet",
        |item| {
            let mut eni = NetworkInterface::default();
            // 見るのは ENI の直下の要素だけ (`attachment` の中の `status` などは数えない)
            while let Some(mut tag) = item.next_tag() {
                let name = tag.start_el().local().to_string();
                match name.as_str() {
                    "networkInterfaceId" => eni.id = text(&mut tag)?,
                    "interfaceType" => eni.interface_type = Some(text(&mut tag)?),
                    "status" => eni.status = Some(text(&mut tag)?),
                    "subnetId" => eni.subnet_id = Some(text(&mut tag)?),
                    "description" => eni.description = Some(text(&mut tag)?),
                    _ => {}
                }
            }
            Ok(eni)
        },
    )
}

fn nat_gateways_page(operation: &str, body: &str) -> Result<Page<NatGateway>> {
    page(
        operation,
        body,
        "DescribeNatGatewaysResponse",
        "natGatewaySet",
        |item| {
            let mut nat = NatGateway::default();
            while let Some(mut tag) = item.next_tag() {
                let name = tag.start_el().local().to_string();
                match name.as_str() {
                    "natGatewayId" => nat.id = text(&mut tag)?,
                    "natGatewayAddressSet" => {
                        let addresses = items(&mut tag, |address| {
                            let mut eni = None;
                            while let Some(mut tag) = address.next_tag() {
                                if tag.start_el().local() == "networkInterfaceId" {
                                    eni = Some(text(&mut tag)?);
                                }
                            }
                            Ok(eni)
                        })?;
                        nat.network_interface_ids
                            .extend(addresses.into_iter().flatten());
                    }
                    _ => {}
                }
            }
            Ok(nat)
        },
    )
}

#[cfg(test)]
mod tests {
    //! 応答は `ec2_fixtures/` の XML。実 AWS の wire の応答を記録し (2026-12-02、SDK 実装の
    //! 置き換え前)、id・IP・account などを placeholder に置き換えたもの。要素の並びと入れ子は
    //! 記録のまま。`nat-gateways-page-1-synthesized` だけは、1 ページで終わる実応答に
    //! `nextToken` を足した合成 (実物を取るには NAT gateway が 6 個要る)。期待値は、同じ
    //! fixture を botocore の parser に読ませた結果と突き合わせてある。

    use std::collections::VecDeque;

    use aws_config::Region;
    use aws_sdk_sts::config::{Credentials, SharedCredentialsProvider};

    use super::*;
    use crate::deploy::testing::{Reply, Request, StubServer};

    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!("ec2_fixtures/", $name, ".xml"))
        };
    }

    const REGION: &str = "ap-northeast-1";
    const NO_WAIT: Policy = Policy {
        backoff: Duration::ZERO,
        read_timeout: Duration::from_secs(60),
    };

    fn config_with(url: &str, session_token: Option<&str>) -> SdkConfig {
        let credentials = Credentials::new(
            "testing",
            "testing",
            session_token.map(str::to_string),
            None,
            "test",
        );
        SdkConfig::builder()
            .region(Region::new(REGION))
            .endpoint_url(url)
            .credentials_provider(SharedCredentialsProvider::new(credentials))
            .build()
    }

    fn config(server: &StubServer) -> SdkConfig {
        config_with(&server.url, None)
    }

    /// 応答 (status, 本文) を順に返す server。尽きたら 500
    fn replies(list: &[(u16, &str)]) -> StubServer {
        let mut queue: VecDeque<(u16, String)> = list
            .iter()
            .map(|(status, body)| (*status, body.to_string()))
            .collect();
        StubServer::start(move |_| {
            let (status, body) = queue
                .pop_front()
                .unwrap_or((500, "応答が尽きました".to_string()));
            Reply {
                status,
                headers: Vec::new(),
                body,
            }
        })
    }

    /// 受けた form の本文を (名前, 値) に戻す
    fn form(request: &Request) -> Vec<(String, String)> {
        let decode = |text: &str| {
            percent_encoding::percent_decode_str(text)
                .decode_utf8()
                .expect("utf-8")
                .into_owned()
        };
        request
            .body
            .split('&')
            .map(|pair| {
                let (name, value) = pair.split_once('=').expect("名前=値");
                (decode(name), decode(value))
            })
            .collect()
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(name, value)| param(name, value))
            .collect()
    }

    fn value<'r>(form: &'r [(String, String)], name: &str) -> Option<&'r str> {
        form.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn actions(server: &StubServer) -> Vec<String> {
        server
            .requests()
            .iter()
            .map(|request| value(&form(request), "Action").expect("Action").to_string())
            .collect()
    }

    fn group(id: &str, name: &str, description: &str) -> SecurityGroup {
        SecurityGroup {
            id: id.to_string(),
            name: name.to_string(),
            description: Some(description.to_string()),
        }
    }

    fn eni(id: &str, interface_type: &str, status: &str, description: &str) -> NetworkInterface {
        NetworkInterface {
            id: id.to_string(),
            interface_type: Some(interface_type.to_string()),
            status: Some(status.to_string()),
            subnet_id: Some("subnet-00000000000000001".to_string()),
            description: Some(description.to_string()),
        }
    }

    fn nat(id: &str, network_interface_ids: &[&str]) -> NatGateway {
        NatGateway {
            id: id.to_string(),
            network_interface_ids: network_interface_ids
                .iter()
                .map(|id| id.to_string())
                .collect(),
        }
    }

    // ---- security_group_id ----

    #[tokio::test]
    async fn security_group_id_returns_the_first_group_with_the_name_tag() {
        let server = replies(&[(200, fixture!("security-groups-tag-1"))]);
        let found = security_group_id(&config(&server), "prod-prj-pocket-rds")
            .await
            .expect("ok");
        assert_eq!(found.as_deref(), Some("sg-00000000000000001"));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].line(), "POST /");
        assert_eq!(requests[0].header("content-type"), Some(CONTENT_TYPE));
        assert_eq!(
            form(&requests[0]),
            pairs(&[
                ("Action", "DescribeSecurityGroups"),
                ("Version", "2016-11-15"),
                ("Filter.1.Name", "tag:Name"),
                ("Filter.1.Value.1", "prod-prj-pocket-rds"),
            ])
        );
    }

    #[tokio::test]
    async fn security_group_id_is_none_when_no_group_matches() {
        let server = replies(&[(200, fixture!("security-groups-empty"))]);
        let found = security_group_id(&config(&server), "none")
            .await
            .expect("ok");
        assert_eq!(found, None);
    }

    #[tokio::test]
    async fn security_group_id_is_none_on_invalid_group_not_found() {
        let server = replies(&[(400, fixture!("security-groups-id-notfound"))]);
        let found = security_group_id(&config(&server), "none")
            .await
            .expect("ok");
        assert_eq!(found, None);
        assert_eq!(server.requests().len(), 1);
    }

    // ---- create_security_group ----

    #[tokio::test]
    async fn create_security_group_sends_the_name_tag_and_returns_the_group_id() {
        let server = replies(&[(200, fixture!("security-group-create"))]);
        // 空白・日本語・form の区切り文字を含む値も、そのまま届く
        let description = "RDS 用 a&b=c+d/e~f";
        let created = create_security_group(
            &config(&server),
            "pocket-fixture-a",
            description,
            "vpc-00000000000000001",
        )
        .await
        .expect("ok");
        assert_eq!(created, "sg-00000000000000001");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            form(&requests[0]),
            pairs(&[
                ("Action", "CreateSecurityGroup"),
                ("Version", "2016-11-15"),
                ("GroupName", "pocket-fixture-a"),
                ("GroupDescription", description),
                ("VpcId", "vpc-00000000000000001"),
                ("TagSpecification.1.ResourceType", "security-group"),
                ("TagSpecification.1.Tag.1.Key", "Name"),
                ("TagSpecification.1.Tag.1.Value", "pocket-fixture-a"),
            ])
        );
        // unreserved 以外は percent-encode する (空白は `+` ではなく `%20`)
        assert!(
            requests[0].body.contains(
                "&GroupDescription=RDS%20%E7%94%A8%20a%26b%3Dc%2Bd%2Fe~f&VpcId=vpc-00000000000000001&"
            ),
            "{}",
            requests[0].body
        );
    }

    #[tokio::test]
    async fn create_security_group_fails_without_a_group_id() {
        let body =
            "<CreateSecurityGroupResponse><return>true</return></CreateSecurityGroupResponse>";
        let server = replies(&[(200, body)]);
        let error = create_security_group(&config(&server), "n", "d", "vpc-1")
            .await
            .expect_err("error");
        assert_eq!(
            error.to_string(),
            "ec2 create_security_group が group id を返しませんでした"
        );
    }

    // ---- delete_security_group ----

    #[tokio::test]
    async fn delete_security_group_sends_the_group_id() {
        let server = replies(&[(200, fixture!("security-group-delete"))]);
        delete_security_group(&config(&server), "sg-00000000000000001")
            .await
            .expect("ok");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            form(&requests[0]),
            pairs(&[
                ("Action", "DeleteSecurityGroup"),
                ("Version", "2016-11-15"),
                ("GroupId", "sg-00000000000000001"),
            ])
        );
    }

    #[tokio::test]
    async fn delete_security_group_is_ok_when_the_group_is_already_gone() {
        let server = replies(&[(400, fixture!("security-group-delete-notfound"))]);
        delete_security_group(&config(&server), "sg-00000000000000001")
            .await
            .expect("ok");
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn delete_security_group_reports_dependency_violation_with_code_and_message() {
        let server = replies(&[(400, fixture!("security-group-delete-dependency"))]);
        let error = delete_security_group(&config(&server), "sg-00000000000000001")
            .await
            .expect_err("error");
        assert_eq!(
            crate::aws_util::error_code(&error),
            Some("DependencyViolation")
        );
        assert_eq!(
            error.to_string(),
            "ec2 delete_security_group: DependencyViolation: \
             resource sg-00000000000000001 has a dependent object"
        );
        // 使用中は再試行しない
        assert_eq!(server.requests().len(), 1);
    }

    // ---- vpc_contents ----

    #[tokio::test]
    async fn vpc_contents_reads_enis_groups_and_nat_gateways() {
        let server = replies(&[
            (200, fixture!("network-interfaces-nat")),
            (200, fixture!("security-groups-tag-1")),
            (200, fixture!("nat-gateways-available")),
        ]);
        let vpc_ids = ["vpc-00000000000000001".to_string(), "vpc-2".to_string()];
        let contents = vpc_contents(&config(&server), &vpc_ids).await.expect("ok");
        assert_eq!(
            contents,
            VpcContents {
                // `attachment` の中の `status` (attached) や、`privateIpAddressesSet` の
                // 入れ子の `item` を ENI として読まない
                network_interfaces: vec![eni(
                    "eni-00000000000000001",
                    "nat_gateway",
                    "in-use",
                    "Interface for NAT Gateway nat-00000000000000001",
                )],
                // `ipPermissionsEgress` の入れ子の `item` を group として数えない
                security_groups: vec![group(
                    "sg-00000000000000001",
                    "pocket-fixture-a",
                    "pocket fixture a",
                )],
                // `tagSet` の `item` ではなく、`natGatewayAddressSet` の ENI を読む
                nat_gateways: vec![nat("nat-00000000000000001", &["eni-00000000000000001"])],
            }
        );
        assert_eq!(
            actions(&server),
            [
                "DescribeNetworkInterfaces",
                "DescribeSecurityGroups",
                "DescribeNatGateways"
            ]
        );
        for request in server.requests() {
            assert_eq!(
                form(&request)[1..],
                pairs(&[
                    ("Version", "2016-11-15"),
                    ("Filter.1.Name", "vpc-id"),
                    ("Filter.1.Value.1", "vpc-00000000000000001"),
                    ("Filter.1.Value.2", "vpc-2"),
                ])
            );
        }
    }

    #[tokio::test]
    async fn vpc_contents_is_empty_for_empty_sets() {
        let server = replies(&[
            (200, fixture!("network-interfaces-empty")),
            (200, fixture!("security-groups-empty")),
            (200, fixture!("nat-gateways-empty")),
        ]);
        let contents = vpc_contents(&config(&server), &["vpc-1".to_string()])
            .await
            .expect("ok");
        assert_eq!(contents, VpcContents::default());
        assert_eq!(server.requests().len(), 3);
    }

    /// 実 AWS は、件数の少ないページ (ENI の 1 ページ目は 1 件) や最後の中身のあるページにも
    /// `nextToken` を付け、token の無い空のページで終わる
    #[tokio::test]
    async fn vpc_contents_follows_next_token_for_each_describe() {
        let server = replies(&[
            (200, fixture!("network-interfaces-page-1")),
            (200, fixture!("network-interfaces-page-2")),
            (200, fixture!("network-interfaces-empty")),
            (200, fixture!("security-groups-page-1")),
            (200, fixture!("security-groups-page-2")),
            (200, fixture!("security-groups-empty")),
            (200, fixture!("nat-gateways-page-1-synthesized")),
            (200, fixture!("nat-gateways-deleted")),
        ]);
        let contents = vpc_contents(&config(&server), &["vpc-1".to_string()])
            .await
            .expect("ok");
        let fixture_eni =
            |id: &str, n: u8| eni(id, "interface", "available", &format!("pocket fixture {n}"));
        assert_eq!(
            contents.network_interfaces,
            [
                fixture_eni("eni-00000000000000002", 4),
                fixture_eni("eni-00000000000000003", 2),
                fixture_eni("eni-00000000000000004", 6),
                fixture_eni("eni-00000000000000005", 3),
                fixture_eni("eni-00000000000000006", 1),
                fixture_eni("eni-00000000000000007", 5),
            ]
        );
        assert_eq!(
            contents.security_groups,
            [
                group(
                    "sg-00000000000000002",
                    "pocket-fixture-c",
                    "pocket fixture c"
                ),
                group(
                    "sg-00000000000000003",
                    "pocket-fixture-b",
                    "pocket fixture b"
                ),
                group(
                    "sg-00000000000000004",
                    "default",
                    "default VPC security group"
                ),
                group(
                    "sg-00000000000000005",
                    "pocket-fixture-f",
                    "pocket fixture f"
                ),
                group(
                    "sg-00000000000000001",
                    "pocket-fixture-a",
                    "pocket fixture a"
                ),
                group(
                    "sg-00000000000000006",
                    "pocket-fixture-e",
                    "pocket fixture e"
                ),
                group(
                    "sg-00000000000000007",
                    "pocket-fixture-d",
                    "pocket fixture d"
                ),
            ]
        );
        // 消した NAT gateway (state が deleted) も絞らずに返す (SDK 実装のときと同じ)
        assert_eq!(
            contents.nat_gateways,
            [
                nat("nat-00000000000000001", &["eni-00000000000000001"]),
                nat("nat-00000000000000001", &["eni-00000000000000001"]),
            ]
        );
        let sent: Vec<(String, Option<String>)> = server
            .requests()
            .iter()
            .map(|request| {
                let form = form(request);
                (
                    value(&form, "Action").expect("Action").to_string(),
                    value(&form, "NextToken").map(str::to_string),
                )
            })
            .collect();
        let expected = [
            ("DescribeNetworkInterfaces", None),
            ("DescribeNetworkInterfaces", Some("Zml4dHVyZS1wYWdl+3/AA==")),
            ("DescribeNetworkInterfaces", Some("Zml4dHVyZS1wYWdl+4/AA==")),
            ("DescribeSecurityGroups", None),
            ("DescribeSecurityGroups", Some("Zml4dHVyZS1wYWdl+1/AA==")),
            ("DescribeSecurityGroups", Some("Zml4dHVyZS1wYWdl+2/AA==")),
            ("DescribeNatGateways", None),
            ("DescribeNatGateways", Some("Zml4dHVyZS1uYXQtcGFnZQ+1/AA==")),
        ]
        .map(|(action, token)| (action.to_string(), token.map(str::to_string)));
        assert_eq!(sent, expected);
        // 2 ページ目以降も filter を付けたまま送る
        for request in server.requests() {
            assert_eq!(value(&form(&request), "Filter.1.Value.1"), Some("vpc-1"));
        }
    }

    #[tokio::test]
    async fn paginate_stops_when_the_same_token_comes_back() {
        let server = replies(&[
            (200, fixture!("security-groups-page-1")),
            (200, fixture!("security-groups-page-1")),
        ]);
        let groups = paginate(
            &config(&server),
            "ec2 describe_security_groups",
            "DescribeSecurityGroups",
            &[],
            security_groups_page,
        )
        .await
        .expect("ok");
        assert_eq!(groups.len(), 10);
        assert_eq!(server.requests().len(), 2);
    }

    // ---- 応答の読み取り ----

    #[test]
    fn pending_and_deleted_nat_gateways_are_read_like_available_ones() {
        for body in [
            fixture!("nat-gateways-pending"),
            fixture!("nat-gateways-available"),
            fixture!("nat-gateways-deleted"),
        ] {
            let page = nat_gateways_page("op", body).expect("ok");
            assert_eq!(
                page.items,
                [nat("nat-00000000000000001", &["eni-00000000000000001"])]
            );
            assert_eq!(page.next_token, None);
        }
    }

    /// 欠けた要素は、id・name が空文字、ほかは `None` (SDK 実装のときと同じ)。空の要素は空文字。
    /// (実応答に要素の欠けた例が無いので、この XML は手で書いたもの)
    #[test]
    fn missing_elements_are_empty_or_none() {
        let enis = network_interfaces_page(
            "op",
            "<DescribeNetworkInterfacesResponse><networkInterfaceSet>\
             <item><attachment><status>attached</status></attachment></item>\
             <item><networkInterfaceId>eni-1</networkInterfaceId><description/></item>\
             </networkInterfaceSet></DescribeNetworkInterfacesResponse>",
        )
        .expect("ok");
        assert_eq!(
            enis.items,
            [
                NetworkInterface::default(),
                NetworkInterface {
                    id: "eni-1".to_string(),
                    description: Some(String::new()),
                    ..NetworkInterface::default()
                }
            ]
        );
        let groups = security_groups_page(
            "op",
            "<DescribeSecurityGroupsResponse><securityGroupInfo><item><vpcId>vpc-1</vpcId></item>\
             </securityGroupInfo><nextToken/></DescribeSecurityGroupsResponse>",
        )
        .expect("ok");
        assert_eq!(groups.items, [SecurityGroup::default()]);
        assert_eq!(groups.next_token, None);
        let nats = nat_gateways_page(
            "op",
            "<DescribeNatGatewaysResponse><natGatewaySet>\
             <item><natGatewayId>nat-1</natGatewayId></item>\
             <item><natGatewayAddressSet><item><privateIp>10.0.0.1</privateIp></item>\
             <item><networkInterfaceId>eni-1</networkInterfaceId></item></natGatewayAddressSet></item>\
             </natGatewaySet></DescribeNatGatewaysResponse>",
        )
        .expect("ok");
        assert_eq!(nats.items, [nat("nat-1", &[]), nat("", &["eni-1"])]);
    }

    #[test]
    fn unreadable_xml_is_an_error_not_an_empty_result() {
        let whole = fixture!("security-groups-tag-1");
        let cut = &whole[..whole.find("</securityGroupInfo>").expect("閉じ tag")];
        for (body, expected) in [
            ("Service Unavailable", "応答の XML を読めません"),
            ("", "要素が閉じていません"),
            (cut, "要素が閉じていません"),
            (
                fixture!("nat-gateways-empty"),
                "root が DescribeSecurityGroupsResponse ではなく DescribeNatGatewaysResponse です",
            ),
        ] {
            let Err(error) = security_groups_page("ec2 describe_security_groups", body) else {
                panic!("エラーになるはず: {body}");
            };
            let message = error.to_string();
            assert!(
                message.starts_with("ec2 describe_security_groups: 応答の XML を読めません: "),
                "{message}"
            );
            assert!(message.contains(expected), "{message}");
        }
    }

    // ---- エラー ----

    #[tokio::test]
    async fn error_with_code_and_message_is_shown_like_the_sdk_error() {
        let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Response><Errors><Error>\
                    <Code>UnauthorizedOperation</Code>\
                    <Message>You are not authorized to perform this operation.</Message>\
                    </Error></Errors><RequestID>r</RequestID></Response>";
        let server = replies(&[(403, body)]);
        let error = create_security_group(&config(&server), "n", "d", "vpc-1")
            .await
            .expect_err("error");
        assert_eq!(
            error.to_string(),
            "ec2 create_security_group: UnauthorizedOperation: \
             You are not authorized to perform this operation."
        );
        assert_eq!(
            crate::aws_util::error_code(&error),
            Some("UnauthorizedOperation")
        );
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn error_without_code_shows_the_status_and_body() {
        let server = replies(&[(400, "bad request")]);
        let error = delete_security_group(&config(&server), "sg-1")
            .await
            .expect_err("error");
        assert_eq!(
            error.to_string(),
            "ec2 delete_security_group: 400 Bad Request: bad request"
        );
        assert_eq!(crate::aws_util::error_code(&error), None);
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn success_with_a_non_xml_body_is_an_error() {
        let server = replies(&[(200, "<html>proxy</html>"), (200, "ok")]);
        for _ in 0..2 {
            let error = security_group_id(&config(&server), "name")
                .await
                .expect_err("error");
            assert!(
                error
                    .to_string()
                    .starts_with("ec2 describe_security_groups: 応答の XML を読めません: "),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn delete_security_group_fails_on_success_with_another_body() {
        let server = replies(&[
            (200, "<html>proxy</html>"),
            (200, ""),
            (200, fixture!("security-group-create")),
        ]);
        for _ in 0..3 {
            let error = delete_security_group(&config(&server), "sg-1")
                .await
                .expect_err("error");
            assert!(
                error
                    .to_string()
                    .starts_with("ec2 delete_security_group: 応答の XML を読めません: "),
                "{error}"
            );
        }
    }

    /// 接続を受けたまま応答を返さない相手には、待ち続けずにエラーにする (再試行しない)
    #[tokio::test]
    async fn stalled_response_times_out() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let (accepted, count) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // 接続を閉じずに持ち続ける
            let mut held = Vec::new();
            for stream in listener.incoming() {
                held.push(stream);
                if accepted.send(()).is_err() {
                    break;
                }
            }
        });
        let policy = Policy {
            backoff: Duration::ZERO,
            read_timeout: Duration::from_millis(200),
        };
        let started = std::time::Instant::now();
        let error = call(
            &config_with(&url, None),
            "ec2 delete_security_group",
            "DeleteSecurityGroup",
            &pairs(&[("GroupId", "sg-1")]),
            &policy,
        )
        .await
        .expect_err("error");
        assert!(
            error
                .to_string()
                .starts_with("ec2 delete_security_group: error sending request"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(count.try_iter().count(), 1, "再試行しない");
    }

    #[tokio::test]
    async fn connection_failure_shows_the_operation() {
        // 誰も聞いていない port
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            listener.local_addr().expect("addr").port()
        };
        let config = config_with(&format!("http://127.0.0.1:{port}"), None);
        let error = security_group_id(&config, "name").await.expect_err("error");
        assert!(
            error
                .to_string()
                .starts_with("ec2 describe_security_groups: error sending request"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn missing_region_is_an_error() {
        let config = SdkConfig::builder().build();
        let error = security_group_id(&config, "name").await.expect_err("error");
        assert_eq!(
            error.to_string(),
            "ec2 describe_security_groups: region が決まっていません"
        );
    }

    // ---- retry ----

    const THROTTLED: &str = "<Response><Errors><Error><Code>RequestLimitExceeded</Code>\
                             <Message>Request limit exceeded.</Message></Error></Errors></Response>";

    async fn call_delete(server: &StubServer) -> Result<String> {
        call(
            &config(server),
            "ec2 delete_security_group",
            "DeleteSecurityGroup",
            &pairs(&[("GroupId", "sg-1")]),
            &NO_WAIT,
        )
        .await
    }

    #[tokio::test]
    async fn server_error_is_retried() {
        let server = replies(&[
            (503, "Service Unavailable"),
            (200, fixture!("security-group-delete")),
        ]);
        let body = call_delete(&server).await.expect("ok");
        assert_eq!(body, fixture!("security-group-delete"));
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn throttling_is_retried() {
        let server = replies(&[
            (400, THROTTLED),
            (503, THROTTLED),
            (200, fixture!("security-group-delete")),
        ]);
        call_delete(&server).await.expect("ok");
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn retry_gives_up_after_three_attempts_with_the_last_error() {
        let server = replies(&[
            (503, "first"),
            (500, THROTTLED),
            (503, "last"),
            (200, fixture!("security-group-delete")),
        ]);
        let error = call_delete(&server).await.expect_err("error");
        assert_eq!(
            error.to_string(),
            "ec2 delete_security_group: 503 Service Unavailable: last"
        );
        assert_eq!(server.requests().len(), 3);

        let server = replies(&[(400, THROTTLED), (400, THROTTLED), (400, THROTTLED)]);
        let error = call_delete(&server).await.expect_err("error");
        assert_eq!(
            error.to_string(),
            "ec2 delete_security_group: RequestLimitExceeded: Request limit exceeded."
        );
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn other_client_errors_are_not_retried() {
        let server = replies(&[
            (400, fixture!("security-group-delete-dependency")),
            (200, fixture!("security-group-delete")),
        ]);
        call_delete(&server).await.expect_err("error");
        assert_eq!(server.requests().len(), 1);
    }

    // ---- 署名 ----

    /// `x-amz-date` (`YYYYMMDDTHHMMSSZ`) の時刻
    fn amz_date(text: &str) -> SystemTime {
        let number = |range: std::ops::Range<usize>| text[range].parse::<i64>().expect("数字");
        assert_eq!((&text[8..9], &text[15..]), ("T", "Z"), "{text}");
        let (year, month, day) = (number(0..4), number(4..6), number(6..8));
        // 1970-01-01 からの日数 (civil → days)
        let shifted_year = if month <= 2 { year - 1 } else { year };
        let era = shifted_year.div_euclid(400);
        let year_of_era = shifted_year.rem_euclid(400);
        let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        let days = era * 146_097 + day_of_era - 719_468;
        let seconds = days * 86_400 + number(9..11) * 3_600 + number(11..13) * 60 + number(13..15);
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds.try_into().expect("1970 年以降"))
    }

    /// server が受けた要求 (URL・content-type・時刻・本文) から、同じ認証情報で署名を
    /// 計算し直した `authorization`
    fn expected_authorization(request: &Request, session_token: Option<&str>) -> String {
        let identity = Credentials::new(
            "testing",
            "testing",
            session_token.map(str::to_string),
            None,
            "test",
        )
        .into();
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(REGION)
            .name("ec2")
            .time(amz_date(request.header("x-amz-date").expect("x-amz-date")))
            .settings(SigningSettings::default())
            .build()
            .expect("params")
            .into();
        let url = format!(
            "http://{}{}",
            request.header("host").expect("host"),
            request.path
        );
        let content_type = request.header("content-type").expect("content-type");
        let signable = SignableRequest::new(
            request.method.as_str(),
            url.as_str(),
            [("content-type", content_type)].into_iter(),
            SignableBody::Bytes(request.body.as_bytes()),
        )
        .expect("signable");
        let (instructions, _) = sign(signable, &params).expect("sign").into_parts();
        let authorization = instructions
            .headers()
            .find(|(name, _)| *name == "authorization")
            .map(|(_, value)| value.to_string());
        authorization.expect("authorization")
    }

    #[test]
    fn amz_date_is_parsed_as_utc() {
        let seconds = |text: &str| {
            amz_date(text)
                .duration_since(SystemTime::UNIX_EPOCH)
                .expect("1970 年以降")
                .as_secs()
        };
        assert_eq!(seconds("19700101T000000Z"), 0);
        assert_eq!(seconds("20240229T123456Z"), 1_709_210_096);
        assert_eq!(seconds("20261202T053000Z"), 1_796_189_400);
    }

    #[tokio::test]
    async fn request_is_signed_for_ec2_in_the_region() {
        let server = replies(&[(200, fixture!("security-groups-empty"))]);
        security_group_id(&config(&server), "名前 a&b")
            .await
            .expect("ok");
        let request = &server.requests()[0];
        let authorization = request.header("authorization").expect("authorization");
        assert!(
            authorization.starts_with("AWS4-HMAC-SHA256 Credential=testing/"),
            "{authorization}"
        );
        assert!(
            authorization.contains("/ap-northeast-1/ec2/aws4_request, "),
            "{authorization}"
        );
        assert!(
            authorization.contains("SignedHeaders=content-type;host;x-amz-date, "),
            "{authorization}"
        );
        assert_eq!(authorization, expected_authorization(request, None));
        assert_eq!(request.header("x-amz-security-token"), None);
    }

    #[tokio::test]
    async fn session_token_is_sent_and_signed() {
        let server = replies(&[(200, fixture!("security-groups-empty"))]);
        let config = config_with(&server.url, Some("session-token"));
        security_group_id(&config, "name").await.expect("ok");
        let request = &server.requests()[0];
        assert_eq!(
            request.header("x-amz-security-token"),
            Some("session-token")
        );
        let authorization = request.header("authorization").expect("authorization");
        assert!(
            authorization
                .contains("SignedHeaders=content-type;host;x-amz-date;x-amz-security-token, "),
            "{authorization}"
        );
        assert_eq!(
            authorization,
            expected_authorization(request, Some("session-token"))
        );
        // token を外して計算した署名とは一致しない (token が署名の対象に入っている)
        assert_ne!(authorization, expected_authorization(request, None));
    }

    #[tokio::test]
    async fn retried_request_is_signed_again() {
        let server = replies(&[
            (503, "Service Unavailable"),
            (200, fixture!("security-group-delete")),
        ]);
        call_delete(&server).await.expect("ok");
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(
                request.header("authorization").expect("authorization"),
                expected_authorization(request, None)
            );
        }
    }
}
