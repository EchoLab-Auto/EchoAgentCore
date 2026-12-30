#!/usr/bin/env bash
# 输入为调用方从指定提交导出的两个可信 git archive；无 .git，无法反查提交。
# 正式构建用 npm ci。仅离线试验：PANEL_NODE_MODULES=/绝对路径/web/node_modules
# 可指定 SOURCE_DATE_EPOCH=Core提交时间；默认取归档中 Cargo.toml 的 mtime。
set -euo pipefail
umask 022
die() { echo "prepare-web: $*" >&2; exit 1; }
[[ $# == 6 ]] || die "usage: bash $0 /CORE /PANEL VERSION CORE_SHA PANEL_SHA /OUT"
core=$1 panel=$2 version=$3 core_sha=$4 panel_sha=$5 out=$6
[[ $core == /* && $panel == /* && $out == /* ]] || die '目录必须为绝对路径'
[[ $version =~ ^[0-9][0-9A-Za-z.+-]*$ ]] || die '版本号不带 v'
[[ $core_sha =~ ^[0-9a-f]{40}$ && $panel_sha =~ ^[0-9a-f]{40}$ ]] || die '需要完整提交 SHA'
for src in "$core" "$panel"; do
    [[ -d $src && ! -e $src/.git ]] || die "需要无 .git 的源码归档：$src"
    [[ $(realpath -m "$out")/ != "$(realpath "$src")/"* ]] || die '输出不能位于源码内'
done
name=protocol-contract-$version
for file in web "$name.tar.gz" "$name.tar.gz.sha256"; do
    [[ ! -e $out/$file && ! -L $out/$file ]] || die "输出已存在：$file"
done
mkdir -p "$out"
work=$(mktemp -d "$out/.prepare-web.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(stat -c %Y "$core/Cargo.toml")}
binding=$panel/web/src/protocol.generated.ts
expected=$(sha256sum < "$binding" | cut -d' ' -f1)

# 只替换构建器的 Git 来源层：归档已由上游完成，仍走 --locked Cargo 生成路径。
python3 -B - "$core" "$core_sha" "$panel_sha" "$version" "$work" "$expected" <<'PY'
import importlib.util
import sys
import tomllib
from pathlib import Path

_, root, sha, panel_sha, version, work, expected = sys.argv
core = Path(root).resolve()
with (core / 'Cargo.lock').open('rb') as f:
    pins = [p.get('source', '').partition('#')[2] for p in tomllib.load(f)['package']
            if p['name'] == 'agent-module-panel']
if pins != [panel_sha]:
    sys.exit('Panel SHA 与 Core Cargo.lock 不符')
script = core / 'scripts/build-protocol-contract.py'
spec = importlib.util.spec_from_file_location('contract', script)
builder = importlib.util.module_from_spec(spec)
spec.loader.exec_module(builder)
if builder.workspace_version(core) != version:
    sys.exit('版本与 Core Cargo.toml 不符')

def archive_metadata(args, cwd):
    if cwd == core and args == ['rev-parse', 'HEAD']:
        return sha
    if cwd == core and args == ['status', '--porcelain', '--untracked-files=normal']:
        return ''
    raise RuntimeError(f'归档不支持 Git 操作：{args}')

def archive_source(path, commit, worktree, tmp):
    if path != core or commit != sha or worktree:
        raise RuntimeError('契约来源与输入归档不符')
    return core, False

builder.git = archive_metadata
builder.materialize_source = archive_source
sys.argv = [str(script), '--source', str(core), '--commit', sha, '--out', work,
            '--expect-ts-sha256', expected, '--target-dir', work + '/target']
sys.exit(builder.main())
PY
bash "$core/scripts/check-panel-protocol.sh" "$work/$name/protocol.generated.ts" "$binding"
python3 -B "$core/scripts/verify-protocol-contract.py" "$work/$name" \
    --expect-ts-sha256 "$expected" --expect-commit "$core_sha" --require-fixtures 8

cp -a "$panel/web" "$work/frontend"
(
    cd "$work/frontend"
    if [[ -n ${PANEL_NODE_MODULES:-} ]]; then
        [[ $PANEL_NODE_MODULES == /* && -d $PANEL_NODE_MODULES ]] || die '需要 node_modules 绝对目录'
        echo '仅离线试验：复制本机依赖，未执行 npm ci' >&2
        cp -a -- "$PANEL_NODE_MODULES/" node_modules
        export npm_config_offline=true
    else
        npm ci
    fi
    # Panel 独立模式：上方已经比对真实绑定，不自动发现宿主机 Core。
    mkdir "$work/home"
    HOME="$work/home" CORE_SOURCE= npm run build
    [[ -s dist/index.html ]] || die '缺少 dist/index.html'
)
(
    cd "$work"
    tar --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner \
        -cf - "$name" | gzip -n > "$name.tar.gz"
    sha256sum "$name.tar.gz" > "$name.tar.gz.sha256"
)
mv -T "$work/frontend/dist" "$out/web"
mv "$work/$name.tar.gz" "$work/$name.tar.gz.sha256" "$out/"
