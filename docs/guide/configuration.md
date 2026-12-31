# 設定ファイル (pocket.toml)

デプロイに関する全ての設定は `pocket.toml` に記述します。

## 基本構造

```toml
[general]           # 全ステージ共通の設定
[vpc]               # VPC設定（単一、トップレベル）
[s3]                # S3設定（全ステージ共通）
[neon]              # Neon設定（全ステージ共通）
[tidb]              # TiDB Serverless設定（全ステージ共通）
[rds]               # RDS Aurora設定（全ステージ共通）
[ses]               # SES設定（全ステージ共通）
[container.main]      # Lambda設定（全ステージ共通）
[cloudfront]        # CloudFront設定（全ステージ共通）
[scheduler]         # EventBridge Scheduler 設定（全ステージ共通）
[iam]               # IAM role を pocket が作るか（全ステージ共通）

[dev.container.main]  # dev ステージ固有のLambda設定
[prod.s3]            # prod ステージ固有のS3設定
```

!!! info "ステージ毎の設定"
    `[neon]` のようにステージ名なしで書くと、全ステージに適用されます。

    `[dev.neon]` のようにステージ名をプレフィックスにすると、そのステージのみに適用されます。
    ステージ固有の設定は、共通設定にディープマージされます。`[general]` を含む全セクションが対象です。

!!! info "ステージ名で挙動が変わる設定はありません"
    pocket は **ステージ名に意味を与えません**。`prod` という名前だからデフォルトが安全側に変わる、といった挙動は一切なく、すべてのステージで同じデフォルトが適用されます。

    ステージ名は `general.stages` に書いた任意の文字列で、プロジェクトによって `prod` / `production` / `live` と揺れます。ツールが特定の名前を特別扱いすると、命名が違うだけで意図した設定が効かなくなり、**しかも効いていないことに気づけません**。

    本番だけ値を変えたい場合は、上記のステージ上書きで**明示**してください。

    ```toml
    [dsql]
    # dev はこのまま

    [prod.dsql]
    deletion_protection = true
    ```

    逆に「全ステージで安全側にすべき」設定は、ステージで分けずにデフォルト自体をそう定めています（例: `[rds.backup]` の `retention_days` は AWS 既定の 1 日ではなく 35 日）。

---

## 相対パスの基準 {#relative-paths}

pocket.toml に書く相対パスは、**pocket.toml のあるディレクトリ**からのパスです。pocket.toml は
カレントディレクトリから上へ探すので、プロジェクトの下位ディレクトリからコマンドを実行しても
同じファイルを指します。

| 設定 | 使われ方 |
|---|---|
| `[container.<name>] dockerfile_path` | Docker ビルドコンテキスト（= pocket.toml のディレクトリ）内の Dockerfile |
| `[[cloudfront.<name>.routes]] build` | `cmd` は pocket.toml のディレクトリで実行し、`dir` もそこからのパス |
| `[[cloudfront.<name>.routes]] upload_dir` | アップロードするディレクトリ |
| `[[cloudfront.<name>.routes]] sources` / `map` | object_hash の入力と map（`pocket static`） |
| `[cloudfront.<name>] managed_assets` | ステージ別アセットのディレクトリ |
| `[container.<name>.django] project_dir` | `pocket django deploy` 等が `manage.py collectstatic` を実行するディレクトリ |

## general（必須）

全ステージ共通の設定です。

```toml
[general]
region = "ap-northeast-1"
stages = ["dev", "prod"]
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `region` | str | **必須** | AWSリージョン |
| `stages` | list[str] | **必須** | ステージ名のリスト |
| `namespace` | str | `"pocket"` | リソース名の名前空間 |
| `project_name` | str | ディレクトリ名 | プロジェクト名（通常は自動取得） |
| `s3_fallback_bucket_name` | str \| None | None | ローカルでS3ストレージを使う場合のバケット名 |

??? example "ステージごとにリージョンを変える例"
    dev は Neon（シンガポール）に近い `ap-southeast-1`、prod は RDS（東京）の `ap-northeast-1` で運用する場合:

    ```toml
    [general]
    region = "ap-northeast-1"
    stages = ["dev", "prod"]

    [dev.general]
    region = "ap-southeast-1"
    ```

    `[dev.general]` の設定は `[general]` にマージされるため、`region` だけを上書きでき、他の設定（`stages`, `project_name` 等）はそのまま維持されます。

    !!! warning "リージョンを変えるとリソース名は同じでもリージョンが異なります"
        S3 バケット、CloudFormation スタック、ECR リポジトリ等はすべて `region` に基づいて作成されます。ステージ間でリージョンが異なる場合、同名のリソースが別リージョンに存在することになります。

### region を移すときの state bucket {#state-bucket-region}

pocket は stage ごとに state bucket（`{stage}-{project}-{namespace}-state`。deploy の記録 `resources.json` と CodeBuild の source を置く）を `region` に作ります。**既存の stage の `region` を変えても state bucket は自動では移りません**。旧 region に残ったままだと、`pocket deploy` / `pocket build` / `pocket promote` / `pocket build` は次のエラーで止まります。

```
state bucket dev-myapp-pocket-state は ap-northeast-1 にありますが、[general] region は ap-southeast-1 です。…
```

止めるのは、ずれを黙って使い続けると気付けないうえ、CodeBuild（source の bucket が build と同じ region にあることを求める）で分かりにくく失敗するためです。S3 の bucket 名は全 region で一意なので、移すには一度消して新しい region で作り直します。

```bash
B=dev-myapp-pocket-state      # エラーに出た bucket 名
NEW=ap-southeast-1            # 新しい region (= [general] region)

# 1. 記録を退避する (無ければ skip)
aws s3 cp s3://$B/resources.json ./resources.json.bak
# 2. 旧 region の bucket を消す (CodeBuild の source の残りも消える)
aws s3 rb s3://$B --force
# 3. 新しい region で作り直す。削除の伝播が終わるまで (最大 1 時間程度)
#    OperationAborted で失敗するので、時間を置いて再実行する
aws s3api create-bucket --bucket $B --region $NEW \
  --create-bucket-configuration LocationConstraint=$NEW
aws s3api put-public-access-block --bucket $B --public-access-block-configuration \
  BlockPublicAcls=true,IgnorePublicAcls=true,BlockPublicPolicy=true,RestrictPublicBuckets=true
# 4. 記録を戻す
aws s3 cp ./resources.json.bak s3://$B/resources.json
```

`us-east-1` へ移す場合は `--create-bucket-configuration` を付けません。手順 2 から 4 の間はその stage の deploy ができないので、deploy の無い時間帯に行ってください。`resources.json` が無かった（bucket が空だった）場合は、手順 2 の後に deploy すれば新しい region に作られます。

### general.django_fallback

ローカル環境で使うDjango設定を記述します。設定項目は [`container.main.django`](#containerdjango) と同じです。

```toml
[general.django_fallback.storages]
default = { store = "filesystem" }
staticfiles = { store = "filesystem", static = true }
```

---

## vpc

VPC設定をトップレベルで定義します。`[vpc]` を定義すると、`container` と `rds` は自動的に VPC 内に配置されます。

VPC名は `{ref}-{namespace}` 形式（例: `main-pocket`）になります。

```toml
[vpc]
ref = "main"
zone_suffixes = ["a", "c"]
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `ref` | str | **必須** | 参照名（VPC名の一部になる） |
| `zone_suffixes` | list[str] | `[]` | AZサフィックス（`manage=true` 時は必須） |
| `nat_gateway` | bool | `true` | NAT Gatewayを作成 |
| `internet_gateway` | bool | `true` | Internet Gatewayを作成 |
| `efs` | Efs \| None | None | EFS設定（下表参照、`manage=true` 時のみ） |
| `manage` | bool | `true` | VPCスタックを自分で管理する。`false` の場合は既存VPCを参照 |
| `sharable` | bool | `false` | 他プロジェクトからの共有を許可（`manage=true` 時のみ） |

**EFS設定**

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `local_mount_path` | str | `"/mnt/efs"` | Lambda内のマウントパス（`/mnt/` で始まる必要あり） |
| `access_point_path` | str | `"/lambda"` | EFSアクセスポイントのパス |

### VPC の共有（外部 VPC）

別プロジェクトが管理する VPC を利用する場合、`manage = false` を指定します。

**VPC 所有者（Project A）:**
```toml
[vpc]
ref = "main"
zone_suffixes = ["a", "c"]
sharable = true  # 共有を許可
```

**VPC 利用者（Project B）:**
```toml
[vpc]
ref = "main"        # 同じ ref → 同じ VPC
manage = false       # zone_suffixes 不要（自動取得）
```

!!! info "タグによる共有管理"
    VPC スタックの CloudFormation タグで共有状態を管理します。

    - `pocket:sharable = true` — 共有許可（所有者が設定）
    - `pocket:consumer:{slug} = deployed` — 利用者の登録（デプロイ時に自動追加、削除時に自動除去）

!!! warning "制約事項"
    - `manage=false` では `sharable`、`efs` は設定できません。
    - `manage=false` では `zone_suffixes` は不要です（VPC スタックから自動取得）。
    - consumer がいる VPC は削除できません。

### use_vpc（container / rds）

`container` や `rds` セクションで `use_vpc` を指定すると、VPC の利用を明示的に制御できます。

| 値 | 動作 |
|---|------|
| 未指定 | auto: `[vpc]` があれば VPC 内に配置 |
| `true` | 必須: `[vpc]` がなければエラー |
| `false` | VPC を使わない |

```toml
[vpc]
ref = "main"
zone_suffixes = ["a"]

[container.main]
dockerfile_path = "pocket.Dockerfile"
use_vpc = false  # VPC を使わない
```

!!! warning "use_vpc = false の container と [rds]"
    VPC 外の container は private subnet の RDS に到達できないため、stage に `[rds]` があっても
    その container には `POCKET_RDS_*` 環境変数を注入せず、Lambda 起動時の `DATABASE_URL` (RDS) の
    構築も行いません (RDS secret の IAM 権限と RDS セキュリティグループへの ingress も付きません)。
    `secrets.managed` に `rds_database_url` を宣言すると検証エラーになります。
    DSQL / Neon / TiDB を使う container を `use_vpc = false` で同居させる構成では、
    `DATABASE_URL` にはその DB の値だけが入ります。

---

## s3

S3バケットの設定です。

```toml
[s3]
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `bucket_name_format` | str | `"{stage}-{project}-{namespace}"` | バケット名のフォーマット |
| `cors` | S3Cors \| None | None | CORS 設定（下記参照） |
| `versioning` | bool | `false` | バケット versioning を有効化する（下記参照） |
| `lifecycle_rules` | list[S3LifecycleRule] | `[]` | Lifecycle ルール（下記参照） |

`bucket_name_format` で使える変数:

- `{namespace}` — 名前空間
- `{stage}` — ステージ名
- `{project}` — プロジェクト名

??? example "prodのみバケットを分ける例"
    ```toml
    [s3]
    bucket_name_format = "{project}-{namespace}"
    [prod.s3]
    bucket_name_format = "{stage}-{project}-{namespace}"
    ```

### cors

ブラウザから S3 presigned URL で直接アップロードする場合に必要な CORS 設定を宣言できます。

```toml
[s3]
cors = { methods = ["PUT", "GET"], cloudfront = "web" }
```

| フィールド | 型 | 説明 |
|-----------|------|------|
| `methods` | list[str] | 許可する HTTP メソッド（`"PUT"`, `"GET"` 等） |
| `cloudfront` | str \| list[str] | AllowedOrigins を解決する CloudFront ディストリビューション名 |

`cloudfront` で指定した `[cloudfront.xxx]` のドメインが AllowedOrigins に設定されます。

- カスタムドメインがある場合: `https://dev.example.com`
- カスタムドメインがない場合: `https://*.cloudfront.net`

`AllowedHeaders` は `["*"]`、`MaxAgeSeconds` は `3600` で固定です。

??? example "複数ディストリビューションの例"
    ```toml
    [s3]
    cors = { methods = ["PUT", "GET"], cloudfront = ["web", "media"] }
    ```

!!! note "宣言的に管理されます"
    `cors` を宣言しない場合、pocket は既存の bucket CORS 設定を**削除**します (`DeleteBucketCors`)。pocket 管理外で手動設定した CORS ルールも次回の `pocket resource s3 create` で削除されるため、手動ルールを残したい場合は toml に取り込んで宣言してください。

### versioning

`versioning = true` で S3 バケットの versioning を有効化します。`pocket resource s3 create` (再実行可能) で既存バケットにも冪等に適用されます。

```toml
[s3]
versioning = true
```

| 設定 | 動作 |
|------|------|
| `versioning = true` | `Enabled` に揃える (既に Enabled なら no-op) |
| `versioning = false` (デフォルト) | 現状が `Enabled` のときのみ `Suspended` に揃える。それ以外 (未設定 / `Suspended`) は no-op |

!!! warning "Suspended は完全な無効化ではない"
    S3 の仕様上、一度 `Enabled` にしたバケットは「未設定」状態には戻れず、`Suspended` までしか戻せません。`versioning = false` で `Suspended` に切り替えても、既に作成された旧バージョンオブジェクトは保持されます (lifecycle で消すか手動削除してください)。

!!! note "宣言的に管理されます"
    pocket は toml で宣言された `versioning` の値を bucket の真実 (source of truth) として扱います。pocket 管理外で手動変更した versioning 状態は、次回の `pocket resource s3 create` 実行時に toml の宣言で上書きされます。

### lifecycle_rules

S3 Lifecycle ルールを宣言できます。`pocket resource s3 create` で冪等に reconcile されます。

```toml
# 旧バージョンの期限切れ (versioning 有効時の掃除)
[[s3.lifecycle_rules]]
id = "expire-non-current-static"
prefix = "static/"
noncurrent_version_expiration_days = 1

# 現行オブジェクトの日数削除 (trash prefix の自動削除など)
[[s3.lifecycle_rules]]
id = "trash-expire"
prefix = "trash/"
expiration_days = 30
```

| フィールド | 型 | 説明 |
|-----------|------|------|
| `id` | str | ルール ID（バケット内で一意） |
| `prefix` | str | 適用対象の prefix（`""` で全オブジェクト） |
| `expiration_days` | int (≥1) \| None | 現行バージョンを削除するまでの日数（Expiration.Days） |
| `noncurrent_version_expiration_days` | int (≥1) \| None | 旧バージョンを期限切れにするまでの日数 |

`expiration_days` と `noncurrent_version_expiration_days` は少なくとも一方の指定が必要です（両方の同時指定も可）。

!!! note "宣言的に管理されます"
    lifecycle は versioning と同じく宣言的に reconcile されます。pocket.toml に無いルール（コンソール等で手動追加したものを含む）は次回の reconcile で削除されるため、ルールは必ず pocket.toml に宣言してください。

| 設定 | 動作 |
|------|------|
| `[[s3.lifecycle_rules]]` を 1 件以上宣言 | 宣言したルール群でバケットの Lifecycle 設定を**置き換え** (`PutBucketLifecycleConfiguration`) |
| 宣言なし (デフォルト) | 既存の Lifecycle 設定を**削除** (`DeleteBucketLifecycle`) |

!!! note "宣言的に管理されます"
    pocket は toml で宣言された `lifecycle_rules` の内容を bucket の真実として扱います。pocket 管理外で手動追加した Lifecycle ルールは、次回の `pocket resource s3 create` 実行時に削除または上書きされます。手動ルールを残したい場合は toml に取り込んで宣言してください。

??? example "versioning + lifecycle の組み合わせ例"
    bucket-wide versioning を有効化しつつ、`static/` `media/` の旧バージョンは 1 日で期限切れにする例:

    ```toml
    [s3]
    versioning = true

    [[s3.lifecycle_rules]]
    id = "expire-non-current-static"
    prefix = "static/"
    noncurrent_version_expiration_days = 1

    [[s3.lifecycle_rules]]
    id = "expire-non-current-media"
    prefix = "media/"
    noncurrent_version_expiration_days = 1
    ```

    `projects/` 等の長期保管 prefix は lifecycle ルールを書かないことで版を残します。

---

## neon

!!! warning "実験的な機能です"
    Neon 対応は実験的な機能です。現在 Neon を使う利用中のプロジェクトが無く、Neon の実アカウントでの動作確認を継続していません。`pocket resource neon` のコマンドは、予告なく変更・廃止することがあります。

Neon PostgreSQLの設定です。Neon プロジェクトは事前に [Neon Console](https://console.neon.tech/){:target="_blank"} で作成しておく必要があります。magic-pocket はプロジェクト内にブランチ・データベース・ロールを作成します。

```toml
[neon]
project_name = "dev-myproject"

[prod.neon]
project_name = "prod-myproject"
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `project_name` | str | **必須** | Neonプロジェクト名 |
| `pg_version` | int | `15` | PostgreSQLのバージョン |

deploy は Neon に一切触れません（API 呼び出しなし・API キー不要）。ブランチ・データベース・
ロールは `pocket resource neon store-url` が用意し、接続 URL を secret store に保存します。
deploy は保存済みの URL（[`secrets.user`](#secretsuser) の `type`）を読むだけです。

```toml
[dev.neon]
project_name = "dev-myproject"

[dev.container.main.secrets.user]
# store-url の保存先。secret の名前は pocket が type から決める
DATABASE_URL = { type = "neon_database_url" }
```

| タイミング | 場所 | コマンド |
|----------|------|---------|
| 初回 / branch 切替時 | **Neon API キーがある場所**（手元の PC・権限を絞った CI ジョブ） | `pocket resource neon store-url --stage=dev` |
| 通常デプロイ | CI/CD（**Neon の API キー不要**） | `pocket deploy --stage=dev` |
| Neon リソース操作 | Neon API キーがある場所 | `pocket resource neon create / status / branch-out / delete` |

Neon の API キーは、`pocket resource neon` のコマンドだけが環境変数 `NEON_API_KEY` から読みます
（`.env` は読みません。pocket.toml にも書けません）。deploy・status・Lambda の中では読みません。
Neon の接続 URL は `reveal_password` 方式で**冪等**なため、`store-url` は何度実行しても同じ値を
書きます。`pocket destroy` は Neon のブランチを消しません。不要になったら
`pocket resource neon delete --stage=<stage>` で消してください。

!!! warning "Neon プロジェクトのリージョン"
    Neon プロジェクトは `[general].region` と同じリージョン（または近いリージョン）で作成してください。
    リージョンが異なると、Lambda ↔ Neon 間の通信がクロスリージョンとなりレイテンシが悪化します。

---

## tidb

TiDB Serverless（MySQL 互換）を使う宣言です。キーは持ちません。

```toml
[tidb]

[container.main.secrets.user]
# 自分で保存した接続 URL を name で参照する
DATABASE_URL = { name = "/{stage}-myproject/tidb-database-url", store = "ssm" }
```

`[tidb]` があると、Django の DB engine が `django_tidb` になります（[Django 連携](django.md)）。

pocket は TiDB Cloud の API を呼びません。クラスターとデータベースは TiDB Cloud の
コンソールで用意し、接続 URL（`mysql://<user>:<password>@<host>:4000/<database>`）を
Secrets Manager / SSM に保存して、[`secrets.user`](#secretsuser) の `name` で
参照します。`pocket destroy` はクラスターを消しません。

---

## dsql

Amazon Aurora DSQL の設定です。`[dsql]` を追加するだけでクラスターが自動作成されます。VPC は不要です。

```toml
[dsql]
```

!!! warning "PostgreSQL 互換だが、通常の PostgreSQL の常識では書けない"
    Aurora DSQL は PostgreSQL 互換の分散データベースですが、**スキーマとクエリの
    書き方に無視できない制約があります**。pocket はクラスターの作成までを担当し、
    スキーマ設計はアプリ側の責任なので、`[dsql]` を使う前に把握しておいてください。

    | 項目 | 通常の PostgreSQL | Aurora DSQL |
    |------|------------------|-------------|
    | `FOREIGN KEY` | 使える | **使えない**（参照整合性はアプリ層で担保する） |
    | `UPSERT`（`INSERT ... ON CONFLICT`） | 使える | **使えない**（delete + insert で代替する） |
    | `SERIAL` / シーケンス | 使える | 非推奨。主キーは `uuid DEFAULT gen_random_uuid()` 等にする |
    | インデックス作成 | `CREATE INDEX`（同期） | **`CREATE INDEX ASYNC`**（非同期。発行直後は未有効の可能性がある） |
    | トランザクション内の DDL | 制限なし | **DDL と DML は別トランザクション。1 トランザクションに DDL は 1 文まで** |
    | 1 トランザクションの更新行数 | 制限なし | **3,000 行まで**（`INSERT` / `UPDATE` / `DELETE`。大量更新はバッチ分割が必要） |
    | 同時実行制御 | ロック（MVCC） | **楽観的並行性制御（OCC）**。コミット時に `40001` で失敗しうるためリトライ設計が要る |
    | 接続 | パスワード等 | **IAM 認証トークン（最大 15 分）**。プールは接続を短命化し、常駐プロセスは期限前に再生成する |

    **3,000 行制限は「更新できる行数」であって、`SELECT` が返せる行数の制限ではありません**
    （混同されがちです）。

    一次情報は AWS の
    [Migrating from PostgreSQL to Aurora DSQL](https://docs.aws.amazon.com/aurora-dsql/latest/userguide/working-with-postgresql-compatibility-unsupported-features.html)
    と [Cluster quotas and database limits](https://docs.aws.amazon.com/aurora-dsql/latest/userguide/CHAP_quotas.html) です。
    実際に動く構成は [サンプルプロジェクト](examples.md) の `example-dsql` を参照してください
    （IAM トークンの生成とプール設定、`CREATE INDEX ASYNC` を含む migration の実例があります）。

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `deletion_protection` | bool | `false` | 削除保護の有効化 |

!!! tip "prod だけ削除保護を有効にする"
    `deletion_protection` のデフォルトは全ステージ共通です（pocket はステージ名で挙動を変えません。[基本構造](#_1)を参照）。本番だけ有効にする場合はステージ上書きで明示してください。

    ```toml
    [dsql]
    # dev はこのまま

    [prod.dsql]
    deletion_protection = true
    ```

Lambda 環境変数として `POCKET_DSQL_ENDPOINT` と `POCKET_DSQL_REGION` が自動設定されます。
`set_envs()` の呼び出し時に、IAM 認証トークンが `POCKET_DSQL_TOKEN` に設定されます。
Lambda の role には、既定で admin として接続する権限（`dsql:DbConnectAdmin`）が付きます。admin 以外の
DB role で接続させるには [`[container.<name>.iam]` の `dsql = "connect"`](#container-iam-dsql) を使います。

### 定期バックアップ

DSQL に組み込みの自動バックアップ（PITR や日次スナップショット）はありません。**何も宣言しなければ、誤削除・論理破壊からの復元手段はゼロです**（宣言が無い stage では deploy が毎回警告します）。定期バックアップはトップレベルの [`[backup.dsql]`](#backup) で宣言してください（1 行書くだけで daily / weekly / monthly の GFS 階層保持が有効になります）。

単発のバックアップは `pocket resource dsql backup` で取得できます（[CLI リファレンス](cli.md) 参照）。**`--retention-days` を省略した単発バックアップは、`[backup.dsql]` の最長階層（monthly）の `delete_after_days` を継承します**（宣言が無い stage では 1095 日）。定期と単発で長期保持ポリシーが一致します。

復元は AWS Backup が常に**新規クラスター**を作成する形で行われます（元のクラスターは変更されません）。`pocket resource dsql restore` を参照してください。

!!! info "endpoint の publish（deploy の外から endpoint を引く）"
    DSQL の cluster identifier は AWS 自動生成のため、endpoint
    （`{id}.dsql.{region}.on.aws`）は命名規約から導出できません。このため deploy は
    cluster の provision 完了時に、endpoint を stored user secret の正準パス
    `/{stage}-{project}-{namespace}-user/dsql_endpoint`（`secrets.store` が `sm` の
    場合は先頭 `/` なしの Secrets Manager secret）へ書き込みます。cluster を再作成
    した場合も deploy が上書きし、常に deploy 済み実体を反映します（値が同じなら
    書き込みません）。`pocket destroy` で cluster を削除すると publish も削除されます。

    deploy の外の消費者（migration ツール・外部 provisioner 等）は
    `pocket.naming` で正準名を導出して読み出せます:

    ```python
    from pocket.naming import DSQL_ENDPOINT, stored_user_secret_name

    name = stored_user_secret_name(
        project="myprj", stage="dev", secret_type=DSQL_ENDPOINT, store="ssm"
    )
    # -> "/dev-myprj-pocket-user/dsql_endpoint"
    ```

    `store` は対象プロジェクトの `[container.main.secrets].store`（未設定なら既定の
    `"sm"`）に合わせてください。

!!! warning "互換性に関する注意"
    DSQL は PostgreSQL 互換ですが、完全な互換ではありません。
    Django ORM のマイグレーション、contrib（auth, admin 等）、およびほとんどの 3rd パーティライブラリは正常に動作しません。
    アプリケーションが DSQL の制約を理解した上で、直接 SQL を実行する用途に適しています。

!!! info "認証方式"
    DSQL はパスワード認証ではなく IAM 認証トークンを使用します。
    `POCKET_DSQL_TOKEN` は `set_envs()` 呼び出し時（Lambda の cold start）に **1 回だけ** 生成され、トークンは約 **15 分** で失効します。

!!! warning "warm Lambda での再接続に注意（トークン期限切れ）"
    `POCKET_DSQL_TOKEN` は cold start で固定されるため、15 分以上稼働した warm Lambda が
    **新しい接続を張る**と、期限切れトークンで認証に失敗します（既存の確立済み接続は
    PostgreSQL の仕様上そのまま使えます）。新規接続の直前に `pocket.runtime.refresh_dsql_token()`
    を呼んでトークンを再生成してください。

    ```python
    from pocket.runtime import refresh_dsql_token

    token = refresh_dsql_token()  # POCKET_DSQL_TOKEN を最新化し、最新トークンを返す
    conn = psycopg.connect(
        host=os.environ["POCKET_DSQL_ENDPOINT"],
        user="admin",
        password=token,
        dbname="postgres",
        sslmode="require",
    )
    ```

    Django の `CONN_MAX_AGE`（接続の再利用時間）を 15 分より十分短くしておくと、期限切れ
    トークンを掴んだ接続が再利用される時間を抑えられます。

---

## rds

RDS Aurora PostgreSQL Serverless v2 の設定です。`[vpc]` と組み合わせてクラスターが自動作成されます。

```toml
[vpc]
ref = "main"
zone_suffixes = ["a", "c"]  # managed VPC では RDS に 2AZ 以上必須

[rds]

[container.main]
dockerfile_path = "pocket.Dockerfile"
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `managed` | bool | `true` | `true` = pocket がクラスタを作成・管理、`false` = 既存クラスタを参照 |
| `min_capacity` | float | `0.5` | Serverless v2 最小キャパシティ（ACU）。`managed = true` のみ |
| `max_capacity` | float | `2.0` | Serverless v2 最大キャパシティ（ACU）。`managed = true` のみ |
| `snapshot_identifier` | str \| None | None | 初回作成時に復元する snapshot の ID / ARN。`managed = true` のみ |
| `backup.retention_days` | int | `35` | 自動バックアップ（PITR）の保持日数（1〜35）。`managed = true` のみ |
| `database` | str \| None | None | DB 名の上書き。未指定なら `{stage}_{project}`（他リソース名と同じ順序）。`managed = true` のみ |
| `rotation_schedule` | str \| None | None | master password のローテーション窓（`cron(...)` / `rate(...)`、**UTC**）。未指定なら AWS 既定のまま。`password_strategy = "aws-managed"` のみ（[下記](#rotation-window)） |
| `rotation_duration` | str \| None | None | 窓の長さ（`"1h"`〜`"24h"`）。`rotation_schedule` と併せて指定 |
| `secret_arn` | str \| None | None | 既存 RDS の Secrets Manager ARN。`managed = false` 時必須 |
| `security_group_id` | str \| None | None | 既存 RDS の SG ID。`managed = false` 時必須 |

!!! info "自動バックアップ（PITR）の保持期間"
    Aurora の自動バックアップは常時有効で、保持期間内の任意の時点に復元（PITR）できます。pocket は保持日数を **35 日**（ネイティブ上限）で作成します（AWS 既定は 1 日）。1 日だと「PITR があるからいつでも戻せる」という理解と実態（24 時間しか遡れない）が乖離するためです。

    ```toml
    [rds.backup]
    retention_days = 14   # 短くしたい場合
    ```

    保持日数はクラスターのネイティブ属性なので、追加リソースも追加権限も不要です。Aurora のバックアップストレージはクラスター容量までは無課金のため、変更（update / delete）の少ないワークロードでは保持を伸ばしても通常は増分コストが生じません。既存クラスターの値が設定と異なる場合は、次の deploy で `ModifyDBCluster`（`ApplyImmediately`）により収束します。

    35 日を超える長期保持（週次・月次）は PITR では実現できず、トップレベル [`[backup.rds]`](#backup)（AWS Backup の backup plan）を宣言して担わせます。PITR のローリングウィンドウと週次・月次スナップショットは独立した仕組みで、「PITR 期間が切れたら自動でスナップショットに移る」わけではなく並走します。PITR 自体は `[backup.rds]` の宣言と無関係に常に有効です（このため `[backup.rds]` に daily 階層はありません）。

!!! info "DATABASE_URL の設定"
    `[container.main.secrets.managed]` に `DATABASE_URL = { type = "rds_database_url" }` または `{ type = "auto_database_url" }` を定義してください。
    Lambda の cold start 時に `POCKET_RDS_SECRET_ARN` から DATABASE_URL が動的に構築されます。

!!! info "master password 自動ローテーションへの追従"
    RDS は `ManageMasterUserPassword=True` で作成され、master password は AWS により自動ローテーション（デフォルト 7 日周期）されます。`get_databases()` は `[rds]` 設定時に RDS 専用の DB backend (`pocket.django.db_backends.rds`) を自動選択し、**接続確立時に認証エラー（PostgreSQL SQLSTATE class 28）を検知すると Secrets Manager から最新パスワードを取り直して 1 度だけ自動再接続します**。

    これにより、ローテーション直後に warm Lambda が古いパスワードで失敗し続けることはなく、cold start を待たずに自己修復します（手動介入不要）。既に確立済みの接続は PostgreSQL の仕様上ローテーション後も生き続けるため、影響を受けるのは再接続が必要になった瞬間だけです。

!!! warning "制約事項"
    - managed VPC（`manage=true`）では `zone_suffixes` が 2 つ以上必要です（DB Subnet Group に最低 2AZ 必要）。
    - 外部 VPC（`manage=false`）ではサブネット数は自動検出されます。
    - `container` も同じ VPC に配置されている必要があります。
    - CloudFormation ではなく boto3 で直接管理されます（データ保持リソースのため）。

??? example "カスタムキャパシティの例"
    ```toml
    [rds]
    min_capacity = 1.0
    max_capacity = 8.0
    ```

### ローテーション窓 {#rotation-window}

AWS 既定の窓は「7 日周期・**UTC の 1 日全体**」で、ローテーションはその日のどこかで起きます。JST では 09:00〜翌 08:59 にあたり、**営業時間を必ず含みます**。上の自己修復があっても、古い版の稼働中や DB backend を自前で組んでいる場合はローテーションの瞬間に認証エラーになりうるため、影響の小さい時間帯へ窓を寄せることを推奨します。

```toml
[prod.rds]
rotation_schedule = "cron(0 15 ? * TUE *)"   # UTC。火 15:00 UTC = 水 00:00 JST
rotation_duration = "4h"                     # 15:00〜19:00 UTC の間に実行
```

- 式は **UTC** で解釈されます（Secrets Manager にタイムゾーン指定はありません）。書式は [Secrets Manager のスケジュール式](https://docs.aws.amazon.com/secretsmanager/latest/userguide/rotate-secrets_schedule.html) に従います。
- 宣言すると deploy のたびに managed secret の窓と比べ、差分があるときだけ `RotateSecret`（`RotateImmediately=False`）で当てます。deploy の瞬間にローテーションが走ることはありません。
- クラスタの作り直しや snapshot からの復元で managed secret が作り直されても、次の deploy で宣言どおりに戻ります（手動で `rotate-secret` を当てた窓は、secret の作り直しで既定に戻ります）。
- 宣言を外しても pocket は窓を既定へ戻しません（未宣言 = 窓に触れない）。
- `password_strategy = "static"` はローテーションしないため、宣言するとエラーになります。

### snapshot からの復元

既存の RDS / Aurora データを新クラスタに持ち込みたい場合、`snapshot_identifier` を指定すると **初回作成時のみ** snapshot から復元されます。awsde などの他ツールからの本番移行、手動バックアップからの起動に利用できます。

```toml
[prod.rds]
snapshot_identifier = "myapp-prod-migration-20260410"
```

#### ID でも ARN でも指定可能

`snapshot_identifier` は **1 フィールドで ID / ARN 両対応** です。AWS の `RestoreDBClusterFromSnapshot` API が同じパラメータに ID・ARN どちらも受け付けるため、用途に応じて書き分けてください。

| 用途 | 書き方 | 例 |
|---|---|---|
| 同一アカウントの snapshot | **ID** | `"myapp-prod-20260410"` |
| 別アカウントの snapshot（クロスアカウント） | **ARN** | `"arn:aws:rds:ap-northeast-1:123456789012:cluster-snapshot:myapp-prod-20260410"` |
| 自動バックアップ snapshot | **ARN** | `"arn:aws:rds:ap-northeast-1:123456789012:cluster-snapshot:rds:myapp-prod-2026-04-10-03-07"` |

#### 初回作成のみ / 2 回目以降は無視される

!!! tip "復元が終わったら pocket.toml から消して良い"
    `snapshot_identifier` は **クラスタがまだ存在しないときだけ** 読まれます。

    - 1 回目の `pocket deploy` で snapshot から復元 → クラスタ作成
    - 2 回目以降の `pocket deploy` では `snapshot_identifier` の値は **一切読まれません**
    - そのため、復元が完了したら `pocket.toml` から `snapshot_identifier` を **削除して OK** です（残しておいても害はありません）
    - 復元済みクラスタに別の snapshot ID を書いても **クラスタは再作成されません**（安全側の挙動で drift も起きません）

    これが可能なのは、pocket が RDS を CloudFormation ではなく boto3 で直接管理しているためです。CloudFormation ベースのツールでは `SnapshotIdentifier` を後から消すとリソース置換が起きる（＝本番クラスタが吹き飛ぶ）典型的な罠がありますが、pocket ではその心配はありません。

#### マスターパスワードの扱い

snapshot から復元すると Aurora のマスターパスワードは snapshot 内のものが引き継がれます。pocket はこれを検出し、**復元直後に自動で AWS 管理シークレットに切り替え**ます:

1. `RestoreDBClusterFromSnapshot` で復元
2. クラスタ available まで待機
3. `ModifyDBCluster(ManageMasterUserPassword=True, ApplyImmediately=True)` を実行
4. 再度 available まで待機

この結果、`DATABASE_URL` は引き続き Secrets Manager から動的に構築され、パスワードローテーションも有効になります。ユーザー側で追加の手順は不要です。

#### 復元で注意すべきこと

!!! warning "バージョン互換性"
    復元されたクラスタの Aurora / Postgres バージョンは **snapshot 側のもの**です。古いバージョンから復元した場合、そのまま運用するかバージョンアップするかは別途判断してください。バージョンアップする場合は復元完了後に `aws rds modify-db-cluster --engine-version ...` を手動で実行します。

!!! warning "本番移行は必ず staging で先に試す"
    本番の snapshot を使う前に、必ず staging 環境で以下の流れを通してください:

    1. staging 用の snapshot を取得
    2. `[stg.rds]` に `snapshot_identifier` を設定して deploy
    3. クラスタ起動、マスターパスワード切替、DATABASE_URL 動作、アプリから DB アクセスまでの一連動作を確認
    4. 問題なければ本番 snapshot で prod を deploy

    Postgres バージョン互換性、VPC/SG 疎通、Secrets Manager 切替など、実環境で初めて顕在化する問題が複数あります。

!!! info "VPC / Subnet Group は別物で OK"
    snapshot の元クラスタと、pocket が作る新クラスタの VPC / Subnet Group は **別物で構いません**。`[vpc]` で指定した pocket 管理の VPC にそのまま復元されます。

!!! warning "復元クラスタの DB 名は snapshot 側のまま（`database` で追従）"
    `RestoreDBClusterFromSnapshot` は `DatabaseName` を**無視**するため、復元後のクラスタには **snapshot 元の DB 名**がそのまま残ります。pocket の既定 DB 名は `{stage}_{project}` なので、元ツールが別の命名（例 `{project}_{stage}`）だった場合、pocket は存在しない DB に接続しようとして `FATAL: database "..." does not exist` になります。

    復元元の実 DB 名に合わせるには `database` で上書きしてください:

    ```toml
    [prod.rds]
    snapshot_identifier = "myapp-prod-migration-20260410"
    database = "prod_myapp"  # 復元元 (snapshot) の実 DB 名に合わせる
    ```

    あるいは復元後に `ALTER DATABASE <old> RENAME TO <new>` で pocket 既定名へ寄せても構いません。

### 既存 RDS への接続 (`managed = false`)

pocket が作成・管理しない既存の RDS クラスタに Lambda から接続する場合、`managed = false` を指定します。pocket はクラスタの作成・削除を行わず、IAM と SG ingress のみを設定します。

```toml
[rds]
managed = false
secret_arn = "arn:aws:secretsmanager:ap-northeast-1:123456789012:secret:my-db-secret"
security_group_id = "sg-0123456789abcdef0"
```

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `managed` | bool | - | `false` で既存参照モード。デフォルト `true` |
| `secret_arn` | str | `managed=false` 時必須 | RDS の Secrets Manager シークレット ARN。host/port/username/password/dbname を含むこと |
| `security_group_id` | str | `managed=false` 時必須 | RDS のセキュリティグループ ID。Lambda SG → この SG への ingress が追加される |

!!! info "DATABASE_URL の構築"
    `managed = false` でも `managed = true` と同じく、Lambda 起動時に `POCKET_RDS_SECRET_ARN` から `DATABASE_URL` が動的に構築されます。`[container.main.secrets.managed]` に `DATABASE_URL` を定義する必要はありません（pocket が自動で注入します）。

!!! warning "制約"
    - `managed = false` では `min_capacity`, `max_capacity`, `snapshot_identifier` は使用できません
    - `secret_arn` と `security_group_id` は `managed = false` でのみ使用可能です（`managed = true` で指定するとエラー）
    - VPC 設定 (`[vpc]`) は不要です（Lambda と RDS が同一 VPC にいる前提で、SG ingress のみで接続します）

---

## backup

DB 層の定期バックアップ（AWS Backup の backup plan）です。pocket が管理する AWS ネイティブ DB をエンジン別に `[backup.dsql]` / `[backup.rds]` で宣言します（opt-in。未宣言なら AWS Backup は使いません）。宣言だけで **GFS（Grandfather-Father-Son）階層保持**が既定で有効になります: 短期は細かく、古くなるほど間引いて長期保持する定石構成です。

```toml
[backup.dsql]         # この 1 行で dsql の GFS 既定（daily / weekly / monthly）
[backup.rds]          # この 1 行で rds の GFS 既定（weekly / monthly。daily は PITR が担当）
```

既定の階層は以下です:

| 階層 | dsql | rds (managed) | 既定スケジュール |
|------|------|---------------|----------------|
| 直近の細かい復元点 | `daily`（35 日保持） | **PITR**（[`[rds.backup]`](#rds)、35 日・秒単位） | daily: 毎日 3:00 |
| weekly | 365 日保持、90 日で cold storage へ | 365 日保持 | 毎週日曜 4:00 |
| monthly | 1095 日（3 年）保持、90 日で cold storage へ | 1095 日（3 年）保持 | 毎月 1 日 5:00 |

各階層は上書きできます（フィールドは `cron` / `delete_after_days`、dsql のみ `cold_storage_after_days`）:

```toml
[backup]
deletable = false     # true で pocket からのバックアップデータ削除を許可
timezone = "UTC"      # 全階層の cron を解釈するタイムゾーン

[backup.dsql]
[backup.dsql.monthly]
delete_after_days = 1825   # monthly だけ 5 年に伸ばす

[backup.rds]
[backup.rds.weekly]
cron = "0 4 ? * 7 *"       # 土曜に変更
```

deploy が AWS Backup の vault（`{stage}-{project}-{namespace}-backup`）・サービスロール（`…-backup-role`）・エンジン別の backup plan / selection（`…-backup-dsql` / `-rds`）を冪等に provision します。いずれも他リソースと同じ stage 単位の名前で、account 内の他 stage・他 project とは共有しません。plan をエンジン別に分けるのは、AWS Backup の rule が selection 全体に一律適用されるためです（rds に daily を作らない・cold storage を使わない、をエンジン単位でしか表現できません）。

!!! warning "backup 関連の宣言は厳密に検証されます"
    「書いたのに守られていない」を防ぐため、以下はすべて警告ではなく**エラー停止**します:

    - `[backup]` だけ書いてエンジン宣言（`[backup.dsql]` / `[backup.rds]`）が無い
    - `[backup.neon]` など対象外エンジンの宣言（外部サービス DB は AWS Backup の対象外。各サービス側のバックアップ機能に依存し、長期保持が必要なら論理ダンプを S3 へ書き出す運用を別途検討してください）
    - `[backup.dsql]` を宣言したのに `[dsql]` が無い（`[backup.rds]` と `[rds]` も同様。`managed = false` の rds も不可）
    - `[backup.rds]` への `cold_storage_after_days`（Aurora の snapshot は AWS Backup の cold storage 非対応）
    - `[backup.rds.daily]`（直近 35 日は PITR の責務）

!!! info "PITR とスナップショットの関係（rds）"
    PITR はローリングウィンドウ（直近 35 日を秒単位で復元）、この plan は離散スナップショット（週次・月次を長期保持）で、両者は独立に並走します。「PITR 期間が切れたら自動でスナップショットに移る」わけではありません。PITR は `[backup.rds]` の宣言と無関係に常に有効です。なお Aurora の PITR ストレージはクラスター容量まで無課金ですが、**AWS Backup のスナップショットには無料枠が無く** GB 単価で課金されます。

!!! info "保存先は backup vault（S3 バケットではありません）"
    AWS Backup の保存先は AWS 管理の **backup vault**（pocket が stage ごとに作る `{stage}-{project}-{namespace}-backup`）で、任意の S3 バケットを保存先に指定することはできません。ただし vault のライフサイクルが「即時取り出し可能な warm → cold storage → 削除」を表現するため、S3 の Standard → Glacier → 有効期限と同じ保持ポリシーを組めます。バックアップの中身をユーザー側で圧縮することはできません（スナップショットはストレージ層で増分保存され、コスト圧縮手段は実質 cold storage 移行です）。

!!! warning "cold storage の最低保持期間"
    AWS Backup の cold storage は最低 90 日課金されます。このため `cold_storage_after_days` を使う階層では `delete_after_days` が `cold_storage_after_days + 90` 以上である必要があり、違反する設定は pocket.toml の検証で弾かれます（例: `cold_storage_after_days = 35` なら `delete_after_days` は 125 以上）。

!!! tip "短いサイクルで検証したい stage（sandbox 等）"
    上の 90 日制約は cold storage へ移動する階層にのみ効きます。`cold_storage_after_days = 0`（移動しない）にすれば `delete_after_days` を自由に短くできます。

    ```toml
    [sandbox.backup.dsql.daily]
    delete_after_days = 7          # 7 日で失効
    [sandbox.backup.dsql.weekly]
    cold_storage_after_days = 0
    delete_after_days = 14
    [sandbox.backup.dsql.monthly]
    cold_storage_after_days = 0
    delete_after_days = 31
    ```

!!! warning "destroy とバックアップデータ"
    `pocket destroy` はバックアップ**設定**（backup plan / selection とサービスロール）を削除しますが、バックアップ**データ**（vault と recovery point）は既定では削除しません。クラスターを消した後こそ復元が必要になりうるためです。データが残る場合は destroy が件数を表示して警告します（保持期限までは課金対象です）。

    データも消したい場合は `[backup]` に `deletable = true` を宣言します。destroy 実行中の確認プロンプト（`[y/N]`、既定 No）で yes と答えた場合のみ削除されます。`--yes` フラグによる一括承認ではデータ削除は行いません（データ削除だけは暗黙に通しません）。destroy とは別に、`pocket backup cleanup` でデータだけを削除することもできます（[CLI リファレンス](cli.md) 参照）。

!!! warning "0.36 以前から更新する場合（vault / サービスロールの改名）"
    0.36 以前は vault（`pocket-backup`）とサービスロール（`forge-pocket-backup-role`）が account 共有の固定名でした。0.37.0 で stage 単位の名前に改めています。更新後の最初の deploy が、plan の保存先と selection のロールを新しい名前へ自動で切り替えます（手作業は不要です）。

    - **旧 vault の recovery point は移動しません**（AWS Backup に移動・改名の API がありません）。取得時に付いた保持期限（lifecycle）で自動的に失効しますが、それまでは `pocket backup cleanup` や destroy の件数表示の**対象外**になります。復元（`pocket resource dsql restore <recovery-point-arn>` / `--latest`）には引き続き使えます。早く消したい場合は AWS Backup コンソールから削除してください。
    - **旧 vault と旧ロールは deploy / destroy では削除されません**。account 内の他 stage・他 project が使っている可能性があるためです。同じ AWS account を使うすべての stage・project を更新し終えたら、`pocket cleanup-deprecated --stage=<stage>` で削除してください（まだ参照が残っていれば中止します。[CLI リファレンス](cli.md#pocket-cleanup-deprecated) 参照）。

!!! info "宣言を外した場合"
    `[backup.dsql]` 等を後から外しても、deploy は既存の plan（スケジュール）に触りません（snapshot は取られ続けます）。スケジュールを止めるには destroy を実行するか、AWS Backup コンソールから plan を削除してください。

    0.36 以前に作られた plan を宣言から外したまま残していると、その plan は旧 vault / 旧ロールを参照し続けるため（deploy が触らないので 0.37.0 以上に上げても切り替わりません）、`pocket cleanup-deprecated` が「参照が残っている」として中止します。その場合は先に plan と selection を手で削除してから再実行してください。

!!! info "権限が足りない場合"
    deploy role に `backup:*`（[権限リファレンス](../permissions/aws.md) 参照）が無い場合、deploy は失敗せず警告を出して定期バックアップの provisioning をスキップします。警告が出たら権限を付与してください。

---

## ses

Amazon SES によるメール送信の設定です。設定すると、Lambda に `AmazonSESFullAccess` IAM ポリシーが付与されます。

```toml
[ses]
from_email = "noreply@example.com"
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `from_email` | str | **必須** | デフォルトの送信元メールアドレス |
| `region` | str \| None | None | SES リージョン（省略時は `general.region` を継承） |
| `configuration_set` | str \| None | None | SES Configuration Set 名 |

??? example "リージョンを指定する例"
    ```toml
    [ses]
    from_email = "noreply@example.com"
    region = "us-east-1"
    configuration_set = "my-tracking-set"
    ```

---

## container

AWS Lambda コンテナの設定です。`[container.<name>]` の dict 形式で、**1 プロジェクトに
複数の container を宣言できます**（0.29.0 で旧 `[awscontainer]`（単数）から
リネーム・一般化。移行手順は CHANGELOG 0.29.0 を参照）。

!!! note "旧命名の stack を残したまま region 移設・廃止する場合"
    0.29.0 で container stack 名が `{slug}-container` → `{slug}-container-{name}` に
    変わっています。移行 deploy を経ずに旧 stack だけ消したい場合（region 移設で旧
    region を片付ける、プロジェクト廃止など）も、`[container.<name>]` 形式の toml で
    `pocket destroy` を実行すれば、旧命名の stack / ECR repository / log group を
    検出して削除対象に含めます（確認プロンプトに「旧形式の container stack」として
    表示されます）。

```toml
[container.main]
dockerfile_path = "pocket.Dockerfile"
```

`<name>` は英小文字始まりの英小文字 + 数字（最大 32 文字、hyphen 不可）です。
Lambda 関数名 (`{prefix}{name}-{handler}`) や ECR リポジトリ名
(`{prefix}{name}-lambda`)、container stack 名 (`{slug}-container-{name}`) の
slot として使われます。

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `dockerfile_path` | str | **必須** | Dockerfileのパス |
| `platform` | str | `"linux/amd64"` | Dockerビルドプラットフォーム（`"linux/amd64"` / `"linux/arm64"`）。Lambda の `Architectures` もこの値から導出される |
| `envs` | dict[str, str] | `{}` | Lambda環境変数 |

!!! note "DEPLOY_HASH は常に注入されます"
    deploy 時の git short hash（`DEPLOY_HASH` 環境変数があればその値）が、
    全 container の Lambda 環境変数 `DEPLOY_HASH` に常に注入されます（CloudFront の
    deploy_hash route の有無には依存しません）。version 表示・Sentry release・ログの
    版識別にそのまま使えます。`envs` に `DEPLOY_HASH` を明示した場合はそちらが優先されます。
    build once（`pocket build` → promote）では「版 = image」なので、image に焼いた
    hash を優先し env は fallback にする設計も有効です。
| `use_vpc` | bool \| None | None | VPC利用の制御（[use_vpc](#use_vpccontainer-rds) 参照） |
| `ecr_name` | str \| None | None | ECRリポジトリ名の上書き。省略時は `{stage}-{project}-{namespace}-{name}-lambda` |
| `build` | str \| dict | `"codebuild"` | コンテナイメージのビルドバックエンド（下記参照） |
| `permissions_boundary` | str \| None | None | Lambda 実行ロール / CodeBuild ロールに適用する IAM Permissions Boundary の ARN（[IAM 権限](../permissions/aws.md) 参照） |

### 複数 container（strangler 移行 / 異 runtime 並行稼働）

同一 CloudFront distribution の path 単位で別 runtime の Lambda origin を足す
（例: Django を残したまま `/v2/*` だけ Rust 実装に切り替える）には、container を
複数宣言し、cloudfront routes の `handler` を `"<container>.<handler>"` の
ドット記法で参照します。

```toml
[container.mydjango]
dockerfile_path = "Dockerfile"
[container.mydjango.handlers.wsgi]
command = "pocket.django.lambda_handlers.wsgi_handler"
apigateway = {}

[container.v2]
dockerfile_path = "v2/Dockerfile"
[container.v2.handlers.wsgi]
command = "admin-v2"          # Rust バイナリ名
apigateway = {}

[cloudfront.web]
routes = [
    { path_pattern = "/v2/*", type = "lambda", handler = "v2.wsgi" },
    { type = "lambda", handler = "mydjango.wsgi", is_default = true },
]
```

- handler 参照（cloudfront routes / scheduler）は container が 1 つでも常に
  ドット記法です
- 各 Lambda には `POCKET_CONTAINER=<name>` が注入され、runtime は自分の
  `[container.<name>]` を自動選択します
- CLI の container 単位コマンド（`pocket resource container ...` /
  `pocket resource image ...`）は `--container <name>` で対象を指定します
  （container が 1 つだけなら省略可）
- 自 container の handler は従来どおり `POCKET_<HANDLER>_HOST` 等で参照でき、
  他 container の handler は `POCKET_<CONTAINER>_<HANDLER>_HOST` /
  `_ENDPOINT` / `_QUEUEURL` の修飾名で参照します
- managed secret は既定で **container ごとに独立**です（保存先は
  `{stage}-{project}-{name}-{namespace}` の container store で、同名の宣言も
  container ごとに別の値が生成されます）。複数 container で値を共有したい
  場合は全宣言に `shared = true` を付けます（保存先は
  `{stage}-{project}-{namespace}` の shared store。strangler 移行で Django の
  `SECRET_KEY` を新旧 container が共有する用途）。
  詳細は [container.secrets](#containersecrets) を参照

### build（ビルドバックエンド）

コンテナイメージのビルド方法を指定します。文字列で backend のみ指定するショートハンドと、テーブルでの詳細指定の両方が使えます。

```toml
[container.main]
build = "docker"   # ショートハンド

# または詳細指定
[container.main.build]
backend = "codebuild"
compute_type = "BUILD_GENERAL1_MEDIUM"
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `backend` | `"codebuild"` \| `"docker"` \| `"depot"` | `"codebuild"` | ビルドバックエンド。`codebuild` = AWS CodeBuild 上でビルド（ローカル Docker 不要）、`docker` = ローカルの Docker でビルド、`depot` = [Depot](https://depot.dev/) でビルド |
| `compute_type` | str | `"BUILD_GENERAL1_MEDIUM"` | CodeBuild のコンピュートタイプ（`backend = "codebuild"` 時のみ） |
| `depot_project_id` | str \| None | None | Depot のプロジェクトID（`backend = "depot"` 時に必要） |

!!! info "`ecr_name` とステージ間のリポジトリ共有"
    デフォルトの ECR リポジトリ名にはステージ名が含まれるため、ステージごとに別リポジトリになります。
    同一 AWS アカウント内の複数ステージで同じ `ecr_name` を指定するとリポジトリを共有でき、
    [build once の昇格](cli.md#build-once)（`pocket django build` + `promote`）がタグの付け替えだけで成立します。

    `ecr_name` を明示指定したリポジトリは、他ステージと共有されている可能性があるため
    `pocket destroy` では削除されません（警告を表示してスキップします）。不要になった場合は手動で削除してください。

!!! info "Docker ビルドコンテキスト"
    Docker ビルドコンテキストは **pocket.toml のあるディレクトリ**です。
    `dockerfile_path` はそこからの相対パスで指定します。
    pocket.toml はカレントディレクトリから上へ探すので、下位ディレクトリ（例: `frontend/`）から
    `pocket deploy` / `pocket build` を実行しても、ビルドコンテキストと Dockerfile は同じです
    （[相対パスの基準](#relative-paths)）。

    uv workspace でフロントエンドとバックエンドを分けている場合、pocket.toml を**プロジェクトルート**に配置すると、
    ルートの `uv.lock` を Dockerfile 内で直接参照できます。

    ```toml
    # プロジェクトルートの pocket.toml
    [container.main]
    dockerfile_path = "backend/pocket.Dockerfile"
    ```

    ```dockerfile
    # ビルドコンテキスト = プロジェクトルート
    COPY uv.lock pyproject.toml backend/pyproject.toml ./
    RUN uv sync --frozen --no-dev --no-install-project --package my-backend

    COPY backend/src/ .
    ```

    Lambda 上の runtime は `pocket.toml` を読みます (作業ディレクトリから上方向に探します)。
    ソースの一部だけを COPY する Dockerfile では、`COPY pocket.toml ./` を足して
    `pocket.toml` を image に入れてください。

!!! warning "ビルドコンテキストのファイル permission"
    Lambda の実行ユーザーは非 root のため、other-read の無いファイル（編集操作の
    副作用で生まれる mode 600 等）が image にそのまま COPY されると読めず、
    **全 handler が INIT フェーズで失敗します**（wsgi も同じ image のためサイトごと
    500。表面のエラーは `Runtime.Unknown` で原因が分かりにくい）。

    - `backend = "codebuild"` はソース zip 作成時に mode を 0644/0755 へ自動正規化
      します
    - `backend = "docker"` / `"depot"` は生の permission のまま image に入るため、
      build 前にコンテキストを走査して該当ファイルを警告します。ただし runtime が
      INIT フェーズで読む `pocket.toml` は該当 container が
      確実に INIT 失敗するため、警告でなく**エラーで deploy を中断**します
      (0.31.0 から。`chmod 644` で修正、image に COPY しないなら .dockerignore へ)
    - 自前の Dockerfile では COPY に `--chmod` を付けて build 段で正規化するのが
      確実です（`pocket django init` 生成のテンプレートは適用済み）:

    ```dockerfile
    # --chmod はディレクトリにも同じ mode が付くため、traverse に x が必要な 755 を使う
    COPY --chmod=755 . .
    ```

### pocket.runtime.toml の廃止 { #pocket-runtime-toml }

以前の版は、`pocket.toml` からビルド専用の設定を除いた `pocket.runtime.toml` を
`pocket deploy` / `pocket build` のたびに生成し、Lambda 上では `pocket.toml` より優先して
読んでいました。今の版は生成せず、runtime も `pocket.runtime.toml` を読みません
（`pocket runtime-config` コマンドも削除しました）。runtime が読むのは `pocket.toml` だけです。

!!! warning "Dockerfile が `pocket.runtime.toml` だけを COPY している場合"
    `COPY pocket.runtime.toml ./` と書いていて `pocket.toml` を COPY していない構成は、
    image に `pocket.toml` が入らず、Lambda の INIT で失敗します。`COPY pocket.toml ./` に
    書き換えてください。`COPY . .` の構成は変更不要です。

    作業ディレクトリ（`container.main.django.project_dir` を設定していればその中）に残っている
    `pocket.runtime.toml` は使われないので、削除してください。

!!! info "生成物は `.gitignore` 推奨"
    `pocket django deploystatic` の中間ビルド成果物 `pocket_cache/`
    (`static_build/<stage>/`) は S3 アップロード後は不要で、git 管理も不要です。
    `.gitignore` に登録しておいてください。

    ```gitignore
    /pocket_cache/
    ```

!!! info "VPCなしデプロイ"
    `[vpc]` セクションがない場合（または `use_vpc = false`）、LambdaはVPCの外（パブリック）で実行されます。
    VPC、NAT Gateway、EFSが不要な開発環境では、VPCなしの方がコスト効率が良く、コールドスタートも高速です。

!!! info "VPCと固定IP"
    `[vpc]` セクションがあると、Lambdaはプライベートサブネットに配置され、外部通信はNAT Gateway経由になります。
    `zone_suffixes` で定義したゾーンごとに1つのNAT Gateway（Elastic IP）が作成されるため、Lambdaの送信元IPはゾーンごとに固定されます。
    例えば `zone_suffixes = ["a"]` なら固定IP 1つ、`zone_suffixes = ["a", "c"]` なら固定IP 2つです。

### container.handlers

Lambda関数の設定を記述します。キー名がハンドラー名になります。

```toml
[container.main.handlers.wsgi]
command = "pocket.django.lambda_handlers.wsgi_handler"

[container.main.handlers.management]
command = "pocket.django.lambda_handlers.management_command_handler"
timeout = 600
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `command` | str | **必須** | Lambda コンテナの `ImageConfig.Command`（エントリーポイント） |
| `timeout` | int | `30` | タイムアウト（秒） |
| `memory_size` | int | `512` | メモリサイズ（MB） |
| `reserved_concurrency` | int \| None | None | 予約済み同時実行数 |
| `envs` | dict[str, str] | `{}` | handler 単位の環境変数。[container.main].envs とマージされ handler 側が優先 |

`envs` を使うと、同一イメージ・同一バイナリを環境変数でモード切替して複数の Lambda に並べられます（Rust バイナリなど、Django の management ハンドラーのようなモジュールパス切替が使えない場合に有用です）:

```toml
[container.main.handlers.web]
command = "myapp-lambda"

[container.main.handlers.admin]
command = "myapp-lambda"
timeout = 600
envs = { MYAPP_MODE = "admin" }
```

`command` は Lambda コンテナイメージの CMD を上書きする値です（CloudFormation の `ImageConfig.Command` にマップされます）。ENTRYPOINT はオーバーライドしません。

- **Django**: Python モジュールパス形式のハンドラー関数を指定します（例: `pocket.django.lambda_handlers.wsgi_handler`）
- **Rust**: コンテナ内のバイナリパスを指定します（例: `myapp-lambda`）

!!! warning "ENTRYPOINT と CMD の関係"
    `command` は Docker の CMD のみをオーバーライドします。

    - Dockerfile が `CMD ["binary"]` の場合 → `command = "binary"` でそのまま起動されます（**推奨**）
    - Dockerfile が `ENTRYPOINT ["binary"]` + `CMD ["arg"]` の場合 → `command = "arg"` とすると `binary arg` で起動されます

    意図しない起動を避けるため、Dockerfile では `ENTRYPOINT` を使わず `CMD` のみで指定することを推奨します。

#### handlers.`name`.apigateway

API Gatewayの設定です。

```toml
# API Gatewayを有効にする（URLは自動生成）
[dev.container.main.handlers.wsgi]
apigateway = {}

# 独自ドメインを利用する場合
[prod.container.main.handlers.wsgi]
apigateway = { domain = "example.com" }
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `domain` | str \| None | None | カスタムドメイン |
| `create_records` | bool | `true` | Route53レコードを自動作成 |
| `hosted_zone_id_override` | str \| None | None | ホストゾーンIDを明示指定 |
| `allow_direct` | bool | `false` | CloudFront の lambda route に載せた handler で、API Gateway の URL（execute-api）への直接の request も受ける（[origin verify](#origin-verify) 参照。lambda route に載せていない handler では意味を持ちません） |

!!! warning "create_records=False 利用時の orphan に注意"
    `create_records = false` を指定すると、Route53 の A レコードに加えて
    **ACM 証明書の検証用 CNAME も pocket の CloudFormation 管理外** になります。
    スタック削除時にこれらが orphan として残るため、必要に応じて手動削除してください。

    - ACM 証明書 (region: API Gateway と同じ): スタック削除後 `InUse: false` で残存（課金なし）
    - 検証用 CNAME (`_<hash>.<domain>.` → `*.acm-validations.aws.`): Route53 に残存

    デフォルト (`create_records = true`) では検証 CNAME も pocket 管理になるため、
    スタック削除時に自動で消えます。

#### handlers.`name`.sqs

SQSキューの設定です。マネジメントコマンドの非同期実行に使えます。

```toml
[container.main.handlers.sqsmanagement]
command = "pocket.django.lambda_handlers.management_command_handler"
timeout = 600
sqs = { dead_letter_alert = { email = "ops@example.com" } }
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `batch_size` | int | `10` | バッチサイズ |
| `message_retention_period` | int | `345600` | メッセージ保持期間（秒） |
| `maximum_concurrency` | int | `2` | 最大同時実行数（最小2） |
| `dead_letter_max_receive_count` | int | `5` | DLQの最大受信回数 |
| `dead_letter_message_retention_period` | int | `1209600` | DLQメッセージ保持期間（秒） |
| `report_batch_item_failures` | bool | `true` | バッチアイテム失敗をレポート |
| `dead_letter_alert` | table | **必須** | DLQ 到達の通知宣言（下記） |

##### sqs.dead_letter_alert（必須）

pocket は queue と DLQ を自動生成しますが、リトライ・失敗系を DLQ に一元化する
設計は「その DLQ を見る手段」があって初めて成立します。**`dead_letter_alert` は
宣言必須**で、未宣言の `pocket.toml` は設定ロード時にエラーになります
（うっかり無監視の防止）。

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `enabled` | bool | `true` | `false` で「意図した無監視」を明示（通知リソースを作らない） |
| `email` | str | - | 通知先メールアドレス（`enabled = true` のとき必須） |

```toml
# 通知する（SNS topic + email 購読 + CloudWatch アラームを生成）
sqs = { dead_letter_alert = { email = "ops@example.com" } }

# 意図的に通知しない（リソースは queue / DLQ のみ）
sqs = { dead_letter_alert = { enabled = false } }
```

`email` を宣言すると、handler ごとに SNS topic（`{queue名}-dead-letter-alert`）と
email 購読、および DLQ の `ApproximateNumberOfMessagesVisible >= 1`（period 300 秒
× 1 datapoint、欠測は正常扱い）で鳴る CloudWatch アラームが生成されます。DLQ が
空に戻ったとき（redrive / purge 後）の OK 通知も届きます。

!!! warning "SNS email 購読の確認が必要です"
    SNS の email 購読は、**宛先が確認メールのリンクを踏むまで
    `PendingConfirmation` のままで、アラームが鳴っても通知は届きません**。
    初回 deploy 後に届く「AWS Notification - Subscription Confirmation」
    メールを必ず確認してください。未確認のあいだは deploy の最後と
    `pocket status` に警告が出ます。
    確認メールのリンクは 3 日で失効し、**未確認の購読は SNS が自動削除**します
    (`pocket status` では `NotSubscribed`)。再 deploy では作り直されないため、
    警告に表示される `aws sns subscribe` で購読し直して確認してください。

!!! warning "メールスキャナによる自動 unsubscribe"
    組織のメール経路にリンクスキャナ（サンドボックス検査等）があると、
    確認リンクを自動クリックして購読を確定した直後に、確認完了ページ内の
    unsubscribe リンクまで辿って**購読を勝手に解除**することがあります
    （解除された購読は `pocket status` に `Deleted` と表示されます）。
    この場合はリンクを踏む代わりに、確認メール内のリンク URL から `Token`
    パラメータを取り出して CLI で確認してください:

    ```bash
    aws sns confirm-subscription --topic-arn <topic-arn> \
      --token <token> --authenticate-on-unsubscribe true
    ```

    `--authenticate-on-unsubscribe true` で確認した購読は、解除に AWS 認証が
    必要になり、スキャナの無認証クリックでは解除されなくなります。

!!! info "CloudWatch アラームの課金"
    CloudWatch アラームの無料枠はアカウントあたり 10 個です。sqs handler が
    多いプロジェクトや多 stage 運用では超過分が課金対象（standard 解像度
    1 個あたり月 $0.10）になりえます。

### container.secrets

シークレット管理の設定です。保存先として Secrets Manager (`sm`) と SSM Parameter Store (`ssm`) を選択できます。

```toml
[container.main.secrets]
store = "sm"  # "sm" (Secrets Manager) or "ssm" (SSM Parameter Store)
pocket_key_format = "{stage}-{project}-{namespace}"
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `store` | `"sm"` \| `"ssm"` | `"sm"` | シークレットの保存先 |
| `pocket_key_format` | str | `"{stage}-{project}-{namespace}"` | シークレットキーのフォーマット |
| `require_list_secrets` | bool | `false` | ListSecrets権限を付与 |

`store` と `pocket_key_format` は全 container で一致が必要です（複数 container
構成でも保存の起点を 1 つに保つため）。

!!! info "保存先パス: container store と shared store"
    managed secret の保存先は宣言によって 2 種類に分かれます。

    | 宣言 | 保存先 (pocket_key) | 意味 |
    |------|--------------------|------|
    | 既定 (`shared` なし) | `{stage}-{project}-{name}-{namespace}` | container ごとに独立した値。SM コンソール上も container 名で識別できる |
    | `shared = true` | `{stage}-{project}-{namespace}` | 同名 + 同 spec で宣言した全 container が同じ値を共有 |

    user secret (stored mode) の正準パスと dsql endpoint の publish 先は常に
    project 側 (`{pocket_key}-user/...`) です。DB URL 等は stage 単位の外部資源への
    参照であり、container ごとに分ける対象ではないためです。

#### secrets.managed

magic-pocketが自動生成・管理するシークレットを定義します。

```toml
[container.main.secrets.managed]
SECRET_KEY = { type = "password", options = { length = 50 } }
DJANGO_SUPERUSER_PASSWORD = { type = "password", options = { length = 16 } }
DATABASE_URL = { type = "auto_database_url" }
```

各 spec は `shared = true` を付けると shared store (project 共有パス) に保存され、
同名 + 同 spec で宣言した複数 container が同じ値を共有します。`shared` なしの
同名宣言 (複数 container) はそれぞれの container store に独立した値として
生成されます (spec が違ってもかまいません)。`shared` の有無が混在する同名宣言も
可能で、`shared` を付けた container 同士だけが値を共有し、無印の container は
独立した値を持ちます (「2 container で共有 + 1 container は独立」のような構成)。
ただし cloudfront から key 名で参照される secret
(`token_secret` / `basic_auth` / `signing_key`) は値の候補が 1 つに決まる必要が
あるため、その key に限り「無印の複数宣言」や「shared と無印の混在」はエラーに
なります。

```toml
# strangler 移行: 新旧 container で Django の署名 secret を共有する
[container.mydjango.secrets.managed]
SECRET_KEY = { type = "password", options = { length = 50 }, shared = true }

[container.v2.secrets.managed]
SECRET_KEY = { type = "password", options = { length = 50 }, shared = true }
```

**type = "auto_database_url"**
:   `[rds]` があるとき、`rds_database_url` と同じ値を設定します。オプションはありません。
    Neon / TiDB の接続 URL は managed では作りません（[`secrets.user`](#secretsuser)
    で宣言します）。

**type = "password"**
:   パスワードを自動生成します。

    | オプション | 型 | デフォルト | 説明 |
    |-----------|------|----------|------|
    | `length` | int | `16` | パスワードの長さ |

**type = "rds_database_url"**
:   RDS Aurora の DATABASE_URL を設定します。実際の URL は Lambda 起動時に `POCKET_RDS_SECRET_ARN` から動的に構築されます（パスワードローテーション対応）。オプションはありません。

**type = "rsa_pem_base64"**
:   RSA鍵ペアを生成しbase64で保存します。環境変数はキー名+suffixで2つ登録されます。

    | オプション | 型 | 説明 |
    |-----------|------|------|
    | `pem_base64_environ_suffix` | str | 秘密鍵の環境変数名suffix |
    | `pub_base64_environ_suffix` | str | 公開鍵の環境変数名suffix |

    ```toml
    [container.main.secrets.managed.JWT_RSA]
    type = "rsa_pem_base64"
    options = { pem_base64_environ_suffix = "_PEM_BASE64", pub_base64_environ_suffix = "_PUB_BASE64" }
    ```
    → 環境変数 `JWT_RSA_PEM_BASE64` と `JWT_RSA_PUB_BASE64` が登録されます。

**type = "cloudfront_signing_key"**
:   CloudFront 署名付き URL 用の RSA 鍵ペアを生成しbase64で保存します。
    秘密鍵と公開鍵は Secrets Manager/SSM 経由で環境変数として登録されます。
    CloudFront PublicKey の ID は CloudFormation のクロススタック参照（`Fn::ImportValue`）で Lambda 環境変数に自動設定されるため、書き戻しは不要です。

    | オプション | 型 | 説明 |
    |-----------|------|------|
    | `pem_base64_environ_suffix` | str | 秘密鍵の環境変数名suffix |
    | `pub_base64_environ_suffix` | str | 公開鍵の環境変数名suffix |
    | `id_environ_suffix` | str | CloudFront PublicKey ID の環境変数名suffix |

    ```toml
    [container.main.secrets.managed.CF_MEDIA_KEY]
    type = "cloudfront_signing_key"
    options = { pem_base64_environ_suffix = "_PEM_BASE64", pub_base64_environ_suffix = "_PUB_BASE64", id_environ_suffix = "_ID" }
    ```
    → 環境変数 `CF_MEDIA_KEY_PEM_BASE64`, `CF_MEDIA_KEY_PUB_BASE64` が secrets 経由で、`CF_MEDIA_KEY_ID` が CloudFormation ImportValue 経由で登録されます。

**type = "spa_token_secret"**
:   SPA トークン認証用の HMAC-SHA256 シークレット（256-bit hex 文字列）を自動生成します。
    CloudFront の `token_secret` で参照し、`require_token` ルートのトークン検証に使用されます。
    オプションはありません。

    ```toml
    [container.main.secrets.managed]
    SPA_TOKEN_SECRET = { type = "spa_token_secret" }
    ```
    → 環境変数 `SPA_TOKEN_SECRET` が secrets 経由で登録されます。Django 側で `pocket.django.spa_auth` を使ってトークン生成・検証が可能です。

**type = "basic_auth_credential"**
:   CloudFront の Basic 認証用 credential（`user:pass` 形式）を生成します。
    CloudFront の [`basic_auth`](#cloudfrontbasic_auth) で参照します。
    `username` は必須、`password` は省略時に英数字ランダム（`length`、既定 16 文字）で生成されます。

    ```toml
    [container.main.secrets.managed]
    BASIC_AUTH = { type = "basic_auth_credential", options = { username = "preview" } }
    # password を固定したい場合 (値が pocket.toml = git に入る点に注意):
    # BASIC_AUTH = { type = "basic_auth_credential", options = { username = "preview", password = "shared-pass" } }
    ```
    → 生成値は `pocket resource container secrets list --show-values` で確認できます。

#### secrets.user

自分で作成したシークレットを参照する場合に使います。
指定すると、GetSecretValue / GetParameter 権限が自動付与されます。

```toml
[container.main.secrets.user]
MY_API_KEY = { name = "arn:aws:secretsmanager:ap-northeast-1:123456789012:secret:my-secret" }
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `name` | str \| None | None | シークレット名またはARN。`type` と排他 |
| `type` | `"neon_database_url"` \| None | None | `pocket resource neon store-url` が保存した接続 URL を読む（後述）。`name` と排他 |
| `store` | `"sm"` \| `"ssm"` \| None | None | 保存先（Noneの場合 `secrets.store` を継承） |

`name` と `type` はどちらか一方を指定します（両方／どちらも無しはエラー）。

`name` には `{stage}` / `{project}` / `{namespace}` の format 変数が使えます
（`bucket_name_format` / `pocket_key_format` と同じ仕組み）。ステージ単位で
SSM パスや SM シークレットを分けたい場合に便利です。

```toml
[container.main.secrets.user]
# prod stage の Lambda は /svc/prod-token を、dev stage は /svc/dev-token を読む
SERVICE_TOKEN = { name = "/svc/{stage}-token", store = "ssm" }
```

##### Neon の接続 URL を読む (type)

Neon の接続 URL は、deploy の前に secret store へ保存しておき、deploy はそれを読むだけに
します。pocket は deploy 中に Neon の API を呼ばないので、deploy する場所（CI など）に
Neon の API キーを置く必要がありません。

```toml
[neon]
project_name = "dev-myproject"

[container.main.secrets.user]
# 事前に保存した接続 URL を読むだけ
DATABASE_URL = { type = "neon_database_url" }
```

保存には `pocket resource neon store-url --stage <stage>` を使います
（branch / role / database を用意し、接続 URL を上記の secret に保存します）。
API キーが要るのはこのコマンドを実行する場所だけです。secret の名前に自分で値を入れても
構いません。

- 対象の `type` は `neon_database_url` だけです。TiDB や Redis など他の接続 URL は、自分で
  secret に保存して `name` で参照します。
- `rds_database_url` は user 側で使えません。RDS は元々 deploy 時に管理 API key を要求せず、
  接続 URL を Lambda 起動時に `POCKET_RDS_SECRET_ARN` から動的構築してパスワード
  ローテーションに追従します。静的な stored URL にするとローテで失効するため対象外です。
- **secret は deploy 前に provision しておく必要があります。** `type` 指定時、pocket は
  secret 名を自動導出します（managed の pocket_store パスとは衝突しない別名）。未 provision
  のまま deploy すると、pocket が期待する正準名を示して **deploy 時にエラー**で止まります
  （runtime まで遅延しません）。エラーメッセージに出る名前にその store（sm/ssm）で値を
  投入してください。値は接続 URL 文字列です。
- 導出名は **`type` 基準**（`/{pocket_key}-user/{type}`）で、env var 名（このテーブルの
  キー）には依存しません。env var をリネームしても保存先は動かず、同一 `type` の user
  secret は 1 stage につき 1 個までです。この規約は 0.12.0 で導入されました。0.11 以前で
  provision 済みの環境は、Python 版 CLI（`magic-pocket-cli` 0.49.0）の
  `pocket migrate secret-paths --stage <stage>`（または引数なしの `pocket migrate`）で
  旧パス（キー基準）から新パス（type 基準）へ移設してから上げてください（冪等。
  [移行の手順](cli.md#migrate-from-python-cli)）。
- **`pocket resource <db> url --stage <stage>`** は保存済み URL を stdout に出力します
  （移行ツール等が `$(...)` で食える純テキスト）。`type` 基準で解決するため、consumer の
  `DATABASE_URL` が別 backend を指していても「その backend の保存 URL」を引けます。

#### secrets.extra_resources

追加のシークレットARN（正規表現可）に対してGetSecretValue / GetParameter 権限を付与します。

```toml
[container.main.secrets]
extra_resources = ["arn:aws:secretsmanager:ap-northeast-1:123456789012:secret:my-prefix-*"]
```

#### secrets の即時反映 (`pocket resource container reload-env`)

SSM / Secrets Manager 側でシークレット値を更新しても、**warm container は
旧値を抱えたまま再利用される**ため、新値の反映は次の cold start を待つ
形になります (典型的には 5〜15 分のラグ)。feature flag の即時切替、secret
rotation 後の即時反映、hotfix で env 1 つだけ変えたい等のユースケースで
このラグが許容できない場合は、`pocket resource container reload-env` を使います。

```bash
# 全 handler の env を SSM/SM の最新値で再構築 + 即時反映
pocket resource container reload-env --stage=prod

# 特定 handler のみ
pocket resource container reload-env --stage=prod --handler=wsgi

# 現状確認 (Lambda 側の env と SSM/SM の宣言値が drift してないか)
pocket resource container status-env --stage=prod
```

仕組み:

1. pocket.toml の `[container.main.secrets.managed/user]` から「現在の宣言上の
   secret キー一式」を構築
2. SSM / Secrets Manager から最新値を boto3 で取得
3. Lambda の現在 `Environment.Variables` に secrets を merge して
   `update_function_configuration` で上書き
4. AWS Lambda が warm container を **強制的に再生成** するため、新しい値が
   次の invocation から即座に反映される

**`pocket waf ip` と同じ side-channel pattern** です。CFn template の
`Environment.Variables` は deploy 時 snapshot として残り、CFn 視点では
drift しますが、**次の `pocket deploy` で自然と再同期** されます (CFn
template が SSM の最新値を読み直して再注入するため)。

`status-env` は drift 検出専用 (副作用なし)。Lambda 側の env と SSM/SM
側の宣言値を比較し、差分のあるキーだけ表示します。

!!! note "secrets 以外の env (POCKET_STAGE / container.envs / RDS pointers 等)"
    `reload-env` は **secrets のキーだけ更新** し、その他の env は Lambda の
    現状値を保持します。POCKET_STAGE 等の静的 env を変更したい場合は通常の
    `pocket deploy` を使ってください。

### container.iam

container の Lambda 実行 role の権限を調整します。pocket が自動で付ける権限を container ごとに外すことと、足りない権限を足すことができます。

#### 自動で付く権限 {#container-iam-auto}

pocket は、pocket.toml の宣言から次の権限を Lambda 実行 role に付けます（この他に、ログの書き込みと、宣言した secret・RDS の認証情報・自 stage の stack を読む権限が付きます）。

| 宣言 | 付く権限 | 外し方 |
|------|---------|--------|
| `[s3]` | `AmazonS3FullAccess` | `s3 = false` |
| `apigateway` を持つ handler | `AmazonRoute53FullAccess` | `route53 = false` |
| `[dsql]` | `dsql:DbConnectAdmin`（自 stage の cluster だけ） | `dsql = "connect"` / `"none"` |
| `sqs` を持つ handler | `AmazonSQSFullAccess` | — |
| `[ses]` | `AmazonSESFullAccess` | — |
| `[container.<name>.vpc.efs]` | `AmazonElasticFileSystemFullAccess` | — |

`[s3]` / `[dsql]` / `[ses]` は stage に 1 つの宣言なので、宣言すると**全 container** の role に権限が付きます。このうち S3・Route 53・DSQL の権限は、使わない container で外せます（「—」のものを外す設定はありません）。

```toml
[container.mcp.iam]
s3 = false              # [s3] があっても AmazonS3FullAccess を付けない
route53 = false         # apigateway の handler があっても AmazonRoute53FullAccess を付けない
dsql = "connect"        # admin ではない DB role として接続する権限だけを付ける
dedicated_role = true   # [iam] external_roles = true のとき、この container 専用の role を使う
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `s3` | bool | `true` | `false` なら `[s3]` による `AmazonS3FullAccess` を付けません |
| `route53` | bool | `true` | `false` なら `apigateway` による `AmazonRoute53FullAccess` を付けません（独自ドメインの設定は deploy が行うので、Lambda がアプリの処理で Route 53 を操作しない限り要りません） |
| `dsql` | `"admin"` \| `"connect"` \| `"none"` | `"admin"` | `[dsql]` があるときに付ける接続の権限（下記） |
| `dedicated_role` | bool | `false` | `[iam] external_roles = true` のとき、共用の role ではなく container 専用の role を使います（下記） |
| `managed_policy_arns` | list[str] | `[]` | LambdaRole の ManagedPolicyArns に追加する AWS managed policy ARN の list |
| `inline_policies` | dict[str, dict] | `{}` | LambdaRole の Policies に追加する inline policy。key は PolicyName の suffix (`resource_prefix` が前置される)、value は PolicyDocument の dict |

どれも宣言しなければ、権限も role の名前も変わりません。これらの項目は、対応した版の runtime（`magic-pocket` / `magic-pocket-rs`）が要ります。古い runtime は、知らない項目のある pocket.toml を読めずに起動に失敗するので、runtime を上げる deploy と同時か、その後に足してください（全 container の runtime が対象です）。

S3 の権限を、使う prefix だけに絞る例:

```toml
[container.api.iam]
s3 = false

[container.api.iam.inline_policies.uploads]
Version = "2012-10-17"

[[container.api.iam.inline_policies.uploads.Statement]]
Effect = "Allow"
Action = ["s3:GetObject", "s3:PutObject"]
Resource = "arn:aws:s3:::my-bucket/uploads/*"
```

#### DSQL を admin 以外で使う (dsql) {#container-iam-dsql}

| 値 | role の権限 | `POCKET_DSQL_TOKEN` |
|------|------|------|
| `"admin"`（既定） | `dsql:DbConnectAdmin` | admin の接続用 |
| `"connect"` | `dsql:DbConnect` | admin 以外の接続用 |
| `"none"` | なし | 権限だけを外します。endpoint の環境変数とトークンの生成は `"admin"` と同じです（そのトークンでは接続できません） |

`dsql = "connect"` を使う前に、DB の側の準備が要ります（pocket は行いません）。admin で接続し、DB role を作って Lambda の role と結び、テーブルの権限を与えます。

```sql
CREATE ROLE mcp_reader WITH LOGIN;
AWS IAM GRANT mcp_reader TO 'arn:aws:iam::<account>:role/<Lambda の実行 role の名前>';
GRANT USAGE ON SCHEMA app TO mcp_reader;
GRANT SELECT ON ALL TABLES IN SCHEMA app TO mcp_reader;
```

- 接続するユーザー名はアプリが指定します（上の例なら `user="mcp_reader"`）。pocket が作るのはトークンだけです。`user="admin"` のままでは接続できません。
- Lambda の実行 role の名前は `pocket permissions roles --stage=<stage>` で確かめられます。

#### container ごとに別の role を使う (dedicated_role) {#container-iam-dedicated-role}

`[iam] external_roles = false`（既定）では、role は元から container ごとに別です。`dedicated_role` は何も変えません。

`external_roles = true` では、全 container が 1 つの role（`{prefix}lambda-role`）を共用し、その role には**共用する container の権限の和**が要ります。つまり、ある container に `s3 = false` を書いても、同じ role を使う他の container が S3 を使うなら、権限は減りません。実際に減らすには `dedicated_role = true` も付けます。

- 専用の role の名前は `{prefix}lambda-role-<container 名>` です。IAM の role 名は 64 文字までなので、長い container 名では収まることを確かめてください。
- 共用の role に要る権限から、その container の分が抜けます。
- **deploy の前に、専用の role を作ってください**（`pocket permissions roles` が定義を出します）。role が無ければ、deploy は何も変えずに止まります。
- scheduler / CodeBuild / AWS Backup の role は共用のままです。

詳しくは [AWS 権限の「IAM role を事前に作る」](../permissions/aws.md#external-roles) を参照してください。

#### 権限を足す (managed_policy_arns / inline_policies)

```toml
[container.main.iam]
managed_policy_arns = [
    "arn:aws:iam::aws:policy/AdministratorAccess",
]

[container.main.iam.inline_policies.cross-account-assume]
Version = "2012-10-17"

[[container.main.iam.inline_policies.cross-account-assume.Statement]]
Effect = "Allow"
Action = "sts:AssumeRole"
Resource = "arn:aws:iam::*:role/provisioner-role"
```

`inline_policies` の value は標準的な IAM PolicyDocument の形式 (`Version` / `Statement` を含む dict) です。TOML の制約から `Statement` を複数行で書く場合は `[[container.main.iam.inline_policies.<name>.Statement]]` 形式の table array を使います。

!!! warning "権限を足すのは、自動の権限でカバーできない場合の最終手段"
    まずは [自動で付く権限](#container-iam-auto)（`[s3]` / `[ses]` や handler の `sqs` などの宣言）と、secret を読むための [`secrets.extra_resources`](#secretsextra_resources) で対応できないかを検討してください。
    `managed_policy_arns` / `inline_policies` は admin tool 等で広い権限が必要なケース、もしくは magic-pocket が built-in でサポートしていない AWS サービスへの権限が必要な場合の逃げ道です。

### container.django

Lambda環境で利用するDjango設定を記述します。

#### storages

Djangoの `STORAGES` に設定する内容です。

```toml
[container.main.django.storages]
default = { store = "s3", location = "media" }
staticfiles = { store = "s3", location = "static", static = true, manifest = true }
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `store` | `"s3"` \| `"filesystem"` | **必須** | ストレージの種類 |
| `location` | str \| None | None | ファイル保存先（s3では必須） |
| `static` | bool | `false` | StaticFileストレージを使用 |
| `manifest` | bool | `false` | ManifestStaticFilesStorageを使用（`static=true` 時のみ） |
| `distribution` | str \| None | None | CloudFront distribution 名（`[cloudfront.xxx]` のキー名） |
| `route` | str \| None | None | CloudFront route の ref（省略時は自動解決） |
| `options` | dict | `{}` | 追加オプション（Djangoの `STORAGES[key]["OPTIONS"]` にそのまま渡される） |
| `publish` | `"deploy"` \| `"command"` | `"deploy"` | staticfiles の publish 方式（`static=true` 時のみ）。下記参照 |
| `link` | bool | `false` | collectstatic を `--link` で実行（`static=true` 時のみ）。下記参照 |

`store`, `static`, `manifest`, `distribution` の組み合わせで以下のバックエンドが選択されます。

| store | distribution | static | manifest | バックエンド |
|-------|-------------|--------|----------|------------|
| s3 | なし | false | — | `storages.backends.s3boto3.S3Boto3Storage` |
| s3 | なし | true | false | `storages.backends.s3boto3.S3StaticStorage` |
| s3 | なし | true | true | `storages.backends.s3boto3.S3ManifestStaticStorage` |
| s3 | あり | false | — | `pocket.django.storages.CloudFrontS3Boto3Storage` |
| s3 | あり | true | false | `pocket.django.storages.CloudFrontS3StaticStorage` |
| s3 | あり | true | true | `pocket.django.storages.CloudFrontS3ManifestStaticStorage` |
| filesystem | — | false | — | `django.core.files.storage.FileSystemStorage` |
| filesystem | — | true | false | `django.contrib.staticfiles.storage.StaticFilesStorage` |
| filesystem | — | true | true | `django.contrib.staticfiles.storage.ManifestStaticFilesStorage` |

!!! note "CloudFront 経由の配信"
    `distribution` を指定すると、S3 に保存しつつ CloudFront 経由で配信します。
    `location` は `origin_path` からの相対パスになります。

    ```toml
    [container.main.django.storages]
    default = { store = "s3", location = "", distribution = "media" }
    staticfiles = { store = "s3", location = "static", static = true, manifest = true, distribution = "main" }
    ```

!!! note "publish — 静的 publish を deploy から切り離す"
    DB/KVS の接続 URL を `store-url` で先に用意するのと同じ考え方の staticfiles 版です。

    - `"deploy"`（デフォルト）: `pocket django deploy` / `promote` が
      collectstatic + S3 アップロードを実行します（zero-config）
    - `"command"`: deploy / promote は静的ファイルに一切触れません。
      publish は `pocket django deploystatic` に一任します

    大容量の静的資産（画像・動画等）を out-of-band 管理し、CI からのデプロイでは
    コードのみ、資産の publish は別経路（VM 等から資産変更時のみ）としたい場合に
    使います。

    ```toml
    [container.main.django.storages]
    staticfiles = { store = "s3", location = "static", static = true, publish = "command" }
    ```

!!! note "link — collectstatic を symlink で行う"
    `link = true` を宣言すると、`pocket django deploy` / `promote` /
    `deploystatic` のすべての経路で collectstatic に `--link` が付きます。
    ビルド先が全量 symlink（0 バイト）になり、大容量資産の複製コストが
    かかりません。upload は symlink の指す先の内容を上げるので、
    link の有無で S3 の内容は変わりません。CLI の `pocket django deploystatic --link/--no-link`
    フラグは宣言の上書き用に使えます。

    link 有効時はビルド先（`pocket_cache/static_build/<stage>/`）を
    collectstatic の前に毎回クリアします。非 link で作られた実体ファイルが
    混在すると collectstatic が全ファイルを実体コピーで作り直すこと、
    ソースファイル削除後に壊れた symlink が残ると upload が失敗する
    ことを避けるためです（symlink の再作成は安価なのでクリアのコストは
    無視できます）。非 link 時は従来どおりクリアしません。

    ```toml
    [container.main.django.storages]
    staticfiles = { store = "s3", location = "static", static = true, link = true }
    ```

#### caches

Djangoの `CACHES` に設定する内容です。

```toml
[container.main.django.caches]
default = { store = "locmem" }
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `store` | `"locmem"` \| `"efs"` \| `"redis"` | **必須** | キャッシュの種類 |
| `location_subdir` | str | `"{stage}"` | EFS上のサブディレクトリ（`efs` の場合のみ） |

- `locmem` → `django.core.cache.backends.locmem.LocMemCache`
- `efs` → `django.core.cache.backends.filebased.FileBasedCache`（VPC + EFS設定が必要）
- `redis` → `django_redis.cache.RedisCache`（`django-redis` のインストールが必要）。接続先は環境変数
  `REDIS_URL` です。Redis は自分で用意し、接続 URL を secret に保存して
  [`secrets.user`](#secretsuser) の `REDIS_URL = { name = "..." }` で渡します

#### settings

環境毎にDjangoの任意のsettingsを設定できます。

```toml
[dev.container.main.django.settings]
DEFAULT_FROM_EMAIL = '"Dev" <test@example.com>'
CORS_ALLOWED_ORIGINS = ["https://dev.example.com"]

[prod.container.main.django.settings]
DEFAULT_FROM_EMAIL = '"Production" <noreply@example.com>'
CORS_ALLOWED_ORIGINS = ["https://www.example.com"]
```

`settings.py` での読み込み方法は「[Django連携](django.md#django-settings)」を参照してください。

---

## cloudfront

CloudFrontディストリビューションの設定です。名前付きサブテーブル `[cloudfront.xxx]` で複数のディストリビューションを定義できます。
S3バケットは `[s3]` で定義したものを共有し、`origin_path` でパスを分離します。

!!! info "この機能について"
    証明書、DNS設定、CloudFront設定、リダイレクト設定を行います。
    SPAのビルドやバケットへのアップロードは別途必要です。

```toml
[cloudfront.main]
domain = "www.example.com"
origin_path = "/spa"
routes = [
    { is_default = true, is_spa = true },
    { path_pattern = "/static/*", ref = "static", versioning = "content_hash" },
]

[cloudfront.media]
domain = "media.example.com"
origin_path = "/media"
signing_key = "CF_MEDIA_KEY"
routes = [
    { is_default = true, signed = true },
]
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `domain` | str \| None | None | 配信ドメイン（省略時は `xxx.cloudfront.net`） |
| `hosted_zone_id_override` | str \| None | None | ホストゾーンIDを明示指定 |
| `redirect_from` | list[RedirectFrom] | `[]` | リダイレクト元ドメイン |
| `routes` | list[Route] | **必須** | ルーティング設定（最低1つ必要） |
| `signing_key` | str \| None | None | 署名付きURL用のmanaged secret名 |
| `token_secret` | str \| None | None | SPA トークン認証用の managed secret 名（`type = "spa_token_secret"`） |
| `basic_auth` | str \| None | None | distribution 全体の Basic 認証用 managed secret 名（`type = "basic_auth_credential"`。下記 [basic_auth](#cloudfrontbasic_auth) 参照） |
| `managed_assets` | str \| None | None | ステージ別アセットのディレクトリ（下記参照） |
| `waf` | dict \| None | None | WAFv2 IP allowlist を attach（下記 [waf](#waf) 参照） |
| `enable_origin_verify` | bool | `false` | **廃止予定（指定しても何も変わりません）**。lambda route があれば origin verify は常に有効です（下記 [origin verify](#origin-verify) 参照） |
| `dedicated_origin_verify_secret` | bool | `false` | origin verify の secret を、この CloudFront と、lambda route の container だけのものにします（下記 [専用の secret を使う](#dedicated-origin-verify-secret) 参照） |

### cloudfront.basic_auth

一般公開前の sandbox / stg サイト全体を Basic 認証で隠せます。distribution 単位の設定で、S3 / SPA / lambda を含む**全 behavior** に適用されます。

```toml
[container.main.secrets.managed]
BASIC_AUTH = { type = "basic_auth_credential", options = { username = "preview" } }

[sandbox.cloudfront.web]
domain = "www.sandbox.example.com"
basic_auth = "BASIC_AUTH"   # managed secret のキー名を参照 (token_secret と同じ方式)
```

- 検証は viewer-request の CloudFront Function が行い、期待する `Authorization` ヘッダ値（`Basic <base64>`）を KVS から読んで文字列比較します。不一致は 401 + `WWW-Authenticate` を返します
- credential は deploy 時に KVS へ書き込まれるため、rotation（secret の再生成 → 再 deploy）にスタック更新は不要です
- `redirect_from` や SPA トークン認証（`require_token`）とは併用可能です（各 Function に認証処理が合成されます）

!!! warning "Authorization ヘッダの占有"
    Basic 認証は `Authorization` ヘッダを使うため、アプリ自身が Authorization ヘッダ認証
    （Bearer トークン等）を使う API とは併用できません。cookie / session 認証
    （Django admin、SPA トークン認証の cookie を含む）は問題ありません。
    また cross-origin の API クライアントは preflight で弾かれます。
    「開発中のサイトを隠す」用途に限定してください。

!!! note "container.main.secrets が必要"
    credential の置き場所として managed secrets を使うため、`[container.main.secrets]`
    の宣言が必要です（静的サイトのみの構成でも同様）。

### managed_assets

`favicon.ico` や `robots.txt` など、ステージごとに異なるファイルを CloudFront 経由で配信できます。

```toml
[cloudfront.web]
managed_assets = "assets/managed"
routes = [
    { is_default = true, is_spa = true, origin_path = "/web" },
]
```

ディレクトリ構成:

```
assets/managed/
├── default/           # フォールバック
│   ├── favicon.ico
│   └── robots.txt
├── sandbox/           # sandbox ステージ用
│   ├── favicon.ico    # 開発用アイコン
│   └── robots.txt     # Disallow: /
└── prod/               # 本番用
    ├── favicon.ico
    └── robots.txt     # Allow: /
```

`pocket deploy --stage=sandbox` 実行時:

1. `assets/managed/sandbox/` が存在すればそのディレクトリを使用
2. 存在しなければ `assets/managed/default/` にフォールバック
3. ファイルを S3 の `pocket_managed/` にアップロード
4. ファイルごとに CloudFront の CacheBehavior を自動生成（`/favicon.ico`, `/robots.txt` 等）

ファイル単位のマージは行いません。ステージディレクトリがあればそれだけ、なければ default だけが配信されます。

!!! note "SPA のビルド成果物との分離"
    managed_assets は S3 の `pocket_managed/` プレフィックスに配置されるため、SPA の `build` / `upload_dir` アップロードとは独立しています。`--delete` による意図しない削除の心配はありません。

!!! note "Django のみ（CloudFront なし）の場合"
    CloudFront を使用しない構成では、同じディレクトリ形式で Django view から配信できます（[Django連携 - ステージ別ファイル配信](django.md#managed_assets) を参照）。

### waf

CloudFront に WAFv2 の **IP allowlist 専用 WebACL** を attach します。
`admin.example.com` のような社内向け管理 UI を「固定 IP 以外からは到達不能」
にする用途を想定しています。

```toml
[cloudfront.admin]
domain = "admin.example.com"
routes = [
    { is_default = true, is_spa = true, origin_path = "/admin" },
]

# block を書くだけで WAF が enable になる (デフォルトは IP allowlist モード)
[cloudfront.admin.waf]
# (optional) AWS managed rules を併用する場合
managed_rule_groups = ["AWSManagedRulesCommonRuleSet"]
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `enable_ip_set` | bool | `true` | IPSet + IP allow rule を生成して IP allowlist で運用 |
| `managed_rule_groups` | list[str] | `[]` | AWS managed rule group 名のリスト |
| `allow_rules` | list | `[]` | IPSet / managed rules より先に評価される allow（下記 [allow_rules](#allow_rules) 参照） |
| `rate_limits` | list | `[]` | 全ルールの先頭で評価される送信元 IP ごとのレートリミット（下記 [rate_limits](#rate_limits) 参照） |

`[cloudfront.<name>.waf]` block を書くと us-east-1 に `AWS::WAFv2::WebACL` が
CFn で作成され、CloudFront distribution の `WebACLId` に attach されます。
block 自体が無い場合は WAF 未 attach (既存挙動と完全互換)。

#### モード 1: IP allowlist (デフォルト)

`enable_ip_set = true` (省略可) の場合、`AWS::WAFv2::IPSet` (Scope=CLOUDFRONT,
Addresses=`[]`) と「IPSet にマッチしたら Allow」ルールを生成し、
`DefaultAction = Block` にします。**初回 deploy 直後は IPSet が空なので
deny-all 状態**。`pocket waf ip add self ...` で CIDR を投入してください。

社内 admin UI を固定 IP から到達可能にする、というのが想定ユースケースです。

#### モード 2: managed rules のみ (`enable_ip_set = false`)

IP 制限はしたくないが AWS managed rules による検査だけ走らせたい場合は:

```toml
[cloudfront.admin.waf]
enable_ip_set = false
managed_rule_groups = ["AWSManagedRulesCommonRuleSet"]
```

このとき:

- `AWS::WAFv2::IPSet` は **生成されない** (`pocket waf ip ...` CLI も使用不可)
- `DefaultAction = Allow` で、managed rules にマッチした怪しいリクエスト
  のみ block される (「許可ベース + 攻撃シグネチャだけ弾く」構成)

`enable_ip_set = false` でかつ `managed_rule_groups` も `action = "block"` の
`rate_limits` も無い構成は、WebACL が何も遮断しない pass-through 状態になるので、
settings の validator がエラーで reject します（`rate_limits` だけの WebACL は
[rate_limits](#rate_limits) を参照）。

#### IP リテラルは toml に書かない

`ip_allow_list_default` のような「IP アドレスを toml で宣言する」フィールドは
意図的に提供していません。`pocket.toml` に IP リテラルを書いた場合は
`extra = "forbid"` で validation エラーになります。

理由は **真実源を一系統に絞るため**:

- 実 IP リストは `pocket waf ip ...` CLI で日常的に更新される (社内 IP 追加、
  外出先からの一時許可など、操作頻度が高い)
- toml にも書けるようにすると、toml と IPSet の値が drift し「toml に書いた
  はずなのに反映されていない」「CLI で消したはずなのに再 deploy で復活」の
  事故が起きる

CFn template も Addresses=`[]` で固定し、再 deploy のたびに空が出力されます。
CFn 視点では IPSet の中身は常に drift しますが、これは仕様です。CLI が
side-channel で書いた CIDR は CFn update で消えません。

#### CLI: `pocket waf ip ...`

IPSet の中身 (実際の CIDR) は専用 CLI で更新します。`update_ip_set` boto3
を直接叩くため、CFn stack を回さずに秒オーダーで反映されます。

```bash
# 一覧表示
pocket waf ip list --name admin --stage prod

# 自分の Global IP を /32 で追加 (checkip.amazonaws.com → ipify fallback)
pocket waf ip add self --name admin --stage prod

# 任意 CIDR を追加
pocket waf ip add 203.0.113.0/24 --name admin --stage prod

# 削除
pocket waf ip remove 203.0.113.0/24 --name admin --stage prod

# 全削除 (deny-all 状態に戻す。確認プロンプトあり)
pocket waf ip clear --name admin --stage prod
```

初回 `pocket deploy` の直後は IPSet が空 (deny-all) なので、最低 1 件 CIDR
を追加するまで CloudFront は全リクエストを 403 で拒否します。デプロイ直後に
`pocket waf ip add self ...` を実行してください。

#### allow_rules

IP allowlist で閉じた stage でも、外形 smoke・uptime チェックなど特定の経路
だけを宣言的に開けられます。`allow_rules` は **IPSet / managed rules より先に
評価される allow** で、match したら通し、しなければ従来どおりの判定に落ちます。

```toml
[prod.cloudfront.web.waf]
enable_ip_set = true

# (a) path 素通し: IP に関係なく誰でも通す (公開しても実害が無いもの向け)
[[prod.cloudfront.web.waf.allow_rules]]
path = "/api/health"

# (b) secret header: pocket が managed secret を自動生成し、
#     固定ヘッダ x-pocket-waf-allow に同値を載せた呼び手だけ通す
[[prod.cloudfront.web.waf.allow_rules]]
path = "/api/smoke/*"
header = "SMOKE_ALLOW_SECRET"
```

| フィールド | 型 | 説明 |
|-----------|------|------|
| `path` | str \| None | 対象 path。末尾 `*` は prefix 一致、それ以外は完全一致。比較は URL デコード後（`/%61pi/` も `/api/` として扱う）。崩れた書き方の request は通さない（下記）。`*` を除いて 200 bytes 以内 |
| `header` | str \| None | managed secret のキー名。指定するとヘッダ `x-pocket-waf-allow` の値が secret と一致するリクエストのみ allow |

- `path` / `header` の**少なくとも一方が必要**です。両方指定した場合は AND
  (その path かつ secret 持ちのみ allow) になります
- `path` は、**崩れた書き方の request を allow しません**。`.` や `..` の区切り、`\`、二重の
  URL エンコード、制御文字を含む request は、`path` に一致していても IP allowlist などの次の
  判定へ進みます。`/<許可した path>/../<別の path>` の書き方で、許可していない path が
  通るのを防ぐためです
- `path` には、URL デコードして正規化した形を書いてください（`//`・`/./`・`/../`・`%` を
  含めない）
- `header` の secret は **toml に値を書かず**、pocket が自動生成して
  SSM に保存します ([origin verify](#origin-verify) の `POCKET_ORIGIN_VERIFY_SECRET` と
  同じ managed secret 経路)。ヘッダ名は `x-pocket-waf-allow` 固定です
- `header` に `POCKET_ORIGIN_VERIFY_SECRET` は書けません（origin verify の secret と同じ値を
  呼び手に配ることになるため）
- `header` を使う場合は `[container.main]` が必要です (secret の保存先のため)
- allow_rules は **WAF を弱める宣言**なので、deploy のたびに一覧が表示されます。
  `pocket settings --stage=<stage>` の出力でも確認できます

CI (GitHub Actions 等) から secret header 付きで叩く例:

```bash
# store = "ssm" の場合 (パラメータ名は /{pocket_key}/<KEY>)
SECRET=$(aws ssm get-parameter \
  --name "/{stage}-{project}-pocket/SMOKE_ALLOW_SECRET" \
  --with-decryption --query Parameter.Value --output text)
curl -H "x-pocket-waf-allow: $SECRET" https://example.com/api/smoke/health
```

!!! note "managed secret は Lambda の設定 env には現れません"
    managed secret は Lambda の「設定」(GetFunctionConfiguration で見える env)
    には焼き込まれず、**runtime 起動時に SSM/SM から注入**されます。CI 等の
    外部から値を読む場合は Lambda の設定ではなく secret store
    (SSM: `/{stage}-{project}-pocket/<KEY>`) を参照してください。

!!! note "secret 値は WAF ルールに焼き込まれます"
    header rule の期待値は WebACL の rule 定義 (CFn template) に含まれます。
    `cloudformation:GetTemplate` / `wafv2:GetWebACL` が可能な principal からは
    値が見える点は origin verify の origin custom header と同じ
    exposure class です。

#### トークンの切り替え {#waf-token-rotation}

`header` の secret をトークンとしてアプリに入れて配布している場合などに、WAF の宣言だけを反映して
切り替えられます。Lambda などの deploy は要りません。

```toml
[prod.cloudfront.web.waf]
allow_rules = [
    { path = "/api/*", header = "APP_TOKEN_G2" },  # 配布済みのアプリが使っている
    { path = "/api/*", header = "APP_TOKEN_G3" },  # 次に配布するアプリに入れる
]
```

1. `allow_rules` に新しいキー名の rule を足す。**配布済みのアプリが使っている key は残し**、それより古い
   key の rule だけを外す
2. 差分と、作る・消す secret の名前を確かめる

    ```bash
    pocket resource cloudfront-waf update --stage prod --name web --dry-run
    ```

3. 反映する（足した key の値が作られ、外した key の値が消えます。残した key の値は変わりません）

    ```bash
    pocket resource cloudfront-waf update --stage prod --name web
    ```

4. 新しい key の値を secret store から読み（[allow_rules](#allow_rules) の例を参照）、アプリに入れて配布する

- 反映するのは **WAF の宣言の全体**です。`rate_limits` などに反映していない変更があれば、一緒に反映
  されます。`enable_ip_set = false` に変えて反映すると、IPSet が登録済みの IP ごと消えます（deploy と
  同じです）。変えなければ、登録済みの IP は変わりません
- managed secret は、動いている Lambda の環境変数にも入っています。次の deploy までの間、起動済みの
  Lambda には外した key が残り、新しく起動した Lambda には入りません。足した key はどちらにも入らず、
  Python の runtime は起動時に「managed 定義にありません」と警告します（次の deploy で出なくなります）
- WAF の stack がまだ無いときは反映できません。先に `pocket deploy` してください

#### rate_limits

送信元 IP ごとのレートリミット（AWS WAF の rate-based rule）を宣言します。
`window_sec` 秒あたり `limit` 回を超えた送信元 IP に、超過している間 `action` を
適用します。

```toml
[prod.cloudfront.web.waf]
enable_ip_set = false
rate_limits = [
    # 認証系だけ厳しく (先に書いたものから評価される)
    { limit = 30, window_sec = 300, path = "/api/auth/*" },
    # 全体: 5 分 1,000 回超で 429
    { limit = 1000, window_sec = 300 },
    # 観測だけ (止めずに CloudWatch メトリクスに記録)
    { limit = 100, window_sec = 60, path = "/api/*", action = "count" },
]
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `limit` | int | 必須 | 窓あたりの上限回数。10 以上 |
| `window_sec` | int | `300` | 集計の窓（秒）。`60` / `120` / `300` / `600` のいずれか |
| `action` | str | `"block"` | `block` = 429 を返す / `count` = 止めずにメトリクスに記録するだけ |
| `path` | str \| None | `None` | 対象 path。末尾 `*` は prefix 一致、それ以外は完全一致。比較は URL デコードと正規化の後（下記）。`*` を除いて 200 bytes 以内。省略で全リクエスト |

- **全ルールの先頭で評価されます**。`allow_rules` の秘密ヘッダを持つ呼び手や
  IP allowlist 済みの IP も、超過すれば止まります。漏れた秘密ヘッダや侵害された
  内部経路からの大量引き抜きに、送信元 IP ごとの速度の上限を付けるためです。
  CI の E2E テストや負荷試験が上限を超えると CI 側が 429 で落ちるので、上限は
  実態に合わせて決めてください（まず `count` で入れて CloudWatch のルール別
  メトリクスを見てから `block` に切り替えるのが安全です）
- **宣言順 = 評価順**です。各ルールは「自分まで到達したリクエスト」だけを数えます。
  先のルールで 429 になったリクエストは、後のルールの集計にも `allow_rules` にも
  届きません。狭い path のルールを先に書いてください
- `block` は **429** を返します（WAF の既定の 403 だと IP allowlist 外の拒否と
  区別できないため）。CloudFront の手前で止まるので Lambda は呼ばれません
- `path` は、request の path を **URL デコード（3 回まで）して正規化した形**と比べます。
  `//`・`/./`・`/../`・`\` を挟んだ書き方や、二重・三重にエンコードした書き方も、同じ path として
  数えます。`path` には正規化した形を書いてください（`//`・`/./`・`/../`・`%` を含む値は、
  意図した request に一致しなくなります）
- **`path` のルールは、同じ処理に届くすべての書き方を数える保証ではありません**。path の途中や
  末尾に余分な文字を足した書き方は、一致しないことがあります。末尾に足す書き方は、`path` の
  末尾に `*` を付けると数えられます。また、正規化すると別の path になる request は、元の path の
  ルールでは数えません（path の一部を正規化せずにデータとして受け取るアプリで差が出ます）。確実に止めたい場合は、`path` の無い全体のルールを
  `action = "block"` で併せて置いてください（書き方に関わらず、すべてのリクエストを数えます）
- `rate_limits` / `allow_rules` を変えたときや、pocket の版上げで WAF の定義が変わったときは、
  次の deploy か `pocket resource cloudfront-waf update` で WAF の stack が更新されます。`rate_limits` のルールの定義が変わると、
  それまでの集計はリセットされます
- 集計キーは送信元 IP 固定です。CloudFront 配下では WAF が見る IP が viewer の
  IP なので、X-Forwarded-For の設定は不要です
- `enable_ip_set = false` で `managed_rule_groups` が無い場合、`action = "block"` の
  ルールが 1 つ以上必要です（`count` だけでは何も遮断しないため）
- 1 つの WebACL に宣言できるのは **10 件まで**（AWS WAF の quota）
- rate_limits も `allow_rules` と同じく deploy のたびに一覧が表示されます

!!! note "AWS WAF の rate-based rule の性質"
    - 制限は厳密ではありません。超過を検知してブロックが始まるまで、また収まって
      解除されるまで、それぞれ数分の遅れがあります
    - ルールの設定を変える（deploy する）とカウントがリセットされます
    - 多数の IP に分散したアクセスには効きません（IP ごとの集計のため）。1 リクエストで
      大量のデータが返る API の数回の呼び出しも止められません
    - 料金はルール 1 件につき月 1 USD です（WebACL 自体は月 5 USD + リクエスト課金）

#### sampled requests に残る値 {#waf-sampled-requests}

AWS WAF は、届いた request の一部を sampled requests として 3 時間残します
（`wafv2:GetSampledRequests` の権限で読めます）。pocket の WebACL は、次の 3 つのヘッダーの値を
`REDACTED` に置き換えます。設定は要りません。

- `x-pocket-waf-allow`（[allow_rules](#allow_rules) の `header` の secret）
- `authorization`
- `cookie`（cookie の名前は残り、値だけが置き換わります）

path・送信元 IP・他のヘッダー・当たったルールは、そのまま見えます。ルールの一致の判定と、アプリに届く
request は変わりません。WebACL に WAF のログや Security Lake を自分で足している場合は、そちらでも
同じ値が置き換わります。

- **アプリ独自の認証ヘッダー（`x-api-key` など）の値は伏せません**。秘密の値は `authorization` か
  `cookie` に載せてください
- `allow_rules` の `header` の secret は、`cloudformation:GetTemplate` / `wafv2:GetWebACL` の権限からは
  見えます（[allow_rules](#allow_rules) の注記を参照）
- この置き換えの無い版（0.53.1 以前）から上げると、次の deploy で WAF の stack が 1 回更新されます
- 上げる前に読まれた値は、上げた後も有効です。見られた心配があるときは作り直してください。
  `allow_rules` の secret は、`header` のキー名を変えて反映すると新しい値になります
  （[トークンの切り替え](#waf-token-rotation) を参照。呼び手に渡した値も差し替えてください）

#### CLI: `pocket waf ratelimit list`

deploy 済みの WebACL から rate rule を読み、ルールごとに **レート超過として
追跡中の IP**（WAF の managed keys）を表示します。`action = "block"` のルール
なら 429 で止めている IP、`count` なら止めずに数えているだけの IP です。

```bash
pocket waf ratelimit list --name web --stage prod
```

```
ratelimit-0: 30 req / 300 秒, path=/api/auth/*, action=block
  203.0.113.45/32
ratelimit-1: 1000 req / 300 秒, path=(全リクエスト), action=block
  (レート超過として追跡中の IP はありません)
```

「429 が出る」という問い合わせでその IP が制限中かを確かめる、NAT 越しの拠点や
正規のクローラが相乗りで引っかかっていないかを見る、`count` のまま「block に
したら今どの IP が止まるか」を確かめる、といった用途です。表示は pocket.toml では
なく deploy 済みのルール定義に従います（deploy していない変更は反映されません）。

!!! note "一覧への反映は遅れる"
    managed keys は WAF が rule action を適用し始めてから**数分〜十数分遅れて**更新されます
    （実測では 429 が返り始めてから約 12 分後に載りました）。429 が出ているのに一覧が空でも
    異常ではないので、時間を置いて再実行してください。超過が収まった IP は自動で外れます。

#### 必要な IAM 権限

`pocket.toml` に `[cloudfront.<name>.waf]` block を 1 つでも書くと、
`wafv2:*` が `pocket permissions list` の出力に追加されます
([AWS 権限](../permissions/aws.md#cloudfront-wafcloudfrontnamewaf) を
参照)。

#### WAF を外す

`[cloudfront.<name>.waf]` block を消して deploy すると CloudFront から WebACL が
外れますが、**WAF の stack 自体は残ります**。外す手順は次の順になります
（他のリソースの撤去は「宣言を残して削除 → 宣言を外す」ですが、WAF は逆です。
WebACL が CloudFront に紐付いたままだと WAF の stack を削除できないためです）。

1. `[cloudfront.<name>.waf]` block を消して `pocket deploy` する（CloudFront の
   `WebACLId` が空になる）
2. 残った WAF の stack を削除する

    ```bash
    pocket resource cloudfront-waf destroy --stage <stage> --name <cf name>
    ```

`--name` を付けると、pocket.toml に waf 宣言が無くても、stack 名
（`<stage>-<project>-<cf name>-waf`、**us-east-1**）から対象を決めて削除します。

- 手順 1 を飛ばして（宣言を残したまま、または宣言を消した deploy の前に）実行すると、
  WebACL が CloudFront に紐付いたままなので、「先に宣言を消して deploy」と案内して
  何も消さずに止まります。CloudFront の stack が更新中のときも止まるので、deploy の完了を
  待って再実行してください。
- stack が既に無ければ、`already deleted` と表示して正常終了します。pocket.toml に無い
  cloudfront 名を渡したときは、探した stack 名を表示します（名前の打ち間違いの確認用）。
- `--name` を省くと、waf 宣言が残っている cloudfront だけが対象になります。宣言を消した後の
  stack は対象に入らないので、`--name` で指定してください。

### origin verify

CloudFront の `type = "lambda"` の route に載せた handler は、**CloudFront を経由した request だけを
受けます**。API Gateway の URL（`https://<api-id>.execute-api.<region>.amazonaws.com/`）を直接叩いた
request は、API Gateway が拒否し、アプリの Lambda は起動しません。設定は要りません
（lambda route があれば常に有効です）。

```toml
[cloudfront.web]
routes = [
    { type = "lambda", handler = "main.wsgi", is_default = true },
]
```

lambda route がある stage に deploy すると、magic-pocket が次を構成します。secret header 名 / env 名 /
viewer IP header 名はすべて magic-pocket の内部の取り決めで、利用者が合わせる必要はありません。

1. **secret の生成と保存**: managed secret `POCKET_ORIGIN_VERIFY_SECRET`
   (`type = "origin_verify_secret"`) を project 共有の secret store に作り、lambda route に載せた
   handler を持つ container の Lambda に env として入れます。利用者が secret を宣言する必要はありません
   （CloudFront ごとに別の値にするには [専用の secret](#dedicated-origin-verify-secret) を使います）。
2. **CloudFront → origin の secret header**: CloudFront が origin への request に
   `X-Pocket-Origin-Verify` を付けます。viewer が同名の header を送っても CloudFront が上書きします。
3. **API Gateway の Lambda authorizer**: lambda route に載せた handler の HTTP API の全 route に
   authorizer を付けます。authorizer は secret header の値を照合し、合わない request を拒否します
   （container ごとに小さな Lambda が 1 つ増えます。`{prefix}origin-verify-{container 名}`）。
4. **viewer の IP**: CloudFront Function が、viewer の IP（CloudFront が TCP 接続から得る値で、
   viewer は詐称できません）を `X-Pocket-Viewer-Ip` に載せます。アプリは同梱の middleware で、
   secret header を確かめた request でだけ、この値を client IP として使います（下記）。

lambda route に載せていない handler（`apigateway = {}` だけで直接公開している API）には、
authorizer は付きません（今までどおり直接受けます）。

!!! note "`enable_origin_verify` は廃止予定です"
    以前はこの仕組みを `enable_origin_verify = true` で有効にしていました。今は lambda route が
    あれば常に有効なので、指定しても何も変わりません（書いたままでも deploy できます。次の
    メジャーな整理で削除する予定なので、消しておくことを勧めます）。

#### 直接の request への応答

| request | 応答 | アプリの Lambda |
|------|------|------|
| CloudFront 経由 | アプリの応答 | 起動する |
| execute-api を直接・secret header なし | **401**（API Gateway が authorizer を呼ばずに返す） | 起動しない |
| execute-api を直接・secret header の値が違う | **403** | 起動しない |
| authorizer の障害（エラー・timeout・throttle） | **500**（通さない側に倒れます） | 起動しない |

- 正しい値の照合結果は、API Gateway が 3600 秒キャッシュします（CloudFront 経由の request で
  authorizer が動くのは、ほぼ 1 時間に 1 回です）。authorizer は外部の API を呼びません。
- でたらめな値を毎回変えて送られると、その都度 authorizer（128MB・数 ms）が動きます。今までは同じ
  request がアプリの Lambda を起動していたので、負荷は小さくなります。account の同時実行数の枠を
  使い切る量の request では authorizer が throttle されて 500 になりえます（その量なら、authorizer が
  無くてもアプリの Lambda が止まります）。reserved concurrency と stage の throttling は設定しません。
- 費用: authorizer の Lambda の実行（上のとおり僅か）と log group（保持 365 日）。secret store が
  Secrets Manager で、project 共有の managed secret をまだ持っていない project は、secret が 1 つ
  増えます。SSM は増えません。

#### 直接の request も受ける (allow_direct)

lambda route に載せた handler で、execute-api への直接の request も受けたいとき（外部の webhook の
宛先に execute-api の URL を登録している等）は、handler に `allow_direct = true` を付けます。

```toml
[container.main.handlers.wsgi]
command = "pocket.django.lambda_handlers.wsgi_handler"
apigateway = { allow_direct = true }
```

- その handler の API には authorizer が付きません（直接の request もアプリに届きます）。
- **`allow_direct = true` の handler には、下記の middleware を入れないでください**。middleware は
  secret header の無い request を 403 にするので、直接の経路が通らなくなります。この handler で
  CloudFront 経由の viewer の IP を得る手段は、今はありません。
- secret の env は container 単位で入ります。lambda route に載せた handler と**同じ container** にある、
  直接公開している他の handler（lambda route に載せていない API）も、middleware を入れると直接の
  request が 403 になります。直接公開する API と middleware を併用するなら、container を分けてください
  （lambda route に載った handler が 1 つも無い container には、secret の env は入りません）。
- **execute-api を直接使っていた handler を、初めて lambda route に載せるとき**は、乗り換えが済むまで
  `allow_direct = true` を付けてください。付けずに deploy すると、container の更新で直接の経路が閉じ、
  CloudFront の更新が終わるまで（数分）どちらの経路も通りません。

#### client IP (middleware)

CloudFront が付ける viewer の IP（`X-Pocket-Viewer-Ip`）を client IP として使う（rate limit・
ログイン試行の制限・アクセスログ等）なら、同梱の middleware を入れます。**入れなくても直接の
request は通りません**。

middleware が無いとき、client IP（Django の `REMOTE_ADDR`）は API Gateway が渡す
`requestContext.http.sourceIp` のままです。実測（2026-12。ap-northeast-1 と ap-southeast-1）では、
CloudFront 経由の request の `sourceIp` は viewer の IP でした（viewer が `X-Forwarded-For` を
付けて送っても変わりません）。ただし AWS の文書はこの値を「API Gateway に直接つないだ TCP 接続の
送信元」と説明していて、CloudFront 経由で viewer の IP になることは保証されていません。IP を制限や
記録の根拠に使うなら、middleware を入れてください（入れ忘れを知らせる検査はありません）。

Django は `MIDDLEWARE` の**先頭**に足します（`REMOTE_ADDR` を読む django-axes / DRF throttling /
ratelimit / access log より前に走らせるため）。

```python
MIDDLEWARE = [
    "pocket.django.origin_verify.OriginVerifyMiddleware",
    "django.middleware.security.SecurityMiddleware",
    # ...
]
```

| 状況 | middleware の挙動 |
|------|------|
| secret の env が無い（local / lambda route に載っていない handler） | 何もしない。`REMOTE_ADDR` はそのまま |
| secret header が一致（CloudFront 経由） | `X-Pocket-Viewer-Ip` を `REMOTE_ADDR` に入れる |
| secret header が無い / 不一致 | **403** で拒否（通常は API Gateway が先に拒否するので、届くのは `allow_direct = true` の handler への直接の request だけです） |

viewer の IP を読むのは middleware だけです（Lambda の入口は読みません）。secret header を
確かめていない request の `X-Pocket-Viewer-Ip` は使いません。

#### secret を作り直すとき (rotation) {#secret-rotation}

secret を作り直したら、**`pocket deploy` で反映してください**（container → CloudFront の順に
新しい値になります）。

- container の更新から CloudFront の更新が終わるまでの数分、CloudFront 経由の request は 403 に
  なります（通さない側に倒れます。無停止の rotation はありません）。
- CloudFront の stack だけを先に更新しないでください。新しい値を古い authorizer が拒否し、その
  結果が API Gateway に最長 1 時間キャッシュされます。
- 照合結果のキャッシュ（3600 秒）があるので、作り直した後も古い値は最長 1 時間通ります。

#### 専用の secret を使う (dedicated_origin_verify_secret) {#dedicated-origin-verify-secret}

既定では、origin verify の secret は project × stage で 1 つです。lambda route に載る container は全部が同じ
値を持つので、ある container の値が漏れると、別の CloudFront を通すはずの container にも直接 request を
送れます。公開範囲や信頼の度合いが違う入口を分けたいときは、CloudFront ごとに専用の値にします。

```toml
[cloudfront.mcp]
dedicated_origin_verify_secret = true
routes = [
    { type = "lambda", handler = "mcp.wsgi", is_default = true },
]
```

- その CloudFront の lambda route が指す container は **1 つだけ**で、その container が他の CloudFront の
  lambda route に載っていないことが要ります（満たさなければ、設定の検証で止まります）。
- 環境変数の名前（`POCKET_ORIGIN_VERIFY_SECRET`）も middleware の使い方も変わりません。値の置き場所だけが、
  project 共有の store から container の store（`{stage}-{project}-{name}-{namespace}`）に変わります。
  `secrets.pocket_key_format` を変えている場合は、書式に `{namespace}` が要ります。
- 対応した版の runtime が要ります（古い runtime は起動に失敗します。runtime を上げる deploy と
  同時か、その後に足してください）。

!!! warning "値を分けるだけでは、他の container から読めることがあります"
    - `[iam] external_roles = true` の共用の role のままでは、同じ role を使う他の container から専用の値を
      読めます。[`dedicated_role = true`](#container-iam-dedicated-role) も付けてください。
    - 逆に、project 共有の store を読む container（`shared = true` の managed secret を持つ container と、
      WAF の header 付き `allow_rules` がある project の全 container）は、専用の値を使っていても、
      **共有の側**の値を読めます。両側を分けるなら、両方の CloudFront で宣言してください。

!!! warning "動いている CloudFront に後から宣言する・外すとき"
    [rotation](#secret-rotation) と同じように、container の更新から CloudFront の更新が終わるまでの数分、CloudFront 経由の
    request が拒否されえます。新しい入口では最初から宣言しておくことを勧めます。

専用の値は **container に結び付きます**。同じ container を別の `[cloudfront.<name>]` に載せ替えても、値は
変わりません。古い CloudFront を残したままだと、そこからも request が通り続けます。設定から外す前に
`pocket resource cloudfront destroy --name=<name>` で消すか、secret を[作り直して](#secret-rotation)ください。

宣言を外した後も、専用の secret は container の store に残ります（更新が終わるまで、動いている Lambda が読む
ため）。もう一度宣言すると、残っている値を使います。要らなければ、deploy が済んだ後に消してください。

```bash
# store = "sm"（既定）。その container に他の managed secret（shared なし）が無いとき。
# 1 つの secret に JSON で入っているので、他にもあるときは、この key だけを値から取り除く
aws secretsmanager delete-secret --secret-id "{stage}-{project}-{name}-{namespace}"
# store = "ssm"
aws ssm delete-parameter --name "/{stage}-{project}-{name}-{namespace}/POCKET_ORIGIN_VERIFY_SECRET"
```

#### 前の版から上げるとき {#origin-verify-upgrade}

0.51 以前で lambda route のある CloudFront を deploy 済みで、`enable_origin_verify = true` を
指定していなかった stage は、CloudFront がまだ secret header を送っていません。そのまま container に
authorizer を付けると CloudFront 経由が止まるので、新しい版の `pocket deploy`（`pocket promote` /
`pocket django deploy` / `pocket resource container update` も同じ）は、**何も変えずに止まり**、
次の移行コマンドを案内します。

```bash
# stage ごとに 1 回。pocket.toml を変える前に実行する
pocket migrate-origin-verify --stage=prod
pocket deploy --stage=prod        # Django は pocket django deploy
```

1. **（`external_roles = true` の project だけ）先に、Lambda の実行 role に project 共有の secret store の
   読み取りを足します**。`pocket permissions roles --stage=<stage>` が出す定義で role を更新して
   ください。足さずに上げると、Lambda が起動時に secret を読めずに止まります（deploy はこの不足を
   検出しません）。
2. **CLI を新しい版にして、`pocket migrate-origin-verify` を実行します**。secret が無ければ作り、
   CloudFront の stack だけを更新して secret header を付けます（container には触れません）。この時点の
   状態は、以前の `enable_origin_verify = true` と同じです。
3. **`pocket deploy` を実行します**。container の API に authorizer が付きます。CloudFront は既に
   header を送っているので、CloudFront 経由の request は止まりません。

- **runtime（`magic-pocket` / `magic-pocket-rs`）は、CLI と同時に上げてかまいません**。新しい
  runtime は起動時に project 共有の secret store を読み、その読み取りを Lambda の role に足すのは
  3 の deploy ですが、deploy は image の切り替えを stack の更新に含めていて、role の権限 → 環境変数 →
  image の順に入ります（[pocket deploy](cli.md#pocket-deploy)）。`external_roles = true` の project は
  role が stack の外にあるので、上の 1 を先に済ませてください。
- **`allow_direct` は新しい runtime が要ります**（古い runtime は、知らない項目のある pocket.toml を
  読めずに起動に失敗します）。`allow_direct = true` は、runtime を上げる deploy と同時か、その後に
  足してください。
- **移行コマンドは、pocket.toml を変える前に実行してください**。今の pocket.toml で CloudFront の
  stack を描くので、新しい route を同時に足していると、参照先がまだ無くて失敗することがあります。
- 移行が済んだ stage・`enable_origin_verify = true` だった stage・新しく作る stage では、移行コマンドは
  何も書かずに「不要」と表示して終わります。CI から deploy しているなら、deploy の前に移行コマンドを
  1 行足しておけば止まりません。
- **上げる前に、execute-api の URL を直接使っている処理が無いかを確かめてください**（外部の webhook の
  宛先・監視・他のサービスからの呼び出し）。あれば、その handler に `allow_direct = true` を付けるか、
  宛先を CloudFront の URL に変えます。
- deploy に使う権限: lambda route のある project は、managed secret を宣言していなくても secret store
  の権限が要るようになります（[`pocket permissions list`](cli.md#pocket-permissions) で確かめられます）。

確かめ方（deploy 後）:

```bash
curl -s -o /dev/null -w '%{http_code}\n' https://<api-id>.execute-api.<region>.amazonaws.com/   # 401
curl -s -o /dev/null -w '%{http_code}\n' -H 'X-Pocket-Origin-Verify: x' \
  https://<api-id>.execute-api.<region>.amazonaws.com/                                          # 403
curl -s -o /dev/null -w '%{http_code}\n' https://<CloudFront の domain>/                        # 今までどおり
```

#### axum (Rust) middleware の組み込み

Rust container には magic-pocket-rs 同梱の axum middleware (feature `axum`) を使います。
挙動は Django 版と同じで、secret の env 注入は `set_envs()` が自動で行います
（入れ忘れを検査する手段は無いので、client IP を使うなら忘れずに入れてください）。
組み込み方は「[Rust 連携](rust.md#origin-verify-middleware)」を参照してください。

### redirect_from

```toml
[prod.cloudfront.main]
domain = "www.example.com"
redirect_from = [{ domain = "example.com" }]
```

`redirect_from` に指定したドメインは、その CloudFront ディストリビューションの
別名（Alias）として同じ配信に載り、証明書も `domain` の証明書に SAN として
まとめられます。リクエストは viewer-request の CloudFront Function が判定し、
canonical な `domain` へ **301 (path・query 保持)** でリダイレクトします
（専用のリダイレクト用ディストリビューションや S3 バケットは作りません）。

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `domain` | str | **必須** | リダイレクト元ドメイン |
| `hosted_zone_id_override` | str \| None | None | ホストゾーンIDを明示指定 |

### routes

CloudFrontのキャッシュ動作ルーティングを定義します。

```toml
[prod.cloudfront.main]
domain = "www.example.com"
routes = [
    { is_default = true, is_spa = true },
    { path_pattern = "/assets/*", versioning = "content_hash" },
]
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `type` | `"s3"` \| `"lambda"` | `"s3"` | ルートの種類 |
| `handler` | str \| None | None | Lambda handler 名（`type = "lambda"` 時必須。WSGI / ASGI / Rust / Go 等、API Gateway 経由で公開される Lambda なら何でも） |
| `origin_path` | str \| None | None | S3 オリジンパス（`type = "lambda"` では指定不可）。`path_pattern` が prefix を持つ route（例 `/media/*`）では**省略可**（省略時は S3 key が単一 prefix `media/` になる）。catch-all（`path_pattern = ""` / `"/*"`）では**必須** |
| `path_pattern` | str | `""` | パスパターン |
| `is_default` | bool | `false` | CloudFront の DefaultCacheBehavior として使用 |
| `is_spa` | bool | `false` | SPA用の設定（フォールバックHTML対応） |
| `versioning` | `"content_hash"` \| `"deploy_hash"` \| `"object_hash"` \| None | None | バージョニング方式。`content_hash` = ファイル内容ハッシュ (ManifestStaticFilesStorage)、`deploy_hash` = git hash で URL prefix 付与、`object_hash` = 内容 hash を名前に入れた immutable key（下記 [object_hash](#object_hash) 参照） |
| `spa_fallback_html` | str | `"index.html"` | SPAフォールバック先のHTML |
| `versioned_max_age` | int | `31536000` | バージョン付きアセットのmax-age（秒、デフォルト1年） |
| `ref` | str | `""` | ルートの参照名（Django storage の route で参照） |
| `signed` | bool | `false` | 署名付きURL（distribution に `signing_key` が必要） |
| `build` | `{ dir, cmd }` \| None | None | pocket にビルドさせる宣言。`dir`（成果物ディレクトリ = アップロード対象）と `cmd`（ビルドコマンド、deploy が upload 前に shell 実行）は**両方必須** |
| `upload_dir` | str \| None | None | ビルドは外部（CI 等）の責任と宣言し、このディレクトリの中身をアップロードだけする。**deploy はビルドを実行しない**ため、成果物を最新にするのは利用者の責任 |
| `delete_stale` | bool \| None | None | `build` / `upload_dir` のアップロードで、今回の成果物に無い S3 key を削除するか。省略時は `versioning = "content_hash"` なら `false`（旧版を残す）、それ以外は `true`（下記 note 参照） |
| `sources` | list[StaticSource] | `[]` | `versioning = "object_hash"` の入力（ローカルファイルの集合）。`pocket static publish` が上げる。下記 [object_hash](#object_hash) 参照 |
| `map` | str \| None | None | `object_hash` の map ファイル（path → 内容 hash）のパス。省略時は `pocket_static/<cloudfront 名>-<route 名>.map` |
| `require_token` | bool | `false` | SPA トークン認証を有効化（`is_spa = true` 必須） |
| `login_path` | str | `"/api/auth/login"` | 未認証時のリダイレクト先パス |

!!! note "制約"
    - `routes` には `is_default = true` のルートが1つ必要です。
    - `is_default = true` のルートは `path_pattern` を空にする必要があります。
    - `is_spa` と `versioning` は同時に設定できません。
    - `path_pattern` は空でないルートは `/` で始まる必要があります。
    - `signed = true` のルートには、distribution に `signing_key` の設定が必要です。
    - `type = "lambda"` のルートでは `origin_path`, `is_spa`, `versioning`, `signed`, `require_token`, `build`, `upload_dir` は使用できません。`is_default = true` は許可されており、Django 単体構成（全リクエストを API Gateway に流す）で利用できます。
    - `origin_path` は `/` で始まり `/` で終わらない必要があります。バケット直下を配信する `origin_path = "/"` はサポートしません（後述の warning を参照）。
    - 旧 `type = "api"` は廃止されました。`type = "lambda"` を使ってください（起動時に分かりやすいエラーが出ます）。
    - 旧 `is_versioned` は廃止されました。`versioning = "content_hash"` を使ってください。
    - `handler` は `container.main.handlers` に定義されている必要があり、`apigateway` が設定されていなければなりません。
    - `build` と `upload_dir` は同時に設定できません（ビルド責任の宣言はどちらか一方）。
    - `delete_stale` は `build` か `upload_dir` を持つルートでだけ指定できます（アップロードしないルートには消す対象がありません）。
    - 旧 `build_dir` と旧文字列形式の `build = "..."` は廃止されました。`build = { dir = "...", cmd = "..." }` または `upload_dir = "..."` を使ってください（起動時に移行手順つきのエラーが出ます）。
    - `require_token = true` のルートには `is_spa = true` が必須です。distribution に `token_secret` の設定が必要です。
    - `versioning = "object_hash"` は `sources` が必須で、`build` / `upload_dir` / `is_spa` / `signed` / `delete_stale` と同時に使えません。`sources` / `map` は `object_hash` のルートでだけ使えます。
    - `path_pattern` は `/.pocket` で始められません（bucket 直下の `.pocket/` は pocket の内部 metadata の置き場です）。

!!! note "差分アップロードと invalidation の範囲"
    `build` / `upload_dir` のアップロードは差分のみです。S3 上のオブジェクトと内容が
    一致するファイルはスキップされるため、数千ファイル規模のアセット（アイコン集・
    絵文字画像・フォント等）を `upload_dir` に置いても deploy 時間は伸びません。

    - 判定は **ETag**。単一 PUT でアップロードされたオブジェクトの ETag は中身の MD5
      なので、ローカルの MD5 と一致したときだけスキップします
    - **multipart でアップロードされたオブジェクト（ETag が `<hash>-<パート数>` 形式）と、
      ETag が MD5 にならないオブジェクト（SSE-KMS 等）は常に再アップロード**します。
      内容の同一性を断定できないためで、サイズ比較での代替はしません（同じサイズで
      内容が違うファイルを「変更なし」と誤判定すると、以後どの deploy でもそのファイルが
      更新されなくなります）
    - ローカルに存在しない key は `delete_stale` に従って削除されます（下記 note 参照）
    - CloudFront の invalidation は**変更があったルートの `path_pattern` に限定**され、
      変更が無ければ invalidation 自体を発行しません。配信専用ルート（`upload_dir` を
      持たないルート）や `versioning = "content_hash"` の immutable なアセットが
      巻き添えで無効化されることはありません

!!! note "旧版のオブジェクトを残す（`delete_stale`）と `content_hash` の Cache-Control"
    `build` / `upload_dir` のアップロードは、今回の成果物に無い S3 key を既定では削除します。
    ただし **`versioning = "content_hash"` のルートは既定で削除しません**（`delete_stale = false`
    相当）。内容ハッシュ付きの名前は上書きで壊れることが無いので消す必要がなく、消すと次の 2 つが
    起きるためです。

    - deploy 前から開いたままのブラウザ（サイネージ端末のような長時間表示の画面）が、まだ読んでいない
      遅延ロードの chunk を取りに来ると 404 になる
    - 前の版の image にロールバックすると、HTML が参照する JS / CSS だけが 404 になる

    SvelteKit / Vite の `_app/immutable/*` のように内容ハッシュ付きで出力されるアセットは、
    次の宣言で前の版を残したまま配れます。

    ```toml
    routes = [
      { path_pattern = "/v2/_app/immutable/*", upload_dir = "frontend/build/_app/immutable", versioning = "content_hash" },
    ]
    ```

    - S3 の増加は版ごとの差分（変わったファイルだけ）です。deploy のログには `旧版を保持 N` と
      件数が出ます。掃除したいときは `pocket resource cloudfront prune --stage=<stage>` で、
      ローカルの成果物に無い key を確認してから削除できます（`--dry-run` で一覧のみ。詳細は
      [CLI リファレンス](cli.md#cloudfront)）。deploy のたびに消す従来の動きに戻したい場合は
      `delete_stale = true` を明示してください
    - `versioning` 無し / `deploy_hash` のルートは同じ key を上書きするので従来どおり削除します。
      消したくなければ `delete_stale = false` を明示してください
    - `content_hash` のルートでは、アップロードするオブジェクトに
      `Cache-Control: public, max-age=<versioned_max_age>, immutable` を付けます。viewer への応答は
      CloudFront Function が同じ値を付けますが、オブジェクト側に無いと edge は behavior の
      cache policy（DefaultTTL 1 日）で切れて origin へ取りに戻るためです。これで edge にも
      `versioned_max_age`（既定 1 年）置かれます
    - Django の `collectstatic` → `pocket django storage upload` 経路（`ref` で参照する
      static ルート）は別の仕組みで、この設定の対象外です

!!! tip "S3 key の二重 prefix を避ける（`origin_path` 省略）"
    S3 route の S3 key prefix は `origin_path + path_pattern` で計算されます。CloudFront の
    `origin_path` はリクエスト URI の前に付加されるため、`path_pattern = "/media/*"` の route に
    `origin_path = "/media"` を付けると、S3 の実キーは `media/media/...` と**二重階層**になります。

    `path_pattern` が prefix を持つ route（`/media/*` 等）は **`origin_path` を省略**すると、
    S3 key が `path_pattern` 由来の**単一 prefix**（`media/...`）になります。`aws s3 sync` 等で
    バケットを直接操作する運用で prefix が直感的になります。

    ```toml
    routes = [
        { is_default = true, is_spa = true, origin_path = "/spa" },  # catch-all は必須
        { path_pattern = "/static/*", ref = "static" },              # origin_path 省略 → static/
        { path_pattern = "/media/*", ref = "media" },                # origin_path 省略 → media/
    ]
    ```

!!! warning "バケット直下の配信（`origin_path = "/"`）はサポートしません"
    catch-all の route（`path_pattern = ""` / `"/*"`）に `origin_path = "/"` を指定して
    **バケット直下をそのまま配信することはできません**。`origin_path` は先頭 `/` 始まり・
    末尾 `/` なしが必須なので `"/"` は設定エラーになります。意図的な制約で、緩和する予定は
    ありません。

    理由は、pocket が **1 つの S3 バケットを複数の route で共有する**設計だからです
    （`/static` は Django の静的ファイル、`/media` はアップロード、`/spa` はフロントエンド、
    `/pocket_managed` は pocket 自身の管理ファイル…）。catch-all をバケット直下に向けると:

    - **CloudFront に渡す OAC バケットポリシーがバケット全体（`arn:aws:s3:::<bucket>/*`）
      許可になります。** 現在は route ごとの prefix から最小の共通 prefix を計算して
      許可範囲を絞っています。バケット全体を許可すると、route を張っていない prefix の
      オブジェクトまで CDN 経由で到達可能になり得ます。
    - **他の route の prefix と衝突します。** catch-all が撒くオブジェクトがバケット直下に
      散らばり、`static/` や `media/` と同じ階層に混ざります。

    catch-all に prefix を与えれば同じ配信結果が得られ、上記の問題も起きません。
    バケット直下に置きたかった場合も、`origin_path` を 1 つ足すだけで機能的な違いは
    ありません（URL 上のパスは `path_pattern` で決まり、`origin_path` は S3 側の
    key prefix にしか影響しないため）。

    ```toml
    routes = [
        # NG: origin_path = "/" は設定エラー。catch-all で origin_path 省略も同様
        { is_default = true, is_spa = true, origin_path = "/spa" },  # OK
    ]
    ```

    catch-all（`path_pattern = ""` / `"/*"`）は prefix を持たないため `origin_path` は必須のままです
    （省略するとバケット直下に散らばり他 route と衝突するため）。

    !!! warning "既存デプロイの移行"
        既にデプロイ済みの route から `origin_path` を外すと S3 key prefix が変わり、
        **既存オブジェクトが参照できなくなります**（`media/media/` → `media/`）。単一 prefix へ
        移行する場合は、CloudFront が読む新 prefix へ既存オブジェクトを `aws s3 mv` 等で移送して
        ください。新規 route はそのまま省略で構いません。

### Django 単体構成（CloudFront → Lambda のみ）

SPA を持たず、Django テンプレートで完結するプロジェクトを CloudFront 経由で配信する構成です。
`is_default = true` の `type = "lambda"` ルートを 1 つだけ定義します。

```toml
[container.main.handlers.wsgi]
command = "pocket.django.lambda_handlers.wsgi_handler"
apigateway = {}

[prod.cloudfront.web]
domain = "www.example.com"
routes = [
    { is_default = true, type = "lambda", handler = "main.wsgi" },
]
```

CloudFront の `DefaultCacheBehavior` が API Gateway オリジンを直接ターゲットにし、`X-Forwarded-Host`
が付与されるため、Django 側ではカスタムドメインがそのまま `request.get_host()` で取得できます。

### バージョニング（キャッシュバスティング）

`versioning` フィールドで静的アセットのキャッシュバスティング方式を選択できます。

#### `content_hash` — ファイル内容ハッシュ

Django の `ManifestStaticFilesStorage` と組み合わせる方式。`collectstatic` 時にファイル名にハッシュが付与されるため、ファイル名が変わればキャッシュが自然に更新されます。

```toml
[cloudfront.web]
routes = [
    { is_default = true, is_spa = true, origin_path = "/app" },
    { path_pattern = "/static/*", ref = "static", versioning = "content_hash" },
]
```

#### `deploy_hash` — デプロイ時 git hash

`ManifestStaticFilesStorage` を使わず、デプロイ時の git hash を URL prefix に付与する方式。manifest 計算が不要で高速、動画など大きなファイルにも適しています。

??? example "deploy_hash の完全な pocket.toml 例"
    ```toml
    [general]
    region = "ap-northeast-1"
    stages = ["sandbox", "prod"]
    project_name = "myproject"

    [s3]

    [container.main]
    dockerfile_path = "pocket.Dockerfile"

    [container.main.handlers.wsgi]
    command = "pocket.django.lambda_handlers.wsgi_handler"
    apigateway = {}

    [container.main.handlers.management]
    command = "pocket.django.lambda_handlers.management_command_handler"
    timeout = 600

    [container.main.django.storages]
    default = { store = "filesystem" }
    staticfiles = { store = "s3", static = true, distribution = "web", route = "static" }

    [container.main.secrets]
    store = "ssm"

    [container.main.secrets.managed]
    SECRET_KEY = { type = "password", options = { length = 50 } }

    [sandbox.cloudfront.web]
    domain = "sandbox.myproject.example.com"
    routes = [
        { type = "lambda", handler = "main.wsgi", is_default = true },
        { path_pattern = "/static/*", ref = "static", versioning = "deploy_hash" },
    ]
    ```

    Django settings.py:

    ```python
    import os

    DEPLOY_HASH = os.environ.get("DEPLOY_HASH", "dev")
    STATIC_URL = f"static/{DEPLOY_HASH}/"

    from pocket.django.utils import get_storages
    STORAGES = get_storages()
    ```

    デプロイ:

    ```bash
    pocket django deploy --stage sandbox -y
    ```

動作:

1. pocket がデプロイ時に `git rev-parse --short HEAD` で hash を取得（`DEPLOY_HASH` 環境変数があればそちらを優先）
2. Lambda 環境変数 `DEPLOY_HASH` に自動注入（deploy_hash route の有無に関係なく、全 container に常に注入されます。下記参照）
3. CloudFront Function が自動生成され、`/static/{hash}/foo.js` → `/static/foo.js` に変換してオリジンに転送
4. Function は外した hash をリクエストヘッダ `x-pocket-deploy-hash` に載せ、route 専用の CachePolicy がそれをキャッシュキーに含める。hash が変われば別のキャッシュになるので、デプロイごとにキャッシュが自然に更新される
5. `versioned_max_age`（デフォルト 1 年）の長期キャッシュ（`cache-control: public, max-age=..., immutable`）が**成功応答（2xx / 304）にだけ**付与される。403 / 404 などのエラー応答には付かないため、エラーがブラウザに長期保存されることはない（`content_hash` も同じ）

!!! info "hash の判定"
    Function は、route の prefix 直下の 1 セグメント（`/static/*` なら `/static/` の直後）が git hash の形（小文字 16 進 7〜40 桁）なら、**値を問わず**外します。S3 のキーは hash に依存しないため、deploy の途中（Lambda と CloudFront の切り替えがずれる間）や、旧 hash の HTML を開いたままの端末からのリクエストも、同じオブジェクトを返せます。

    - `STATIC_URL` は hash が route の prefix の直後に来る形（`static/{DEPLOY_HASH}/`）にしてください。形が違うと（`static/v2/{DEPLOY_HASH}/` や hash を含まない `static/`）、Django の system check がエラー `pocket.E001` を出します。`collectstatic` / `runserver` / `check` で実行され、`pocket django deploy` は Lambda の更新前の collectstatic で止まります（`DEPLOY_HASH` 未設定のローカル開発では検査しません）。
    - `DEPLOY_HASH` を git hash の形でない値（`v1.2.3` など）で上書きした場合は、その値だけを追加で外します。この場合、旧い値の URL は deploy 後に 403 になります。
    - route 直下に、名前が 16 進 7〜40 桁だけのディレクトリを置かないでください（hash と区別できません）。

!!! info "upload の順序"
    `pocket django deploy` / `promote` は、image の build の後・Lambda の更新の前に static を upload します（pocket が upload する `versioning` route も同じです）。Lambda が新しい hash の URL を出し始める時点で、S3 には新しい内容が揃っています。逆の順序だと、その間に読まれたファイルは upload 前の内容が新しい hash のキャッシュに入り、ブラウザにも `versioned_max_age` の間残ります。

    - 初回 deploy（bucket や CloudFront が未作成）だけは、従来どおり Lambda の更新の後に upload します。
    - upload から Lambda の更新までの間、稼働中の版（旧 hash の URL）でまだキャッシュされていないファイルは、新しい内容で返ります。旧 hash の URL は deploy が終われば使われなくなります。
    - `publish = "command"` で static を deploy から切り離している場合は、同じ理由で `pocket django deploystatic` を deploy より先に実行してください。

#### `object_hash` — 内容 hash の immutable key {: #object_hash }

ファイルの内容 hash を**名前に入れた S3 key に置き、同じ key には二度と書かない**方式。URL は key そのものなので、CloudFront Function で hash を外す処理はありません。数万件・数十 GB の静的ファイル（画像・生成物など）を、deploy と切り離して配信する用途向けです。

| | `deploy_hash` | `content_hash` | `object_hash` |
|---|---|---|---|
| URL の形 | `/static/<git hash>/img/a.jpg` | `/static/img/a.<hash>.jpg`（Django の manifest が付ける） | `/static/img/a.<内容 hash 16 hex>.jpg` |
| code だけの deploy | 全 URL が変わる（CDN / ブラウザのキャッシュがすべて外れる） | 変わらない | 変わらない |
| 1 ファイルの差し替え | 全 URL が変わる | その URL だけ変わる | その URL だけ変わる |
| 上げる経路 | deploy（collectstatic） | deploy（collectstatic + manifest） | **`pocket static publish`**（deploy は触らない） |
| 想定規模 | 小〜中 | 小〜中（manifest 計算が全件を読む） | 数万件・数十 GB |

**仕組み**

- key は `<route prefix>/<dir>/<stem>.<sha256 の先頭 16 hex>.<ext>`（拡張子が無ければ `<stem>.<hash>`、`archive.tar.gz` は `archive.tar.<hash>.gz`）
- PutObject は `If-None-Match: *` と `ChecksumSHA256` を付けるので、同じ key に別の内容は載りません。先に同じ key があれば内容 hash を照合し、違えばエラーで止まります
- 2xx / 304 の応答に `cache-control: public, max-age=<versioned_max_age>, immutable` が付きます（`content_hash` / `deploy_hash` と同じ CloudFront Function）
- どの path がどの key かは **map**（下記）で決まり、runtime の `static_url(path)` は S3 上の release 表から URL を解決します

```toml
[cloudfront.web]
domain = "cdn.example.com"

[[cloudfront.web.routes]]
is_default = true
is_spa = true
origin_path = "/spa"

[[cloudfront.web.routes]]
path_pattern = "/static/*"
ref = "static"
versioning = "object_hash"
sources = [
    { name = "data", dir = "data", exclude = ["*.tmp"] },
    { name = "derived", dir = "derived", prefix = "thumb/" },
    { name = "code", dir = "frontend/build/_app/immutable", prefix = "_app/immutable/", hashed = false },
]
```

!!! note "routes を `[[cloudfront.web.routes]]` で書く"
    `sources` を持つルートは inline table だと長くなるので、TOML の array of tables（`[[cloudfront.web.routes]]`）で 1 ルートずつ書けます。inline table の `routes = [ ... ]` と同じ意味です。

**`sources`**

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `name` | str | **必須** | source の名前（英数字と `-` `_`。ルート内で一意）。map に記録されます |
| `dir` | str | **必須** | ローカルのディレクトリ（`pocket.toml` からの相対パス）。symlink は追いません |
| `prefix` | str | `""` | 論理 path の前置（末尾 `/`、例 `thumb/`）。`dir` からの相対 path の前に付いて、map の path と URL の path になります |
| `include` | list[str] | `[]` | 取り込むファイルの gitignore 風 pattern。空なら全件 |
| `exclude` | list[str] | `[]` | 除くファイルの gitignore 風 pattern |
| `hashed` | bool | `true` | `false` にすると名前を変えずに置きます（下記） |

`hashed = false` は、Vite の `_app/immutable/` のように**出力の名前に既に内容 hash が入っている**ファイル向けです。key は `<route prefix>/<prefix><path>` のままで、書き込み規則は同じです。**同じ名前のまま内容を変えると publish はエラーになります**（一度配った URL の内容は変わらない、を守るため）。内容を変えたら名前も変えてください。

!!! warning "ファイル内の参照は書き換えません"
    CSS の `url(...)` や JavaScript の `import` が指す先を hash 付きの名前に書き換える処理は**ありません**（Django の `ManifestStaticFilesStorage` 相当の後処理は無い）。他のファイルを参照するビルド成果物は、生成側（Vite 等）で命名と参照の書き換えを済ませたうえで `hashed = false` の source として置いてください。`hashed = true` は画像・動画・データのように、他から名前で参照されるだけのファイルに向いています。

**map（release の正本）**

`pocket static hash generate` / `pocket static publish --hash-generate` が、ローカルの `sources` を hash して map ファイルに書きます。既定の置き場所は `pocket_static/<cloudfront 名>-<route 名>.map`（`map` で変更可）。テキストで path 順に並び、1 行 1 entry（`path<TAB>sha256<TAB>source<TAB>H|P`）なので、変更が少ないときの diff は小さく、レビューできます。

```
# magic-pocket static map v1
# route: web/static
_app/immutable/chunks/index-BxYz1234.js	3f79bb7b...	code	P
img/photo.jpg	ca978112...	data	H
thumb/photo.webp	559aead0...	derived	H
```

**map は git に commit してください。** release id は map の内容から決まり、`pocket static publish`（照合モード）は commit 済みの map とローカルを照合してから上げるので、**同じ map から publish した stage は同じ内容を配信します**（dev で確かめた release と同じものが prod に出る）。コマンドの使い方は [pocket static](cli.md#pocket-static) を参照してください。

map は 1 ルートに複数持てます。`pocket static publish --map <file>` は設定の `map` の代わりにその file を使うので、版ごとの map を git に置き、release を先に上げておいて（`--no-switch`）、配信する release を `pocket static switch` で後から切り替えられます（[release を先に上げて、後から切り替える](cli.md#pocket-static)）。

**S3 上の metadata**

| key | 内容 |
|-----|------|
| `.pocket/static/<cloudfront 名>/<route 名>/current` | 配信中の release id（runtime はこの ETag で更新を検知する） |
| `.pocket/static/<cloudfront 名>/<route 名>/releases/<release id>.json.gz` | release 表（path → key） |

`current` を書くのは `pocket static publish`（`--no-switch` を付けないとき）と `pocket static switch` だけです。release 表は publish のたびに増え、`current` が指していない release の表も残ります（`switch` の切り替え先になります）。

bucket 直下の `.pocket/` は、どのルートの key prefix にも含まれない（ルートは prefix を要し、`origin_path = "/"` は使えない）ので CloudFront からは到達しません。

!!! note "運用の注意"
    - **map から path を消さない**: runtime は常に最新の `current` を追います。map から path を消して publish すると、ロールバック中の古い app などがその path を解決できなくなります（`StaticPathNotFound`）。app が参照する path は map に残してください。
    - **旧 object は消しません**: 差し替え前の URL は前の内容を返し続けます。掃除は `pocket static purge`（配信を止める操作）で行い、参照されなくなった object だけを消す GC は後続の機能です。
    - **purge した release へは switch できません**: purge は release 表を残して object を消すので、`pocket static switch` は object が無いことを検知して止まります。その release の map で publish し直してから切り替えてください。
    - deploy は `object_hash` のルートに触りません（`pocket deploy` の案内に `pocket static publish` を使う旨が出ます）。

### CloudFront 経由の API Gateway（Cookie 認証）

SPA と API を同一ドメインで配信し、Cookie（session + CSRF）認証を使う構成です。
`/api/*` → API Gateway、`/*` → S3（SPA）というルーティングを実現します。

```
Browser → CloudFront (example.com)
             ├─ /*       → S3 (SPA)
             └─ /api/*   → API Gateway → Lambda (Django)
```

```toml
[container.main.handlers.wsgi]
command = "pocket.django.lambda_handlers.wsgi_handler"
apigateway = {}

[cloudfront.main]
domain = "example.com"
routes = [
    { is_default = true, is_spa = true },
    { path_pattern = "/api/*", type = "lambda", handler = "main.wsgi" },
]
```

`type = "lambda"` のルートでは以下が自動設定されます:

- **CachePolicyId**: CachingDisabled（API レスポンスはキャッシュしない）
- **OriginRequestPolicy**: Cookie 全転送、allViewerExceptHostHeader、QueryString 全転送
- **AllowedMethods**: 全7メソッド（GET, HEAD, OPTIONS, PUT, PATCH, POST, DELETE）
- **Origin**: API Gateway（https-only、CloudFormation のクロススタック参照で接続）

!!! tip "Django CSRF の設定"
    CloudFront 経由の場合、`CSRF_COOKIE_DOMAIN` と `CSRF_TRUSTED_ORIGINS` を設定してください。

    ```python
    CSRF_COOKIE_DOMAIN = ".example.com"
    CSRF_TRUSTED_ORIGINS = ["https://example.com"]
    ```

!!! note "API Gateway のドメイン設定"
    `handler` の `apigateway` には独自ドメインを設定しないでください（`apigateway = {}` のみ）。
    CloudFront がフロントとなるため、API Gateway の execute-api エンドポイントがそのまま使われます。

### SPA トークン認証

SPA に HMAC-SHA256 トークンによるログイン必須機能を追加できます。
未認証ユーザーは CloudFront Function（viewer-request）でログインページにリダイレクトされます。
シークレットは CloudFront KeyValueStore (KVS) に格納され、Function コードには埋め込まれません。

```
未認証ユーザー → CloudFront
  → viewer-request: CloudFront Function (async)
    → SPA fallback（URI 書き換え）
    → KVS からシークレット取得
    → Cookie 'pocket-spa-token' の HMAC-SHA256 検証
    → 失敗 → 302 リダイレクト → login_path
  → 成功 → S3 オリジンへ
```

```toml
[container.main.secrets.managed]
SECRET_KEY = { type = "password", options = { length = 50 } }
SPA_TOKEN_SECRET = { type = "spa_token_secret" }

[cloudfront.main]
token_secret = "SPA_TOKEN_SECRET"
routes = [
    { is_default = true, is_spa = true, require_token = true, origin_path = "/app" },
    { path_pattern = "/api/*", type = "lambda", handler = "main.wsgi" },
]
```

トークンの形式は `{user_id}:{expiry_unix}:{hmac_hex}` です。
Django 側では `pocket.django.spa_auth` モジュールでトークンの生成・検証・Cookie 設定が可能です。
詳細は「[実行環境 - SPA トークン認証](runtime.md#spa-トークン認証)」を参照してください。

!!! warning "login_path の除外"
    `login_path`（デフォルト: `/api/auth/login`）はトークン検証の対象外にする必要があります。
    `type = "lambda"` ルートで `/api/*` を API Gateway にルーティングしている場合、ログインエンドポイントは Lambda 側で処理されるためトークン検証は行われません。

---

## scheduler

EventBridge Scheduler (`AWS::Scheduler::Schedule`) で Lambda handler を定期実行します。
旧来の EventBridge Rule (`AWS::Events::Rule`) ではなく、AWS が現在推奨する EventBridge Scheduler を採用しています。Lambda Permission が不要、1 schedule = 1 リソース、IAM role ベースで invoke するため、構成がシンプルでスケーラビリティも高いです。

### 基本

```toml
[scheduler.schedules.rotate_logs]
rate = "1 hour"
handler = "main.worker"
input = { task = "rotate_logs" }

[scheduler.schedules.daily_digest]
scheduler = "pocket.django.management_lambda_scheduler"
cron = "0 18 * * ? *"
handler = "main.management"
manage = "send_daily_digest --verbose"
```

各 entry は `[scheduler.schedules.{key}]` の dict 形式で書きます。`{key}` (例: `rotate_logs`) はそのまま CloudFormation logical ID と物理名の素材になるため、**並び順に依存しない安定した命名**が得られます。

### entry の共通フィールド

| フィールド | 型 | デフォルト | 説明 |
|---|---|---|---|
| `scheduler` | `"pocket.lambda_scheduler"` \| `"pocket.django.management_lambda_scheduler"` \| `"pocket.sqs_scheduler"` | `pocket.lambda_scheduler` | スケジューラ実装。default は汎用 Lambda |
| `cron` | str \| None | None | EventBridge cron 式（`cron(...)` のラッパー部分は不要、中身だけ書く） |
| `rate` | str \| None | None | EventBridge rate 式（`rate(...)` のラッパー部分は不要） |
| `handler` | str | **必須** | `container.main.handlers.{key}` の key を指定 |

`cron` と `rate` は **どちらか一方を必ず指定**します（両方や両方無しはエラー）。

### `pocket.lambda_scheduler` (default)

汎用の Lambda invoke。任意の dict を `input` フィールドで EventBridge Target Input にそのまま渡します。

```toml
[scheduler.schedules.rotate_logs]
rate = "1 hour"
handler = "main.worker"
input = { task = "rotate_logs", target = "primary" }
```

handler 側では `event["task"]` のように直接読めます。

| フィールド | 型 | デフォルト | 説明 |
|---|---|---|---|
| `input` | dict | `{}` | EventBridge Target Input としてそのまま渡される dict |

### `pocket.django.management_lambda_scheduler`

Django management command を呼び出すショートカット。`manage` に shell-style コマンドラインをそのまま書きます。

```toml
[scheduler.schedules.daily_digest]
scheduler = "pocket.django.management_lambda_scheduler"
cron = "0 18 * * ? *"
handler = "main.management"
manage = "send_daily_digest some_param --verbose --batch-size 100"
```

| フィールド | 型 | デフォルト | 説明 |
|---|---|---|---|
| `manage` | str | **必須** | shell-style の management command (例: `"send_daily_digest --verbose"`) |

**制約**: 参照する `handler` は `command = "pocket.django.lambda_handlers.management_command_handler"` でなければなりません（deploy 前にバリデーションエラーになります）。

実装的には、Lambda には `{"manage": "<コマンド文字列>"}` が渡され、handler 側で `shlex.split` → `call_command` を行います。既存の `{command, args, kwargs}` 形式と完全に共存しており、後方互換性は壊しません。

### `pocket.sqs_scheduler`

Lambda を直接 invoke せず、**handler の SQS queue へ `SendMessage`** します（EventBridge Scheduler の universal target。`message` が JSON 化されて MessageBody になります）。定期実行を queue に載せることで、リトライは SQS の visibility timeout / redrive に一元化され、**失敗系の監視は queue の DLQ 1 箇所だけ**になります。worker handler は SQS event だけを受ければよく、「EventBridge 直接 invoke と SQS event の両受け」を実装する必要がありません。その 1 箇所の監視は `sqs.dead_letter_alert`（宣言必須。上記）が担います。

```toml
[container.main.handlers.sqsmanagement]
command = "pocket.django.lambda_handlers.sqs_management_command_report_failures_handler"
timeout = 60
sqs = { dead_letter_alert = { email = "ops@example.com" } }

[scheduler.schedules.cleanup]
scheduler = "pocket.sqs_scheduler"
rate = "15 minutes"
handler = "main.sqsmanagement"
message = { command = "clearsessions", args = [], kwargs = {} }
```

| フィールド | 型 | デフォルト | 説明 |
|---|---|---|---|
| `message` | dict | `{}` | JSON 化されて SQS MessageBody として送られる dict |

**制約**: 参照する `handler` は `sqs` を設定している必要があります（deploy 前にバリデーションエラーになります）。

`message` の形式は受け側の worker が決めます。Django の SQS management handler (`sqs_management_command_report_failures_handler`) へ送る場合は `command` / `args` / `kwargs` の 3 キーが必須です。Rust worker の場合はアプリ側で定義した Job 型（serde タグ付き enum 等）に一致する形を書きます。

### ステージ別 schedule

dict 形式は **deep merge** が効くため、entry 単位で stage オーバーライド・追加・調整が自然に書けます。

```toml
# 全 stage 共通
[scheduler.schedules.rotate_logs]
rate = "1 hour"
handler = "main.worker"
input = { task = "rotate_logs" }

[scheduler.schedules.daily_digest]
scheduler = "pocket.django.management_lambda_scheduler"
cron = "0 18 * * ? *"
handler = "main.management"
manage = "send_daily_digest"

# sandbox では rotate_logs の頻度だけ落とす
[sandbox.scheduler.schedules.rotate_logs]
rate = "1 day"

# prod だけで動く追加 schedule
[prod.scheduler.schedules.month_end_invoice]
scheduler = "pocket.django.management_lambda_scheduler"
cron = "0 0 L * ? *"
handler = "main.management"
manage = "send_monthly_invoice"
```

### 命名のコツ

- **handler key** は「何をする Lambda か」(`management`, `worker`, `mailer`)
- **entry key** は「いつ動くか」(`nightly`, `hourly`, `month_end`, `rotate_logs`)

`cron` のような AWS 用語を key に使うと、cron 式そのものとの混同が起きやすいので避けてください。

### CloudFormation リソース構成

各 entry に対して 1 つの `AWS::Scheduler::Schedule` が出力されます。Lambda Permission は不要で、共有の `AWS::IAM::Role` (`{resource_prefix}scheduler`) が EventBridge Scheduler に対して `lambda:InvokeFunction` を許可します。`Resource` は schedule で参照されている Lambda 関数 ARN に絞り込まれます。`pocket.sqs_scheduler` の entry は Lambda ではなく対象 queue が Target になり、role には対象 queue に絞った `sqs:SendMessage` が付きます（その handler の Lambda ARN は `lambda:InvokeFunction` に含まれません）。

### wsgi handler のウォームアップは非対応

`wsgi_handler` は API Gateway proxy event 形式を期待するため、scheduler が渡す任意 input dict では呼び出せません。Lambda のコールドスタートを抑えたい場合は **Provisioned Concurrency** を利用してください（reserved_concurrency や warmup の handler を別途書くより堅牢です）。

## iam

pocket が IAM role を作るかどうかを設定します。

```toml
[iam]
external_roles = true
namespace = "platform"   # 任意
```

| フィールド | 型 | デフォルト | 説明 |
|-----------|------|----------|------|
| `external_roles` | bool | `false` | `true` なら pocket は IAM role（Lambda 実行 / scheduler / CodeBuild / AWS Backup の種別ごとに 1 つ）を作らず、事前に作られた role を名前で参照します。deploy 権限から IAM の書き込みを外せます。Lambda 実行 role だけは、[`dedicated_role = true`](#container-iam-dedicated-role) で container ごとに分けられます |
| `namespace` | string | `[general] namespace` | external の role 名 `{stage}-{project}-{namespace}-{kind}-role` の namespace だけを上書きします。他のリソース名は変わりません |

必要な role と権限は `pocket permissions roles` が JSON で、名前だけは `pocket permissions role-names` が出力します。deploy は role が存在し pocket の service を信頼しているかだけを最初に検査し、policy の中身は見ません（充足は role の持ち主の責任）。使い方と既存 stage からの切り替え手順は [AWS 権限の「IAM role を事前に作る」](../permissions/aws.md#external-roles) を参照してください。
