#!/bin/sh
# A negative control (a fault-injection feature that a test must catch): `neg_control.sh MESSAGE COMMAND...`, where COMMAND is a `cargo test` line
# (it may begin with `env VAR=value`). SFU2: it BUILDS the test first, with the compiler's output left on the screen, and fails if the build fails;
# only then does it run the test, which must FAIL. Before, `if cargo test ... >/dev/null 2>&1; then ...` read a feature that no longer compiled as a
# test that failed, that is, as "caught". `check_docs.py` refuses a negative-control line in the Makefile that does not go through this script.
# A COMMAND with test-binary arguments after `--` (`-- --exact NAME`: one test by its exact name) is built with the part before `--`.
build() {
    seen=0
    for a; do
        shift
        [ "$a" = "--" ] && seen=1
        [ $seen = 0 ] && set -- "$@" "$a"
    done
    "$@" --no-run
}
msg=$1
shift
if ! build "$@"; then
    echo "negative control does not build: $msg" >&2
    exit 1
fi
if "$@" >/dev/null 2>&1; then
    echo "$msg" >&2
    exit 1
fi
