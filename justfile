# 引数にスペースが含まれても分解されないよう位置パラメータを有効化する
# (例: just test -k "a or b")。pass-through するレシピの body では
# {{args}} ではなく "$@" を使うこと
set positional-arguments

# semgrep の版 (semgrep-all = ローカルと CI の test.yml で共用。上げたら just semgrep-all を一度回す)
semgrep_version := "1.166.0"

# 開発用 VM (forge のコンテナ。`FORGE=1`) はメモリ上限が約 4GB で、aws-sdk-ec2 のコンパイル
# (rustc 1 個で約 3GB) が終わらない。VM の中でだけ CLI の feature `ec2` を外す。CI と VM の外は
# ec2 込み。VM で素の `cargo build` / `cargo test` を叩くと ec2 がコンパイルされて固まるので、
# 下のレシピを使うか `-p magic-pocket-cli-rs --no-default-features` を付ける
vm_build := if env("CI", "") != "" { "" } else if env("FORGE", "") == "1" { "1" } else { "" }
cli_features := if vm_build == "1" { "--no-default-features" } else { "" }

# cargo は scripts/vm-cargo.sh を通す (VM の中では 1 本ずつ、メモリの上限と実行時間の上限つき。
# CI と VM の外ではそのまま cargo を呼ぶ)。ビルドを伴う cargo を素で撃たない
cargo := justfile_directory() / "scripts/vm-cargo.sh"

docs:
    uv run zensical serve -a 0.0.0.0:8080

# テスト実行 (引数は pytest にパススルー。"$@" で "a or b" 等の空白引数を保つ)
test *args: _target-gc-guard
    uv run pytest "$@"
    {{ if vm_build == "1" { cargo + " test --all-features --workspace --exclude magic-pocket-cli-rs && " + cargo + " test -p magic-pocket-cli-rs --no-default-features" } else { cargo + " test --all-features" } }}

# 任意の cargo を、上限つきの script 経由で実行する (例: just cargo test -p magic-pocket-cli-rs
# --no-default-features)。VM で CLI をビルドするときは --no-default-features を付ける
cargo *args: _target-gc-guard
    {{cargo}} "$@"

# VM を作り直した後に入れ直すツール。rust-analyzer は rustup の component で、VM を作り直すと
# 消える (rust-toolchain.toml の components には足さない。CI も同じファイルから toolchain を入れるため)
install-tools:
    rustup component list --installed | grep -q '^rust-analyzer' || rustup component add rust-analyzer

# 共有 test vector を作り直す。設定モデル (tests/data/settings_vectors 等) と permissions の
# 表は runtime (Python) の実装から、CloudFormation template (tests/data/template_vectors) と
# permissions の roles は CLI (Rust) の描画から書く。出た差分を review してから commit する
vectors: _target-gc-guard
    uv run python tests/vectors/generate_settings_vectors.py
    uv run python tests/vectors/generate_permissions_vectors.py
    POCKET_UPDATE_VECTORS=1 {{cargo}} test -p magic-pocket-cli-rs {{cli_features}} vectors

# Python の lint (ruff)。pre-commit と同じ検査で、Dependabot の auto-merge の関門が呼ぶ
lint:
    uv run ruff check .
    uv run ruff format --check .

# Python の型チェック (pyright)。同上
typecheck:
    uv run pyright

# Rust の lint (clippy -D warnings)。チェックのみでリンクしないので test より軽い。CI の test.yml も呼ぶ
lint-rust: _target-gc-guard
    {{cargo}} clippy --workspace --all-targets {{cli_features}} -- -D warnings
    # runtime lib を、利用側 (git 依存で magic-pocket-rs だけを引く project) と同じ feature の
    # 組み合わせでビルドする。workspace 全体では CLI が magic-pocket-settings の `context` を
    # 有効にするので、runtime lib が CLI 専用の feature に依存しても上の行では気づけない
    {{cargo}} clippy -p magic-pocket-rs --all-features -- -D warnings
    {{cargo}} clippy -p magic-pocket-settings -- -D warnings

# prod 昇格 (op が host の main worktree で実行): origin/dev 先端の CI (test) を検証 → origin/main を
# ff → pyproject.toml の version の tag が無ければ tag を打ってリリース (deploy の代わり。
# release.yml が PyPI へ publish し、CLI の binary を GitHub Release に置く)。version が
# 変わっていなければ ff だけ。sha 明示はリリースコミットだけを昇格するとき。
# 表示だけ見るなら DRY_RUN=1 just ship-prod (手順は docs/releasing.md)
ship-prod sha="":
    bash scripts/ship.sh prod {{sha}}

# SAST (semgrep) を repo 全量に掛ける。CI の test.yml も呼ぶ。検出があれば exit 1 (--error)
semgrep-all:
    uvx semgrep@{{semgrep_version}} scan --config p/python --config p/django --error --metrics=off .

# target/ を作り直し、フルビルド直後のサイズを baseline として記録する
target-gc:
    #!/usr/bin/env bash
    set -uo pipefail
    state=".forge/vm/target-gc"
    mkdir -p "$(dirname "$state")"
    now=$(date +%s)
    echo "[target-gc] cargo clean → フルビルドで baseline を取り直します (並列 1 で回すので 10 分ほどかかります)"
    # clean も script を通す (素の cargo clean は、実行中のビルドを待たずに target/ を消す)
    if ! {{cargo}} clean; then
        echo "[target-gc] cargo clean に失敗したため中止します (baseline は更新していません)" >&2
        exit 1
    fi
    # VM_CARGO_REPORT=1 で、script がメモリの上限と scope の最大メモリを出す。target/ を測れない
    # (別の target-gc の clean と重なった) ときも、baseline を更新しない
    # フルビルドだけ並列を 1 にする (-j 1)。2GB 級の aws-sdk-* の rustc が重なると VM のメモリの
    # 上限に届き、エラーを出さないまま進まなくなる。普段の差分ビルドは .cargo/config.toml の jobs のまま
    if VM_CARGO_REPORT=1 {{cargo}} build -j 1 --workspace --all-targets {{cli_features}} \
        && kb=$(du -sk target 2>/dev/null | cut -f1) && [ "${kb:-0}" -gt 0 ]; then
        printf 'baseline_kb=%s\nlast_gc=%s\nlast_check=%s\n' "$kb" "$now" "$now" > "$state"
        echo "[target-gc] baseline = $((kb / 1024)) MiB を記録しました (フルビルド $(( $(date +%s) - now )) 秒)"
    else
        # 編集途中の壊れたツリー・上限 (メモリ / 実行時間) で止まった場合に、失敗ビルドの
        # 途中サイズを baseline として過小記録しない (gc 時刻だけ更新して次回に回す)
        base=$(sed -n 's/^baseline_kb=//p' "$state" 2>/dev/null | tail -1)
        printf 'baseline_kb=%s\nlast_gc=%s\nlast_check=%s\n' "${base:-0}" "$now" "$now" > "$state"
        echo "[target-gc] ビルド失敗 (または target/ を測れない) のため baseline は更新していません ($(( $(date +%s) - now )) 秒で終了)" >&2
        exit 1
    fi

# cargo を呼ぶレシピの前段ガード。TARGET_GC=never で無効化、TARGET_GC_RATIO で倍率変更。
# CI (GitHub Actions は CI=true) では発火させない
_target-gc-guard:
    #!/usr/bin/env bash
    set -uo pipefail
    [ "${TARGET_GC:-}" = "never" ] && exit 0
    [ -n "${CI:-}" ] && exit 0
    state=".forge/vm/target-gc"
    now=$(date +%s)
    if [ ! -f "$state" ]; then
        echo "[target-gc] baseline 未確立のため target-gc を実行します"
        exec just target-gc
    fi
    baseline_kb=$(sed -n 's/^baseline_kb=//p' "$state" | tail -1)
    last_gc=$(sed -n 's/^last_gc=//p' "$state" | tail -1)
    last_check=$(sed -n 's/^last_check=//p' "$state" | tail -1)
    if [ $(( now - ${last_gc:-0} )) -gt $(( 30 * 86400 )) ]; then
        echo "[target-gc] 前回 gc から 30 日超のため target-gc を実行します"
        exec just target-gc
    fi
    # du -s target は数秒かかるので 1 日 1 回に間引く
    [ $(( now - ${last_check:-0} )) -lt 86400 ] && exit 0
    kb=$(du -sk target 2>/dev/null | cut -f1)
    sed -i "s/^last_check=.*/last_check=$now/" "$state"
    ratio=${TARGET_GC_RATIO:-5}
    if [ "${baseline_kb:-0}" -gt 0 ] && [ "${kb:-0}" -gt $(( baseline_kb * ratio )) ]; then
        echo "[target-gc] target/ が baseline の ${ratio} 倍を超えました ($((kb / 1024)) MiB)"
        exec just target-gc
    fi
