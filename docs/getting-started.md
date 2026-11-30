# はじめに

このページでは、Djangoプロジェクトをmagic-pocketでAWS Lambda上にデプロイする手順を説明します。
Admin画面がLambda上で動くところまでを目標にします。

## 事前準備

以下の3つが必要です。

### Python パッケージマネージャー

magic-pocketはPyPIおよびGitHubからインストール可能です。
以下の例では [uv](https://docs.astral.sh/uv/){:target="_blank"} を使います。他のツールを使う場合は、コマンドを適宜読み替えてください。

### AWS アカウント

[AWSアカウント](https://aws.amazon.com/){:target="_blank"} が必要です。

credentialsは `~/.aws/credentials` への設定を想定しています。
[boto3のドキュメント](https://boto3.amazonaws.com/v1/documentation/api/latest/guide/credentials.html#shared-credentials-file){:target="_blank"} を参考に設定してください。

### データベース

以下のいずれかを選択してください。

- **[Neon](https://neon.tech/){:target="_blank"}**: サーバーレス PostgreSQL。APIキー（`NEON_API_KEY`）は DB を用意するコマンドだけが使います。
- **[TiDB Serverless](https://www.pingcap.com/tidb-serverless/){:target="_blank"}**: MySQL 互換のサーバーレス DB。クラスターは自分で用意し、接続 URL を secret に保存して渡します。
- **RDS Aurora PostgreSQL Serverless v2**: AWS マネージド。外部アカウント不要で、`[rds]` セクションと VPC 設定のみで利用できます。
- **[Aurora DSQL](https://aws.amazon.com/dsql/){:target="_blank"}**: AWS マネージドのサーバーレス PostgreSQL 互換 DB。VPC 不要、IAM 認証。Django ORM との互換性が低いため、直接 SQL 実行向けです。

このガイドでは Neon を使った手順を説明します。TiDB を使う場合は「[設定ファイル - tidb](guide/configuration.md#tidb)」、RDS を使う場合は「[設定ファイル - rds](guide/configuration.md#rds)」、DSQL を使う場合は「[設定ファイル - dsql](guide/configuration.md#dsql)」を参照してください。

---

## 1. Djangoプロジェクトの作成

!!! warning "プロジェクト名の注意"
    - `pocket` をプロジェクト名に含めないでください。リソースのprefixと混同します。
    - 他のmagic-pocketプロジェクトと名前が被らないようにしてください。S3バケット名がコンフリクトします。

```bash
# Djangoプロジェクトを作成
uv init --python 3.12 your-project-name
cd your-project-name
uv add django
uv run django-admin startproject your_project_name .
uv run python manage.py runserver
```

localhost:8000 でDjangoが動くことを確認してください。

## 2. 依存パッケージの追加

```bash
# runtime ライブラリ (Lambda image にも入る)。Django プロジェクトでは
# [django] extra を付ける (django-storages 等の Django 向け依存が入る)
uv add django-environ psycopg "magic-pocket[django]"

# CLI (`pocket` コマンド)。単一のバイナリで、~/.local/bin/pocket に入る。
# X.Y.Z は magic-pocket と同じ版 (uv.lock の版) を指定する
curl -fsSL https://github.com/worgue/magic-pocket/raw/main/install.sh | sh -s -- X.Y.Z
```

!!! note "パッケージ構成"
    `magic-pocket` は Lambda runtime ライブラリ、`pocket` コマンドは Python の要らない
    単一のバイナリです。CLI は Lambda image には不要です。
    Django を使わないプロジェクト (Rust backend 等) でも同じ CLI を使います。

!!! tip "CLI の版を揃える"
    CLI は project の `magic-pocket` と同じ版を入れてください。版を上げるときも、同じ
    コマンドに新しい版を渡して入れ直します。置き場所や CI での入れ方は
    [コマンドライン - 導入](guide/cli.md#install) を参照してください。

!!! note "psycopgについて"
    macで開発している場合、`uv add "psycopg[binary]"` が必要になることがあります。

## 3. 初期設定の生成

`pocket django init` を実行すると、以下のファイルが自動生成されます。

- `pocket.toml` — デプロイ設定
- `pocket.Dockerfile` — Lambda用Dockerfile
- `settings.py` — 環境変数対応に書き換え（django-environが必要）
- `.env` — ローカル開発用の環境変数

!!! tip "事前にgit commitしておくと安心"
    `settings.py` が上書きされるので、差分を確認しやすくなります。
    `.gitignore` には次のエントリも追加しておきましょう (deploy のたびに
    再生成される副産物の誤コミットを防ぐため):

    ```gitignore
    # ローカル開発用
    db.sqlite3
    .env

    # magic-pocket: deploy のたび再生成される副産物
    /pocket_cache/
    ```

```bash
pocket django init
```

### 生成される pocket.toml

```toml
[general]
region = "ap-southeast-1" # (1)!
stages = ["dev", "prod"] # (2)!

[s3] # (3)!

[neon] # (4)!
project_name = "dev-your-project-name"

[container.main] # (5)!
dockerfile_path = "pocket.Dockerfile"

[container.main.handlers.wsgi] # (6)!
command = "pocket.django.lambda_handlers.wsgi_handler"
[container.main.handlers.management] # (7)!
command = "pocket.django.lambda_handlers.management_command_handler"
timeout = 600

[dev.container.main.handlers.wsgi] # (8)!
apigateway = {}
[prod.container.main.handlers.wsgi]
apigateway = {}

[container.main.secrets.managed] # (9)!
SECRET_KEY = { type = "password", options = { length = 50 } }
DJANGO_SUPERUSER_PASSWORD = { type = "password", options = { length = 16 } }

[container.main.secrets.user] # (10)!
DATABASE_URL = { type = "neon_database_url" }

[container.main.django.storages] # (11)!
default = { store = "s3", location = "media" }
staticfiles = { store = "s3", location = "static", static = true, manifest = true }
```

1. AWSリージョンを指定してください。Neon プロジェクトも同じリージョン（または近いリージョン）で作成してください。
2. devとprodの2ステージ構成です。
3. S3バケットを作成。バケット名はプロジェクト名+ステージ名から自動生成。
4. 既存の Neon プロジェクトを使う宣言。ブランチ・DB は手順 4 のコマンドが作ります。プロジェクトは事前に [Neon Console](https://console.neon.tech/) で作成してください。
5. Lambdaコンテナの設定。
6. WSGIハンドラーのLambda関数を作成。
7. マネジメントコマンド実行用のLambda関数（timeout 600秒）。
8. dev/prod各環境にAPI Gatewayを設定。URLはAWSが自動生成。独自ドメインの場合は `apigateway = { domain = "example.com" }` と指定。
9. SECRET_KEY、スーパーユーザーパスワードを自動生成しシークレットストアに保存。
10. DB接続URL。手順 4 のコマンドが保存した値を読みます。
11. S3上の `media` と `static` ディレクトリをDjangoのSTORAGESとして利用。

### 生成される .env

```bash
DEBUG=true
SECRET_KEY=ランダムに生成された値
DATABASE_URL=sqlite:///db.sqlite3
```

### settings.py への変更

以下のコードが追加され、環境変数とpocket.tomlから設定を読み込むようになります。

```python
from pocket.django.runtime import set_envs
from pocket.django.utils import get_caches, get_storages

STORAGES = get_storages()
CACHES = get_caches()

environ.Env.read_env(BASE_DIR / ".env")
env = environ.Env(
    SECRET_KEY=str,
    DEBUG=(bool, False),
    ALLOWED_HOSTS=(list, []),
)

set_envs()
SECRET_KEY = env.str("SECRET_KEY")
DEBUG = env.bool("DEBUG")
DATABASES = {"default": env.db()}
ALLOWED_HOSTS = env.list("ALLOWED_HOSTS")
```

## 4. データベースの用意

環境変数 `NEON_API_KEY` に Neon の API キーを入れ、ステージごとに 1 回、DB を用意する
コマンドを実行します。Neon にブランチ・データベース・ロールを作り、接続 URL を
シークレットストアに保存します。

```bash
export NEON_API_KEY=あなたのNeon APIキー
pocket resource neon store-url --stage=dev
```

!!! info "NEON_API_KEY が要るのはこのコマンドだけ"
    `pocket deploy` と Lambda は Neon の API を呼びません（保存済みの接続 URL を読むだけ）。
    API キーは `.env` からは読みません。
    CI からデプロイする場合も、CI に `NEON_API_KEY` を置く必要はありません。

## 5. デプロイ

### dev環境

```bash
# デプロイ（インフラ構築 + コンテナイメージの作成・アップロード）
pocket deploy --stage=dev

# Djangoの初期設定
pocket django manage migrate --stage=dev
pocket django manage collectstatic --noinput --stage=dev
pocket django manage createsuperuser --username=admin --email=admin@example.com --noinput --stage=dev
```

自動生成されたシークレット（superuserのパスワード等）は以下で確認できます。

```bash
pocket resource container secrets list --stage=dev --show-values
```

### prod環境

同じコマンドで `--stage=prod` に変えるだけです。環境・シークレットは全て別になります。

```bash
pocket resource neon store-url --stage=prod
pocket deploy --stage=prod
pocket django manage migrate --stage=prod
pocket django manage collectstatic --noinput --stage=prod
pocket django manage createsuperuser --username=admin --email=admin@example.com --noinput --stage=prod
```

!!! success "デプロイ完了"
    API GatewayのURLにアクセスして、Django Admin画面が表示されれば成功です。
    URLは `pocket deploy` の出力に表示されます。
