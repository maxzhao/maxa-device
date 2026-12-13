# Fixed sh -c program. Only positional parameters carry paths/metadata. Raw
# bytes and the commit decision arrive separately on shell-v2 stdin.
set -eu
export LC_ALL=C
umask 077
root=$1 op=$2 path=$3
shift 3
fail() { printf '%s\n' "$1" >&2; exit 1; }
conflict() { fail 'VERSION_CONFLICT: no changes made'; }
absent() {
    case "$op" in
        allow-absent|preflight) printf 'absent\n'; exit 0 ;;
        *) fail 'Android path does not exist' ;;
    esac
}
check_parent() {
    [ "$(pwd -P)" = "$parent" ] && [ -r . ] && [ -x . ] || fail 'Linked, moved or inaccessible Android directory'
}
# Walk from the canonical root and operate relative to the resulting cwd, not
# through a second traversal of mutable ancestor names.
parent=$root
cd -P "$root" || fail 'Android shared storage unavailable'
check_parent
case "$path" in
    "$root") [ "$op" = stat ] || fail 'Expected a path below shared storage'; printf dir; exit 0 ;;
    "$root"/*) rest=${path#"$root"/} ;;
    *) fail 'Outside shared storage' ;;
esac
while [ "${rest#*/}" != "$rest" ]; do
    part=${rest%%/*}
    rest=${rest#*/}
    [ ! -L "./$part" ] || fail 'Linked Android directory'
    if [ ! -e "./$part" ]; then
        [ "$op" = write ] || absent
        [ -z "$1" ] || [ "$1" = absent ] || conflict
        mkdir "./$part" || fail 'Cannot create Android parent directory'
    fi
    cd -P "./$part" || fail 'Expected Android directory'
    parent=$parent/$part
    check_parent
done
leaf=./$rest
classify() {
    check_parent
    [ ! -L "$leaf" ] || fail 'Linked Android file or directory'
    if [ -f "$leaf" ]; then kind=file
    elif [ -d "$leaf" ]; then kind=dir
    elif [ -e "$leaf" ]; then fail 'Special Android file'
    else kind=absent
    fi
}
classify

# Only compare the live descriptor with the name while it is open. Do not
# assume an inode survives a rename, another session, or a FUSE remount.
snapshot() {
    check_parent
    [ -f /proc/self/fd/0 ] && [ -f "$1" ] && [ ! -L "$1" ] || fail 'Expected regular Android file'
    opened=$(stat -L -c '%d:%i:%Y:%Z:%s' /proc/self/fd/0) || fail 'Cannot stat Android descriptor'
    named=$(stat -L -c '%d:%i:%Y:%Z:%s' "$1") || fail 'Cannot stat Android file'
    [ "$opened" = "$named" ] || fail 'Android file changed during access'
    printf '%s' "$opened"
}
file_hash() {
    first=$(snapshot "$1") || exit 1
    sum=$(sha256sum) || fail 'Android SHA-256 unavailable'
    last=$(snapshot "$1") || exit 1
    [ "$first" = "$last" ] || conflict
    printf '%s' "${sum%% *}"
}
version() {
    classify
    case "$kind" in
        absent) printf absent ;;
        file) file_hash "$leaf" < "$leaf" ;;
        *) fail 'Expected regular Android file' ;;
    esac
}

case "$op" in
    stat)
        [ "$kind" != absent ] || absent
        printf '%s' "$kind" ;;
    page|read|allow-absent)
        [ "$kind" != absent ] || absent
        [ "$kind" = file ] || fail 'Expected regular Android file'
        exec < "$leaf"
        first=$(snapshot "$leaf") || exit 1
        size=${first##*:}
        if [ "$op" != page ] && [ "$size" -gt "$1" ]; then fail 'edit source exceeds 16 MiB'; fi
        printf '%s\n' "$size"
        if [ "$size" != 0 ]; then head -c "$size" || fail 'Android file read failed'; fi
        last=$(snapshot "$leaf") || exit 1
        [ "$first" = "$last" ] || conflict ;;
    destination)
        [ "$kind" = absent ] || fail 'destination exists'
        [ -w . ] || fail 'Cannot write Android destination' ;;
    source|preflight|delete)
        [ "$kind" != absent ] || absent
        [ -w . ] || fail 'Cannot modify Android directory'
        if [ "$kind" = dir ]; then
            # find never follows links. Stop at the first unsafe entry; do
            # not materialize a directory listing or pass it through argv.
            bad=$(find "$leaf" -xdev \( ! -type d ! -type f -o -name '*[[:cntrl:]]*' \) -print -quit) || fail 'Cannot validate Android directory'
            [ -z "$bad" ] || fail 'Linked, special or unsafe Android directory entry'
        fi
        if [ "$op" = preflight ]; then printf '%s' "$kind"; fi
        if [ "$op" = delete ]; then
            classify
            [ "$kind" = "$1" ] || fail 'Android delete target changed'
            if [ "$kind" = file ]; then
                rm "$leaf" || fail 'Android delete failed'
            else
                # Some Toybox builds also print the deleted entries. Only the
                # exit status and the subsequent absence check are our protocol.
                find "$leaf" -xdev -depth \( -type f -o -type d \) -delete >/dev/null || fail 'Android directory deletion incomplete'
            fi
            [ ! -e "$leaf" ] && [ ! -L "$leaf" ] || fail 'Android deletion incomplete'
        fi ;;
    write)
        expected=$1 tmp=./$2 len=$3 wanted=$4
        before=$(version) || exit 1
        [ -z "$expected" ] || [ "$expected" = "$before" ] || conflict
        [ -w . ] || fail 'Cannot write Android directory'
        # The random sibling must be exclusively created. While fd 3 is open
        # a trap may unlink only that very same object in the pinned cwd.
        owns_stage() {
            [ ! -L "$tmp" ] && [ -f "$tmp" ] || return 1
            fd=$(stat -L -c '%d:%i' /proc/self/fd/2 2>&3) || return 1
            entry=$(stat -L -c '%d:%i' "$tmp") || return 1
            [ "$fd" = "$entry" ]
        }
        cleanup() {
            if owns_stage; then rm "$tmp" || fail 'Android staging cleanup failed'; fi
        }
        [ ! -e "$tmp" ] && [ ! -L "$tmp" ] || fail 'Android staging collision'
        set -C
        exec 3> "$tmp"
        trap cleanup EXIT
        trap 'exit 1' HUP INT TERM PIPE
        set +C
        owns_stage || fail 'Cannot verify Android staging descriptor'
        printf 'upload\n'
        if [ "$len" != 0 ]; then head -c "$len" >&3 || fail 'Android upload failed'; fi
        verify_stage() {
            owns_stage || fail 'Android staging file changed'
            [ "$(stat -c '%s' "$tmp")" = "$len" ] || fail 'Short Android upload'
            got=$(file_hash "$tmp" < "$tmp") || exit 1
            [ "$got" = "$wanted" ] && owns_stage || fail 'Android staging verification failed'
        }
        verify_stage
        if [ "$before" = absent ]; then
            current=$(version) || exit 1
            [ "$current" = absent ] || conflict
            # The caller publishes via rename_noreplace while this process
            # retains cleanup ownership. EOF, abort or HUP is not a commit.
            printf 'create\n'
            IFS= read -r decision || exit 1
            [ "$decision" != abort ] || exit 0
            [ "$decision" = committed ] && [ ! -e "$tmp" ] || fail 'Android creation unconfirmed'
        else
            printf 'replace\n'
            IFS= read -r decision || exit 1
            [ "$decision" = replace ] || fail 'Android replacement cancelled'
            verify_stage
            current=$(version) || exit 1
            [ "$current" = "$before" ] || conflict
            check_parent
            owns_stage || fail 'Android staging file changed'
            # Only version-checked replacement of a regular file uses mv.
            # -T prevents interpreting a raced directory as a container.
            mv -fT "$tmp" "$leaf" || fail 'Safe Android file replacement failed'
        fi
        trap - EXIT
        # FUSE can settle timestamp metadata after rename. Repeat only the
        # readback, never the mutation. A pre-commit conflict is no longer a
        # truthful outcome after publication.
        after=$(version 2>/dev/null) || after=$(version 2>/dev/null) || fail 'OUTCOME_UNKNOWN: cannot verify committed Android file'
        [ "$after" = "$wanted" ] || fail 'OUTCOME_UNKNOWN: committed Android file changed' ;;
    *) fail 'Invalid Android file operation' ;;
esac
