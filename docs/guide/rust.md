# Rust 連携（axum）

Rust アプリケーションでは、`magic-pocket-rs` crate を使って環境変数をセットアップします。
Django の `set_envs()` に相当する機能を Rust で提供します。

使う仕組みは 3 つです: `lambda_http` で axum Router を Lambda ハンドラーにする、
`set_envs()` でシークレット / リソース情報を注入する、`pocket.toml` の
`handlers.command` でバイナリを指定する。デプロイは plain `pocket deploy` で完結します。

---

## セットアップ

`Cargo.toml` に依存を追加します。

```toml
[dependencies]
magic-pocket-rs = { git = "https://github.com/worgue/magic-pocket.git" }
lambda_http = "0.14"
tokio = { version = "1", features = ["full"] }
axum = "0.8"
```

Django では `apig-wsgi` が WSGI アプリを Lambda ハンドラーに変換しますが、axum では [`lambda_http`](https://crates.io/crates/lambda_http) が axum Router を直接 Lambda ハンドラーとして使えます。フレームワーク側で完結するため、Lambda Web Adapter のような外部 Extension は不要です。

!!! warning "アプリ側で `aws-sdk-*` を直接使うときは default feature を外す"
    `aws-sdk-*` crate の default feature (`rustls`) は legacy TLS スタック (rustls 0.21 系) を引き込み、脆弱性アドバイザリの対象である `rustls-webpki` 0.101.x が依存ツリーに残ります。`magic-pocket-rs` 本体は外して宣言していますが、Cargo の feature は依存全体で合算されるため、アプリ側で 1 箇所でも default のまま使うと元に戻ります。次の形で宣言してください。

    ```toml
    aws-sdk-dsql = { version = "1", default-features = false, features = ["default-https-client", "rt-tokio"] }
    ```

    `aws-config` は default feature に legacy TLS を含まないので、そのままで構いません。`cargo tree -i rustls-webpki` で 0.101.x が残っていないことを確認できます。

---

## Lambda エントリポイント

`src/bin/lambda.rs` を作成します。`set_envs()` で環境変数を注入し、axum Router を
組み立てて `lambda_http::run(router)` に渡します。

```rust
use axum::{routing::get, Router};

#[tokio::main]
async fn main() -> Result<(), lambda_http::Error> {
    magic_pocket_rs::set_envs().await.unwrap();

    let router = Router::new().route("/api/health", get(|| async { "ok" }));

    lambda_http::run(router).await
}
```

---

## set_envs()

`set_envs()` は、Secrets Manager / SSM からシークレットを取得し、CloudFormation Output から API Gateway のホスト情報を取得して、すべて環境変数にセットします。セットされる環境変数の一覧は「[実行環境](runtime.md#env-vars)」を参照してください。

| 関数 | 説明 |
|------|------|
| `set_envs()` | シークレット + AWS リソース情報をすべてセット |
| `set_envs_from_secrets(stage)` | シークレットのみセット |
| `set_envs_from_resources(stage)` | AWS リソース情報のみセット |

`POCKET_STAGE` が設定されていない場合、シークレット取得はスキップされます（ローカル環境での安全動作）。

---

## origin verify middleware

CloudFront の lambda route に Rust container の handler を載せると、
[origin verify](configuration.md#origin-verify) が有効になります（設定は要りません）。
execute-api への直接の request は API Gateway の authorizer が拒否するので、middleware が
無くても直接の request は通りません。**CloudFront が付ける viewer の IP を使うなら**、feature `axum` を
有効にして同梱の middleware を Router に組み込みます（Django 版 `OriginVerifyMiddleware` の axum 版。
入れないと `ClientIp` は入りません。middleware が無いときに API Gateway が渡す `sourceIp` の扱いは、
[client IP (middleware)](configuration.md#client-ip-middleware) を参照してください。入れ忘れを知らせる
検査はありません）。
検証用 secret（`POCKET_ORIGIN_VERIFY_SECRET`）の runtime env 注入は `set_envs()` が
cloudfront 設定から自動で行うため、利用者側の宣言は不要です。

```toml
[dependencies]
magic-pocket-rs = { git = "https://github.com/worgue/magic-pocket.git", features = ["axum"] }
```

```rust
use axum::{routing::get, Extension, Router};
use magic_pocket_rs::origin_verify::{origin_verify_middleware, ClientIp};

// origin verify を通過したリクエストには詐称耐性のある client IP が
// ClientIp extension として入る (Django 版の REMOTE_ADDR 上書きに相当)
async fn whoami(ip: Option<Extension<ClientIp>>) -> String {
    ip.map(|Extension(ClientIp(ip))| ip.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

let app: Router = Router::new()
    .route("/whoami", get(whoami))
    // client IP を読む layer より外側 (.layer() は後着が外側) に置く
    .layer(axum::middleware::from_fn(origin_verify_middleware));
```

挙動は Django 版と同じです:

| 状況 | 挙動 |
|------|------|
| env secret 未設定 (local/dev、CloudFront 無し) | **no-op**。`ClientIp` は挿入されない |
| secret header が一致 (CloudFront 経由) | viewer IP を `ClientIp` extension で提供 |
| secret header が無い / 不一致 (origin 直叩き) | **403** で拒否 (通常は API Gateway が先に拒否します) |

`apigateway = { allow_direct = true }` の handler には、この middleware を入れないでください
(直接の request を 403 にします)。

---

## メール受信 (inbound) worker {: #inbound-worker }

[`[inbound.<name>]`](../inbound.md) の受信 handler を Rust で書く場合は feature `inbound` を
有効にします。Python 側 `pocket.inbound` と同じ契約で、SNS envelope と SES 通知の検証、
原本の VersionId / SHA256 と完全な通知の `metadata/<受信ID>.json` への条件付き保存を
行ってから利用側の処理を呼びます。MIME の解析は利用側で行います (`mail-parser` 等)。

```toml
[dependencies]
magic-pocket-rs = { git = "https://github.com/worgue/magic-pocket.git", features = ["inbound"] }
```

```rust
use aws_lambda_events::event::sqs::{SqsBatchResponse, SqsEvent};
use lambda_runtime::{service_fn, LambdaEvent};
use magic_pocket_rs::inbound::{process_inbound_records, ReceivedMail, Receiver};

async fn process(mail: ReceivedMail) -> Result<(), String> {
    // 業務処理は mail.id (受信 ID) を一意キーにして冪等化する
    if mail.verdict("virusVerdict") != Some("PASS") {
        return Ok(()); // 原本と受信情報は保存済み。隔離状態を DB に記録する等
    }
    let recipients = mail.recipients(); // ルールに一致した実際の宛先
    let _ = (recipients, &mail.raw);    // mail.raw を MIME として解析して保存する、など
    Ok(())
}

async fn handle(event: LambdaEvent<SqsEvent>) -> Result<SqsBatchResponse, lambda_runtime::Error> {
    let receiver = Receiver::from_env("inbox").await?; // POCKET_INBOUND の [inbound.inbox]
    Ok(process_inbound_records(&receiver, event.payload, process).await)
}

#[tokio::main]
async fn main() -> Result<(), lambda_runtime::Error> {
    magic_pocket_rs::set_envs().await?;
    lambda_runtime::run(service_fn(handle)).await
}
```

| 項目 | 挙動 |
|------|------|
| 検証失敗 (想定外の topic / 保存先 / 宛先) | その record だけ失敗として報告 (partial batch response)。何も保存しない |
| 同じ通知の再送・同時受信 | 保存済みの版と受信情報に揃える (`If-None-Match: *` の 412 に追従) |
| SES の初期設定通知 | 保存だけして `process` には渡さない |
| `process` が `Err` | その record だけ再配信。副作用は `mail.id` で冪等化すること |

`Receiver::load_import(manifest_key)` は `pocket resource inbound copy` で揃えた原本 +
受信情報を、明示的な取り込み handler から読むためのものです。S3 の [`ObjectStore`]
trait を差し替えられるので、AWS 無しでユニットテストできます。

---

## pocket.toml の構成例

```toml
[general]
region = "ap-northeast-1"
stages = ["dev", "prod"]

[s3]

[neon]
project_name = "dev-myproject"

[container.main]
dockerfile_path = "pocket.Dockerfile"

[container.main.handlers.wsgi]
command = "myapp-lambda"

[dev.container.main.handlers.wsgi]
apigateway = {}

[container.main.secrets.managed]
SECRET_KEY = { type = "password", options = { length = 50 } }

# deploy の前に `pocket resource neon store-url --stage=<stage>` で保存しておく
[container.main.secrets.user]
DATABASE_URL = { type = "neon_database_url" }
```

### データベースの選択

`set_envs()` は Django 版と同じ DB backend に対応しています。`DATABASE_URL` の
宣言を差し替えるだけで切り替わります。

| 宣言 | 備考 |
|------|------|
| `neon_database_url` | 上記の例 (`secrets.user`)。VPC 不要 |
| `name = "..."` | 自分で保存した接続 URL（TiDB など）を `secrets.user` で参照する。VPC 不要 |
| `rds_database_url` | `secrets.managed` に書く。VPC 必須。認証情報から実行時に `DATABASE_URL` を構築 |
| （DSQL） | `[dsql]` を設定。IAM 認証トークンを `POCKET_DSQL_TOKEN` にセット（admin の接続用。[`dsql = "connect"`](configuration.md#container-iam-dsql) の container では admin 以外の接続用） |

RDS を使う場合は `[rds]` と VPC の設定が必要です。

```toml
[vpc]
ref = "main"
zone_suffixes = ["a", "c"]  # managed VPC では RDS に 2AZ 以上必須

[rds]

[container.main.secrets.managed]
DATABASE_URL = { type = "rds_database_url" }
```

RDS のマスターパスワードは自動ローテーションされるため、`DATABASE_URL` は
deploy 時ではなく `set_envs()` 呼び出し時に認証情報から構築されます。詳細は
「[実行環境](runtime.md#env-vars)」を参照してください。

---

## Dockerfile の例

```dockerfile
FROM rust:1-bookworm AS builder
WORKDIR /app
COPY . .
RUN cargo build --release --bin myapp-lambda

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/myapp-lambda /usr/local/bin/
# pocket.toml は set_envs() が実行時に読むため image に含める
COPY --from=builder /app/pocket.toml /app/pocket.toml
WORKDIR /app
CMD ["myapp-lambda"]
```

`command` は Docker の CMD をオーバーライドするため、Dockerfile では `CMD` のみを使用し `ENTRYPOINT` は設定しないことを推奨します。詳細は「[設定ファイル - container.main.handlers](configuration.md#containerhandlers)」を参照してください。
