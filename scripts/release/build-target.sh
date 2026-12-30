#!/usr/bin/env bash
# bash build-target.sh CORE CHECKLIST PLATFORM ABS_OUT (Bash 3.2+)
# 输入为 release.sh 提取的锁定快照；若直接传 Checklist 仓，提取锁定提交而非 HEAD。
set -euo pipefail
die() { echo "build-target: $*" >&2; exit 1; }
[[ $# == 4 && $4 == /* ]] || die 'expected CORE CHECKLIST PLATFORM ABS_OUT'
core=$(cd "$1" && pwd -P)
module=$(cd "$2" && pwd -P)
platform=$3
out=$4
cross=0
case "$(uname -s):$(uname -m):$platform" in
  Linux:x86_64:linux-x86_64|Linux:aarch64:linux-aarch64) ;;
  Linux:x86_64:linux-aarch64) cross=1 ;;
  Darwin:x86_64:macos-x86_64|Darwin:arm64:macos-aarch64)
    [[ $(sysctl -in sysctl.proc_translated) != 1 ]] || die 'Rosetta not allowed'
    [[ $(sysctl -n kern.hv_vmm_present) == 0 ]] || die 'physical Mac required' ;;
  *) die "unsupported host for $platform; macOS requires a matching physical Mac" ;;
esac
cache=${XDG_CACHE_HOME:-$HOME/.cache}
mkdir -p "$cache"
work=$(mktemp -d "$cache/ea-build.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
unset ECHO_EXTERNAL_MODULES_LOCK CARGO_BUILD_TARGET
lock=$core/scripts/release/external-modules.sh
bash "$lock" validate
pin=$(bash "$lock" field checklist commit)
echo "Checklist lock: $pin"
if [[ -e $module/.git ]]; then
  mkdir "$work/module"
  git -C "$module" archive "$pin" | tar xf - -C "$work/module"
  module=$work/module
fi
version=$(bash "$core/scripts/bump-version.sh" --print)
target=${CARGO_TARGET_DIR:-$core/target}
args=(--release --locked)
if ((cross)); then
  triple=aarch64-unknown-linux-gnu
  tools=${EA_ARM_TOOLS:-$cache/ea-arm-tools}
  target=${EA_ARM_TARGET:-$cache/ea-arm-target}
  export PATH="$tools/usr/bin:$PATH" LD_LIBRARY_PATH="$tools/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
  export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
  export CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar
  qemu=$tools/usr/bin/qemu-aarch64-static
  sysroot=$tools/usr/aarch64-linux-gnu
  [[ -x $qemu && -x $tools/usr/bin/aarch64-linux-gnu-gcc ]] || die "missing ARM tools in $tools"
  # /tmp 为 noexec 时，只有宿主 build scripts / proc macros 需要可执行缓存。
  [[ $target == /* ]] || die 'EA_ARM_TARGET must be absolute'
  mkdir -p "$target"
  if [[ ! -e $target/release ]] && findmnt -T "$target" -no OPTIONS | grep -qw noexec; then
    mkdir -p "$tools/host"
    ln -s "$tools/host" "$target/release"
  fi
  args+=(--target "$triple")
  bin=$target/$triple/release
else
  bin=$target/release
fi
[[ $target == /* ]] || die 'target cache must be absolute'
export CARGO_TARGET_DIR=$target
build() {
  (cd "$1" && cargo build "${args[@]}" -p "$2" --bin "$2")
  install -m 755 "$bin/$2" "$work/$3"
}
build "$core" echo-agent-core echo-agent-core-bin
build "$module" agent-module-checklist agent-module-checklist
cd "$work"
run() {
  if ((cross)); then "$qemu" -L "$sysroot" "$@"; else "$@"; fi
}
reported=$(run ./echo-agent-core-bin --version)
echo "$reported"
[[ $reported == "echo-agent-core $version" ]] || die "expected Core $version"
# 该版 Checklist 是 stdio 服务，无版本输出；关闭 stdin 验证启动及正常 EOF 退出。
run ./agent-module-checklist --version </dev/null
smoke=$core/tests/smoke-workspace-restart.sh
if ((cross)); then
  # 只给两处实际执行加 QEMU 前缀。预检、摘要、权限仍针对真实 ELF，不依赖 binfmt。
  cp "$core/tests/smoke-workspace-restart.py" .
  sed -e 's/"$CORE_BIN" -c /"$EA_QEMU" -L "$EA_SYSROOT" "$CORE_BIN" -c /' \
      -e 's/"$CORE_BIN" --version /"$EA_QEMU" -L "$EA_SYSROOT" "$CORE_BIN" --version /' \
      "$smoke" > smoke-arm.sh
  [[ $(grep -c '"$EA_QEMU"' smoke-arm.sh) == 2 ]] || die 'smoke invocation changed'
  EA_QEMU=$qemu EA_SYSROOT=$sysroot SMOKE_TIMEOUT=${SMOKE_TIMEOUT:-180} \
    bash smoke-arm.sh --core "$core" --core-bin "$work/echo-agent-core-bin"
elif [[ $platform == linux-* ]]; then
  bash "$smoke" --core "$core" --core-bin "$work/echo-agent-core-bin"
fi
mkdir -p "$out"
install -m 755 echo-agent-core-bin agent-module-checklist "$out/"
echo "Verified $platform: $out"
