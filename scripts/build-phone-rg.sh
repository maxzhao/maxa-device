#!/usr/bin/env bash
# Linux x86_64, Rust + rust-docs and aarch64-linux-android std, jq, curl, unzip.
# Output contains only the two pinned Mobile pack inputs. No device access.
set -euo pipefail
export LC_ALL=C
root=$(cd -- "$(dirname -- "$0")/.." && pwd)
get() { jq -er ".runtimeSources[\"phone-rg\"].$1" "$root/components.json"; }
check() { printf '%s  %s\n' "$1" "$2" | sha256sum -c -; }
[[ $# == 1 && ! -e $1 && ! -L $1 ]] || { echo 'Expected a new output directory' >&2; exit 1; }
out=$(realpath -m -- "$1")
[[ $(uname -sm) == 'Linux x86_64' && $(rustc -V) == "rustc $(get rust) "* ]] || {
    echo "Linux x86_64 with rustc $(get rust) required" >&2; exit 1;
}
work=$(mktemp -d)
trap 'rm -r -- "$work"' EXIT
cd "$work"
fetch() {
    if [[ -f $1 ]]; then cp -- "$1" "$4"; else
        curl -fLsS --proto '=https' --retry 2 "$(get "$2")" -o "$4"
    fi
    check "$(get "$3")" "$4"
}
fetch "${MAXA_RG_CRATE:-}" url sourceSha256 source.crate
fetch "${MAXA_ANDROID_CACHE:-$HOME/.cache/maxa-device-android}/android-ndk-r28c-linux.zip" ndkUrl ndkSha256 ndk.zip
unzip -q ndk.zip
toolchain=$work/android-ndk-r28c/toolchains/llvm/prebuilt/linux-x86_64
bin=$toolchain/bin
target=$(get target)
cc=$bin/$target$(get api)-clang
"$cc" -O2 -Wall -Wextra -Werror -c "$root/src-tauri/src/mobile/search/guard.c" -o guard.o
tar xzf source.crate
cd "ripgrep-$(get version)"
check "$(get lockSha256)" Cargo.lock
[[ $(jq -er '.git.sha1' .cargo_vcs_info.json) == "$(get commit)" ]]
unset CARGO_ENCODED_RUSTFLAGS RIPGREP_BUILD_GIT_HASH GIT_DIR GIT_WORK_TREE
export GIT_CEILING_DIRECTORIES=$work CARGO_TARGET_DIR=$work/target
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=$cc
export RUSTFLAGS="-C target-feature=+crt-static -C link-arg=-static -C link-arg=-Wl,-z,max-page-size=16384 --remap-path-prefix=$PWD=/build/rg --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/build/cargo --remap-path-prefix=$HOME=/build/user"
cargo rustc --locked --release --target "$target" --bin rg -- \
    -C link-arg="$work/guard.o" -C link-arg=-Wl,--wrap=main,--wrap=open,--wrap=opendir,--wrap=readdir,--wrap=closedir
elf=$CARGO_TARGET_DIR/$target/release/rg
"$bin/llvm-nm" "$elf" > "$work/symbols"
for symbol in main open opendir readdir closedir; do grep -q " T __wrap_$symbol\$" "$work/symbols"; done
artifact=$(get artifact)
notices=$(get noticeFile)
mkdir "$work/dist"
"$bin/llvm-strip" -o "$work/dist/$artifact" "$elf"
"$bin/llvm-readelf" -hlW "$work/dist/$artifact" > "$work/elf"
grep -q 'Machine:.*AArch64' "$work/elf"
awk '/INTERP|DYNAMIC/ {bad=1} / LOAD / {load++; if ($NF!="0x4000") bad=1} END {exit bad || !load}' "$work/elf"

# Preserve verbatim package texts, including encoding_rs's WHATWG notice,
# Android sysroot and compiler runtime notices and the Rust std attributions.
cargo metadata --locked --format-version 1 --filter-platform "$target" > "$work/meta"
cargo tree --locked --target "$target" --edges normal --prefix none --format '{p}' \
    | awk '{print $1,substr($2,2)}' | sort -u > "$work/linked"
append() { printf '\n===== %s =====\n' "${1##*/}"; cat "$1"; }
{
    printf 'Maxa Device phone rg, linked with Maxa root guard (Apache-2.0).\n'
    get repository; get commit
    while read -r name version; do
        path=$(jq -er --arg n "$name" --arg v "$version" '.packages[]|select(.name==$n and .version==$v)|.manifest_path' "$work/meta")
        printf '\n--- %s %s ---\n' "$name" "$version"
        (cd "${path%/*}"; shopt -s nullglob; files=(COPY* LICENSE* NOTICE* UNLICENSE*);
         ((${#files[@]})) || { echo "No notices for $name" >&2; exit 1; }
         for f in "${files[@]}"; do append "$f"; done)
    done < "$work/linked"
    docs=$(rustc --print sysroot)/share/doc/rust
    append "$docs/COPYRIGHT-library.html"
    for f in "$docs"/licenses/*.txt; do append "$f"; done
    append "$toolchain/sysroot/NOTICE"; append "$toolchain/NOTICE"
} > "$work/dist/$notices"
cd "$work/dist"
sha256sum "$artifact" "$notices"
check "$(get sha256)" "$artifact"
check "$(get noticeSha256)" "$notices"
mkdir -- "$out"
cp -- "$artifact" "$notices" "$out/"
