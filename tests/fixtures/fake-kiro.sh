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
cat > "$p.stdin"
printf '%s\n' 'private-process-diagnostic' >&2
if [ -f "$p.reply" ]; then cat "$p.reply"; fi
if [ -f "$p.fail" ]; then exit 7; fi
