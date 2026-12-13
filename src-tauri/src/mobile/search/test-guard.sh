#!/bin/sh
# Run the shipped Android rg under qemu-user with only a synthetic shared root.
# Usage: sh test-guard.sh /path/to/qemu-aarch64-static /path/to/phone-rg
set -eu
qemu=${1:?qemu-aarch64-static required}
rg=${2:?Android rg required}
test ! -e /storage || { echo 'Refusing a host with /storage' >&2; exit 1; }
fixture=$(mktemp -d)
trap 'find "$fixture" -depth -delete' EXIT
root=/storage/emulated/0
base=$fixture$root
mkdir -p "$base/Android/data" "$base/Android/obb" "$base/Android/media" "$base/Download/data"
for name in Android/data/private Android/obb/private Android/media/ok Download/data/ok; do
    echo needle > "$base/$name"
done
ln -s ../Android/data "$base/Download/link"
ln -s data/ok "$base/Download/link-file"
mkfifo "$base/Download/pipe"
query() {
    "$qemu" -L "$fixture" "$rg" --no-config --no-follow --no-ignore --hidden --threads=1 --sort=path "$@"
}
for sub in '' /Android; do
    if [ -z "$sub" ]; then expected=$(printf './Android/media/ok\n./Download/data/ok'); else expected='./media/ok'; fi
    files=$(query --files -- "$root$sub")
    matches=$(query --files-with-matches --regexp=needle -- "$root$sub")
    test "$files" = "$expected" && test "$matches" = "$expected" || exit 1
done
for denied in Android/data Android/obb/private Download/link Download/link-file; do
    rc=0
    query --files -- "$root/$denied" > "$fixture/out" 2> "$fixture/error" || rc=$?
    test "$rc" = 2 && test ! -s "$fixture/out" && grep -q PHONE_SEARCH_DENIED "$fixture/error" || exit 1
done
echo 'Shared-root traversal and explicit denials passed'
