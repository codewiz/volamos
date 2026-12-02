#!/usr/bin/env bash
# PreToolUse(Bash) hook: refuse `gh pr create` until /code-review has
# been run, and its valid findings addressed, for the current HEAD.
#
# Proof is a marker holding the reviewed commit, kept in the git dir so
# it is never tracked and never leaks into a PR. Honour-system by
# design: a hook cannot run a skill, only refuse until the marker
# matches HEAD. Any commit after the review makes the marker stale, so
# a fix made after review means re-reviewing (or re-recording).
#
# Anything unexpected (no jq, not a git repo) exits 0 silently: a
# broken hook must not stop work.

set -uo pipefail
command -v jq >/dev/null 2>&1 || exit 0

cmd=$(jq -r '.tool_input.command // empty' 2>/dev/null)
# `gh` must be in command position (start, or after ; & | ( ), optionally
# behind VAR=value assignments, so a command that merely mentions the
# phrase (echo, grep, a commit message) does not trip it.
printf '%s' "$cmd" | grep -Eq '(^|[;&|(])[[:space:]]*([A-Za-z_][A-Za-z0-9_]*=[^[:space:]]*[[:space:]]+)*gh[[:space:]]+pr[[:space:]]+create' || exit 0

# Escape hatch for a PR that genuinely needs no review (typo, dep bump):
# the assignment has to sit in front of `gh` like any env var, not just
# appear somewhere in the text (a --body that quotes the docs must not
# bypass the gate).
printf '%s' "$cmd" | grep -Eq '(^|[;&|(])[[:space:]]*([A-Za-z_][A-Za-z0-9_]*=[^[:space:]]*[[:space:]]+)*CLAUDE_SKIP_CODE_REVIEW=1[[:space:]]+([A-Za-z_][A-Za-z0-9_]*=[^[:space:]]*[[:space:]]+)*gh[[:space:]]+pr[[:space:]]+create' && exit 0

# The PR is made from wherever the command ends up, not where the session
# started: a `cd ~/src/volamos-rdb && ...` in front (a linked worktree, say)
# runs the PR command there, but this hook runs first, in the session's
# directory. Follow the last `cd DIR` ahead of the PR command so the commit
# checked is the one the PR is opened from.
before=$(printf '%s' "$cmd" | sed -E 's/(^|[;&|(])[[:space:]]*([A-Za-z_][A-Za-z0-9_]*=[^[:space:]]*[[:space:]]+)*gh[[:space:]]+pr[[:space:]]+create.*$/\1/')
cd_re='(^|[;&|(])[[:space:]]*cd[[:space:]]+("([^"]*)"|'"'"'([^'"'"']*)'"'"'|([^[:space:];&|()"'"'"']+))[[:space:]]*(&&|;)'
dir=""
rest=$before
while [[ $rest =~ $cd_re ]]; do
  dir=${BASH_REMATCH[3]:-${BASH_REMATCH[4]:-${BASH_REMATCH[5]}}}
  rest=${rest#*"${BASH_REMATCH[0]}"}
done
if [ -n "$dir" ]; then
  case "$dir" in
    "~") dir=$HOME ;;
    "~/"*) dir="$HOME/${dir#"~/"}" ;;
    '$HOME'*) dir="$HOME${dir#'$HOME'}" ;;
    '${HOME}'*) dir="$HOME${dir#'${HOME}'}" ;;
  esac
  # A relative `cd` is relative to the session's directory.
  case "$dir" in /*) ;; *) dir="$(pwd)/$dir" ;; esac
  [ -d "$dir" ] || dir=""
fi
[ -n "$dir" ] || dir=.

git -C "$dir" rev-parse --show-toplevel >/dev/null 2>&1 || exit 0
head=$(git -C "$dir" rev-parse HEAD 2>/dev/null) || exit 0
gitdir=$(git -C "$dir" rev-parse --absolute-git-dir 2>/dev/null) || exit 0
marker="$gitdir/claude-code-review-head"
[ "$(cat "$marker" 2>/dev/null)" = "$head" ] && exit 0

cat >&2 <<EOF
Blocked: /code-review has not been recorded for HEAD ($head).
Before creating the PR: run /code-review, fix or answer each finding,
commit any fixes, then record the commit you are opening the PR from:
  git -C "$dir" rev-parse HEAD > "$marker"
and re-run this command. (For a PR that genuinely needs no review,
prefix the command with CLAUDE_SKIP_CODE_REVIEW=1.)
EOF
exit 2
