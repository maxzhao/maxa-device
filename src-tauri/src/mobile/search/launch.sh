# Android /system/bin/sh. Only fixed pack metadata precedes the rg options.
# Protocol: P requests exactly $size stdin bytes; R precedes verified output.
export PATH=/system/bin LC_ALL=C
unset RIPGREP_CONFIG_PATH
fail() { echo "PHONE_SEARCH_UNAVAILABLE: $*" >&2; exit 2; }
rg=$1 expected=$2 size=$3 mode=$4
shift 4
case ,$(getprop ro.product.cpu.abilist64), in
    *,arm64-v8a,*) ;;
    *) fail 'Android arm64 required' ;;
esac
[ "$(getprop ro.build.version.sdk)" -ge 30 ] || fail 'Android API 30+ required'
[ -d /data/local/tmp ] && [ ! -L /data/local/tmp ] && [ -x /data/local/tmp ] || fail 'unavailable helper directory'
for tool in sha256sum head mktemp chmod mv rm rmdir; do
    command -v "$tool" >/dev/null || fail "missing Android $tool"
done
verify() {
    [ ! -L "$1" ] && [ -f "$1" ] || fail 'linked or non-regular helper'
    sum=$(sha256sum < "$1") || fail 'helper SHA256 unavailable'
    [ "${sum%% *}" = "$expected" ] || fail 'helper SHA256 mismatch'
}
if [ ! -e "$rg" ] && [ ! -L "$rg" ]; then
    [ -w /data/local/tmp ] || fail 'helper directory not writable'
    # Status is observational: deployment requires the preflighted search call.
    if [ "$mode" = probe ]; then printf R; exit 0; fi
    umask 077
    stage=$(mktemp -d /data/local/tmp/maxa-phone-rg.XXXXXXXX) || fail 'cannot stage helper'
    cleanup() { rm -f "$stage/rg"; rmdir "$stage"; }
    trap cleanup EXIT
    trap 'exit 2' HUP INT TERM
    printf P
    head -c "$size" > "$stage/rg" || fail 'helper transfer failed'
    verify "$stage/rg"
    chmod 500 "$stage/rg" || fail 'helper chmod failed'
    # A concurrent installer may win. Never adopt its file without rechecking.
    mv -n "$stage/rg" "$rg" || fail 'helper publish failed'
    cleanup || fail 'helper staging cleanup failed'
    trap - EXIT HUP INT TERM
fi
verify "$rg"
[ -x "$rg" ] || fail 'helper not executable'
version=$("$rg" --version) || fail 'static rg cannot run'
[ "${version%%
*}" = 'ripgrep 15.1.0' ] || fail 'unexpected rg version'
printf R
if [ "$mode" = probe ]; then exit 0; fi
exec "$rg" "$@" < /dev/null
