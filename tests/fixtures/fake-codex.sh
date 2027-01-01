#!/bin/sh
set -eu
base=${0%/*}
n=$(cat "$base/count")
n=$((n+1))
printf '%s' "$n" > "$base/count"
p="$base/$n"
pwd -P > "$p.cwd"
printf '%s\n' "$@" > "$p.args"
env | sed 's/=.*//' > "$p.env"
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output-schema) cp "$2" "$p.schema"; shift 2;;
        --output-last-message) out=$2; shift 2;;
        --sandbox) mode=$2; shift 2;;
        *) shift;;
    esac
done
if [ -f "$p.stall" ]; then
    (sleep 2; echo survived > "$p.late") &
    echo ready > "$p.started"
    wait
fi
cat > "$p.stdin"
if [ "$mode" = workspace-write ] && [ -f "$p.edit" ]; then
    printf 'fixture edit\n' > worker-edit
fi
printf '%s\n' 'private-process-diagnostic' >&2
printf '%s\n' 'private-stdout' '{"kind":"dev"}'
if [ -f "$p.reply" ]; then cat "$p.reply" > "$out"; fi
if [ -f "$p.fail" ]; then exit 7; fi
