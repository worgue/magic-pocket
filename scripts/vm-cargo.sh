#!/usr/bin/env bash
# cargo を、VM の中では 1 本ずつ、メモリの上限と実行時間の上限の中で実行する
# (justfile のレシピが、この script 経由で cargo を呼ぶ。素の cargo は上限も排他も通らない)。
#
# - 同じ project の cargo は 1 本ずつ走る。別の cargo が走っていたら、終わるまで待つ
# - メモリの上限と実行時間の上限は、その実行 (scope) に付く (別の cargo や貸し出しを待った時間も、
#   実行時間の上限に含む)。
#   時間切れで rustc ごと止まる → 理由を出して exit 143
# - メモリの上限を超えたら、カーネルが scope の中のプロセス (rustc 等) だけを止める → exit 137
# - 起動の前に、コンテナの空きを見る。「この cargo の上限 + コンテナで今使われている回収できないメモリ + 余裕」が
#   コンテナの上限 (soft = memory.high) を超えるなら、まずこの user の rust-analyzer と配下を止めて見直す。
#   それでも超えるなら、forge-resources memory request --wait でコンテナの上限を借りてから起動し、cargo が
#   終わったら (失敗・中断でも) 返す。超えたまま起動すると、超えた分はセッションの側 (Claude Code・shell) が
#   swap に出て、エラーも出ずに止まる。待っても借りられなければ、起動せずに exit 2
# - CI と、user の systemd が使えない環境 (host・cloud のコンテナなど) では、何も足さずにそのまま cargo を呼ぶ。
#   forge VM (FORGE=1) で user の systemd が使えないときは、上限が外れることを警告してから呼ぶ
#
# 環境変数:
#   VM_CARGO_MEMORY   メモリの上限 (既定 3072M。セッションの分を足してもコンテナの 4GB に収まる値)。
#                     既定で足りないレシピは、レシピの側で大きい値を指定する (足りない分は借りる)。
#                     借りられない host で、コンテナの上限を超える値を明示すると、cargo を起動せずに止まる
#   VM_CARGO_LEASE    never で、起動前の空きの判定と貸し出しの利用をしない (rust-analyzer も止めない)
#   VM_CARGO_LEASE_WAIT  借りられるまで待つ時間 (分。既定 30。実行時間の上限の残りより長くは待たない)
#   VM_CARGO_TIMEOUT  実行時間の上限 (秒。既定 1800)。0 で上限なし・待たない (常駐する
#                     開発サーバーの run 用。ビルドには使わない)
#   VM_CARGO_SCOPE    never で上限を付けない・待たない
#   VM_CARGO_REPORT   1 で、上限と scope の最大メモリを stderr に出す (target-gc が使う)。
#   VM_CARGO_CGROUP_ROOT / VM_CARGO_RESOURCES  テスト用 (既定 /sys/fs/cgroup / forge-resources)
set -uo pipefail

memory="${VM_CARGO_MEMORY:-3072M}"
limit="${VM_CARGO_TIMEOUT:-1800}"
total="$limit"

# VM_CARGO_HELD: この script が起動した cargo の中から呼ばれた (外側の上限の中にいる)
if [ -n "${CI:-}" ] || [ "${VM_CARGO_SCOPE:-}" = "never" ] || [ -n "${VM_CARGO_HELD:-}" ]; then
    exec cargo "$@"
fi
if ! command -v systemd-run >/dev/null 2>&1 || ! systemctl --user show-environment >/dev/null 2>&1; then
    # VM の中で黙って上限が外れると、ビルドがコンテナの soft 上限に当たって進まなくなる
    if [ "${FORGE:-}" = "1" ]; then
        echo "[vm-cargo] 警告: user の systemd が使えないので、メモリの上限なしで cargo を実行します" >&2
    fi
    exec cargo "$@"
fi

props=(-p "MemoryMax=${memory}" -p MemorySwapMax=0)
if [ "$limit" != "0" ]; then
    # ロックはこの script のファイルに取る (project に 1 つ。repo の中の独立 crate も同じ script を
    # 指すので同じロックになる)。下の shell が cargo の終了まで持つ。cargo には
    # 渡さない (9<&-): テストが残したプロセスがロックを握り続けると、次の cargo が待たされる
    exec 9<"$0"
    if ! flock -n 9; then
        echo "[vm-cargo] 別の cargo の完了を待っています (最大 ${limit} 秒)" >&2
        if ! flock -w "$limit" 9; then
            echo "[vm-cargo] ${limit} 秒待っても別の cargo が終わりません。cargo は起動していません" >&2
            exit 2
        fi
        limit=$((limit - SECONDS))
    fi
    if [ "$limit" -lt 1 ]; then
        echo "[vm-cargo] 待っている間に実行時間の上限に達しました。cargo は起動していません" >&2
        exit 2
    fi
    export VM_CARGO_HELD=1
fi

# --- 起動前の空きの判定 ---
# 別の cargo を待った後に見る (待っている間に、借りた分の期限が切れてコンテナの上限が
# 戻ることがある。借りている時間も短くなる)。
# 余裕: 判定の後にセッションが増える分 (M)
margin_mb=256
cgroot="${VM_CARGO_CGROUP_ROOT:-/sys/fs/cgroup}"
resources="${VM_CARGO_RESOURCES:-forge-resources}"
want=""
if [[ "$memory" =~ ^([0-9]+)([KMGT]?)$ ]]; then
    want=${BASH_REMATCH[1]}
    case "${BASH_REMATCH[2]}" in
        K) want=$((want * 1024)) ;;
        M) want=$((want * 1024 * 1024)) ;;
        G) want=$((want * 1024 * 1024 * 1024)) ;;
        T) want=$((want * 1024 * 1024 * 1024 * 1024)) ;;
    esac
fi

# コンテナの上限 (byte)。読めない・max なら空
container_high() {
    local high
    high=$(cat "$cgroot/memory.high" 2>/dev/null || true)
    if [[ "$high" =~ ^[0-9]+$ ]]; then echo "$high"; fi
}

# コンテナで今使われている、回収できないメモリ (byte)。読めなければ空。
# memory.current はファイルキャッシュ (回収できる) を含むので使わない
container_used() {
    awk '
        $1 == "anon" || $1 == "shmem" || $1 == "kernel" { used += $2; seen++ }
        $1 == "slab_reclaimable" { used -= $2 }
        END { if (seen == 3 && used >= 0) printf "%d\n", used }
    ' "$cgroot/memory.stat" 2>/dev/null || true
}

# 0 = 収まる / 1 = 収まらない / 2 = 判定できない (上限か使用量が読めない)。high / used / need を置く
fits() {
    high=$(container_high)
    used=$(container_used)
    if [ -z "$want" ] || [ -z "$high" ]; then return 2; fi
    if [ -z "$used" ]; then
        # 使用量が読めなくても、上限そのものが足りないことは分かる
        need=$want
        if [ "$want" -gt "$high" ]; then return 1; fi
        return 2
    fi
    need=$((want + used + margin_mb * 1024 * 1024))
    if [ "$need" -gt "$high" ]; then return 1; fi
    return 0
}

mb() { echo $(($1 / 1048576)); }

borrowed=0
release_lease() {
    if [ "$borrowed" = 1 ]; then
        borrowed=0
        if "$resources" memory release >/dev/null; then
            echo "[vm-cargo] 借りた上限を返しました" >&2
        else
            echo "[vm-cargo] 警告: 借りたメモリの上限を返せませんでした (期限で元に戻ります。確認: forge-resources memory status)" >&2
        fi
    fi
}

# PID が動いているか (居ない・zombie なら 1)
running() { grep -q '^State:[[:space:]]*[^ZX[:space:]]' "/proc/$1/status" 2>/dev/null; }

# まだ凍っていないスレッドがあるか (SIGSTOP は、送った時点では全部のスレッドに効いていない)
unfrozen() {
    local pid states
    states=$(for pid in "$@"; do grep -hs '^State:' "/proc/$pid/task/"*/status; done)
    [[ "$states" =~ State:[[:space:]]+[^TtZX[:space:]] ]]
}

# この user の rust-analyzer (proc-macro の server を含む) と配下 (cargo check・rustc) を止める。
# 索引をメモリに持つだけなので、SIGKILL で失うものは無い (次に使うとき作り直す)。
# 0 = 止めた (一部が残ったときは警告を出す。空きは見直す) / 1 = 居ない・止めていない。
# 空きが足りないままなら、この後の借りる処理が守る
stop_rust_analyzer() {
    local targets=() new=() left=() found pid rc frozen=0
    # rust-analyzer-proc-macro-srv のプロセス名は、15 文字で切れて rust-analyzer-p
    found=$(pgrep -u "$(id -u)" -x 'rust-analyzer|rust-analyzer-p')
    rc=$?
    if [ "$rc" -gt 1 ]; then
        echo "[vm-cargo] 警告: rust-analyzer の有無を確かめられません (pgrep exit=${rc})" >&2
        return 1
    fi
    for pid in $found; do
        if running "$pid"; then targets+=("$pid"); fi
    done
    if [ "${#targets[@]}" = 0 ]; then return 1; fi

    # 凍らせてから配下を引く (凍ったプロセスは子を作れないので、新しい PID が出なくなれば対象が確定する)。
    # 途中で中断されると凍ったまま残るので、INT / TERM は受けたことだけを控え、止め終わってから終わる
    local interrupted=""
    trap 'interrupted="${interrupted:-130}"' INT
    trap 'interrupted="${interrupted:-143}"' TERM
    for _ in {1..20}; do
        kill -STOP "${targets[@]}" 2>/dev/null
        # 最大 1 秒待つ (I/O 待ちで凍らないものがあっても、止める方へ進む)
        for _ in {1..20}; do
            if ! unfrozen "${targets[@]}"; then break; fi
            sleep 0.05
        done
        found=$(pgrep -P "$(IFS=,; echo "${targets[*]}")")
        rc=$?
        if [ "$rc" -gt 1 ]; then break; fi
        new=()
        for pid in $found; do
            if [[ " ${targets[*]} " != *" $pid "* ]]; then new+=("$pid"); fi
        done
        if [ "${#new[@]}" = 0 ]; then
            frozen=1
            break
        fi
        targets+=("${new[@]}")
    done
    if [ "$frozen" = 1 ]; then
        kill -KILL "${targets[@]}" 2>/dev/null
    else
        kill -CONT "${targets[@]}" 2>/dev/null
    fi
    trap - INT TERM
    if [ -n "$interrupted" ]; then
        echo "[vm-cargo] 中断されたので、cargo は起動していません" >&2
        exit "$interrupted"
    fi
    if [ "$frozen" = 0 ]; then
        echo "[vm-cargo] 警告: 配下のプロセスを確かめられないので、rust-analyzer を止めませんでした (PID ${targets[*]})" >&2
        return 1
    fi

    for _ in {1..30}; do
        left=()
        for pid in "${targets[@]}"; do
            if running "$pid"; then left+=("$pid"); fi
        done
        if [ "${#left[@]}" = 0 ]; then break; fi
        sleep 0.1
    done
    if [ "${#left[@]}" -gt 0 ]; then
        echo "[vm-cargo] 警告: rust-analyzer か配下の一部が止まりません (PID ${left[*]})" >&2
        return 0
    fi
    echo "[vm-cargo] コンテナの空きが足りないので、rust-analyzer を止めました (配下を含めて ${#targets[@]} 個)。cargo の実行中は LSP ツールを呼ばないでください" >&2
}

if [ "${VM_CARGO_LEASE:-}" != "never" ]; then
    fits
    fit=$?
    if [ "$fit" = 1 ] && stop_rust_analyzer; then
        # 止めた分が使用量に出るまで少し遅れるので、収まるまで最大 3 秒見る
        for _ in {1..15}; do
            fits
            fit=$?
            if [ "$fit" != 1 ]; then break; fi
            sleep 0.2
        done
    fi
    if [ "$fit" = 1 ]; then
        echo "[vm-cargo] コンテナのメモリの上限 $(mb "$high")M に収まりません (この cargo の上限 ${memory} + 使用中 $(mb "${used:-0}")M + 余裕 ${margin_mb}M = $(mb "$need")M)" >&2
        lease_rc=2
        if [ "$limit" = "0" ]; then
            # 期限の無い実行 (常駐する run) は、期限つきの貸し出しでは賄えない
            echo "[vm-cargo] VM_CARGO_TIMEOUT=0 の実行では、上限を借りません" >&2
        elif ! command -v "$resources" >/dev/null 2>&1; then
            echo "[vm-cargo] forge-resources が無いので、上限を借りられません" >&2
        elif [ "$("$resources" memory status --json 2>/dev/null | jq -r '.mine // false' 2>/dev/null)" = "true" ]; then
            # 既にこのコンテナが借りている (人が借りた分)。重ねて借りず、返しもしない
            echo "[vm-cargo] このコンテナは既に上限を借りていますが、それでも収まりません。cargo は起動していません" >&2
            echo "[vm-cargo] 次の手: VM_CARGO_MEMORY を下げる (表示された値より大きくしない) か、メモリを使っている他のプロセスを止める" >&2
            exit 2
        else
            wait_min="${VM_CARGO_LEASE_WAIT:-30}"
            # 待った時間も実行時間の上限に含むので、残りより長くは待たない (分へ切り上げ。最短 1 分)
            left_min=$(((total - SECONDS + 59) / 60))
            if [ "$left_min" -lt 1 ]; then left_min=1; fi
            if [ "$wait_min" -gt "$left_min" ]; then wait_min="$left_min"; fi
            lease_min=$(((limit + 59) / 60 + 2))
            if [ "$lease_min" -gt 180 ]; then lease_min=180; fi
            echo "[vm-cargo] forge-resources memory request でコンテナの上限を借ります (期限 ${lease_min} 分。借りられなければ最大 ${wait_min} 分待ちます)" >&2
            # 待っている間にこの script が止められたら、頼む側も止める (残すと、後から借りて誰も返さない)。
            # setpriv --pdeathsig は、trap を通らない止まり方 (SIGKILL) の分
            pdeath=()
            if command -v setpriv >/dev/null 2>&1; then pdeath=(setpriv --pdeathsig TERM); fi
            "${pdeath[@]}" "$resources" memory request --minutes "$lease_min" --wait "$wait_min" >/dev/null &
            request_pid=$!
            trap 'kill "$request_pid" 2>/dev/null; exit 143' TERM
            trap 'kill "$request_pid" 2>/dev/null; exit 130' INT
            lease_rc=0
            wait "$request_pid" || lease_rc=$?
            trap - TERM INT
        fi
        case "$lease_rc" in
            0)
                borrowed=1
                trap release_lease EXIT
                trap 'exit 130' INT
                trap 'exit 143' TERM
                fits
                fit=$?
                echo "[vm-cargo] 借りました: コンテナの上限 $(mb "${high:-0}")M (cargo が終わったら返します)" >&2
                if [ "$fit" = 1 ]; then
                    echo "[vm-cargo] 借りた後の上限 $(mb "$high")M にも収まりません ($(mb "$need")M)。cargo は起動していません" >&2
                    echo "[vm-cargo] 次の手: VM_CARGO_MEMORY を下げるか、メモリを使っている他のプロセスを止める" >&2
                    exit 2
                fi
                ;;
            2)
                # この host は貸し出しに対応していない (または借りない実行)。明示して上げた上限そのものが
                # コンテナの上限を超えるなら起動しない (既定値のままなら、今までどおり起動する)
                if [ -n "${VM_CARGO_MEMORY:-}" ] && [ "$want" -gt "$high" ]; then
                    echo "[vm-cargo] VM_CARGO_MEMORY=${memory} は、コンテナのメモリの上限 $(mb "$high")M を超えています。cargo は起動していません" >&2
                    echo "[vm-cargo] 次の手: forge-resources memory request で上限を借りる (期限が切れていれば借り直す) か、VM_CARGO_MEMORY を下げる・外す" >&2
                    exit 2
                fi
                echo "[vm-cargo] 警告: 上限を借りられないので、このまま起動します。セッションが swap に出て遅くなることがあります" >&2
                ;;
            3)
                echo "[vm-cargo] 待っても上限を借りられませんでした。cargo は起動していません (コンパイルエラーではありません)" >&2
                echo "[vm-cargo] 足りない上限のまま回さず (VM_CARGO_LEASE=never を付けない)、上の理由を添えて人に報告してください" >&2
                exit 2
                ;;
            *)
                echo "[vm-cargo] 上限を借りる手続きが失敗しました (forge-resources exit=${lease_rc})。cargo は起動していません" >&2
                echo "[vm-cargo] 上の文言を添えて人に報告してください (判定を外して回すなら VM_CARGO_LEASE=never。セッションが遅くなることがあります)" >&2
                exit 2
                ;;
        esac
    fi
fi

if [ "$total" != "0" ]; then
    # ここまでに使った時間 (別の cargo・貸し出しの待ち) を引いた残りを、scope の上限にする
    limit=$((total - SECONDS))
    if [ "$limit" -lt 1 ]; then
        echo "[vm-cargo] 待っている間に実行時間の上限 ${total} 秒に達しました。cargo は起動していません" >&2
        exit 2
    fi
    props+=(-p "RuntimeMaxSec=${limit}")
fi
if [ "${VM_CARGO_REPORT:-}" = "1" ]; then
    echo "[vm-cargo] メモリの上限 ${memory} / 実行時間の上限 ${limit} 秒" >&2
fi
# OOMPolicy=continue: user の systemd の既定 (stop) では、1 個の OOM kill で scope ごと止まり、
# `Terminated` しか残らない (理由を出す shell も止まる)。scope の OOMPolicy を知らない古い systemd
# (Ubuntu 22.04 の 249 など) は、この指定があると起動そのものを断るので、先に試して、断られたら外す。
# ほかの理由の失敗では外さない (下の本番の起動が、同じ理由を出して止まる)
if ! probe=$(systemd-run --user --scope --collect -q -p OOMPolicy=continue true 2>&1) && [[ "$probe" == *OOMPolicy* ]]; then
    echo "[vm-cargo] 警告: この VM の systemd は scope の OOMPolicy を受け付けないので、外して起動します (メモリの上限は付きます。超えたときに、理由が出ずに Terminated だけで終わることがあります)" >&2
else
    props+=(-p OOMPolicy=continue)
fi
# --collect: 上限で止まった scope を failed のまま残さない。
# --expand-environment=no: 新しい systemd (254 以降) は、--scope でも引数の ${名前} を bash に渡す前に展開し、
# 下の文言の値が空になる。古い systemd はこの option を知らない (展開もしない)
scope=(systemd-run --user --scope --collect -q)
if systemd-run --help 2>/dev/null | grep -q -- '--expand-environment'; then
    scope+=(--expand-environment=no)
fi
export VM_CARGO_SCOPE_MEMORY="$memory"
export VM_CARGO_SCOPE_LIMIT="$limit"
export VM_CARGO_SCOPE_TOTAL="$total"
# 時間切れでは scope の全プロセスに SIGTERM が届き、cargo が止まった後に on_term が理由を出す。
# 最大メモリは cargo が終わったときだけ出る (時間切れでは出ない)
scope+=("${props[@]}" bash -c '
    on_term() {
        # 秒の端数と起動の差があるので、1 秒の幅を見る
        if [ "$VM_CARGO_SCOPE_LIMIT" != 0 ] && [ "$SECONDS" -ge $((VM_CARGO_SCOPE_LIMIT - 1)) ]; then
            echo "[vm-cargo] 実行時間の上限 ${VM_CARGO_SCOPE_TOTAL} 秒に達したので止めました (コンパイルエラーではありません)" >&2
            echo "[vm-cargo] 途中までの成果物は残っているので、もう一度実行すると続きから進みます。延ばすなら VM_CARGO_TIMEOUT=<秒>" >&2
        fi
        exit 143
    }
    trap on_term TERM
    cg="${VM_CARGO_CGROUP_ROOT:-/sys/fs/cgroup}$(cut -d: -f3 /proc/self/cgroup)"
    if [ ! -e "$cg/memory.max" ]; then
        echo "[vm-cargo] 警告: memory controller が user の systemd に委譲されておらず、メモリの上限が効いていません" >&2
    fi
    cargo "$@" 9<&-
    rc=$?
    if [ "${VM_CARGO_REPORT:-}" = "1" ]; then
        peak=$(cat "$cg/memory.peak" 2>/dev/null)
        [ -n "$peak" ] && echo "[vm-cargo] scope の最大メモリ $((peak / 1048576)) MB" >&2
    fi
    killed=$(sed -n "s/^oom_kill //p" "$cg/memory.events" 2>/dev/null)
    if [ "${killed:-0}" -gt 0 ]; then
        echo "[vm-cargo] メモリの上限 $VM_CARGO_SCOPE_MEMORY を超えたので、カーネルが cargo の中のプロセスを $killed 個止めました (コンパイルエラーではありません)" >&2
        echo "[vm-cargo] 次の手: CARGO_BUILD_JOBS=1 を付けて再実行する。テストの実行中に超えたなら RUST_TEST_THREADS=1 を付ける" >&2
        echo "[vm-cargo] それでも超えるなら: VM_CARGO_MEMORY=<大きい値> (例 6000M) を付けて再実行する。コンテナの上限に収まらない分は、この script が forge-resources で借りる" >&2
        echo "[vm-cargo] 上限を外した cargo (素の cargo / VM_CARGO_SCOPE=never) で回さない: コンテナの soft 上限に当たり、エラーも出ずに進まなくなる" >&2
        rc=137
    fi
    exit "$rc"' vm-cargo "$@")
if [ "$borrowed" = 1 ]; then
    # 借りた分を返すために、この shell を残す (返すのは EXIT の trap)
    "${scope[@]}"
    exit $?
fi
exec "${scope[@]}"
