#!/usr/bin/env bash
# 仅使用临时目录和假程序，不构建、不启动服务。
set -Eeuo pipefail
scripts=$(cd "$(dirname "$0")/.." && pwd)
for file in install update; do bash -n "$scripts/$file.sh"; done
# 假 CLI 必须可执行；部分环境的 /tmp 挂载了 noexec。
root=$(mktemp -d "$HOME/.module-origin.XXXXXX")
trap 'rm -rf "$root"' EXIT
export HOME="$root" XDG_DATA_HOME="$root/data" ECHO_SERVICE_SCOPE=user
cd "$root"
lib="$root/custom libexec"
modules="$lib/modules"
name=agent-module-mcp
exe="$modules/$name/$name"
mkdir -p "$modules/manual" unpack/modules/{extra,agent-module-mcp} src/target/release mock state
printf 'enabled = false\n' > modules.toml
printf manual > "$modules/manual/manual"
printf abc > "unpack/modules/$name/$name"
printf abc > unpack/modules/extra/extra
printf xyz > "src/target/release/$name"
chmod +x "src/target/release/$name"
abc=ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad
xyz=3608bca1e44ea6c4d268eb6db02260269892c0b42b86bbf1e77a6fa16c3c9282
check() {
    [[ -x $1 && ! -e $(dirname "$1")/install.json ]]
    printf '%s\n%s\n' "$2" "$3" | cmp - "$1.origin"
    [[ ! -e "$modules/manual/manual.origin" && $(cat modules.toml) == 'enabled = false' ]]
}
# 执行安装器的原始事务、模块循环与函数，跳过下载、构建、单元注册。
cat > install-test <<'SH'
set -Eeuo pipefail
INSTALL_MODE=$1
MODULES_DIR="$PWD/custom libexec/modules"
LIBEXEC_DIR="$PWD/custom libexec"
UNPACK_DIR=$PWD/unpack SOURCE_DIR=$PWD/src STATE_DIR=$PWD/state BIN_DIR=$PWD/bin
PANEL_WEB_DIR=$PWD/web CORE_UNIT_FILE=$PWD/unit UPDATE_UNIT_FILE=''
CORE_CONFIG=$PWD/core.toml MODULES_CONFIG=$PWD/modules.toml STATUS_FILE=$PWD/state/status
SYSTEMCTL=(true)
# 隐藏 GNU 工具，强制使用 macOS 的 shasum 路径。
command() { if [[ $* == '-v sha256sum' ]]; then return 1; fi; builtin command "$@"; }
SH
sed -n '/^MODULE_BINARIES=(/,/^)/p; /^sha256_file() {/,/^}/p; /^write_module_origin() {/,/^}/p; /^ROLLBACK_DIR=/,/^trap install_rollback ERR/p; /^install_one_module() {/,/^INSTALL_PHASE=config/p' "$scripts/install.sh" >> install-test
bash install-test binary
check "$exe" framework_binary "$abc"
check "$modules/extra/extra" framework_binary "$abc"
mkdir unpack/modules/zzz
printf xyz > unpack/modules/extra/extra
if bash install-test binary; then exit 1; fi
check "$modules/extra/extra" framework_binary "$abc"
cmp "$modules/extra/extra" "unpack/modules/$name/$name"
bash install-test source
check "$exe" framework_source "$xyz"
check "$modules/extra/extra" framework_binary "$abc"

# 运行完整更新脚本，替身只模拟外部命令和热更新 CLI。
touch src/Cargo.toml core.toml
printf '%040d\n' 1 > state/installed-revision
cat > mock/git <<'SH'
#!/bin/bash
case "$3" in
    rev-parse) printf '%040d\n' 1 ;;
    diff) if [[ $4 == --name-only ]]; then echo source/modules/agent-module-mcp/src/main.rs; fi ;;
esac
SH
printf '#!/bin/bash\nexit 0\n' > mock/cargo
cp mock/cargo mock/systemctl
cat > "$lib/core" <<'SH'
#!/bin/bash
[[ "$5" == "$EXPECTED" && -f "$5.origin" && ${FAIL_HOT:-0} == 0 ]]
SH
chmod +x mock/* "$lib/core"
export PATH="$PWD/mock:$PATH" EXPECTED="$exe"
update() {
    bash "$scripts/update.sh" --local --modules-only --source "$PWD/src" \
        --binary "$lib/core" --config "$PWD/core.toml" --status "$PWD/state/status"
}
printf abc > "src/target/release/$name"
update
check "$exe" framework_source "$abc"
[[ -z $(find "$modules" -name '*.rollback*' -o -name '*.new.*') ]]
printf xyz > "src/target/release/$name"
# 注入侧车发布失败：旧标记不能被截断，临时文件必须清除。
cat > mock/mv <<'SH'
#!/bin/bash
if [[ $2 == *.origin.new.* && $3 == "$EXPECTED.origin" ]]; then exit 1; fi
exec /bin/mv "$@"
SH
chmod +x mock/mv
if update; then exit 1; fi
rm mock/mv
check "$exe" framework_source "$abc"
cmp "$exe" "unpack/modules/$name/$name"
[[ -z $(find "$modules" -name '*.rollback*' -o -name '*.new.*') ]]
export FAIL_HOT=1
if update; then exit 1; fi
grep -q '^state=rolled_back$' state/status
check "$exe" framework_source "$abc"
cmp "$exe" "unpack/modules/$name/$name"
rm "$exe.origin"
if update; then exit 1; fi
[[ ! -e "$exe.origin" ]]
cmp "$exe" "unpack/modules/$name/$name"
rm "$exe"
if update; then exit 1; fi
[[ ! -e "$exe" && ! -e "$exe.origin" ]]
rm "src/target/release/$name"
if update; then exit 1; fi
[[ ! -e "$exe" && ! -e "$exe.origin" ]]
check "$modules/extra/extra" framework_binary "$abc"
echo 'module-origin: OK'
