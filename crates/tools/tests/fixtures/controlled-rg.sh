#!/bin/sh
# Read the real file supplied on stdin before publishing a match or a PID.
set -eu
IFS= read -r line || exit 1
root=$TANDRIO_TEST_RG_ROOT
case "$TANDRIO_TEST_RG_MODE" in
    cancel)
        printf '%s' "$$" > "$root/rg.pid"
        exec sleep 10
        ;;
    error)
        printf '<stdin>\n1:needle\n2:other\n'
        printf 'controlled rg failure\n' >&2
        exit 2
        ;;
    eof)
        printf '<stdin>\n1:needle\n'
        exec 1>&-
        printf '%s' "$$" > "$root/rg.pid"
        # Closing stdout must not terminate the search. Wait for the parent
        # without spinning on the filesystem, even if the test is interrupted.
        attempts=0
        while [ ! -f "$root/release" ]; do
            attempts=$((attempts + 1))
            [ "$attempts" -lt 80 ] || exit 88
            sleep 0.05
        done
        ;;
    capped)
        printf '%s' "$$" > "$root/rg.pid"
        printf '<stdin>\n1:needle\n2:other\n'
        exec sleep 3
        ;;
    *) exit 64 ;;
esac
