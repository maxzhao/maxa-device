#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Host-only smoke test. MAXA_TEST mounts the fixture working directory, never ADB.
set -eu
cd "$(dirname "$0")"
testdir=$(mktemp -d ./native-test.XXXXXXXX)
trap 'find "$testdir" -depth -delete' EXIT
(
    cd "$testdir"
    cc -std=c11 -DMAXA_TEST -Wall -Wextra -Werror -O2 ../helper.c -o h
    root=/storage/emulated/0
    tmp=.maxa-copy-00000000-0000-4000-8000-000000000000.tmp
    test "$(printf '%s\n' "$root/d/sub" | ./h probe | cut -d' ' -f1)" = absent
    test ! -e d
    printf '%s\n' "$root/d/sub" | ./h mkdir
    test -d d/sub
    truncate -s 100000000000 d/large
    printf '%s\n' "$root/d/large" | ./h stat | grep -q '^f:100000000000:'
    ./h list "$root/d" | tr '\000' '=' | grep -q '^large=f:100000000000:'
    ln -s d/sub link
    if printf '%s\n' "$root/link/other" | ./h probe 2>/dev/null; then exit 1; fi
    if printf '%s\n' "$root/link" | ./h stat 2>/dev/null; then exit 1; fi
    if printf '%s\n' "$root/../anything" | ./h probe 2>/dev/null; then exit 1; fi
    head -c 150000 /dev/urandom > sample
    { printf +; cat sample; } | ./h stage "$root/d/$tmp" 150000 > receipt
    test "$(tail -1 receipt | cut -d' ' -f1)" = "$(sha256sum sample | cut -d' ' -f1)"
    version=$(head -1 receipt | cut -c2-)
    ./h read "$root/d/$tmp" "$version" > result
    cmp sample result
    printf old > d/taken
    if ./h move "$root/d/$tmp" "$root/d/taken" 2>/dev/null; then exit 1; fi
    test "$(cat d/taken)" = old
    if ./h publish "$root/d/$tmp" "$root/d/taken" "$version" absent 2>/dev/null; then exit 1; fi
    test "$(./h publish "$root/d/$tmp" "$root/d/new" "$version" absent)" = C
    cmp sample d/new
    printf + | ./h stage "$root/d/$tmp" 0 > receipt
    version=$(head -1 receipt | cut -c2-)
    before=$(printf '%s\n' "$root/d/taken" | ./h stat | cut -d' ' -f1)
    test "$(./h publish "$root/d/$tmp" "$root/d/taken" "$version" "$before")" = C
    test ! -s d/taken
    ./h move "$root/d/new" "$root/d/sub/new"
    cmp sample d/sub/new
    if printf +x | ./h stage "$root/d/$tmp" 2 >/dev/null 2>&1; then exit 1; fi
    ./h clean "$root/d/$tmp" partial
    test ! -e "d/$tmp"
    ln -s taken "d/$tmp"
    if ./h clean "$root/d/$tmp" partial 2>/dev/null; then exit 1; fi
    test -L "d/$tmp" && test -f d/taken
)
echo 'Phone helper host checks passed'
