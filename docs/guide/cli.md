# コマンドライン (CLI)

magic-pocketは `pocket` コマンドを提供します。Python の要らない単一のバイナリです（[導入](#install)）。
全てのデプロイ関連コマンドは `--stage` オプションで対象ステージを指定します。

以下の例では dev 環境を操作する場合を示します。

---

## 導入 {#install}

`pocket` は単一のバイナリで、Python は要りません。版は Python パッケージと同じ tag（`X.Y.Z`）で、その版の GitHub Release に 4 target（`aarch64-apple-darwin` / `x86_64-unknown-linux-gnu` / `x86_64-unknown-linux-musl` / `aarch64-unknown-linux-musl`）のバイナリが添付されます。repo ルートの `install.sh` が環境に合う target を選び、sha256 を検証してから入れます。

```bash
# X.Y.Z は project の pin（magic-pocket の版）と同じ版。省略はできません（latest は入れません）
curl -fsSL https://github.com/worgue/magic-pocket/raw/main/install.sh | sh -s -- X.Y.Z
pocket --version   # pocket X.Y.Z
```

- 置き場所は `~/.local/bin/pocket`（`POCKET_INSTALL_DIR` で変更）。既存があれば版を表示してから上書きします
- target は `uname` から決めます。Linux の x86_64 は glibc があれば `gnu`、無ければ（Alpine 等）静的リンクの `musl`、aarch64 は常に `musl` です。Intel Mac 向けは配っていません
- 依存は `curl` / `tar` / `sha256sum`（または `shasum`）だけです。取得・検証に失敗すると非 0 で止まります
- **CLI の版を project の pin（`magic-pocket` / `magic-pocket-rs` の版）と揃えてください**。map / release の format version が違うとエラーで止まります（黙って食い違うことはありません）

## Python 版 CLI からの移行 {#migrate-from-python-cli}

<span id="pocket-rs"></span>
0.49 系までの CLI は Python 版（PyPI の `magic-pocket-cli`）でした。0.50 以降の CLI は、上の手順で入れる単一のバイナリだけです。コマンド名（`pocket …`）・オプション・stack 名・リソース名・state は同じなので、デプロイ済みのステージにそのまま使えます（設定が変わっていなければ stack の更新は起きません）。PyPI の `magic-pocket-cli` の 0.50 以降は、移行の案内を出して終了コード 2 で止まるだけです。

1. **0.49.0 より前の版から上げる場合**は、先に `magic-pocket-cli` を 0.49.0 にして、全ステージで `pocket migrate --stage=<stage>` を実行します（stack のタグ付けと、0.11 以前の secret の path の移設）。新しい CLI に `pocket migrate` はありません
2. Python 版を外します: `uv remove magic-pocket-cli`（project の依存に入れている場合。tool として入れているなら `uv tool uninstall magic-pocket-cli`、pip なら `pip uninstall magic-pocket-cli`）。runtime の `magic-pocket` は残します
3. [導入](#install)の手順で新しい CLI を入れます。`uv run pocket …` と書いている script・justfile・CI は `pocket …` に直します
4. 0.47〜0.49 の `pocket-rs` を使っていた場合は、コマンド名を `pocket` に読み替えます（別名はありません）。置き場所を変える環境変数は `POCKET_RS_INSTALL_DIR` から `POCKET_INSTALL_DIR` に変わりました。古い `~/.local/bin/pocket-rs` は消して構いません

Python 版から変わる点:

- `--stage` を省略し `POCKET_DEPLOY_STAGE` も無いときは、入力を求めずにエラーで止まります（`resource vpc` を除く。`--stage` を省略すると共通の `[vpc]` を使います）
- `resource … yaml-diff` は無くなりました。差があるかは `status`、描画後の template は `yaml` で確かめます
- `status` は AWS に何も書き込みません（Python 版は削除予定の managed secret を restore していました）。Lambda 関数と DSQL cluster の照会で権限不足や throttling が起きたときは、`NOEXIST` ではなくエラーで止まります
- Django の static の upload は AWS CLI を使わず、内容（S3 の ETag とローカルの MD5）で差分を決めます。AWS CLI と Django のインストールは CLI の実行には要りません
- `permissions roles` は Context を組むときに `domain` の hosted zone を引きます。該当する hosted zone が無い（または `route53:ListHostedZones` の権限が無い）と、`hosted_zone_id_override` を指定していない限りエラーで止まります

---

## POCKET_DEPLOY_STAGE 環境変数

環境変数 `POCKET_DEPLOY_STAGE` を設定すると、`--stage` オプションのデフォルト値として使用されます。

```bash
export POCKET_DEPLOY_STAGE=dev

# 以下は全て --stage=dev と同等
pocket deploy
pocket status
pocket resource s3 status
```

`--stage` を明示的に指定すると、環境変数より優先されます。

```bash
export POCKET_DEPLOY_STAGE=dev

# 環境変数を上書き
pocket deploy --stage=prod
```

`POCKET_DEPLOY_STAGE` も `--stage` も未指定の場合は、エラーで止まります。

!!! note "ランタイム用の `POCKET_STAGE` と別物です"
    Lambda 上のランタイム環境の判定には `POCKET_STAGE` という別の環境変数が使われます（[実行環境](runtime.md) を参照）。
    `POCKET_DEPLOY_STAGE` は **ローカル側でデプロイ対象を指定する用途専用** で、ローカル実行プロセスの runtime 動作には影響しません。
    これにより、ローカルで `POCKET_DEPLOY_STAGE=prod` を設定して `pocket deploy` を実行しつつ、`manage.py shell` などの runtime helper は AWS リソースを参照しない、という運用が可能です。

---

## 基本コマンド

### pocket version

版の番号だけを 1 行で出力します（`pocket --version` は `pocket X.Y.Z` の形）。

```bash
pocket version
```

### pocket deploy

全リソースをデプロイします。

```bash
pocket deploy --stage=dev
```

`pocket.toml` の設定に応じて、以下の処理が行われます。

- RDS Aurora クラスターの作成（`[rds]` 設定時）
- Secrets Managerへのシークレット登録
- S3バケットの作成と権限設定
- コンテナイメージの作成とECRへのアップロード
- CloudFormationによるLambda関連リソースの作成・更新
- CloudFormationによるCloudFront関連リソースの作成・更新
- フロントエンドのビルドとS3アップロード（`build` / `upload_dir` が設定されたルートがある場合。ビルドを実行するのは `build` のみ）

| オプション | 説明 |
|-----------|------|
| `--stage` | 対象ステージ |
| `--openpath` | デプロイ後にブラウザで開くパス |
| `--skip-frontend` | フロントエンドのビルド・アップロードをスキップ |
| `--yes`, `-y` | 確認プロンプトをスキップ（非対話実行用） |

- リソースの状態が `FAILED`（作成の失敗で rollback した stack など）か `PROGRESS`（前回の操作が進行中）のときは、そのリソースで止まります
- Lambda の image は、container の stack の更新の中で切り替わります（template の `ImageUri` が、ECR の `:<stage>` タグの image の digest を持ちます）。1 回の更新の中で、role の権限 → 環境変数 → image の順に入るので、新しいコードが起動時に要る権限・環境変数は、コードと同じ deploy で足せます。stack の更新が失敗して rollback すると、image も前のものへ戻ります（`:<stage>` タグは新しい image を指したままなので、原因を直してもう一度 deploy します）
    - **今動いているコードが新しい設定では動かない変更は、2 回に分けてください**。Lambda の設定（role の権限・環境変数・handler の `command`）は image より先に切り替わるので、同じ deploy で変えると、image が切り替わるまでの数十秒、古いコードが新しい設定で動きます
        - 要る権限・環境変数を消すとき: 先に、それを使わないコードを deploy し、次の deploy で消します
        - handler の `command` を、新しい image にしか無いものへ変えるとき: 先に、新しい command を含むコードを deploy し、次の deploy で `command` を変えます
    - rollback は、前の image が ECR に残っていることが前提です。pocket は ECR に lifecycle policy を付けません。タグの外れた image を消す lifecycle policy を自分で足している場合は、直前の deploy の image が消えない設定にしてください（消えていると rollback が失敗します）
- Django の static のアップロードと migration も行うときは [`pocket django deploy`](#pocket-django-deploy) を使います

### pocket build

現在の作業ツリーからコンテナイメージをビルドし、git commit hash（full）をタグにして
ECR へ push します。デプロイは行いません。

```bash
pocket build --stage=dev
```

- タグは `COMMIT_HASH` 環境変数があればそれを、なければ `git rev-parse HEAD` を使います
  （CI では `COMMIT_HASH=${{ github.sha }}` のように渡せます）
- commit hash とイメージ内容の一致が前提のため、作業ツリーに未コミットの変更がある
  場合はエラーになります（`--allow-dirty` で回避できますが、そのイメージの昇格は
  推奨しません）

| オプション | 説明 |
|-----------|------|
| `--stage` | 対象ステージ |
| `--allow-dirty` | 作業ツリーが dirty でもビルドする（ローカル検証用） |

- ビルドコンテキストは pocket.toml のディレクトリで、`dockerfile_path` はそこからの相対パスです
- `docker` / `depot` backend では build 前に、other-read の無いファイルを警告します（`pocket.toml` は
  エラー）。`codebuild` は source zip の作成時に mode を 0644 / 0755 にそろえます

Django の導入は不要です。Rust / axum でも同じコマンドを使います。
ビルド後は `pocket promote --stage=<stage> --commit-hash=<sha>` で反映します。
Django の static / migration 処理も必要な場合は `pocket django promote` を使います。

### pocket promote

ビルド済みのコンテナイメージへステージを向けてデプロイします（再ビルドなし）。

```bash
pocket promote --stage=stg --commit-hash=<full-sha>
```

[`pocket build`](#pocket-build) で push した `:<commit hash>` イメージに
`:<stage>` タグを付け替え、インフラ / Lambda を更新します。イメージのビルドは行いません。
指定した commit hash のイメージが ECR に存在しない場合はエラーになります（勝手にビルドしません）。

一度ビルドした同一イメージを複数ステージへ昇格させる build once 運用に使います。
詳細は「[build once と昇格](#build-once)」を参照してください。

| オプション | 説明 |
|-----------|------|
| `--stage` | 対象ステージ |
| `--commit-hash` | 昇格するイメージの git commit hash（**必須**） |
| `--openpath` | デプロイ後にブラウザで開くパス |
| `--skip-frontend` | フロントエンドのビルド・アップロードをスキップ |
| `--yes`, `-y` | 確認プロンプトをスキップ（非対話実行用） |

container の無いステージではエラーになります。

### pocket status

全リソースの状態を確認します。

```bash
pocket status --stage=dev
```

| オプション | 説明 |
|-----------|------|
| `--stage` | 対象ステージ |
| `--show-info` | 各リソースの説明と Context の JSON（secret は `****` に伏せる）も出す |

状態は `NOEXIST`（未作成）/ `REQUIRE_UPDATE`（設定と差がある）/ `PROGRESS`（作成・更新中）/ `COMPLETED` / `FAILED` のどれかです。状態の行と警告は stderr、`--show-info` の JSON と inbound の詳細は stdout に出ます。

AWS には読み取りだけで接続し、何も書き込みません。削除予定の managed secret は restore せず、まだ無いものとして扱います。Lambda 関数と DSQL cluster の照会で権限不足や throttling が起きたら、エラーで止まります。

最後に、**宣言（`pocket.toml`）に無いのに AWS に残っているリソース**を探し、見つけたら名前と消し方を警告します（残っていなければ何も出しません）。`pocket deploy` / `pocket django deploy` の最後にも同じ警告が出ます。検出するだけで、削除はしません。

| 見るもの | 見つけ方 |
|---|---|
| container の stack | 名前が `<stage>-<project>-container-<container 名>` の形で、template が container のものである stack のうち、宣言に無い container のもの |
| RDS cluster | managed な `[rds]` の宣言が無いときに、`<prefix>aurora` という cluster が在るか |
| backup plan | 宣言済みの DB に対応しない `<prefix>backup-rds` / `<prefix>backup-dsql` / `<prefix>dsql-backup`（旧形式）が在るか |

- container の stack は、stack 名と template の種類からの推定です（所有を示すタグはありません）。消す前に、警告に出た stack 名を確かめてください。
- VPC・DSQL cluster・CloudFront や inbound の stack・0.29.0 より前の形式の container stack（`<stage>-<project>-container`）は見ません。
- 調べる権限が無いときは「確認できませんでした」の警告を出して続けます（status / deploy は失敗しません）。stack の一覧（`cloudformation:ListStacks`）は deployer の権限に含まれますが、`rds:DescribeDBClusters` と `backup:ListBackupPlans` は、`[rds]` / `[dsql]` の宣言が無い project の `pocket permissions list` には出ません。警告に出た Action を deployer に足して再実行すると確認できます。

警告が出たときの対処は[リソースの撤去手順](#resource-removal)を参照してください。

### pocket destroy

ステージの全リソースを一括削除します。

```bash
pocket destroy --stage=dev
```

| オプション | 説明 |
|-----------|------|
| `--stage` | 対象ステージ |
| `--without-secrets` | pocket管理シークレットを削除せずに残す |
| `--with-state-bucket` | ステートバケットも削除 |
| `--yes`, `-y` | 確認プロンプトをスキップ |

デフォルトでpocket管理シークレット（SSM / Secrets Manager）も削除されます。
残したい場合は `--without-secrets` を指定してください。

削除は以下の順序（デプロイの逆順）で行われます:

1. CloudFront（CFNスタック + バケットポリシー）+ ACM 証明書
2. Container（CFNスタック + ECR + CodeBuild + CloudWatch Logs + secrets）
3. AWS Backup plan / selection（DSQL / RDS の cluster 削除より先。recovery point と vault は残す）
4. DSQL クラスター
5. RDS Aurora クラスター（Final Snapshot 付き）
6. VPC（CFNスタック + EFS。RDS の削除後）と CloudFront 署名鍵（`signing_key` 設定時）
7. S3 バケット
8. ステートバケット（`--with-state-bucket` 指定時のみ）

!!! note "Neon / TiDB は削除されません"
    deploy と同じく、destroy も provider の API を呼びません。不要になった Neon のブランチは
    `pocket resource neon delete` で、TiDB のクラスターは TiDB Cloud のコンソールで消してください
    （destroy の最後に案内が出ます）。

!!! note "ECR リポジトリの扱い"
    [`[container.main].ecr_name`](configuration.md#container) を明示指定している場合、
    ECR リポジトリは他ステージと共有されている可能性があるため削除されません（警告を表示してスキップ）。

!!! note "バックアップデータの扱い"
    バックアップ**データ**（recovery point）は既定では削除されず、残る場合は件数が警告表示されます。[`[backup]` の `deletable = true`](configuration.md#backup) を宣言している場合のみ、destroy 実行中に `[y/N]` で削除するか確認されます（既定 No。`--yes` による一括承認ではデータ削除は行いません）。

- 実行前に削除対象の一覧を表示し、確認を求めます。標準入力が閉じている（非対話）ときに `-y` が無ければ、何も消さずに終了します
- 途中で止まったときは、同じコマンドを再実行すると続きから進みます（削除中の stack は完了を待つだけで、削除の指示を出し直しません）
- 受信口（`[inbound.*]`）は、受信を止めてデプロイしてから 36 時間が過ぎ、queue に滞留が無いときだけ削除します。条件を満たさないと、そこで止まります（[メール受信](../inbound.md)）

### リソースの撤去手順 {#resource-removal}

`pocket.toml` の宣言を消しても、既存リソースは削除されません。deploy / destroy は
現在の宣言を対象にするため、宣言を先に消すと削除対象にも載らなくなり、課金が続きます。
リソースを撤去するときは **宣言を残して削除を完了し、その後で宣言を外します**。
CloudFront の WAF だけは順序が逆で、`[cloudfront.<name>.waf]` を消して deploy した後に
`pocket resource cloudfront-waf destroy --name <cf name>` で stack を削除します
（[設定ガイドの「WAF を外す」](configuration.md#waf_1)）。
宣言を先に外してしまったリソースのうち、container の stack・RDS cluster・backup plan は
`pocket status` と deploy の最後が検知して警告します（自動では削除しません。対処は下の
「status / deploy が残りを警告したとき」）。VPC などは検知しないので、外す前にこの手順に従ってください。

container を 1 つだけ外す場合（`main` は外す container 名、`live` は任意のステージ名の例）:

1. CloudFront の route がその container の API を参照しているときは、先に route を外して
   deploy します（参照が残っていると stack を削除できません）。
2. `[container.main]` を残したまま、`pocket resource container destroy --stage=live --container=main`
   を実行します。`--container` を付けると、その container の stack（Lambda / API Gateway / SQS /
   scheduler）・ECR repository・log group だけを消します。CodeBuild・project 共有の secret・
   他の container は残ります。その container だけの managed secret も消すときは
   `--with-secrets` を付けます。
   外部の VPC（`manage = false`）を使う最後の container だったときは、VPC の stack に付けた
   consumer タグも外します。
3. AWS 上で削除を確認した後に、`[container.main]` の宣言を外して deploy します。

消した container が VPC 内の最後の container で、RDS と VPC も使わなくなるときは、続けて
下の手順 2 以降を実行します。VPC 内の container が 1 つも無くなっても、`[rds]` / `[vpc]` は
宣言に残せます（読み込みのたびに警告が出ます。この状態の deploy は、在る RDS を今までどおり
扱い（宣言との差分があれば更新します）、RDS を新しく作ることはしません）。

RDS と VPC を使わなくなる場合:

1. `[live.rds]` / `[live.vpc]` を残し、対象 container を `use_vpc = false` にして
   deploy します（container ごと外すときは上の手順）。アプリの DB 接続先の移行も先に
   済ませてください。
2. `[backup.rds]` を宣言しているときは、RDS を消すまで宣言に残します。
   recovery point を消す必要がある場合は DB 削除前に `pocket backup cleanup --stage=live`
   を使います（`[backup] deletable = true` が必要）。保存する場合は残存課金を確認します。
3. `pocket resource rds destroy --stage=live` で RDS を削除します。RDS 用の backup plan /
   selection も一緒に削除します（recovery point・vault・サービスロールは残ります）。
   `[backup.rds]` を先に外していると backup の権限が無く、plan を消せなかった旨の警告が
   出ます。そのときは `[backup.rds]` を宣言に戻して権限を付け直し、同じコマンドを再実行するか
   （cluster が既に無くても plan を削除します）、警告に出た plan を AWS Backup で削除してください。
   最終スナップショットは残るため、その保持・削除は別途管理してください。
4. `pocket resource vpc destroy --stage=live` で VPC を削除します。
   他の consumer がある共有 VPC は削除できません。Lambda / RDS の ENI 解放には
   時間がかかり、ENI や SG が残る場合は所有元・依存関係を確認してから再実行します。
5. AWS 上で削除を確認した後に、不要な RDS / VPC / backup の宣言を外します。

撤去の後に残りうるもの（不要なら手で削除します）:

| 残るもの | 残る理由 |
|---|---|
| `ecr_name` を明示した ECR repository | 他のステージと共有している可能性があるため、削除しません |
| container の managed secret | `--with-secrets` を付けたときだけ削除します。保存先（`pocket_key_format`）が project 共有や他の container と同じときは、付けても削除しません |
| user secret（`[secrets.user]` で参照する値） | 利用者が作ったものなので削除しません |
| RDS の最終スナップショット（`<cluster>-final-<時刻>`） | 削除のたびに作成します |
| バックアップデータ（recovery point）と vault | [`[backup]`](configuration.md#backup) の説明のとおり、既定では削除しません |
| backup のサービスロール | DSQL の plan と共有するため、`pocket destroy`（ステージ全体）だけが削除します |
| CodeBuild の project・role・log group（`/aws/codebuild/<project 名>`） | container が共有するため、`--container` 付きの削除では残します |

#### status / deploy が残りを警告したとき

`pocket status` と deploy の最後に「宣言 (pocket.toml) に無い … が残っています」と出たら、
宣言を先に外したリソースが AWS に残っています。どの種類も、**宣言を戻す → 削除する →
AWS 上で削除を確認する → 宣言を外す** の順で対処します（`live` は任意のステージ名の例）。

| 警告に出たもの | 対処 |
|---|---|
| container の stack（`<stage>-<project>-container-<名前>`） | 警告に出た stack 名が自分の container のものかを確かめ、`[container.<名前>]` を宣言に戻して `pocket resource container destroy --stage=live --container=<名前>` を実行します（上の「container を 1 つだけ外す場合」と同じ） |
| RDS cluster（`<prefix>aurora`） | 元と同じ `[rds]`（と `[vpc]`）を宣言に戻して `pocket resource rds destroy --stage=live` を実行します。VPC も使わなくなるなら、続けて `pocket resource vpc destroy --stage=live`（上の「RDS と VPC を使わなくなる場合」の手順 2 以降） |
| backup plan `<prefix>backup-rds` | 元と同じ `[rds]`（と `[vpc]`。`[rds]` の読み込みに要ります）を宣言に戻して `pocket resource rds destroy --stage=live` を実行します（cluster が既に無くても plan / selection を削除します） |
| backup plan `<prefix>backup-dsql` / `<prefix>dsql-backup` | pocket のコマンドでは消せません。AWS Backup で selection → plan の順に削除します（recovery point と vault は残ります） |

「確認できませんでした (権限不足)」と出たときは、残っているかどうかを調べられていません。
警告に出た Action（`rds:DescribeDBClusters` / `backup:ListBackupPlans` など）を deployer に足して、
`pocket status` を再実行してください。

VPC は検知されません。宣言を既に外した場合は、元と同じ ref・namespace・region・識別子の宣言を復元して
削除してください。VPC 名は ref と namespace から決まり、stage 名を含みません。
`--stage` は対象設定の選択であり、VPC を stage 別に作り直す指定ではありません。

### pocket backup cleanup

ステージのバックアップデータ（AWS Backup の recovery point）を削除します。誤操作でデータを失わないため、[`[backup]` の `deletable = true`](configuration.md#backup) を宣言している場合のみ実行できます（削除する時だけ宣言するのが推奨です）。

```bash
pocket backup cleanup --stage=dev
```

| オプション | 説明 |
|-----------|------|
| `--stage` | 対象ステージ |
| `--yes`, `-y` | 確認プロンプトをスキップ |

削除対象はこの stage の pocket 管理 vault（`{stage}-{project}-{namespace}-backup`）にある、**現存する**対象 DB（dsql / managed rds）の recovery point です。plan（スケジュール）には触りません。`--vault` で利用者の vault に取ったオンデマンドバックアップは利用者の管理物とみなし削除しません。削除済み cluster の recovery point は ARN で引けないため対象外です（AWS Backup コンソールから削除してください）。

### pocket cleanup-deprecated

旧バージョンの pocket が残した、**AWS account 単位の共有リソース**を削除します。stage 単位の移行（deploy が行うもの）と違い、account 内の全 stage・全 project が共有していたものが対象なので、deploy から自動では実行されません。

```bash
pocket cleanup-deprecated --stage=dev --dry-run   # 対象の確認だけ
pocket cleanup-deprecated --stage=dev
```

| 対象 | 由来 |
|------|------|
| backup vault `pocket-backup` | 0.36 以前の共有 vault（0.37.0 で stage 単位の `{stage}-{project}-{namespace}-backup` に変更） |
| IAM role `forge-pocket-backup-role` | 0.36 以前の共有サービスロール（同 `…-backup-role` に変更） |

**同じ AWS account を使うすべての stage・project を 0.37.0 以上で deploy し終えてから**、account / region ごとに 1 回実行します（`--stage` は region の解決に使います）。

- 旧 vault・旧ロールをまだ参照している backup plan / selection が 1 つでもあれば、一覧を表示して**中止**します（その stage が未更新のまま消すと、定期バックアップが失敗し始めるため）。
- 旧 vault に recovery point が残っている場合、既定では vault を残し、すべて失効する日付を案内します（ロールは削除します）。`--delete-recovery-points` を付けた場合だけ、データごと削除します。**旧 vault は共有だったため、他 project のバックアップデータも含まれる点に注意してください。**
- IAM ロールは全 region 共通です。複数 region で pocket を使っている場合は、全 region の更新後に実行してください。
- `-y` / `--yes` で確認プロンプトを省略できます。

### pocket migrate-origin-verify

0.51 以前で deploy した stage を、[origin verify](configuration.md#origin-verify) が常に有効な版へ
上げるときに、**stage ごとに 1 回**実行します（`pocket deploy` の前）。

```bash
pocket migrate-origin-verify --stage=prod
```

- lambda route のある CloudFront のうち、origin への secret header をまだ付けていないものを探し、
  secret が無ければ作って、その CloudFront の stack だけを更新します（container には触れません）。
- 該当する CloudFront が無ければ、何も書かずに「不要」と表示して正常終了します（何度実行しても
  かまいません。CI では deploy の前に置けます）。
- 移行が要る stage では、`pocket deploy` / `pocket promote` / `pocket django deploy` /
  `pocket resource container create|update` が、何も変えずに止まってこのコマンドを案内します。
- 手順の全体と注意（pocket.toml を変える前に実行する・`external_roles` の role）は「[前の版から上げるとき](configuration.md#origin-verify-upgrade)」を参照してください。

このコマンドは移行のためのもので、後の版で削除します。

### pocket static {#pocket-static}

`versioning = "object_hash"` のルート（[設定ファイル - object_hash](configuration.md#object_hash)）の静的ファイルを、内容 hash 付きの immutable key で S3 に上げます。deploy はこのルートに触りません。

```bash
# map（path → 内容 hash）を書くだけ（upload しない）
pocket static hash generate --stage=dev

# dev 向け: map を作り直してから publish（map は commit する）
pocket static publish --stage=dev --hash-generate

# prod 向け: commit 済みの map と照合してから publish（op が host で実行）
pocket static publish --stage=prod

# 既存の平置き key から server-side copy で移行
pocket static adopt --stage=dev --hash-generate

# current の release と map の release の一致を表示
pocket static status --stage=dev

# current を切り替えずに release を上げ、後から切り替える
pocket static publish --stage=dev --map releases/v2.map --no-switch
pocket static switch --stage=dev --map releases/v2.map
pocket static status --stage=dev --map releases/v1.map --map releases/v2.map

# release が参照する object を全部消す（配信を止める操作）
pocket static purge --stage=dev --dry-run
```

| コマンド | 動作 |
|---------|------|
| `hash generate` | `sources` を hash して map を書く。S3 には触らない |
| `publish --hash-generate` | map を作り直してから publish する（dev 向け）。map が未 commit でもよい |
| `publish` | **照合モード**（prod 向け）。commit 済みの map とローカルを照合し、hash のずれ・map に無いファイル・map にあってローカルにも S3 にも無い path はエラーで止まる。map が git で未 commit か作業ツリーと差があれば拒否する（`--allow-dirty` で通す） |
| `publish --map <file>` | route の設定の map の代わりに、指定した map を使う（`--hash-generate` と併用すると、その file に map を書く）。map を版ごとに持つとき用 |
| `publish --no-switch` | object と release 表だけを上げ、`current` を読まず・書かない。配信中の release は変わらない |
| `switch --map <file>` / `switch --release <id>` | `current` を、上げ済みの release に切り替える（upload はしない）。下記「release を先に上げて、後から切り替える」 |
| `adopt` | publish と同じだが、同じ prefix の平置き key（`<route prefix>/<path>`）と内容が一致する（ETag が MD5 で一致する）ファイルは upload せず server-side copy で hashed key を作る。`deploy_hash` / `content_hash` からの移行で host から上げ直さないため |
| `purge` | release が参照する object を全部消す（`current` と release 表は残す） |
| `status` | `current` の release id とローカル map の release id の一致を表示する |
| `status --map <file>`（複数可） | `current` が、指定した map のどれと一致するかを表示する（設定の map は読まない） |

共通オプション: `--name <cloudfront 名>` / `--route <ref か path_pattern>` で対象を絞る、`--jobs`（hash / upload の並列数、既定 8）。診断メッセージは stderr に出ます。stdout は `status` の JSON だけです。

`--map` を付けたコマンドと `switch` は、対象のルートが 1 つに絞れている必要があります（`object_hash` のルートが 1 つだけなら指定不要。複数あれば `--name` / `--route` で絞る）。`--map` の相対 path は、コマンドを実行したディレクトリから解決します（pocket.toml の `map` は pocket.toml のディレクトリから）。

**publish の動作**

1. `sources` を列挙して並列に hash する（毎回すべての内容を読む）
2. map と照合する（照合モード）か、map を書く（`--hash-generate`）
3. ルートの key prefix 配下を一覧し、**無い key だけ**上げる。変更なしの再 publish は upload 0 件
4. upload は `If-None-Match: *` + `ChecksumSHA256` 付き。同じ key が先にあれば内容を照合し、違えばエラー
5. 全部上がってから release 表を書き、`current` を切り替える（publish 開始時点から `current` が変わっていれば競合として止める）。`--no-switch` のときは release 表を書いて終わり、`current` には触らない

!!! note "途中で止まっても再実行で続きから進みます"
    上げ終わった key は次回の一覧で除かれるので、初回の prod publish のように件数・容量が大きいときも、止まったら同じコマンドを再実行するだけで続きから進みます。`current` は全部上がってから切り替わるので、途中の状態が配信されることはありません。

    1 件の PutObject / CopyObject が一過性のエラー（接続の瞬断・timeout・5xx・`SlowDown`）で失敗したときは、その key だけ 1 秒・2 秒と待って最大 3 回まで試し直します（警告を出します）。3 回とも失敗したときと、一過性でないエラー（403 / 412 等）はそのまま止まります。

!!! note "既存 key の内容照合"
    `hashed = false` の source（名前に hash が無い）は、S3 に既にある key の内容を**必ず** HEAD で照合します（同じ名前で内容を変えた publish を止めるため）。`hashed = true` の key は名前に内容 hash が入っているので既定では存在確認だけで skip します。`--verify-existing` を付けると全件を照合します（件数分の HEAD が走ります）。

**release を先に上げて、後から切り替える**

同じ論理 path の中身を版ごとに差し替え、どの版を配信するかを後から選びたいとき（データの版と静的ファイルを連動して切り替える・切り戻す）は、map を版ごとに git に置き、release を先に上げておきます。

```bash
# 1. その版の sources が揃った状態で、その版の map を作って上げる (current はそのまま)
pocket static publish --stage=dev --map releases/v2.map --hash-generate --no-switch
git add releases/v2.map && git commit -m "static v2"

# 2. 配信する release を切り替える
pocket static switch --stage=dev --map releases/v2.map

# 3. 切り戻す (map が手元にあれば --map、無ければ release id)
pocket static switch --stage=dev --map releases/v1.map
pocket static switch --stage=dev --release 0123456789abcdef

# 4. current がどの map の release かを確かめる
pocket static status --stage=dev --map releases/v1.map --map releases/v2.map
```

- **publish は、その版の sources が揃った状態で、その版の map を指定します。** 照合モード（`--hash-generate` なし）はローカルにあるファイルを map と照合するので、別の版の sources を置いたまま古い版の map を publish すると「map と違う」で止まります。ローカルに無いファイルは、S3 に key があれば通ります（今までの publish と同じ）。切り替え・切り戻しは、上げ済みの release の間で `switch` を使います
- `switch` は upload をしません。**release 表と、表が参照する object が S3 に全部あること**を確かめてから `current` を書きます。release 表が無い（まだ publish していない）release と、object が無い（`purge` した後などの）release には切り替わらず、エラーで止まります（`current` は変わりません）。その release の map で publish し直してください
- `switch` も publish と同じく、`current` を読んでから書くまでの間に別の publish / switch が `current` を書いていたら、競合として止まります
- 切り替え先が今の `current` と同じ release なら、確認だけ行い、`current` は書きません（終了コード 0）。確認の間に別の publish / switch が `current` を書いていたら、このときも競合として止まります
- `--release` に渡す id は、publish / switch の表示か `status` の JSON（`maps[].release` / `current_release`）にある 16 桁の hex です。`--release` で切り替えた `current` には `map_sha256` が入りません（map が手元に無いため。配信には影響しません）
- runtime は `current` の ETag の変化で release 表を読み直すので、切り替えに deploy は要りません
- `switch` は確認プロンプトを出さず、map の git の commit 状態も見ません（上げ済みの release だけが対象のため）

`status --map` の JSON（stdout）は次の形です。一致・不一致とも終了コードは 0 で、指定した map が読めないとき（無い・形式が違う・別ルートの map）だけエラーになります。

```json
{
  "route": "web/static",
  "bucket": "my-bucket",
  "key_prefix": "static/",
  "maps": [
    { "map": "/path/to/releases/v1.map", "release": "0123456789abcdef", "entries": 120, "current": false },
    { "map": "/path/to/releases/v2.map", "release": "fedcba9876543210", "entries": 121, "current": true }
  ],
  "current_release": "fedcba9876543210",
  "published_at": "2026-12-01T00:00:00+00:00",
  "matched_map": "/path/to/releases/v2.map",
  "in_sync": true
}
```

`in_sync` は「どれかの map が `current` と一致した」、`matched_map` は一致した map（複数が同じ内容なら指定順で最初のもの、無ければ `null`）です。まだ publish されていないルートでは `current_release` / `published_at` が出ません。`--map` を付けない `status` の JSON は今までと同じ形です。

**host で実行する（prod）**

prod への publish は、op が host で実行します（CI には prod の credential を置かない。数十 GB を runner に通さない）。

- host には [`install.sh`](#install) で `pocket` を入れます（project と独立）
- `pocket.toml` のあるディレクトリで、その stage の AWS profile を使って実行します
- 上げるファイル（`sources` の `dir`）は worktree の中（git ignore でよい）に置きます。VM で生成したファイルも、host と VM の共有 mount にあれば host の `pocket` がそのまま読めます

**VM / CI で使う**

dev の publish を VM や CI で行うときも同じ `install.sh` で入れます。CI では版を project の pin から渡し、`PATH` に置き場所を足します。

```yaml
# GitHub Actions の例 (版は project の pin に合わせる)
- name: pocket を入れる
  run: |
    curl -fsSL https://github.com/worgue/magic-pocket/raw/main/install.sh | sh -s -- X.Y.Z
    echo "$HOME/.local/bin" >> "$GITHUB_PATH"
- run: pocket static publish --stage=dev
```

**移行手順（`deploy_hash` / `content_hash` から）**

`adopt` は route の `versioning` を `object_hash` に変えた pocket.toml を読みますが、deploy は要りません。**切り替え前に adopt を済ませておき、app の切り替えと pocket.toml の deploy を同じ commit で行う**と、配信と app が同時に切り替わります。

1. ルートの `versioning` を `object_hash` に変え、`sources` を宣言する（[設定ファイル](configuration.md#object_hash)）。この時点では deploy しない
2. `pocket static adopt --stage=dev --hash-generate`（平置き key と同じ内容は copy、無いものは upload）。CloudFront はまだ旧構成のままだが、hash 付きの名前の URL（`/static/img/a.<hash>.png`）は旧構成でもそのまま配信される（`deploy_hash` の hash を外す Function は `/static/` 直後の要素が git hash のときだけ働く）
3. map を commit する
4. app の URL 解決を object_hash に切り替え（[Django](django.md#object_hash) / [runtime](runtime.md#static_url)）、pocket.toml の変更と同じ commit で `pocket deploy --stage=dev`（CloudFront Function の構成が変わる）
5. prod は host で `pocket static adopt --stage=prod`（照合モード）を先に済ませてから、同じ順で deploy する
6. 平置きの旧 key は凍結して残す（更新しない）

**旧形式の URL がいつまで使えるか**は、移行元で異なります。

- `content_hash` から: 旧 URL は平置きの key（`/static/img/a.<manifest hash>.png`）をそのまま指すので、旧 key を残す限り deploy 後も配信される。開いたままの端末・ブラウザが旧 URL を持っていても切れない
- `deploy_hash` から: 旧 URL（`/static/<git hash>/img/a.png`）は hash を外す CloudFront Function が無いと解決できず、**切り替えた deploy の時点で 403 になる**（object_hash の route にはこの Function が無い）。ページを開いたままの端末は次の読み込みまで画像が取れないので、端末が止まっている時間帯に切り替えるか、切り替え後にページを再読み込みさせる

!!! warning "purge は配信を止める操作です"
    `purge` は release が参照する object を全部消します。**消してから次の publish までの間、そのルートの URL は 404** になります。`purge` → `publish` で同じ内容は同じ key に戻るので URL は変わらず、CDN とブラウザのキャッシュはそのまま使えます。`--dry-run` で件数だけ確認でき、実行には確認プロンプト（`-y` で省略）があります。一部の object が消せなかったとき（S3 の DeleteObjects は一部失敗でも HTTP 200 を返す）は、消せなかった key を列挙して終了コード 1 で止まります。原因を直して再実行すると残りが対象になります。

### pocket settings

pocket.toml を読んで、stage をマージした設定を JSON で出力します。AWS には接続しません。secret の値（`api_key` / `private_key` / `public_key` / `token_secret` / `password`）は `****` に伏せます。

```bash
pocket settings --stage=dev
```

`--stage` を省略すると `POCKET_DEPLOY_STAGE` を使います。設定に誤りがあるとエラーの場所と理由を出して終了コード 1 で止まります。

### pocket context

設定から deploy 用の値（リソース名・ARN・hosted zone ID・`DEPLOY_HASH` 等）を導出した Context を JSON で出力します。secret の値は `settings` と同じく `****` に伏せます。

```bash
pocket context --stage=dev
```

`--stage` を省略すると `POCKET_DEPLOY_STAGE` を使います。AWS には読み取りのために接続します。

- Route53 の hosted zone 一覧: `domain` を持つ cloudfront / redirect_from / apigateway の hosted zone ID を引く（`hosted_zone_id_override` を書いた箇所は引かない）
- Secrets Manager: `store = "sm"` の managed secret の ARN を引く。まだ作られていなければ warning を出して ARN を省いた Context を出す（削除予定の secret は restore してから読む）

どちらも要らない設定なら AWS の認証情報は不要です。`DEPLOY_HASH` は環境変数 → git の short hash の順に決まります。

### pocket waf

CloudFront の WAF の IP allowlist（IPSet の中身）と、レート超過として追跡中の IP を扱います。使い方は [設定ガイドの waf](configuration.md#waf) を参照してください。

```bash
pocket waf ip list --name=admin --stage=dev
pocket waf ip add self --name=admin --stage=dev
pocket waf ip add 203.0.113.0/24 --name=admin --stage=dev
pocket waf ip remove 203.0.113.0/24 --name=admin --stage=dev
pocket waf ip clear --name=admin --stage=dev     # 確認あり (--yes で省略)
pocket waf ratelimit list --name=admin --stage=dev
```

`ratelimit list` は pocket.toml の宣言ではなく、deploy 済みの WebACL の rate rule を読みます。IPSet の更新は LockToken を付けて行い、別の更新と競合したとき（`WAFOptimisticLockException`）は再試行せずにエラーで止まります（もう一度実行してください）。

### pocket permissions

deploy に要る AWS の Action と、pocket が使う IAM role の定義・名前を出力します。使い方は [AWS 権限](../permissions/aws.md#permissions-list) と [IAM role を事前に作る](../permissions/aws.md#external-roles) を参照してください。

```bash
pocket permissions list --stage=prod                  # 1 行 1 Action
pocket permissions list --stage=prod --format=json    # {"actions": [...]}
pocket permissions roles --stage=prod --account-id=123456789012
pocket permissions role-names --stage=prod
```

`role-names` は種別ごとの role 名を出し、`[container.<name>.iam] dedicated_role = true` の container があれば `lambda:<container 名>` の項目を足します。`list` と `role-names` は pocket.toml だけを読み、AWS には接続しません。`roles` は `--account-id` を省略すると `sts:GetCallerIdentity` で account を取得します。

`roles` は [`pocket context`](#pocket-context) と同じく、Context を組むときに `domain` の hosted zone を引きます。

---

## Django コマンド

CLI は Django を import しません（storage の upload 先は pocket.toml だけで決まります）。project の Python を呼ぶのは collectstatic（`manage.py collectstatic`）と、`init` の django-environ の確認（`uv` があれば `uv run python`、無ければ `python3` / `python`）だけです。S3 への upload は CLI が直接行い、AWS CLI は要りません。上げ直すかどうかは内容（S3 の ETag とローカルの MD5）で決めるので、内容が同じファイルは collectstatic で作り直されても上げ直しません。

### pocket django init

Djangoプロジェクトの初期設定ファイルを生成します。

```bash
pocket django init
```

以下のファイルが生成されます。

| ファイル | 説明 |
|---------|------|
| `pocket.toml` | デプロイ設定 |
| `pocket.Dockerfile` | Lambda用Dockerfile |
| `settings.py` | 環境変数対応に書き換え（django-environが必要） |
| `.env` | ローカル開発用の環境変数 |

`pocket.toml` / `pocket.Dockerfile` / `settings.py` が既にあるときは、上書きするかをファイルごとに確認します（既定は上書きしない）。`.env` も既にあれば上書きを確認します。

### pocket django deploy

デプロイ + マイグレーション + 静的ファイルをまとめて実行する便利コマンドです。

```bash
pocket django deploy --stage=dev
```

| オプション | 説明 |
|-----------|------|
| `--stage` | 対象ステージ |
| `--openpath` | デプロイ後にブラウザで開くパス |
| `--yes`, `-y` | 確認プロンプトをスキップ |
| `--skip-migrate` | `migrate` を実行しない（確認も出さない）。`-y` と併用可 |

!!! note "`pocket deploy` との違い"
    `pocket deploy` はインフラのデプロイのみ行います。
    `pocket django deploy` はインフラデプロイに加え、ローカルでの `collectstatic` + S3アップロード、Lambda上での `migrate` も対話形式で実行します。static の upload は Lambda の更新より先に行います（初回 deploy を除く）。

!!! tip "DB に繋がらない状態でデプロイしたいとき"
    `migrate` は Lambda 経由で実際に DB へ接続するため、DB が停止・制限中だと
    そこで失敗します。`-y` は「聞かれたことに全部 yes」なので `migrate` も走ります。
    インフラ更新だけ通したい場合は `--skip-migrate` を付けてください
    （`pocket deploy` に切り替えると `collectstatic` も行われない点に注意）。

### pocket django build

[`pocket build`](#pocket-build) の互換用の別名です。処理とオプションは同じです。

### pocket django promote

[`pocket promote`](#pocket-promote) に加え、ローカルでの `collectstatic` + S3アップロード、
Lambda 上での `migrate` も対話形式で実行します（`pocket django deploy` の昇格版）。

```bash
pocket django promote --stage=stg --commit-hash=<full-sha>
```

| オプション | 説明 |
|-----------|------|
| `--stage` | 対象ステージ |
| `--commit-hash` | 昇格するイメージの git commit hash（**必須**） |
| `--openpath` | デプロイ後にブラウザで開くパス |
| `--yes`, `-y` | 確認プロンプトをスキップ |
| `--skip-migrate` | `migrate` を実行しない（確認も出さない）。`-y` と併用可 |

### build once と昇格 {#build-once}

`pocket django deploy` は実行のたびにイメージをビルドしますが、`build` + `promote` を
使うと **一度ビルドした同一イメージを複数ステージへ再ビルドなしで昇格**できます
（build once）。

```bash
# 1. 一度だけビルド（:<full-sha> タグで push）
pocket django build --stage=dev

# 2. 同じイメージを各ステージへ昇格（再ビルドなし）
pocket django promote --stage=dev --commit-hash=<full-sha>
pocket django promote --stage=stg --commit-hash=<full-sha>
```

- **イメージはステージ非依存です。** `pocket.toml` は全ステージの設定を含んで
  イメージに入り、ステージは Lambda の `POCKET_STAGE` 環境変数で実行時に解決
  されます。`build --stage=dev` の `--stage` は ECR リポジトリ等の対象を決めるだけで、
  生成されるイメージ自体はどのステージでも動きます。
- **ステージ間で ECR リポジトリを共有するには** [`[container.main].ecr_name`](configuration.md#container)
  を設定します。デフォルトでは ECR リポジトリ名にステージ名が含まれるため、
  ステージごとに別リポジトリになり昇格が成立しません。同一 AWS アカウント内の
  ステージで同じ `ecr_name` を指定すると、昇格がタグの付け替えだけで完結します。
- **静的アセット（SPA ビルド + collectstatic）は昇格時も再ビルドされます。**
  build once の対象はコンテナイメージのみです。
- 通常の `pocket django deploy` の挙動は変わりません（commit hash タグも付きません）。
  開発ループでは従来どおり `deploy` を、リリースフローでは `build` + `promote` を
  使い分けてください。

### pocket django manage

Lambda上でDjangoマネジメントコマンドを実行します。

```bash
# マイグレーション
pocket django manage migrate --stage=dev

# 静的ファイル収集
pocket django manage collectstatic --noinput --stage=dev

# スーパーユーザー作成
pocket django manage createsuperuser --username=admin --email=admin@example.com --noinput --stage=dev
```

| オプション | 説明 |
|-----------|------|
| `--stage` | 対象ステージ |
| `--timeout-seconds` | ログ表示のタイムアウト（秒。既定 120） |

management command の handler を非同期で呼び出し、CloudWatch Logs の出力を表示します。handler が成功の印を出さないまま終わったとき・`--timeout-seconds` までに終わらなかったときは終了コード 1 で止まります。`--stage` と `--timeout-seconds` は command の後ろに書いても読みます（`--` より後ろは command にそのまま渡します）。

### pocket django resetdb

データベースの public スキーマをリセットします。
Lambda 経由で `DROP SCHEMA public CASCADE; CREATE SCHEMA public;` を実行し、全テーブルを削除します。

```bash
pocket django resetdb --stage=dev
```

| オプション | 説明 |
|-----------|------|
| `--stage` | 対象ステージ |
| `--yes`, `-y` | 確認プロンプトをスキップ |

リセット後は `pocket django manage migrate --stage=dev` でマイグレーションをやり直してください。

!!! warning "破壊的操作"
    全テーブルとデータが削除されます。本番環境での実行には十分注意してください。

### pocket django deploystatic

静的ファイルのみをデプロイします（ローカルで `collectstatic` → S3にアップロード）。

```bash
pocket django deploystatic --stage=dev
```

| オプション | 説明 |
|-----------|------|
| `--stage` | 対象ステージ |
| `--skip-collectstatic` | collectstaticをスキップしてアップロードのみ実行 |
| `--delete` | collectstatic 出力に無い S3 上のファイルを削除する |
| `--link` / `--no-link` | collectstatic に `--link` を渡す (大容量資産の複製コスト削減)。省略時は staticfiles 宣言の `link` に従う |

!!! note "`--delete` は opt-in"
    デフォルトではアップロードのみで、S3 上の既存ファイルは削除しません。
    削除すると、旧デプロイのアセットを参照中のリクエスト (キャッシュ済み HTML や
    切替前の Lambda が返すページ) や過去 commit への rollback が壊れる可能性が
    あるためです。不要ファイルの掃除をしたいときだけ `--delete` を付けてください。
    ローカルの出力先にファイルが 1 つも無いときは、S3 の object を消さずにエラーで止まります。

静的ファイルの publish を deploy / promote から切り離したい場合
(CI と資産更新で publish 経路を分ける等) は、staticfiles 宣言に
`publish = "command"` を指定します ([Django ストレージ設定](configuration.md) 参照)。

staticfiles の route が `versioning = "object_hash"`（[object_hash の staticfiles](django.md#object_hash)）のときは、deploystatic はエラーで止まります。`pocket static publish` で上げてください（`pocket django deploy` / `promote` は deploystatic を飛ばし、同じ案内を出します）。

link を常用する場合は、フラグではなく staticfiles 宣言に `link = true` を
指定してください。deploy / promote 内の collectstatic にも適用され、
link 有効時はビルド先を collectstatic 前に毎回クリアします
(非 link 実体との混在と壊れ symlink の残留を避けるため。同ドキュメント参照)。

### pocket django storage upload

ローカルのファイルをデプロイ先のS3にアップロードします。

```bash
pocket django storage upload management --stage=dev
```

| オプション | 説明 |
|-----------|------|
| `--stage` | 対象ステージ |
| `--delete` | S3側の不要ファイルを削除 |
| `--dryrun` | 実行内容を表示するのみ |

ローカル側は `filesystem`、デプロイ先は `s3` で定義されている必要があります。`<ローカル> -> s3://<bucket>/<location>` を 1 行出し、上げる・消すファイルを 1 行ずつ出します（`--dryrun` も同じ）。

??? example "使い方の例"
    `pocket.toml` でローカルとリモートのストレージを対応付けます。

    ```toml
    [general.django_fallback.storages]
    management = { store = "filesystem", location = "data/management" }
    [container.main.django.storages]
    management = { store = "s3", location = "management" }
    ```

    ローカルの `data/management/` にファイルを置き、以下でアップロードします。

    ```bash
    pocket django storage upload management --stage=dev
    ```

    リモートでも `storages['management']` で同じファイルにアクセスできます。

---

## リソースコマンド {#resource-commands}

個別リソースの状態確認や管理を行います。作成・更新・削除は `pocket deploy` / `destroy` と同じ実装を使います。

| リソース | コマンド |
|---|---|
| `vpc` | `yaml` / `status` / `create` / `update` / `destroy`（`--stage` を省略すると共通の `[vpc]` を使う） |
| `container` | `yaml` / `status` / `url`（`--openpath`）/ `create` / `update` / `destroy`（`--container` / `--with-secrets` / `-y`）/ `reload-env` / `status-env`（`--handler`）/ `secrets list`（`--show-values`）・`create-pocket-managed`・`delete-pocket-managed`。`--container` は container が 1 つなら省略可（`destroy` は別で、省略すると全 container と共有リソースを消し、付けるとその 1 つだけを消す） |
| `image` | `repo` / `uri` |
| `s3` | `context` / `status` / `create` / `destroy` |
| `rds` / `dsql` | `status` / `endpoint`（`--format text\|json`）/ `destroy` |
| `dsql` | `backup`（`--vault` / `--iam-role-arn` / `--retention-days` / `--watch`）/ `backup-status`（`--job-id` / `--watch`）/ `restore`（recovery point の ARN か `--latest`、`--yes` / `--skip-backup`。再開は `--resume --job-id`）/ `restore-status`（`--job-id`）。手順は [dsql](#dsql) と同じ |
| `neon` | `context` / `status` / `create` / `reset-database` / `branch-out`（`--base-stage`）/ `delete`（`-y`）/ `store-url`（`--key` / `--force`）/ `url`（`--live`）。API key は環境変数 `NEON_API_KEY` から読む。**実験的**（Neon の実アカウントでは確認していない。[neon](#neon)） |
| `cloudfront` | `yaml` / `context` / `status` / `create` / `update` / `destroy`（`-y`）/ `upload`（`--skip-build`）/ `prune`（`--route` / `--dry-run` / `-y`）。`--name` を省略すると全部 |
| `cloudfront-keys` | `yaml` / `status` / `destroy`（`-y`） |
| `cloudfront-waf` | `yaml` / `status` / `update`（`--dry-run`）/ `destroy`（`-y`）。`--name` を省略すると waf 宣言のある全部 |
| `inbound` | `status` / `yaml` / `reconcile` / `destroy`（`-y`）/ `copy`（`--receipt-id` / `--to-stage` / `--to-name`）/ `import`（`--manifest-key` / `--handler`）/ `redrive`（`--queue delivery\|worker` / `--limit`）。`--stage` と `--name` はサブコマンドの前に書く |

削除は確認してから行います。`vpc` / `s3` / `rds` / `dsql` の `destroy` と `container secrets delete-pocket-managed` には `-y` が無く、必ず確認します。標準入力が閉じている（非対話）ときは何も消さずに終了します。

- `inbound` は Context を組んでから受信口を選ぶので、Context の組み立てに要る照会（hosted zone など）も行います
- `inbound redrive` は、受け取りが空を返すか `--limit` に達するまで移します。`--limit` に達する前に空で終わるときは、最後に 2 秒ほど待ちます（[メール受信](../inbound.md)）
- `dsql restore` / `restore-status` で、切り替えの後に新しい cluster が `Name` タグで見つからないときは、endpoint を公開せずにエラーで止まります（`restore --resume` の再実行で続きから進みます）

### container

```bash
# Lambda環境の状態確認
pocket resource container status --stage=dev

# wsgiエンドポイントのURLを表示
pocket resource container url --stage=dev

# CloudFormation YAMLを表示
pocket resource container yaml --stage=dev

# CFNスタックの作成 / 更新（通常は pocket deploy 経由で実行）
pocket resource container create --stage=dev
pocket resource container update --stage=dev

# SSM/Secrets Manager の最新値で Lambda 環境変数を即時更新（CFNを介さない）
pocket resource container reload-env --stage=dev

# Lambda の現在の環境変数と SSM/Secrets Manager 上の宣言値の差分を表示
pocket resource container status-env --stage=dev

# リソース削除（CFNスタック + ECRリポジトリ）
pocket resource container destroy --stage=dev

# シークレットも含めて削除
pocket resource container destroy --stage=dev --with-secrets

# container を 1 つだけ削除（CodeBuild・project 共有の secret・他の container は残す）
pocket resource container destroy --stage=dev --container=main
```

#### secrets サブコマンド

```bash
# シークレットの一覧表示
pocket resource container secrets list --stage=dev

# 値も表示
pocket resource container secrets list --stage=dev --show-values

# pocket管理シークレットの作成
pocket resource container secrets create-pocket-managed --stage=dev

# pocket管理シークレットの削除
pocket resource container secrets delete-pocket-managed --stage=dev
```

### image

pocket がビルド・デプロイしたコンテナイメージの参照情報を出力します。外部ツール
（pocket と併走するデプロイ系）が pocket の内部命名を再実装せずにイメージを参照
するための導線です。stdout には値のみが出るため `$(...)` でスクリプトから使えます。

```bash
# ECR リポジトリ名（ecr_name 上書きを含め pocket.toml 準拠）
pocket resource image repo --stage=sandbox

# deploy 済み実イメージの URI（{repo_uri}@{digest}。以後の deploy でタグが動いても壊れない）
pocket resource image uri --stage=sandbox
```

toml を読まない静的導出には Python API の `pocket.naming.ecr_repo_name()` /
`pocket.naming.ecr_image_tag()` も利用できます（`ecr_name` や `prefix_template` を
上書きしている構成では引数で渡す必要があります。詳細は docstring 参照）。

### neon

!!! warning "実験的な機能です"
    Neon 対応（[設定](configuration.md#neon)）は実験的な機能です。現在 Neon を使う利用中のプロジェクトが無く、Neon の実アカウントでの動作確認を継続していません。`pocket resource neon` のコマンドは、予告なく変更・廃止することがあります。

`pocket resource neon` のコマンド（`context` を除く）は、Neon の API キーを環境変数
`NEON_API_KEY` から読みます。`.env` は読みません。API キーを読むのはこのコマンド群だけです。

```bash
export NEON_API_KEY=...

# Neon ブランチの状態確認
pocket resource neon status --stage=dev

# コンテキスト（テンプレートに渡される変数）を表示
pocket resource neon context --stage=dev

# ブランチの作成（通常は store-url が行う）
pocket resource neon create --stage=dev

# データベースの削除 + 再作成
pocket resource neon reset-database --stage=dev

# 別ステージのブランチから分岐して作成
pocket resource neon branch-out --stage=feature1 --base-stage=dev

# ブランチの削除
# (root branch は Neon 仕様で単体削除できないため、project 内に他の branch が
#  なければ再確認のうえ project ごと削除。他の branch が残る場合はエラーで中断)
pocket resource neon delete --stage=dev

# branch / role / database を用意し、DATABASE_URL を user secret に保存
# （deploy の前に、Neon の API キーがある場所で実行する。既存があれば --force で上書き）
pocket resource neon store-url --stage=dev
```

`store-url` は保存前に、解決した接続先を表示します（pocket.toml の意図と目視照合
できます）。この実行で branch を新規作成した場合（= 空の branch に接続する）は
警告が添えられるため、既存データへ接続するつもりで意図しない branch 名を焼いた
ことに気づけます:

```
stage=dev → project=dev-myapp → branch=main → endpoint=ep-misty-cherry-xxxx.ap-southeast-1.aws.neon.tech
Neon URL を DATABASE_URL (/dev-myapp-pocket-user/neon_database_url) に保存しました。
```

### dsql

```bash
# DSQL クラスターの状態確認
pocket resource dsql status --stage=dev

# 接続情報の表示（endpoint, region, port）
pocket resource dsql endpoint --stage=dev

# 機械可読な JSON で stdout に出力（スクリプト / CI 向け。クラスター不在時は exit 1）
pocket resource dsql endpoint --stage=dev --format=json
# => {"endpoint": "xxxxx.dsql.ap-northeast-1.on.aws", "region": "ap-northeast-1", "port": 5432}

# オンデマンドバックアップの開始（AWS Backup。DSQL に組み込みの自動バックアップは
# 無いため、これが唯一のバックアップ手段。--watch で完了まで待機）
# 前提リソース（stage 単位の vault "{stage}-{project}-{namespace}-backup" と
# サービスロール "…-backup-role"）は初回実行時に冪等に自動作成される
pocket resource dsql backup --stage=dev
pocket resource dsql backup --stage=dev --watch

# 既存の vault・サービスロールを使う場合や保持日数の指定（指定したものは存在確認しない）
pocket resource dsql backup --stage=dev --vault=my-vault \
  --iam-role-arn=arn:aws:iam::123456789012:role/my-backup-role --retention-days=35

# 明示的に無期限で残す（pocket からは削除できなくなるため警告が出る）
pocket resource dsql backup --stage=dev --retention-days=0

# バックアップ job の状態確認（--job-id 省略時はこのクラスターの最新 job。
# --watch で終端状態まで待機。aws CLI 直接でも可:
#   aws backup describe-backup-job --backup-job-id <id> --region <region>）
pocket resource dsql backup-status --stage=dev
pocket resource dsql backup-status --stage=dev --job-id=<id> --watch

# バックアップからの復元（新しいクラスターを作成して現用に切り替える）
# 復元前に現用クラスターのバックアップを取るか確認する（--skip-backup で省略、
# --yes で自動承認）。restore job の完了まで待機する
pocket resource dsql restore --stage=dev --latest
pocket resource dsql restore --stage=dev <recovery-point-arn>

# restore job の状態確認（読むだけで、切り替えはしない）。完了していれば復元先の
# cluster と、それが現用かどうかを表示する。進行中でも待たずに終わる
pocket resource dsql restore-status --stage=dev --job-id=<id>

# 待機が中断された復元を再開する（新しい job は始めず、job の完了を待って切り替え、
# endpoint を公開する。冪等）。現用と違う cluster へ切り替えるときは、現用と切り替え先を
# 表示して確認する（既定は No、--yes で省略）。現用の backup は取らない
# （最初の restore で取っている。取り直したい場合は先に backup を実行する）
pocket resource dsql restore --stage=dev --resume --job-id=<id>

# クラスターの削除（確認プロンプト付き）
pocket resource dsql destroy --stage=dev
```

!!! info "オンデマンドバックアップの保持日数"
    `--retention-days` を省略した場合の保持日数は **`[backup.dsql]` の最長階層（monthly）の `delete_after_days`（既定 1095 日 = 3 年）→ 宣言が無ければ 1095 日** の順で決まります。解決結果は実行時に `Retention: 1095 days (from [backup.dsql] monthly)` のように表示されます。復元前に取られる現用クラスターのバックアップも同じ解決を通ります。

    保持日数を渡さないと AWS Backup の recovery point は**無期限**に残ります。pocket がバックアップ**データ**を削除するのは `[backup]` の `deletable = true` 宣言 + 明示確認の経路だけのため（[設定ファイル](configuration.md)の「backup」節を参照）、無期限の recovery point は放置すると残り続けます。既定で失効日を付けているのはこのためです。

    意図して無期限にする場合は `--retention-days=0` を明示してください（警告を出したうえで `Lifecycle` を付けずに実行します）。

!!! info "定期バックアップの job が一覧に出るまでのラグ"
    `[backup.dsql]` の plan 由来の job は、スケジュール時刻を過ぎても `backup-status`（AWS Backup の `ListBackupJobs`）やコンソールの一覧にすぐには現れません。実測で **30 分ほど遅れて** `CREATED` として見え始めた例があります（`CreationDate` はスケジュール時刻のまま）。

    さらに AWS Backup は指定時刻ちょうどではなく start window 内で開始するため、**一覧に出ない = 実行されなかった、ではありません**。定期実行の確認は時間に余裕を持って行ってください。

!!! warning "復元後は deploy が必要です"
    復元は常に**新しいクラスター**を作成します（AWS Backup は既存クラスターを上書きしません）。`restore` は Name タグの付け替えと SSM の endpoint 更新まで行います。Lambda の `dsql:DbConnectAdmin` は Name タグで対象を絞っているため付け替えと同時に新クラスターへ移りますが、**Lambda の `POCKET_DSQL_ENDPOINT` は CloudFormation 管理**のため、`pocket deploy` を実行するまでアプリは旧クラスターに書き込み続けます。

    旧クラスターは削除しません（復元結果が期待どおりでなかったときの戻り先）。Name タグを `<tag_name>-replaced-<identifier>` へ退避するだけなので、**明示的に削除するまで課金され続けます**。

    マルチリージョンクラスターの復元には witness / peer リージョンの指定が必要で、pocket は対応していません（AWS Backup のコンソールまたは CLI を使用してください）。

### rds

```bash
# RDS Aurora クラスターの状態確認
pocket resource rds status --stage=dev

# 接続情報の表示（endpoint, port, database, username）
pocket resource rds endpoint --stage=dev

# 機械可読な JSON で stdout に出力（スクリプト / CI 向け。クラスター不在時は exit 1）
pocket resource rds endpoint --stage=dev --format=json

# クラスターの削除（確認プロンプト付き、Final Snapshot 作成。RDS 用の backup plan / selection も削除）
pocket resource rds destroy --stage=dev
```

### s3

```bash
# S3バケットの状態確認
pocket resource s3 status --stage=dev

# コンテキストを表示
pocket resource s3 context --stage=dev

# バケットの作成（通常は pocket deploy 経由で実行）
pocket resource s3 create --stage=dev

# S3バケットを中身ごと削除
pocket resource s3 destroy --stage=dev
```

### cloudfront

```bash
# CloudFrontの状態確認
pocket resource cloudfront status --stage=dev

# CloudFormation YAMLを表示
pocket resource cloudfront yaml --stage=dev

# コンテキスト（テンプレートに渡される変数）を表示
pocket resource cloudfront context --stage=dev

# 特定のディストリビューションのみ
pocket resource cloudfront yaml --stage=dev --name=main

# CFNスタックの作成 / 更新 / 削除（通常は pocket deploy / destroy 経由で実行）
pocket resource cloudfront create --stage=dev
pocket resource cloudfront update --stage=dev
pocket resource cloudfront destroy --stage=dev

# フロントエンドのビルド・S3アップロード・キャッシュ無効化
pocket resource cloudfront upload --stage=dev

# ビルドをスキップしてアップロードのみ
pocket resource cloudfront upload --stage=dev --skip-build

# 特定のディストリビューションのみ
pocket resource cloudfront upload --stage=dev --name=main

# ローカルの成果物に無い S3 key（旧版）を一覧して削除（確認プロンプトあり）
pocket resource cloudfront prune --stage=dev

# 削除せず一覧だけ / 特定の route だけ / 確認をスキップ
pocket resource cloudfront prune --stage=dev --dry-run
pocket resource cloudfront prune --stage=dev --route="/v2/_app/immutable/*"
pocket resource cloudfront prune --stage=dev -y
```

`upload` は `build` / `upload_dir` が設定されたルートに対して、ビルド（`build` のルートのみ）→ S3アップロード → CloudFrontキャッシュ無効化を実行します。
`pocket deploy` 実行時にも自動的に呼ばれます（`--skip-frontend` で抑制可能）。

アップロードは**差分のみ**です。S3 上のオブジェクトと内容が一致するファイルはスキップされるため、数千ファイル規模のアセットを `upload_dir` に置いても deploy 時間は伸びません（判定は ETag。詳細は [routes](configuration.md#routes) を参照）。
キャッシュ無効化も**変更があったルートの `path_pattern` に限定**され、変更が無ければ invalidation 自体を発行しません。

`prune` は `build` / `upload_dir` が設定されたルートの S3 prefix 配下で、**ローカルの成果物に無い key（旧版）**を一覧し、確認のうえ削除します。`versioning = "content_hash"` のルートは deploy で旧版を消さない（`delete_stale` の既定）ため、その掃除に使います（[routes](configuration.md#routes) の note を参照）。ビルドは実行しないので、`upload_dir` を最新のビルドにしてから実行してください（`upload --skip-build` と同じ前提）。`--route` で `path_pattern` を指定して 1 ルートに絞れます。

### cloudfront_keys

CloudFront 署名付き URL 用の鍵リソースを管理します。`signing_key` が設定されたディストリビューションのみ対象です。

```bash
# CloudFormation YAMLを表示
pocket resource cloudfront-keys yaml --stage=dev

# 状態確認
pocket resource cloudfront-keys status --stage=dev

# 鍵リソースの削除
pocket resource cloudfront-keys destroy --stage=dev

# 特定のディストリビューションのみ
pocket resource cloudfront-keys yaml --stage=dev --name=media
```

### cloudfront_waf

CloudFront にアタッチする WAFv2 (IP allowlist / レートリミット) リソースを管理します。`waf` が設定されたディストリビューションのみ対象です。IPSet の中身の更新は `pocket waf ip ...`、レート超過として追跡中の IP の表示は `pocket waf ratelimit list` で行います（[`pocket waf`](#pocket-waf)・[設定ガイドの waf](configuration.md#waf) 参照）。

```bash
# 状態確認
pocket resource cloudfront-waf status --stage=dev

# CloudFormation YAMLを表示
pocket resource cloudfront-waf yaml --stage=dev

# pocket.toml の WAF の宣言だけを反映する（--dry-run は差分の表示だけ）
pocket resource cloudfront-waf update --stage=dev --dry-run
pocket resource cloudfront-waf update --stage=dev

# WAFリソースの削除（waf 宣言が残っている cloudfront の全部）
pocket resource cloudfront-waf destroy --stage=dev

# cloudfront 名を指定して削除（pocket.toml の waf 宣言を消した後でも使える）
pocket resource cloudfront-waf destroy --stage=dev --name=web
```

`update` は、`[cloudfront.<name>.waf]` の宣言の全体（`allow_rules` / `rate_limits` /
`managed_rule_groups` / `enable_ip_set`）を WAF の stack に反映します。Lambda・CloudFront・S3 には
触れません。`allow_rules` のトークンを切り替える手順は
[設定ガイドの「トークンの切り替え」](configuration.md#waf-token-rotation) を参照してください。

- 反映の前に、deploy 済みの template との行の差分と、作る・消す secret の名前を表示します（確認の
  質問はしません）。secret の値は表示しません。`--dry-run` は、表示だけで終わります
- `allow_rules` の `header` に足した secret は、無いときだけ作ります。宣言から外した secret は、
  WAF の更新が済んだ後に消します（他の cloudfront の WAF がまだ使っている値は残します）。
  WAF の `header` 以外の secret には触れません
- WAF の stack がまだ無いとき・更新中・失敗した状態のときは、どの対象にも書かずに止まります。最初の
  作成は `pocket deploy` で行ってください（WebACL を CloudFront に付けるのは deploy です）
- 更新に失敗したときは、宣言から外した secret を消しません。原因を直して、同じコマンドを再実行できます

WAF を外すときは、先に `[cloudfront.<name>.waf]` を消して deploy し、その後で `--name` を付けて
`destroy` を実行します（[設定ガイドの「WAF を外す」](configuration.md#waf_1) 参照）。WebACL が
CloudFront に紐付いたままのときは、案内を出して何も消さずに止まります。stack が既に無ければ
`already deleted` と表示して正常終了します。

### vpc

```bash
# VPCの状態確認
pocket resource vpc status

# CloudFormation YAMLを表示
pocket resource vpc yaml

# CFNスタックの作成 / 更新（通常は pocket deploy 経由で実行）
pocket resource vpc create
pocket resource vpc update

# VPCを削除（CFNスタック + EFS）
pocket resource vpc destroy
```

各 VPC サブコマンドは `--stage=<stage>`（または `POCKET_DEPLOY_STAGE`）を受け取り、
`[<stage>.vpc]` を共通設定にマージします。省略時は従来どおり共通の `[vpc]` を使用します。
container が VPC を使わなくなった後でも、VPC 宣言があれば操作できます。

削除前に VPC 内のスタック外 ENI（ID・種別・状態・説明）と SG を表示し、残っていれば
削除を中断します。スタック自身の NAT Gateway / EFS の ENI と SG は除外します。
consumer タグだけでは分からない、VPC 離脱後の Lambda ENI・孤立 SG も対象です。
`available` や名前だけを根拠に削除せず、所有元と他の利用者を確認してください。
[Lambda の ENI 解放条件](https://docs.aws.amazon.com/ja_jp/lambda/latest/dg/configuration-vpc.html)
には、他の関数・公開済みバージョンによる共有や実行ロールの権限も関係します。

VPC と RDS の削除待機は各段階で最大30分です。タイムアウトしても AWS 側の処理を
取り消しません。同じ destroy コマンドを再実行すると、削除中なら待機を再開します。
CloudFormation の `DELETE_FAILED` では失敗リソースと理由を表示します。依存を解消して
再実行すると残りのリソースの削除を再試行します。検査対象外の依存（VPC Peering 等）や
検査後に発生した依存は CloudFormation の失敗理由で確認してください。

!!! note "VPCコマンド"
    VPC は `pocket.toml` の `[vpc]` セクションから自動的に読み込まれます。
    外部 VPC（`manage = false`）の場合、`create` / `update` / `destroy` は実行できません。
    consumer がいる managed VPC は削除できません。

---

## CloudFormation テンプレートの確認

各リソースの `yaml` サブコマンドで、デプロイ時に使われる CloudFormation テンプレートを標準出力で確認できます。
AWS にアクセスせずにテンプレートの内容を確認したい場合に便利です。

```bash
# container（Lambda関連）
pocket resource container yaml --stage=dev

# cloudfront
pocket resource cloudfront yaml --stage=dev

# cloudfront_keys（署名付きURL用鍵）
pocket resource cloudfront-keys yaml --stage=dev

# vpc
pocket resource vpc yaml
```

デプロイ済みの stack と差があるかは `pocket status`（`REQUIRE_UPDATE`）で確認します。
