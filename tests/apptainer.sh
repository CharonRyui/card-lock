#!/usr/bin/env bash
# Run as a submitter with a newly deployed daemon and an idle managed test card.
# The image needs /bin/sh and readlink. No accelerator is required.
set -euo pipefail
image=${1:?usage: bash tests/apptainer.sh IMAGE TEST_CARD [CARD_LOCK_BINARY]}
card=${2:?provide an idle managed test card}
binary=$(realpath "${3:-/usr/local/bin/card-lock}")
socket=/run/card-lock/control.sock

timeout --kill-after=5s 45s apptainer exec --userns --containall --no-privs --no-eval \
    --bind "$binary:/usr/bin/card-lock:ro" --bind "$socket:$socket:ro" \
    "$image" /bin/sh -eu -c '
        card=$1
        mnt=$(readlink /proc/self/ns/mnt)
        pid=$(readlink /proc/self/ns/pid)
        export TEST_LITERAL="literal \$HOME"
        /usr/bin/card-lock status >/dev/null
        for name in first second; do
            rc=0
            /usr/bin/card-lock run --wait -d "$card" -n "apptainer/$name" -t 1m -- /bin/sh -eu -c '\''
                test "$(readlink /proc/self/ns/mnt)" = "$1"
                test "$(readlink /proc/self/ns/pid)" = "$2"
                test "$PWD" = "$3"
                test "$TEST_LITERAL" = "literal \$HOME"
                exit 23
            '\'' job "$mnt" "$pid" "$PWD" || rc=$?
            test "$rc" -eq 23
        done
        printf "%s\n" "PASS: two tasks ran in the same existing Apptainer container"
    ' apptainer-test "$card"
