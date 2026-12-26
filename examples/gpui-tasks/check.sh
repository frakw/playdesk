#!/usr/bin/env bash
# A UI test of the running app: no model, no screenshots, the same on macOS, Windows and Linux.
#   ./check.sh                                      the app on this machine
#   PLAYDESK="playdesk --ssh my-pc" ./check.sh      the app on another one
set -euo pipefail

pd() { ${PLAYDESK:-playdesk} "$@"; }
tree() { pd tree --window Tasks; }
id() { tree | grep -m1 -F "\"$1\"" | sed 's/^\[\([0-9]*\)\].*/\1/'; }
fail() { echo "FAIL: $1. The window shows:"; tree; exit 1; }
shows() { tree | grep -qF "$1" || fail "\"$1\" is missing"; }
hides() { ! tree | grep -qF "$1" || fail "\"$1\" should be gone"; }

pd wait "All 6" --window Tasks > /dev/null

pd --then-tree invoke "$(id 'Home 3')" > /dev/null
shows "Buy coffee"
hides "Fix the export button"
echo "ok: the filter shows only its own tasks"

pd --then-tree invoke "$(id 'Water the plants')" > /dev/null
shows "The fern needs less than the others."
echo "ok: a task opens"

pd toggle "$(id 'Done')" | grep -q ' on"' || fail "the task is not done"
echo "ok: a task can be done"
