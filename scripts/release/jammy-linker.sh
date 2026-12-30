#!/usr/bin/env bash
# Native x86_64 GCC supplies libgcc and crtbegin/end; Jammy supplies glibc and startup objects.
set -euo pipefail
root=${XDG_CACHE_HOME:-$HOME/.cache}/ea-jammy/sysroot
lib=$root/lib/x86_64-linux-gnu
dev=$root/usr/lib/x86_64-linux-gnu
[[ -f $dev/libc.so && -f $lib/libc.so.6 && -f $dev/Scrt1.o ]] || { echo 'Run setup-jammy.sh first' >&2; exit 1; }
exec x86_64-linux-gnu-gcc --sysroot="$root" -B"$dev/" -L"$dev" -L"$lib" -Wl,-rpath-link,"$lib" "$@"
