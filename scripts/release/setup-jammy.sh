#!/usr/bin/env bash
set -euo pipefail
base=${XDG_CACHE_HOME:-$HOME/.cache}/ea-jammy
# Run once without arguments. Then: eval "$(bash scripts/release/setup-jammy.sh --env)"
if [[ ${1:-} == --env ]]; then
  inc=$base/sysroot/usr/include
  [[ -f $inc/features.h && -f $inc/x86_64-linux-gnu/bits/libc-header-start.h ]] || exit 1
  # C dependencies must not pick up the build host's __isoc23_* redirects.
  printf 'export CFLAGS_x86_64_unknown_linux_gnu=%q\n' "-I$inc/x86_64-linux-gnu -I$inc"
  printf 'export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=%q\n' "$(dirname "$(realpath "$0")")/jammy-linker.sh"
  printf 'export CARGO_TARGET_DIR=%q TMPDIR=%q\n' "$base/target" "$base/target"
  exit 0
fi
mkdir -p "$base/target"
cd "$base"
space() { (( $(df -B1 --output=avail . | tail -1) >= 8589934592 )) || { echo 'Less than 8 GiB free' >&2; exit 1; }; }
space
mkdir -p apt/{lists/partial,archives/partial,empty} sysroot
cd apt
: >status
cat >apt.conf <<CONF
Dir::Etc::parts "$PWD/empty";
Dir::Etc::main "/dev/null";
Dir::Etc::sourcelist "$PWD/sources.list";
Dir::Etc::sourceparts "$PWD/empty";
Dir::State "$PWD";
Dir::State::status "$PWD/status";
Dir::Cache "$PWD";
Dir::Log "$PWD";
APT::Architecture "amd64";
Acquire::Languages "none";
APT::Update::Error-Mode "any";
CONF
export APT_CONFIG=$PWD/apt.conf
for suite in jammy jammy-updates; do
  echo "deb [arch=amd64 signed-by=/usr/share/keyrings/ubuntu-archive-keyring.gpg] https://archive.ubuntu.com/ubuntu $suite main"
done >sources.list
apt-get update
for p in libc6 libc6-dev; do
  space
  version=$(LC_ALL=C apt-cache policy "$p:amd64" | awk '/Candidate:/ {print $2}')
  [[ $version == 2.35-* ]]
  apt-get download "$p:amd64=$version"
  dpkg-deb -x "${p}_${version}_amd64.deb" "$base/sysroot"
done
"$base/sysroot/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2" --version
