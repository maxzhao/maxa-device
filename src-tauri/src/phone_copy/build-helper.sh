#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Phone helper v1: first-party helper.c only, NDK 29.0.14206865, Android API 26+.
# Toolchain: https://developer.android.com/ndk/downloads ; dynamic system libc.
# Rebuild locally; verify and update the release hashes in bridge.rs on changes.
set -eu
cd "$(dirname "$0")"
ndk=${ANDROID_NDK_HOME:-"$HOME/Android/Sdk/ndk/29.0.14206865"}
for arch in aarch64 x86_64; do
    "$ndk/toolchains/llvm/prebuilt/linux-x86_64/bin/$arch-linux-android26-clang" \
        -std=c11 -Os -fPIE -pie -Wall -Wextra -Werror -D_FORTIFY_SOURCE=2 \
        -Wl,-s,-z,relro,-z,now,-z,max-page-size=16384,--build-id=none \
        helper.c -o "helper-$arch"
    sha256sum "helper-$arch"
done
