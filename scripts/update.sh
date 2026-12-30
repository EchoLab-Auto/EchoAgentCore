#!/usr/bin/env bash
set -Eeuo pipefail

PROJECT_ROOT=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
DATA_HOME=${XDG_DATA_HOME:-"$HOME/.local/share"}
STATE_HOME=${XDG_STATE_HOME:-"$HOME/.local/state"}
PREFIX=${ECHO_PREFIX:-"$HOME/.local"}

# Defaults mirror install.sh's installed layout, so a bare `scripts/update.sh`
# rebuilds and replaces the running installation. `--source` prefers this
# checkout when it has a Cargo.toml (covers dev worktrees with uncommitted
# changes), falling back to the managed source checkout.
DEFAULT_BINARY="$PREFIX/libexec/echo-agent-core/echo-agent-core-bin"
# 随安装落地的进程外模块二进制（`modules/<包名>/<二进制>`）。
# **必须与 install.sh 的同名表一致**（守护测试：
# source/modules/core/tests/install_script_flag.rs）；自更新与首装装同一套。
#
# 只列**本仓** `source/modules/*` 里的可安装模块 crate。外部仓模块
# （`agent-module-checklist`）刻意不在这里 —— 源码安装只带 Core 本体，
# 理由见 install.sh 顶部 MODULE_BINARIES 的注释。
#
# 模块安装根 `MODULES_DIR` 不在这里定：它由 `--binary` 反推（见下方），
# 因为决定落点的是单元里那个绝对路径，不是 `$HOME`。
MODULE_BINARIES=(
  agent-module-mcp
)
DEFAULT_STATUS_FILE="$STATE_HOME/echo-agent-core/update-status"
DEFAULT_SOURCE_DIR="$DATA_HOME/echo-agent-core/source"

# ── 服务作用域 ──────────────────────────────────────────────────────────
# 本脚本最后要 `systemctl restart` 正在运行的 Core，而 unit 在哪个作用域决定
# 了该敲 `systemctl` 还是 `systemctl --user`。两者指向**两套互不可见的 manager**：
# 敲错不是报错而是"查无此单元"，于是重启静默失败、状态文件写 failed，看起来像
# 构建出错。
#
# 取值顺序：
#   1. ECHO_SERVICE_SCOPE —— install.sh 把它写进单元（唯一可信来源）；
#   2. 单元文件探测 —— 手工在 shell 里跑本脚本时没有 1，只能看文件在哪；
#   3. user —— 历史默认值。
# 探测刻意用**文件存在**而不是 is-active：服务停着的时候 is-active 两个作用域
# 都是 inactive，探不出东西来。
resolve_service_scope() {
    case "${ECHO_SERVICE_SCOPE:-}" in
        system) echo system; return ;;
        user) echo user; return ;;
    esac
    if [[ -e /etc/systemd/system/echo-agent-core.service ]]; then
        echo system
    else
        echo user
    fi
}
SERVICE_SCOPE=$(resolve_service_scope)
if [[ "$SERVICE_SCOPE" == system ]]; then
    SYSTEMCTL=(systemctl)
else
    SYSTEMCTL=(systemctl --user)
fi

# 默认落点随作用域（与 install.sh 的 resolve_system_prefix 同规则）：system
# 作用域的可执行文件在 `/usr/local`，user 作用域在 `$HOME/.local`。显式
# ECHO_PREFIX 永远优先——`--prefix` 装出来的实例把绝对路径写进了单元，所以
# 下面用 `--binary` 反推才是真正的权威。
if [[ -z "${ECHO_PREFIX:-}" && "$SERVICE_SCOPE" == system ]]; then
    PREFIX=/usr/local
    DEFAULT_BINARY="$PREFIX/libexec/echo-agent-core/echo-agent-core-bin"
fi

SOURCE_DIR=""
BINARY=""
STATUS_FILE=""
UPDATE_MODE=local
UPDATE_SCOPE=auto
CORE_CONFIG=${XDG_CONFIG_HOME:-"$HOME/.config"}/echo-agent-core/core.toml
# 二进制目录里保留多少个历史备份（`<binary>.bak-*` / `<binary>.rollback*`）。
# 每次安装/更新都会留下上一版二进制，多年累积会白占数百 MiB——实测一天内
# 多次部署后单目录堆到 308 MiB / 12 个文件。默认保留最近 4 个（够回滚几版），
# 可用 ECHO_KEEP_BACKUPS 覆盖（0 = 只留本次的 .rollback；非数字或负数回落默认 4）。
KEEP_BACKUPS=${ECHO_KEEP_BACKUPS:-4}

usage() {
    cat <<'EOF'
Usage: scripts/update.sh [options]

Rebuild EchoAgentCore and atomically replace the installed binary, then
restart the Core service if it is running. After the restart the updater
verifies the new binary's built-in module manifests (module-aware update):
every built-in module id must be present in the running binary.

Options:
  --source <dir>   Source tree to build. Default: this checkout when it
                   contains Cargo.toml, else $HOME/.local/share/echo-agent-core/source
  --binary <path>  Installed binary to replace. Default:
                   $HOME/.local/libexec/echo-agent-core/echo-agent-core-bin
  --status <path>  Update status file. Default:
                   $HOME/.local/state/echo-agent-core/update-status
  --local          Build the source tree as-is, including uncommitted changes
                   (default). No fetch or merge is performed.
  --remote         Fetch and fast-forward the clean managed checkout before
                   building (requires network access and a clean checkout).
  --full           Force a full Core + modules update and Core restart.
  --modules-only   Require an external-module-only change and hot upgrade it;
                   refuse any Core/builtin/config change (fail-closed).
  --config <path>  Core config used by module-upgrade. Default:
                   $HOME/.config/echo-agent-core/core.toml
  -h, --help       Show this help
EOF
}

# 原始命令行：`--remote` 合并到含新脚本的版本后要重入（见下面的 re-exec 段），
# 而解析循环按位置 shift 掉了，所以先留一份。set -u 下用 `+` 展开，空参数也安全。
ORIGINAL_ARGS=("$@")

while (($#)); do
    case "$1" in
        --source)
            SOURCE_DIR=${2:-}
            shift 2
            ;;
        --binary)
            BINARY=${2:-}
            shift 2
            ;;
        --status)
            STATUS_FILE=${2:-}
            shift 2
            ;;
        --local)
            UPDATE_MODE=local
            shift
            ;;
        --remote)
            UPDATE_MODE=remote
            shift
            ;;
        --full)
            UPDATE_SCOPE=full
            shift
            ;;
        --modules-only)
            UPDATE_SCOPE=modules
            shift
            ;;
        --config)
            CORE_CONFIG=$2
            shift 2
            ;;
        --config=*)
            CORE_CONFIG=${1#*=}
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            exit 2
            ;;
    esac
done

if [[ -z "$SOURCE_DIR" ]]; then
    if [[ -f "$PROJECT_ROOT/Cargo.toml" ]]; then
        SOURCE_DIR="$PROJECT_ROOT"
    elif [[ -f "$DEFAULT_SOURCE_DIR/Cargo.toml" ]]; then
        SOURCE_DIR="$DEFAULT_SOURCE_DIR"
    else
        echo "error: --source is required (no Cargo.toml in $PROJECT_ROOT or $DEFAULT_SOURCE_DIR)" >&2
        usage >&2
        exit 2
    fi
fi
[[ -n "$BINARY" ]] || BINARY="$DEFAULT_BINARY"
[[ -n "$STATUS_FILE" ]] || STATUS_FILE="$DEFAULT_STATUS_FILE"

# 模块安装根从二进制反推（`<libexec>/modules`）。二进制是单元里写死的绝对
# 路径，这是唯一不会算错的口径：按 `$HOME` 猜会在 system 作用域（/usr/local）、
# `--prefix` 安装、以及从旧布局迁移来的存量实例上全部指错方向，而指错的表现
# 是"更新完模块还是旧的"——静默失败。
MODULES_DIR="$(dirname -- "$BINARY")/modules"

STATE_DIR=$(dirname -- "$STATUS_FILE")
REVISION_FILE="$STATE_DIR/installed-revision"
LOCK_FILE="$STATE_DIR/update.lock"
PHASE=initializing
TARGET=unknown
ROLLBACK_ACTIVE=0
BIN_REPLACED=0
UPDATER_REPLACED=0
MODULES_REPLACED=0
ROLLBACK_BINARY=""
ROLLBACK_UPDATER=""
# 每个模块二进制本次的回滚副本路径（assoc array；失败时逐个还原）。
declare -A MODULE_ROLLBACKS=() ORIGIN_ROLLBACKS=()
REPLACED_MODULES=()
SELECTED_MODULES=("${MODULE_BINARIES[@]}")
HOT_SWAPPED=()
temporary=""
FINALIZED=0

# 两个脚本都可独立运行。对暂存的程序取摘要，避免把并发换入的文件认作框架产物。
sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum <"$1" | awk '{print tolower($1)}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 <"$1" | awk '{print tolower($1)}'
    else
        openssl dgst -sha256 <"$1" | awk '{print tolower($NF)}'
    fi
}

# 只发布来源凭据；install.json 由 Core 核验后生成，不修改启用配置。
write_module_origin() {
    local origin="$1.origin" kind=$2 digest=$3 tmp
    [[ $digest =~ ^[0-9a-f]{64}$ && ! -d "$origin" ]] || return 1
    tmp=$(mktemp "$origin.new.XXXXXX")
    if ! printf '%s\n%s\n' "$kind" "$digest" >"$tmp" ||
       ! chmod 644 "$tmp" || ! mv -f "$tmp" "$origin"; then
        rm -f "$tmp"
        return 1
    fi
}

write_status() {
    local state=$1 message=$2 revision=${3:-unknown}
    local temporary="$STATUS_FILE.tmp"
    {
        printf 'state=%s\n' "$state"
        printf 'phase=%s\n' "${PHASE:-unknown}"
        printf 'revision=%s\n' "$revision"
        printf 'message=%s\n' "$message"
        printf 'pid=%s\n' "$$"
        printf 'updated_at=%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    } >"$temporary"
    mv -f "$temporary" "$STATUS_FILE"
}

# Keep only the N most recent binary backups in the install directory.
#
# Why: every install/update keeps a copy of the previous binary
# (`<binary>.bak-*` from manual deploys, `<binary>.rollback*` from failed runs).
# Nothing pruned them, so the directory had grown to 12 files / 308 MiB in a
# single day of iterating. Retention default = 4 (env ECHO_KEEP_BACKUPS).
#
# Never touches the binary itself, the running rollback of THIS run
# (`$ROLLBACK_BINARY`), the revision file, or `update.sh`. Sorting is by mtime
# with a name tie-break so runs in the same second stay deterministic.
prune_backups() {
    local keep=$KEEP_BACKUPS
    local dir
    dir=$(dirname -- "$BINARY")
    [[ -d "$dir" ]] || return 0
    if ! [[ "$keep" =~ ^[0-9]+$ ]]; then
        keep=4
    fi
    local -a candidates=()
    local f
    # glob may not match anything: `nullglob`-style manual expansion.
    shopt -s nullglob
    # 覆盖三类残留（都实测过会堆积）：
    #   <binary>.bak-*        手工部署/历史安装留下的二进制副本
    #   <binary>.rollback*    失败运行留下的回滚副本
    #   <binary>.old          更早期的命名习惯（不在 bak/rollback 之列，
    #                         Panel 侧实测残留 4.8 MiB 未被任何规则覆盖；
    #                         Core 侧当前无此文件，一并纳入以免将来漏）
    for f in "$BINARY".bak-* "$BINARY".rollback* "$BINARY".old; do
        # 保护本次运行仍在用的回滚文件（失败时还要靠它还原）
        if [[ -n "${ROLLBACK_BINARY:-}" && "$f" == "$ROLLBACK_BINARY" ]]; then
            continue
        fi
        candidates+=("$f")
    done
    shopt -u nullglob
    local total=${#candidates[@]}
    (( total > keep )) || return 0
    # 新 → 旧：mtime 倒序，同 mtime 用名字倒序兜底（时间戳后缀保证可比）
    local -a sorted=()
    # `ls -1t` 按 mtime 新→旧排序（同一秒内按名字，时间戳后缀保证可比）。
    # mapfile 直接吃 NUL/换行分隔都行，避免 xargs 的引号/空参数坑。
    mapfile -t sorted < <(ls -1t -- "${candidates[@]}" 2>/dev/null || true)
    local removed=0
    local i
    for (( i = keep; i < ${#sorted[@]}; i++ )); do
        rm -f -- "${sorted[$i]}" && removed=$((removed + 1))
    done
    if (( removed > 0 )); then
        echo "pruned $removed old binary backup(s); kept $keep (ECHO_KEEP_BACKUPS)"
    fi
}

# Restore the previous binary / updater / revision and restart Core if it was
# active before this update. Best-effort: every step tolerates failure.
rollback_installation() {
    if [[ -n "$ROLLBACK_BINARY" && -x "$ROLLBACK_BINARY" ]]; then
        mv -f "$ROLLBACK_BINARY" "$BINARY" || true
    elif ((BIN_REPLACED)); then
        rm -f "$BINARY" || true
    fi
    if ((MODULES_REPLACED)); then
        local _p
        # 只还原本次已动过的程序；原来没有的文件不能在回退后留下。
        for _p in "${REPLACED_MODULES[@]}"; do
            if [[ -n "${MODULE_ROLLBACKS[$_p]:-}" ]]; then
                mv -f "${MODULE_ROLLBACKS[$_p]}" "$MODULES_DIR/$_p/$_p" || true
            else
                rm -f "$MODULES_DIR/$_p/$_p" || true
            fi
            if [[ -n "${ORIGIN_ROLLBACKS[$_p]:-}" ]]; then
                mv -f "${ORIGIN_ROLLBACKS[$_p]}" "$MODULES_DIR/$_p/$_p.origin" || true
            else
                rm -f "$MODULES_DIR/$_p/$_p.origin" || true
            fi
        done
        MODULES_REPLACED=0
    fi
    if [[ -n "$ROLLBACK_UPDATER" && -f "$ROLLBACK_UPDATER" ]]; then
        mv -f "$ROLLBACK_UPDATER" "$(dirname -- "$BINARY")/update.sh" || true
    elif ((UPDATER_REPLACED)); then
        rm -f "$(dirname -- "$BINARY")/update.sh" || true
    fi
    if [[ -n "${installed:-}" ]]; then
        revision_restore="${REVISION_FILE}.restore.$$"
        printf '%s\n' "$installed" >"$revision_restore"
        mv -f "$revision_restore" "$REVISION_FILE" || true
    else
        rm -f "$REVISION_FILE" || true
    fi
    if [[ "$UPDATE_SCOPE" == modules ]] && (( ${core_was_active:-0} )); then
        local _p
        for _p in "${HOT_SWAPPED[@]}"; do
            "$BINARY" --config "$CORE_CONFIG" module-upgrade --binary "$MODULES_DIR/$_p/$_p" --timeout 30 >/dev/null 2>&1 || true
        done
    elif [[ "$UPDATE_SCOPE" != modules ]] && (( ${core_was_active:-0} )); then
        "${SYSTEMCTL[@]}" restart echo-agent-core.service >/dev/null 2>&1 || true
    fi
}

# Record a definitive failure state: roll back when a binary/updater was
# already replaced, otherwise just mark the run as failed. Idempotent.
finalize_failure() {
    local code=$1 reason=$2
    if ((FINALIZED == 1)); then
        return
    fi
    FINALIZED=1
    trap - ERR EXIT
    set +e
    if [[ -n "$temporary" ]]; then rm -f "$temporary"; fi
    if ((BIN_REPLACED || UPDATER_REPLACED || MODULES_REPLACED)); then
        ROLLBACK_ACTIVE=1
        rollback_installation
        write_status rolled_back "$reason; restored previous installation" "${installed:-unknown}" || true
    else
        write_status failed "$reason" "${TARGET:-unknown}" || true
    fi
}

on_error() {
    local code=$?
    finalize_failure "$code" "update failed during $PHASE"
    exit "$code"
}
trap on_error ERR

# EXIT trap: always leave a terminal state. Covers signals (SIGTERM from
# systemd timeouts, Ctrl+C, killed tool sessions) and any path that bypassed
# the ERR trap, so the status file can never stay stuck at "running" while
# systemd reports a failure.
on_exit() {
    local code=$?
    trap - EXIT ERR
    if [[ -n "$temporary" ]]; then
        rm -f "$temporary" 2>/dev/null || true
    fi
    if ((FINALIZED == 0)) && ((code != 0)); then
        set +e
        if ((BIN_REPLACED || UPDATER_REPLACED || MODULES_REPLACED)); then
            ROLLBACK_ACTIVE=1
            rollback_installation
            write_status rolled_back "update interrupted (exit $code) during $PHASE; restored previous installation" "${installed:-unknown}" || true
        else
            write_status failed "update interrupted (exit $code) during $PHASE" "${TARGET:-unknown}" || true
        fi
    fi
}
trap on_exit EXIT

install -d -m 755 "$STATE_DIR" "$(dirname -- "$BINARY")"
exec 9>"$LOCK_FILE"
if ! flock -n 9; then
    write_status busy "another update is already running"
    FINALIZED=1
    exit 0
fi

# Holding the lock means no other update is running, so a leftover "running"
# state belongs to an interrupted attempt. Record it before continuing.
# 例外：本进程是上一轮 `exec` 交棒来的（`ECHO_UPDATER_REEXEC=1`，同一个 PID、
# 同一把锁），那条 running 是**本次尝试自己**刚写的，不是中断残留。
if [[ "${ECHO_UPDATER_REEXEC:-0}" != 1 ]] \
    && [[ -f "$STATUS_FILE" ]] && grep -q '^state=running' "$STATUS_FILE" 2>/dev/null; then
    write_status interrupted "previous update was interrupted; starting a new attempt" "$(cat "$REVISION_FILE" 2>/dev/null || true)"
fi
installed=$(cat "$REVISION_FILE" 2>/dev/null || true)
core_was_active=0
if "${SYSTEMCTL[@]}" is-active --quiet echo-agent-core.service 2>/dev/null; then
    core_was_active=1
fi

for command in cargo git install systemctl; do
    command -v "$command" >/dev/null 2>&1 || {
        write_status failed "required command not found: $command"
        FINALIZED=1
        exit 1
    }
done
if [[ ! -f "$SOURCE_DIR/Cargo.toml" ]]; then
    write_status failed "source Cargo.toml is missing"
    FINALIZED=1
    exit 1
fi
current=$(git -C "$SOURCE_DIR" rev-parse HEAD 2>/dev/null || echo unknown)
if [[ "$UPDATE_MODE" == local ]]; then
    TARGET="local:$current"
    if ! git -C "$SOURCE_DIR" diff --quiet 2>/dev/null \
        || ! git -C "$SOURCE_DIR" diff --cached --quiet 2>/dev/null \
        || [[ -n "$(git -C "$SOURCE_DIR" ls-files --others --exclude-standard 2>/dev/null)" ]]; then
        TARGET+="+dirty"
    fi
    write_status running "building local source tree" "$TARGET"
else
    if [[ ! -d "$SOURCE_DIR/.git" ]]; then
        write_status failed "managed source checkout is missing"
        FINALIZED=1
        exit 1
    fi
    if ! git -C "$SOURCE_DIR" diff --quiet || ! git -C "$SOURCE_DIR" diff --cached --quiet; then
        write_status failed "managed source has tracked local changes; refusing to overwrite"
        FINALIZED=1
        exit 1
    fi

    branch=$(git -C "$SOURCE_DIR" branch --show-current)
    if [[ -z "$branch" ]]; then
        write_status failed "managed source is on a detached HEAD"
        FINALIZED=1
        exit 1
    fi

    PHASE=fetching
    write_status running "fetching origin/$branch" "$current"
    git -C "$SOURCE_DIR" fetch --prune origin "$branch"
    TARGET=$(git -C "$SOURCE_DIR" rev-parse FETCH_HEAD)
    if ! git -C "$SOURCE_DIR" merge-base --is-ancestor "$current" "$TARGET"; then
        write_status failed "origin/$branch is not a fast-forward" "$current"
        FINALIZED=1
        exit 1
    fi
    git -C "$SOURCE_DIR" merge --ff-only "$TARGET"

    # ── 自交棒：本次合并可能改到本脚本自身 ──────────────────────────────
    # bash 在启动时就把整份脚本读进内存了；`git merge` 之后磁盘上的是新脚本，
    # 但**继续往下执行的是旧逻辑**。凡是"新版本要装新东西 / 新增一步安装"的
    # 升级，旧逻辑都不知道该做什么，于是整整晚一个版本才生效——实测
    # 0.1.0 → 0.3.0：新版本要在 `libexec/modules` 下装模块二进制，而升级当场
    # 一行安装代码都没跑，目录都没建，全程无报错、看起来成功。
    #
    # 所以合并后先看本脚本是否在本轮变更；是就用新脚本重新跑一遍（同一批参数）。
    # `exec` 而不是子进程：fd 9 的锁随之交给新进程（同一个 PID，systemd 的
    # TimeoutStartSec 也继续算在这一个进程上），新脚本重开 fd 9 时旧锁自然释放，
    # 中间不存在"父进程攥着锁、子进程 flock -n 报 busy 直接退出"的坑。
    # 守卫变量保证只交棒一次：万一两版对同一差异判读不一致，也不会无限循环。
    if [[ "${ECHO_UPDATER_REEXEC:-0}" != 1 ]] \
        && ! git -C "$SOURCE_DIR" diff --quiet "$current" "$TARGET" -- scripts/update.sh 2>/dev/null; then
        export ECHO_UPDATER_REEXEC=1
        write_status running "scripts/update.sh changed by this revision; re-executing the new updater" "$TARGET"
        echo "==> scripts/update.sh changed in this update; handing over to the new version" >&2
        exec bash "$SOURCE_DIR/scripts/update.sh" "${ORIGINAL_ARGS[@]}"
    fi

    # 快路径：修订号一致还不够——模块二进制可能没装（旧脚本漏装 / 手工删过）。
    # 那种安装看起来"已是最新"，实际跑的是内置那份；不修就一直修不好。
    if [[ "$installed" == "$TARGET" && -x "$BINARY" ]]; then
        missing_installed=""
        for _p in "${SELECTED_MODULES[@]}"; do
            [[ -x "$MODULES_DIR/$_p/$_p" ]] || missing_installed+=" $_p"
        done
        unset _p
        if [[ -z "$missing_installed" ]]; then
            write_status current "already up to date" "$TARGET"
            FINALIZED=1
            exit 0
        fi
        echo "==> revision matches but module binaries are missing:${missing_installed}; repairing" >&2
    fi
fi

revision_base() {
    local value=${1#local:}
    value=${value%+dirty}
    if [[ "$value" =~ ^[0-9a-fA-F]{40}$ ]]         && git -C "$SOURCE_DIR" cat-file -e "$value^{commit}" 2>/dev/null; then
        printf '%s\n' "$value"
    fi
}

# 可信基线不明确或含任何非受管模块路径时 fail-closed 到完整更新。
select_update_scope() {
    local base=$1 path module matched
    [[ "$UPDATE_SCOPE" == full ]] && return
    base=$(revision_base "$base")
    if [[ -z "$base" ]]; then
        if [[ "$UPDATE_SCOPE" == modules ]]; then
            echo "cannot prove module-only scope: installed revision is unavailable" >&2
            return 1
        fi
        UPDATE_SCOPE=full
        return
    fi
    local -a changed=()
    mapfile -t changed < <(
        git -C "$SOURCE_DIR" diff --name-only "$base" --
        git -C "$SOURCE_DIR" ls-files --others --exclude-standard
    )
    if ((${#changed[@]} == 0)); then
        if [[ "$UPDATE_SCOPE" == modules ]]; then
            echo "no external module changes detected" >&2
            return 1
        fi
        UPDATE_SCOPE=full
        return
    fi
    SELECTED_MODULES=()
    for path in "${changed[@]}"; do
        matched=0
        for module in "${MODULE_BINARIES[@]}"; do
            # 变量是 `$module`（单数，循环变量），不是不存在的 `$modules`。
            # 后者在 `[[ ]]` 里**不会报错**（`set -u` 对算术/数组之外的空展开
            # 不拦），只会静默展开成空串 → 模式变成 `source/modules//*` →
            # 永远不匹配 → `SELECTED_MODULES` 恒空 → 模块从来没被自更新替换过。
            # 直到 `MODULE_BINARIES` 有了第一个成员（agent-module-mcp）才暴露：
            # 构建产物 6.2 MB，装机目录里还是上一次手动 install 的 7.9 MB。
            if [[ "$path" == "source/modules/$module/"* ]]; then
                matched=1
                if [[ ! " ${SELECTED_MODULES[*]} " =~ " $module " ]]; then
                    SELECTED_MODULES+=("$module")
                fi
                break
            fi
        done
        if ((!matched)); then
            if [[ "$UPDATE_SCOPE" == modules ]]; then
                echo "refusing module-only update: non-module path changed: $path" >&2
                return 1
            fi
            UPDATE_SCOPE=full
            SELECTED_MODULES=("${MODULE_BINARIES[@]}")
            return
        fi
    done
    UPDATE_SCOPE=modules
}

scope_base=${installed:-}
if [[ "$UPDATE_MODE" == remote ]]; then scope_base=$current; fi
select_update_scope "$scope_base"
PHASE=building
if [[ "$UPDATE_SCOPE" == modules ]]; then
    write_status running "hot-building external modules: ${SELECTED_MODULES[*]}" "$TARGET"
    module_build_args=(build --release --locked)
else
    write_status running "building revision $TARGET" "$TARGET"
    module_build_args=(build --release --locked -p echo-agent-core)
fi
for _module in "${SELECTED_MODULES[@]}"; do
    module_build_args+=(-p "$_module")
done
cargo "${module_build_args[@]}" --manifest-path "$SOURCE_DIR/Cargo.toml"

PHASE=installing
# 出厂技能同步（2026-10 技能分层）：自更新只滚出厂层——把新检出里的
# skills/ 刷新到只读层 skills-builtin/；用户技能层（skills/ 数据目录）
# 绝不触碰。目录不存在（旧部署未迁移过）时静默跳过，由下次 install 补齐。
BUILTIN_SKILLS_DIR="$DATA_HOME/echo-agent-core/skills-builtin"
if [[ "$UPDATE_SCOPE" != modules && -d "$BUILTIN_SKILLS_DIR" && -d "$SOURCE_DIR/skills" ]]; then
    # 逐技能目录同步，且**绝不带 .git**（2026-10-18 实况：一次 git 安装的
    # 技能让自更新整体失败）：
    # ① `git clone` 出来的 `.git/objects/pack/*` 是 0400 只读位，`cp -a`
    #    第二次覆盖同一路径时打不开写 → `Permission denied` → 脚本 exit 1，
    #    二进制已构建却没装上，更新半途而废；
    # ② 运行期只用 SKILL.md；git 历史属于 `skills/`（用户层），更新/回滚
    #    都在那一侧做，出厂层留一份拷贝没有意义。
    # 顺带只同步带 SKILL.md 的目录：`.sources.json` 等来源记录不该进只读层。
    for _skill_src in "$SOURCE_DIR"/skills/*/; do
        [[ -f "$_skill_src/SKILL.md" ]] || continue
        _skill_name=$(basename -- "$_skill_src")
        _skill_dst="$BUILTIN_SKILLS_DIR/$_skill_name"
        if command -v rsync >/dev/null 2>&1; then
            rsync -a --delete --exclude='/.git/' "$_skill_src" "$_skill_dst/"
        else
            rm -rf "$_skill_dst"
            cp -a "$_skill_src" "$_skill_dst"
        fi
        rm -rf "$_skill_dst/.git"
    done
    # 反向清理（2026-11）：上面只同步「源里仍然存在」的技能——源里**删掉**的
    # 技能根本不进循环，于是旧部署的只读层会永远留着它。实测后果：Core 先前
    # 把几个旧技能迁给各自模块，部署里这些目录在 skills-builtin/ 存活了 9 天，
    # Panel 照旧列出并触发它们（容器里连对应模块都没装）。
    #
    # 判据：只看**还含 SKILL.md 的目录**。那正是技能发现逻辑会加载的东西
    # （`SkillRegistry::discover` 递归找 SKILL.md）；其它残留（备份、临时文件）
    # 不归本脚本管，删了可能伤人。
    for _skill_dst in "$BUILTIN_SKILLS_DIR"/*/; do
        [[ -d "$_skill_dst" ]] || continue
        _skill_name=$(basename -- "$_skill_dst")
        [[ -f "$SOURCE_DIR/skills/$_skill_name/SKILL.md" ]] && continue
        [[ -n "$(find "$_skill_dst" -name SKILL.md -print -quit 2>/dev/null)" ]] || continue
        rm -rf "$_skill_dst"
        echo "    pruned stale factory skill: $_skill_name"
    done
    unset _skill_dst _skill_name
    unset _skill_src
fi

# fabric-arch 版本门禁（2026-11）：进程内模块（Panel / subagent / workspace /
# prodoc）与 Core 必须锁同一个 `echo-module`——两份 `Module` trait 会让编译
# 直接失败，而错误信息是「expected `Module`, found `Module`」，无法定位。
# 检查放在安装二进制**之前**：不一致就不该把这次构建推上去。
# 只告警不阻断：本机可能只检出部分仓（CI/容器里通常只有 Core），缺仓时脚本
# 会跳过；真漂移时人已经在看日志了。
if [[ -x "$SOURCE_DIR/scripts/check-fabric-arch-sync.sh" ]]; then
    if ! "$SOURCE_DIR/scripts/check-fabric-arch-sync.sh"; then
        echo "    WARNING: fabric-arch 版本漂移（见上），本次更新继续但请尽快对齐" >&2
    fi
fi

if [[ "$UPDATE_SCOPE" != modules ]]; then
    temporary=$(mktemp "${BINARY}.new.XXXXXX")
    install -m 755 "$SOURCE_DIR/target/release/echo-agent-core" "$temporary"
    rollback="${BINARY}.rollback"
    ROLLBACK_BINARY="$rollback"
    if [[ -x "$BINARY" ]]; then
        rollback_temporary=$(mktemp "${rollback}.new.XXXXXX")
        install -m 755 "$BINARY" "$rollback_temporary"
        mv -f "$rollback_temporary" "$rollback"
    fi
    mv -f "$temporary" "$BINARY"
    BIN_REPLACED=1
    temporary=""
    prune_backups || true
fi

# ── 进程外模块二进制同步（与 Core 同一版本）──
# Core 与模块必须配套升级：`Hello.config` 的字段语义、协议 capabilities
# 都在同一份仓库里演进。逐个版本化替换（旧文件留 `.rollback`），任何一个
# 失败都由 finalize_failure → rollback_installation 把**全部**模块还原回
# 上一版，不留"半新半旧"的组合。
# 目录不存在（旧部署尚未跑过新 install.sh）时静默创建——自更新不该因为
# 多了个目录就失败。
if ((${#SELECTED_MODULES[@]} > 0)); then
    install -d -m 755 "$MODULES_DIR"
    module_failed=0
    for _module in "${SELECTED_MODULES[@]}"; do
        module_dir="$MODULES_DIR/$_module"
        module_source="$SOURCE_DIR/target/release/$_module"
        if [[ ! -x "$module_source" ]]; then
            echo "warning: module binary missing after build: $module_source" >&2
            module_failed=1
            continue
        fi
        install -d -m 755 "$module_dir"
        temporary=$(mktemp "$module_dir/$_module.new.XXXXXX")
        install -m 755 "$module_source" "$temporary"
        if ! module_digest=$(sha256_file "$temporary"); then
            echo "error: cannot hash module $_module" >&2
            false
        fi
        module_rollback="$module_dir/$_module.rollback"
        [[ ! -d "$module_dir/$_module" && ! -d "$module_dir/$_module.origin" ]]
        if [[ -f "$module_dir/$_module" ]]; then
            module_rollback_tmp=$(mktemp "${module_rollback}.new.XXXXXX")
            cp -p "$module_dir/$_module" "$module_rollback_tmp"
            mv -f "$module_rollback_tmp" "$module_rollback"
            MODULE_ROLLBACKS["$_module"]=$module_rollback
        fi
        if [[ -f "$module_dir/$_module.origin" ]]; then
            origin_backup=$(mktemp "$module_dir/$_module.origin.rollback.XXXXXX")
            cp -p "$module_dir/$_module.origin" "$origin_backup"
            ORIGIN_ROLLBACKS["$_module"]=$origin_backup
        fi
        REPLACED_MODULES+=("$_module")
        MODULES_REPLACED=1
        mv -f "$temporary" "$module_dir/$_module"
        temporary=""
        write_module_origin "$module_dir/$_module" framework_source "$module_digest"
    done
    unset _module module_dir module_source module_rollback module_rollback_tmp module_digest origin_backup
    if ((module_failed)); then
        false
    fi
fi

if [[ "$UPDATE_SCOPE" == modules ]] && ((core_was_active)); then
    PHASE=upgrading_modules
    if [[ ! -x "$BINARY" || ! -f "$CORE_CONFIG" ]]; then
        echo "module hot upgrade requires the installed Core CLI and config: $BINARY / $CORE_CONFIG" >&2
        false
    fi
    for _module in "${SELECTED_MODULES[@]}"; do
        module_dir="$MODULES_DIR/$_module"
        write_status running "hot upgrading $_module; core stays active" "$TARGET"
        "$BINARY" --config "$CORE_CONFIG" module-upgrade --binary "$module_dir/$_module" --timeout 30
        HOT_SWAPPED+=("$_module")
    done
elif ((core_was_active)); then
    PHASE=restarting
    # 重启前先落一个"即将重启"的中间终态：正在轮询 update-status 的 agent
    # （self-update 流程）看到 restarting 就应立即结束当前 turn，而不是等
    # state=updated——updated 在重启与健康检查之后才写入，等它的 turn 会被
    # 自己的重启杀死（排空窗口耗尽后 SIGKILL，遗留僵尸 running 工具条目）。
    write_status restarting "binary installed; restarting core (active turns drain first)" "$TARGET"
    if ! "${SYSTEMCTL[@]}" restart echo-agent-core.service; then
        restart_failed=1
    else
        restart_failed=1
        healthy_checks=0
        for _ in {1..15}; do
            sleep 1
            if "${SYSTEMCTL[@]}" is-active --quiet echo-agent-core.service; then
                ((healthy_checks += 1))
                if ((healthy_checks >= 3)); then
                    restart_failed=0
                    break
                fi
            else
                healthy_checks=0
            fi
        done
    fi
    if ((restart_failed)); then
        false
    fi

    # ── 平台侧连接的恢复不在本脚本 ──
    #
    # 容器编排与连接恢复是**实例模块自己的部署形状**：Core 的自更新脚本不该
    # 认识任何具体平台，也不该去等某个平台的连接恢复。
    #
    # 需要「装完模块并确认平台已恢复」的场景，走对应实例模块自己的部署脚本
    # （各模块仓的 scripts/ 下有各自的等待 + 兜底 + 回滚）。
    #
    # 因此 Core 自更新成功后只保证「Core 自己健康」，平台侧连接由平台模块
    # 自负；真要确认恢复，请在那之后调用该模块部署脚本的检查入口（--check）。
fi

if [[ "$UPDATE_SCOPE" != modules && -f "$SOURCE_DIR/scripts/update.sh" ]]; then
    PHASE=refreshing_updater
    updater="$(dirname -- "$BINARY")/update.sh"
    updater_temporary=$(mktemp "${updater}.new.XXXXXX")
    if [[ -f "$updater" ]]; then
        ROLLBACK_UPDATER="${updater}.rollback"
        updater_rollback_temporary=$(mktemp "${ROLLBACK_UPDATER}.new.XXXXXX")
        install -m 755 "$updater" "$updater_rollback_temporary"
        mv -f "$updater_rollback_temporary" "$ROLLBACK_UPDATER"
    fi
    install -m 755 "$SOURCE_DIR/scripts/update.sh" "$updater_temporary"
    mv -f "$updater_temporary" "$updater"
    UPDATER_REPLACED=1
fi

PHASE=committing
revision_temporary=$(mktemp "${REVISION_FILE}.new.XXXXXX")
printf '%s\n' "$TARGET" >"$revision_temporary"
mv -f "$revision_temporary" "$REVISION_FILE"
# ── 模块感知校验：确认新二进制内含全部内置模块 manifest（id/kind）。 ──
# 校验失败不视为更新失败（二进制已替换并运行），仅警告并记录。
if [[ "$UPDATE_SCOPE" != modules ]]; then
    PHASE=verifying_modules
    missing_modules=""
if [[ -x "$BINARY" ]]; then
    # 先落盘再 grep：pipefail 下 `strings | grep -q` 会因 grep -q 提前退出
    # 触发 strings SIGPIPE（退出码 141）而误判全部 missing——与二进制内容无关。
    strings_tmp=$(mktemp "${BINARY}.strings.XXXXXX")
    strings "$BINARY" >"$strings_tmp" || true
    # 与 `echo_agent::modules::BUILTIN_MODULE_IDS` 必须一致（守护测试：
    # source/modules/core/src/instance_manifests.rs 的单测把两侧并起来比）；
    # 移除模块时两处同改。
    # 实例模块 id 自 2026-10 由平台名派生（`echo-agent.instance.<platform>`），
    # 无法静态枚举——校验**前缀**即可确认派生逻辑进了二进制。其余为框架内置。
    expected_ids="echo-agent.instance. echo-agent.tools.builtin echo-agent.shell echo-agent.skills.dir echo-agent.subagent echo-agent.federation echo-agent.provider.llm echo-agent.selfupdate echo-agent.loop.single echo-agent.management.panel echo-agent.session echo-agent.transcript echo-agent.security.sanitize echo-agent.kernel.defs echo-agent.kernel.config echo-agent.kernel.protocol echo-agent.kernel.session echo-agent.prodoc echo-agent.proxy"
    for id in $expected_ids; do
        if ! grep -q "$id" "$strings_tmp"; then
            missing_modules="$missing_modules $id"
        fi
    done
    rm -f "$strings_tmp"
fi
if [[ -n "$missing_modules" ]]; then
    echo "警告：新二进制缺少内置模块 manifest：$missing_modules（请检查构建产物）" >&2
    echo "missing_modules=$missing_modules" >>"$STATUS_FILE"
fi

fi
if [[ "$UPDATE_SCOPE" == modules ]]; then
    write_status updated "external modules hot upgraded; core restart skipped" "$TARGET"
elif [[ "$UPDATE_MODE" == local ]]; then
    write_status updated "installed successfully from local source" "$TARGET"
else
    write_status updated "updated successfully" "$TARGET"
fi
FINALIZED=1
BIN_REPLACED=0
UPDATER_REPLACED=0
MODULES_REPLACED=0
rm -f "$ROLLBACK_BINARY" "$ROLLBACK_UPDATER" "${MODULE_ROLLBACKS[@]}" "${ORIGIN_ROLLBACKS[@]}" || true
MODULE_ROLLBACKS=()
# 成功收尾后再修剪一次：本次的 .rollback 已删除，名额回滚给更早的备份。
ROLLBACK_BINARY=""
ROLLBACK_UPDATER=""
prune_backups || true
