#!/usr/bin/env bash
# Local release driver. Build only from a trusted, pinned tag, never the working tree.
set -euo pipefail
umask 077
unset GH_TOKEN GITHUB_TOKEN ECHO_EXTERNAL_MODULES_LOCK PANEL_NODE_MODULES
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
die() { echo "release: $*" >&2; exit 1; }
version=${1:-}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die 'usage: release.sh 0.3.14 [--target PLATFORM | --prepare | --verify | --plan]'
shift
case ${1:-all} in
  all) targets=(linux-x86_64 linux-aarch64); mode=all; [[ $# == 0 ]] || die 'unexpected arguments';;
  --target) [[ $# == 2 ]] || die 'expected one platform'; mode=single
    case $2 in linux-x86_64|linux-aarch64|macos-x86_64|macos-aarch64) targets=("$2");; *) die 'invalid platform';; esac;;
  --prepare|--verify|--plan) mode=$1; [[ $# == 1 ]] || die 'unexpected arguments';;
  *) die 'unknown option';;
esac
sha=$(git -C "$root" rev-parse --verify "refs/tags/v$version^{commit}")
base=${RELEASE_DIR:-$HOME/.cache/echo-release}
[[ $base == /* ]] || die 'RELEASE_DIR must be absolute'
run=$base/v$version-$sha
mkdir -p "$run"
# fcntl is available on both Linux and macOS, unlike the flock CLI.
if [[ ${EA_LOCKED_PID:-} != $$ ]]; then
  exec python3 -c 'import fcntl,os,sys
fd=os.open(sys.argv[1],os.O_CREAT|os.O_RDWR,0o600)
fcntl.flock(fd,fcntl.LOCK_EX|fcntl.LOCK_NB)
os.set_inheritable(fd,True)
os.environ["EA_LOCKED_PID"]=str(os.getpid())
os.execvp("bash",["bash",*sys.argv[2:]])' "$run/lock" "$here/release.sh" "$version" "$@"
fi
stage=$(mktemp -d "$run/staging.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
export SOURCE_DATE_EPOCH=$(git -C "$root" show -s --format=%ct "$sha")
core=$stage/core
out=$run/assets
snapshot() {
  local repo=$1 revision=$2 dest=$3
  [[ $(git -C "$repo" rev-parse --verify "$revision^{commit}") == "$revision" ]] || die "missing commit $revision in $repo"
  mkdir "$dest"
  git -C "$repo" archive "$revision" | tar -xf - -C "$dest"
}
snapshot "$root" "$sha" "$core"
bash "$core/scripts/bump-version.sh" "$version" --check
panel=$(python3 - "$core/Cargo.lock" <<'PY'
import re, sys, tomllib
with open(sys.argv[1],'rb') as f:
    packages = tomllib.load(f)['package']
source, = [p['source'] for p in packages if p['name']=='agent-module-panel']
m = re.fullmatch(r'git\+https://github\.com/EchoLab-Auto/EchoAgentPanel\?rev=([a-f0-9]{40})#\1', source)
if not m: sys.exit('unexpected or unpinned Panel source')
print(m[1])
PY
)
modules() { bash "$core/scripts/release/external-modules.sh" "$@"; }
modules validate
[[ $(modules list-keys tarball) == checklist ]] || die 'unexpected external module set'
checklist=$(modules field checklist commit)
printf 'Core %s\nPanel %s\nChecklist %s\nOutput %s\n' "$sha" "$panel" "$checklist" "$out"
if [[ $mode == --verify ]]; then
  python3 "$here/publish.py" "$version" "$out" "$sha"
  exit
fi
snapshot "${PANEL_REPO:-$root/../../echo-agent-panel/source}" "$panel" "$stage/panel"
snapshot "${CHECKLIST_REPO:-$HOME/src/agent-module-checklist}" "$checklist" "$stage/checklist"
[[ -s $stage/checklist/Cargo.lock ]] || die 'missing external module lock'
[[ $mode != --plan ]] || exit 0
mkdir -p "$out" "$stage/result"
common_hash() {
  (cd "$1" && python3 - <<'PY'
import hashlib, json, pathlib
paths = sorted(pathlib.Path('.').rglob('*'))
if any(path.is_symlink() for path in paths):
    raise SystemExit('unexpected symlink in common outputs')
print(json.dumps({str(p): hashlib.sha256(p.read_bytes()).hexdigest()
                  for p in paths if p.is_file()}, sort_keys=True))
PY
  )
}
# Keep the same frontend and protocol archive when retrying a failed platform.
if [[ ! -d $run/common ]]; then
  bash "$here/prepare-web.sh" "$core" "$stage/panel" "$version" "$sha" "$panel" "$stage/common"
  test -s "$stage/common/web/index.html"
  common_hash "$stage/common" > "$stage/common.sha"
  mv "$stage/common.sha" "$run/common.sha"
  mv "$stage/common" "$run/common"
fi
common_hash "$run/common" | cmp - "$run/common.sha"
cp "$run/common"/protocol-contract-*.tar.gz{,.sha256} "$out/"
[[ $mode != --prepare ]] || exit 0
for target in "${targets[@]}"; do
  echo "Building $target"
  bash "$here/build-target.sh" "$core" "$stage/checklist" "$target" "$stage/$target"
  python3 "$here/package.py" "$core" "$target" "$version" "$sha" "$panel" "$stage/$target" "$run/common/web" "$stage/result"
  mv "$stage/result"/*.tar.gz{,.sha256} "$out/"
done
if [[ $mode == all ]]; then python3 "$here/publish.py" "$version" "$out" "$sha"; fi
