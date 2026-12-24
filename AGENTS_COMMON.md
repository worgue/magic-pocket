# AGENTS_COMMON.md

このリポジトリで作業する coding agent (Claude Code / Codex 等) 共通の指示書です。
agent 非依存の指示はすべてここに書きます (Claude / Codex 固有の記述のみ CLAUDE.md / CODEX.md)。

## 言語設定
**このプロジェクトは日本語が基準です。エージェントとのやり取りは日本語で行ってください。**
コメント、ドキュメント、コミットメッセージなど、すべて日本語で記述してください。
コミットメッセージは gitmoji + 日本語で書く: `:{gitmoji}: {日本語の要約}` (例: `:sparkles: 〜を追加` / `:bug: 〜を修正` / `:memo: 〜を追記`)

## ファイルフォーマット
- 文字エンコーディング: UTF-8
- すべてのファイルは改行（LF）で終わる
- 行末の空白は削除する

## シェル実行の罠

- **op に host で実行してもらう複数行のコマンドは、貼り付け用の code block で出さず
  script ファイルで渡す**。repo root の `op-scripts/` に置き (`.gitignore` で除外済み)、
  host から見える絶対 path (`git worktree list` が出す worktree の path +
  `op-scripts/<名前>.sh`) を 1 行で伝える。端末への貼り付けは行頭に字下げが入って heredoc の
  終端が効かず、host の zsh では変数が語に分かれないので、複数行はそのままでは動かない
  ことが多い。渡す前に `bash -n` で構文を確かめ、用が済んだら消す。1 行で済むコマンドは
  code block でよい

## secret の取り扱い

- API キーなどの secret は AWS SSM Parameter Store に `SecureString` で置く
  (`aws ssm put-parameter --type SecureString` / `aws ssm get-parameter --with-decryption`)

## 公開リポジトリに書いてよい語彙

このリポジトリは公開されている。tracked ファイル (docs / コード / テスト / example の
`pocket.toml` / workflow のコメントを含む) に、**法人名・個人名・社内ツール名・内部 URL /
ARN・実ドメイン・メールアドレス**を書かないこと。pre-push の gitleaks (scan-leaks) が
denylist で検出して push を止める (push する差分の commit を全部走査するので、未 push の
commit に混ぜた場合は commit の書き直しが要る)。

- docs / tests の例に組織名や namespace が要るときは `platform` / `myorg` のような中立語を使う
- example の `pocket.toml` で実値が要る項目 (domain / email / `[iam] namespace` 等) は
  placeholder で commit し、deploy 前に書き戻す (書き戻しは commit しない)
- `git add` はパスを明示する (`-A` で書き戻し済みの実値を巻き込んだ事故あり)
- GitHub の organization 名を含む URL (`github.com/<org>/magic-pocket` 等) は許容されている
- kadai の課題番号 (`KN1234`) は内部トラッカーの ID なので、CHANGELOG / docs / GitHub Release など
  公開物には書かない (読者に意味が通らない)。コミットメッセージへの記載は可

## Python

### 開発環境の Python

配布パッケージ (`magic-pocket`) の `requires-python` は `>=3.10` ですが、
**開発環境 (`dev` group) は Python 3.11 以上**です (`pyproject.toml` の
`[tool.uv.dependency-groups] dev = { requires-python = ">=3.11" }`)。3.10 で
`uv sync --all-groups` すると dev group の一部が入らず、pre-commit / pytest が動きません。

理由: dev group 専用の依存 (pre-commit → virtualenv → filelock) で、脆弱性の修正版が
Python 3.11 以上専用のものがあり、3.10 を含めたままだと lock に脆弱な版が残って
Dependabot alert が消えないため。配布側の対応 Python は変えずに dev group だけ上げています。
同種の alert (dev 専用依存で修正版の Python 要件が配布側より新しい) が出たときも同じ方法で対処します。

### コード品質

**重要**: uvによるパッケージ管理は以下の方法を厳守してください。

- `uv add <package>`: パッケージを追加
- `uv remove <package>`: パッケージを削除
- `uv sync --all-groups`: 依存関係を同期

**重要**: Pythonファイル（.py）を編集・作成した後は、必ず以下のチェックを実行してください。

1. **フォーマット**: `uv run ruff format` でコードを整形
2. **リントチェック**: `uv run ruff check` でエラーを検出
3. **typeチェック**: `uv run pyright` で型エラーを検出
4. **エラー修正**: エラーが検出された場合は、エラー内容を報告し、修正すること

**重要**:

- Ruffエラーを無視する設定（`# noqa`, `# ruff: noqa`, `pyproject.toml`でのignore設定など）は、勝手に追加してはいけない
- エラーを無視する必要がある場合は、必ずユーザーに報告して判断を委ねること
- エラーを残したままタスクを完了しないこと

```bash
# 1. フォーマット実行（Pythonファイル編集後は必須）
uv run ruff format .

# 2. リントチェック（エラー検出）
uv run ruff check .

# 特定のファイルのみチェック
uv run ruff check <file_path>

# 3. typeチェック（型エラー検出）
uv run pyright
```

### 型チェックのガイドライン

- **型エラーの解決方法**: `typing.cast()` は使用せず、ユーザーに確認したうえで、型アノテーション + `# type: ignore` で対処してください。
- **理由**:
  - `cast()` よりもシンプルで読みやすい
  - 実行時のオーバーヘッドがない（インポート不要）
  - 意図が明確（型チェッカーの判断が厳しすぎる場合の無視）
- **例**:
  ```python
  # 良い例
  result: tuple[int] = cursor.fetchone()  # type: ignore
  count = result[0]

  # 避ける例
  result = cast(tuple[int], cursor.fetchone())
  count = result[0]
  ```

- **boto3 client を引数で受け取るとき**: `mypy-boto3-*` の client 型を注釈する (`def read(client: S3Client, ...)`、import は `if TYPE_CHECKING:` 内)。deploy 権限の同期テスト (`tests/test_permissions_sync.py`) が型注釈で runtime (`pocket/`) の呼び出しを追跡しており、注釈の無い client 引数はテストで落ちる。新しい service は `pyproject.toml` の `boto3-stubs-lite` の extras に足す
- **CLI (Rust) から AWS の API を呼ぶとき**: 同じテストが `crates/pocket-cli/src` の `.send()` /
  `.into_paginator()` を走査し、呼ぶ API が `pocket/permissions.py` に無いと落ちる。
  `client.operation()...send()` の形で書く (builder を変数に入れるなら同じ関数の `let`)。
  AWS でない `.send()` (reqwest) と、署名した HTTP で呼ぶ API は、テストの表
  (`_RUST_NON_AWS_SENDS` / `_RUST_SIGNED_HTTP`) に足す

### Pythonの制約事項

- except Exception は絶対に使用してはいけません。他にも曖昧な例外キャッチは避け、特定の例外をキャッチしてください。出来ない場合、raiseでプログラムが止まって構いません。
- 例外は重要な情報を含むので、無理にexceptしないでください。以下の様な、単にエラーメッセージを表示してsys.exit(1)するだけの例外処理は作らず自然に失敗させて問題ありません。
  ```python
  except mysql.connector.Error as e:
      print(f"MySQLエラー: {e}", file=sys.stderr)
      sys.exit(1)
  ```
- **sys.pathへの動的追加禁止**: `sys.path.append()`や`sys.path.insert()`でパスを動的に追加してはならない。パッケージ構造とインストールで解決すること。
- **インポートはファイル先頭で行う**: すべてのimport文はファイルの先頭に配置する。関数内での遅延インポートが必要な場合は、事前に確認すること。

### Pythonの推奨事項

- 引数を取るPythonスクリプトには、Clickライブラリを使用してください。argparseは使用しないでください。
- 続けて5行以上の情報をprintする場合、print()を何度も呼ばず、print_xxx()関数を作成してまとめてください。4行以下なら分ける必要はありません。print_xxx()関数はファイルの最後にまとめて配置してください。xxxには、表示内容が分かる名前を入れてください。長くても構いません。

### パッケージ構成と依存方針

このリポジトリは Python の runtime パッケージ + Rust の CLI / runtime lib の構成です。依存を追加・移設する際は、どれに属する変更かを必ず意識してください。

- **`magic-pocket` (runtime, リポジトリルート)**: Lambda ランタイムに同梱される。全ユーザーの Lambda にバンドルされるため、**依存は最小限に保つ**こと。新規の実行時依存を安易に追加しない。
- **`magic-pocket-cli-rs` (`crates/pocket-cli/`、bin `pocket`)**: CLI。新機能・不具合修正はここだけに入れる
  (Python 版 CLI は 0.49 系で廃止した。コメントの「Python 版」はそれを指す)。
  Rust lib (`crates/pocket-rs`) には CLI 用の依存を足さない (runtime の依存を増やさない)。
- **`magic-pocket-rs` (`crates/pocket-rs/`)**: Rust の runtime lib (利用側の Lambda に入る)。
- **CloudFormation template (`crates/pocket-cli/templates/cloudformation/`)**:
  `crates/pocket-cli/src/stack/` が描画する。stack の `pocket:template_hash` タグは描画後のテキストの hash
  なので、**コメント 1 文字の変更でも全利用者の stack が REQUIRE_UPDATE になる** (template の中の
  `pocket_cli/…` という古い path のコメントも、このため直していない)。
  期待値は `tests/data/template_vectors` に固定している (Python 版 CLI の出力を引き継いだもの)。
  template や template に渡す変数を意図して変えたら `just vectors` で期待値を書き直し、差分を review して
  `just cargo test -p magic-pocket-cli-rs` を green にする。書き直すのは manifest の
  `stacks`・template のテキスト・`*.input.json`・`roles.json` で、manifest の入力側
  (`input` / `stage` / `context` / `external` / `stack_external`) と `documents.json` は手で書く
  (新しい入力は入力側だけの manifest.json を置いて `just vectors`)
- **`magic-pocket-settings` (`crates/pocket-settings/`)**: pocket.toml の設定モデルの Rust 版
  (runtime lib と CLI の両方が使う)。Python の `pocket.settings` との一致は共有 test vector で固定している。
  **Python の設定モデル (`pocket/settings.py` 等) を変えたら `just vectors` で
  `tests/data/settings_vectors` / `tests/data/toml_errors/*.expected.json` を作り直し、Rust 側を直して
  `tests/test_settings_vectors.py` と `just cargo test -p magic-pocket-settings` を両方 green にする**。
  新しい field には既定でない値を与える fixture (`tests/data/toml_vectors/`) を、新しい検証には
  1 ファイル 1 欠陥の fixture (`tests/data/toml_errors/`) を足す (カバレッジ検査が field の不足を落とす)。
  example の pocket.toml に実値を書き戻したまま `just vectors` を回すと vector に実値が入るので、
  書き戻しを戻してから回す
- **permissions の表 (`pocket/permissions.py` と `crates/pocket-cli/src/permissions.rs`)**: 表・判定を変えたら
  両方を直し、`just vectors` で `tests/data/permissions_vectors` を作り直す (`groups` / `list` / `role-names` は
  runtime から、`roles` は CLI から書かれる)。`tests/test_permissions_vectors.py` と
  `just cargo test -p magic-pocket-cli-rs` を両方 green にする

runtime の公開 API (例: 外部 provisioner から import 共有させる `pocket.provisioning`) に HTTP が要るときは、**`requests` ではなく stdlib `urllib` で書く**（`pocket.provisioning.neon` はこの方針で実装済み）。やむを得ず runtime に依存を足す判断が要る場合は、**ユーザーに確認**してください。

### 設定 (pocket.toml) を追加するときの方針

**ステージ名に意味を持たせないこと。** 「`prod` のときだけデフォルトを安全側にする」といった分岐を実装しないでください。ステージ名は `general.stages` に書かれた任意の文字列で、プロジェクトによって `prod` / `production` / `live` と揺れます。特定の名前を特別扱いすると、命名が違うだけで安全側のデフォルトが効かなくなり、**効いていないことに気づけない**ぶん無設定より危険になりえます。現状このリポジトリにステージ名依存の分岐は 1 つもありません（`__none__` センチネル判定や data のキー参照は該当しません）。

判断は次の 2 択に落とします。

- **全ステージで安全側にすべき** → ステージで分けず、デフォルト自体を変える（例: `[rds.backup]` の `retention_days` は AWS 既定の 1 日ではなく 7 日）
- **ステージによって変えたい** → デフォルトは共通のまま。利用者がステージ上書き（`[prod.dsql]` 等）で明示する。docs にその書き方を示す

「prod だけ特別扱い」という中間案は採りません。

## Rust のビルド (開発用 VM のメモリ上限)

forge の VM (コンテナ) はメモリの上限が約 4GB で、超えても OOM kill されず、reclaim と swap で
**エラーを出さないまま進まなくなる** (VM ごと固まり、session が切れる)。`free` は空きを大きく
見せるので当てにならない。上限は `/sys/fs/cgroup/memory.high`、到達の回数は
`/sys/fs/cgroup/memory.events` の `high` で見る。

- **ビルドを伴う cargo (`build` / `test` / `clippy` / `check` / `run`) は just のレシピ経由で回す
  (`just test` / `just lint-rust` / `just vectors`、個別の実行は `just cargo <引数>`)。素の `cargo` を
  撃たない**。レシピは VM の中で、1 本ずつ、メモリの上限と実行時間の上限つきで cargo を起動する
  (`scripts/vm-cargo.sh`)。別の cargo が走っていたら、終わるまで待つ (待ちの表示が出たら、止めずに
  待つ)。素の cargo はこれを通らず、フルビルドが重なると VM が固まる。`cargo fmt` / `cargo add` /
  `cargo tree` などビルドを伴わないものは素でよい
- **レシピの cargo のメモリの上限は既定 3072M**。超えると exit 137 で止まり、理由と次の手が出る
  (コンパイルエラーではない)。依存を全部作り直すビルドは、並列 2 だと超えうるので
  `CARGO_BUILD_JOBS=1` を付けて回す。コンテナの空きが足りないと、レシピは起動の前に rust-analyzer を
  止め、それでも足りなければ `forge-resources` で上限を借りる。**借りられずに exit 2 で終わったら、
  判定や上限を外して回さず、表示された理由を添えて人に報告する**
- **ビルドを伴う just のレシピの実行中は、LSP ツールを呼ばない**。rust-analyzer は本体で 2GB 級を使い、
  ビルドと重なると VM が固まる。実行中に起動した分は、レシピからは止められない。
  cargo が進まないときは、rust-analyzer の配下に `cargo check` が居て `target/` のロックを握って
  いないかを見る (`pgrep -x rust-analyzer | xargs -rn1 pgrep -a -P`。居れば `pkill -x rust-analyzer` で
  止め、`cargo check` が残っていないことを `pgrep -af '[c]argo check'` で確かめる)。VM を作り直すと
  rust-analyzer は消えるので、`just install-tools` で入れ直す
- **root の `Cargo.toml` の `[profile.dev]` と `.cargo/config.toml` の `jobs = 2` は外さない**
  (依存の debuginfo を切ってリンクのメモリと `target/` を減らし、重い crate の同時コンパイルを
  2 個までにする)。CI は `CARGO_BUILD_JOBS: default` で並列数の上限を外している
- **aws-sdk-* を足すときは rustc の最大メモリを測る** (2GB を大きく超えるなら足さない。使う API が
  少なければ、署名した HTTP で呼ぶ = `crates/pocket-cli/src/ec2.rs` と `deploy/upload.rs` の
  CloudFront の invalidation)。
  実測 (dev profile、rustc 1 個の最大 RSS。2026-12-01): ssm 2.3GB / rds 2.0GB / CLI 本体 1.7GB /
  iam 1.6GB / s3・lambda・cloudwatchlogs・backup 1.5GB / sesv2・cloudformation 1.2GB / wafv2 1.1GB。
  CLI の test target (`cargo test` が作る、テスト込みの CLI 本体) は 2.0GB (2026-12-02)。
  **CLI のテストを大きく足したら測り直す** (`/proc/<pid>/status` の `VmHWM`)。2GB を大きく超えるなら、
  テストを別の test target (`crates/pocket-cli/tests/`) に分けることを検討する
- 依存が全部作り直しになる操作 (profile や feature の変更、別の target dir) を試すときも、
  `just cargo <引数>` で回す (上限を超えたら固まらずに止まる)。`target/` の作り直しは
  `just target-gc` (メモリの上限・最大メモリ・フルビルドの時間を表示する)。target-gc のフルビルドは
  並列 1 (`-j 1`) で回す (2GB 級の rustc が重なると VM の上限に届くため。root で 10 分ほど)。
  表示される scope の最大メモリ (`memory.peak`) は file cache を含み、上限近くまで増えるので、
  余裕はこの値ではなく rustc の RSS (`/proc/<pid>/status` の `VmHWM`) か scope の `memory.stat` の
  `anon` で見る (2026-12-01 の root: 並列 1 で anon 最大 2.2GB、並列 2 で 3.1GB)
- dev profile や feature の構成を変える commit では、workflow の rust-cache の `prefix-key` を上げる
  (古い cache の上にフルビルドが載ると runner のディスクが尽きる)

## CLI のテスト

CLI (`crates/pocket-cli`) の挙動は Rust のテスト (各 module の `#[cfg(test)]`) で確かめる。AWS の応答は
`aws-smithy-mocks` の rule で差し替え、外のプロセス (moto 等の server) は立てない。

- **差し替え口**: AWS の client は `aws_util::Sdk` から、実行した dir・環境変数・確認の入力は
  `cli_env::CliEnv` から取る。出力は `Sink` に書く。入口の関数はどれも `cli: &CliEnv` と
  `sink: &mut dyn Sink` を受け取るので、テストは `crate::testing` の補助 (`mock_sdk` / `cli_env` /
  `Project`) で作った `CliEnv` と `Recorded` (出力の記録) を渡して入口から通す。
  **新しいコードで `std::env::var` / `std::env::current_dir` / `println!` / 自前の `SdkConfig` を
  直接使わない** (テストから差し替えられなくなる)
- **(A) 応答の rule** (`mock!(Client::operation)`): request の中身と、応答・エラーの読み方を確かめる。
  **書き込みの rule は、呼ばれた回数 (`rule.num_calls()`) と request の値 (`match_requests`) を
  必ず確かめる** (応答を登録しただけで通るテストにしない)。rule に合わない request は panic するので、
  呼ぶはずのない API を呼んだテストは落ちる
- **(B) 状態を持つ fake** (`crate::testing` の `FakeS3` / `FakeSecrets` / `FakeCfn`、署名した HTTP を
  受ける `HttpRecorder`): 書いたものを読み戻す・競合する、という状態の連動を確かめるときに使う。
  fake は書き込みの記録 (`writes()`) を持つ。「壊さない・上げ直さない」テストは書き込みが 0 回で
  あることを、書くテストは書いた後の状態と記録を確かめる
- **fake のエラーは、実 AWS と同じ model 済みの型で返す**
  (`XxxError::ResourceNotFoundException(…)`。`generic` で返すと、`is_resource_not_found_exception()` で
  判定しているコードが実 AWS と違う経路を通る)
- **テストコードから SDK の `.send()` を呼ばない** (deploy 権限の同期テストが `crates/pocket-cli/src` の
  `.send()` を走査している)。テストの準備は、rule の応答か fake の状態を直接置く
- 入口から通すテストは `#[tokio::test(flavor = "multi_thread")]` にし (context の読み込みが
  `block_in_place` を使う)、入口の future は `Box::pin(…).await` で呼ぶ (future が大きく、テストの
  thread の stack に載らない)。待ち時間 (IAM の伝播待ち・Lambda の更新待ち) は `cfg!(test)` で 0 にしてある
- **(C) バイナリを実行するテスト** (`tests/test_cli_bin.py` ほか、`pocket_rs_bin` の fixture が
  cargo build したバイナリを pytest から実行する): プロセスの入口でしか確かめられないこと
  (引数の誤りの終了コード・`Error: ` の形・環境変数から読む stage・pocket.toml の探索・`version`) と、
  runtime と同じ入力を読んだ出力の照合 (`settings` / `django init`) だけ。AWS を呼ぶコマンドは実行しない
  - **プロセスの入口の確認を Rust の統合テスト (`crates/pocket-cli/tests/`) へ移さない** (実測で決めた)。
    統合テストがあると、`cargo test` は単体テストの harness に加えて bin 本体もビルドし、`jobs = 2` で
    この 2 つの rustc が並ぶ。実測 (2026-12-07。incremental cache なしで
    `cargo test -p magic-pocket-cli-rs --no-run` と `cargo test --all-features --no-run` を 2 回ずつ):
    cargo は成功するが、並んだ rustc の最大 RSS の和が 3088〜3255MB (harness 約 1.8GB + bin 約 1.5GB)、
    scope の anon が最大 2937MB で、scope が上限 (3600M) に届いた回数 (`memory.events` の `max`) が
    459〜16773 回、VM の `memory.events` の `high` の増分が 6360〜26573 回。統合テストなし (harness だけ) は
    anon 最大 1842MB・`max` 0 回・`high` の増分 1105〜1811 回。`-j 1` なら統合テストありでも
    harness だけと同じ水準 (anon 最大 1800MB・`max` 0 回) だが、並列数を下げてまでは移さない
- **runtime (Python) との取り決めは共有の vector で固定する**: `pocket context` の出力
  (`tests/data/context_vectors` の `masked_text`)、django の storage の解決
  (`tests/data/django_storages`)、managed secret の保存の形 (`tests/data/secret_store_vectors.json`。
  これだけは手で書く)。runtime 側を変えたら `just vectors` で作り直し、pytest (vector が最新であること) と
  `just cargo test -p magic-pocket-cli-rs` を両方 green にする
- `pocket/` (runtime) のテストは、これまでどおり pytest と in-process の moto (`mock_aws`) で書く

## 検査の置き場所 (pre-commit / pre-push / CI)

- **pre-commit** (commit 毎、数秒): ruff / ruff format / pyright / `cargo fmt --check` 等の軽い検査
- **pre-push**: gitleaks (scan-leaks) だけ。push する差分を走査し、push は数秒で終わる
- **CI の `test` workflow** (`.github/workflows/test.yml`、dev push と PR で起動):
  gitleaks (全履歴・標準ルール。誤検知は `.gitleaksignore`) / semgrep (`just semgrep-all`) /
  clippy (`just lint-rust`) / pytest + cargo test (`just test`)。
  push しただけでは検査が終わっていないので、区切り (リリース・main への ff・完了報告) の前に
  `gh run list --workflow test.yml --branch dev` で対象 commit の結果を確かめる。
  dev が一時的に赤になるのは許容するが、赤のまま tag や main へ進めない

pre-push に重い検査を戻さないこと。push 中に tracked ファイルを編集すると pre-commit が
`files were modified by this hook` で偽失敗し、検査対象も push する commit ではなく作業ツリーになる。

## リリース手順

リリース (version バンプ → CHANGELOG 確定 → tag push → PyPI publish) と、リリース後に
毎回行うフォローアップ (example の pin 更新・GitHub Release 作成・main の fast-forward) は
**`docs/releasing.md` の手順に従う**。手順はそのページが正本で、ここには要約を置かない
(要約に無い手順が抜ける事故を防ぐため)。
