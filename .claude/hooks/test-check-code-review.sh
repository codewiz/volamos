#!/usr/bin/env bash
# Exercises .claude/hooks/check-code-review.sh against a throwaway repo and
# a linked worktree of it, from the repo's own directory (the "session").
set -uo pipefail
HOOK=${1:?path to the hook}
# The test changes directory, so the hook's path has to be absolute.
HOOK=$(cd "$(dirname "$HOOK")" && pwd)/$(basename "$HOOK")
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT

git init -q "$T/main" && cd "$T/main"
git config user.email t@t && git config user.name t
git commit -q --allow-empty -m one
git worktree add -q "$T/wt" -b feature
git -C "$T/wt" commit -q --allow-empty -m two
mkdir "$T/wt with space" 2>/dev/null
git worktree add -q "$T/wt with space/x" -b spaced
git -C "$T/wt with space/x" commit -q --allow-empty -m three

record() { git -C "$1" rev-parse HEAD > "$(git -C "$1" rev-parse --absolute-git-dir)/claude-code-review-head"; }

pass=0; fail=0
# expect NAME EXPECTED_EXIT COMMAND [ENV...]
expect() {
  local name=$1 want=$2 cmd=$3
  local json
  json=$(jq -n --arg c "$cmd" '{tool_input:{command:$c}}')
  printf '%s' "$json" | bash "$HOOK" >/dev/null 2>"$T/err"
  local got=$?
  if [ "$got" = "$want" ]; then pass=$((pass+1)); echo "ok   $name"
  else fail=$((fail+1)); echo "FAIL $name: want $want got $got"; sed 's/^/       /' "$T/err"; fi
}

PR='gh pr create --title x'

echo "-- nothing recorded anywhere"
expect "no cd, nothing recorded"            2 "$PR"
expect "cd to worktree, nothing recorded"   2 "cd $T/wt && $PR"
expect "not a PR command"                   0 "cd $T/wt && echo hello"

echo "-- worktree reviewed, session checkout not"
record "$T/wt"
expect "no cd: session HEAD has no marker"  2 "$PR"
expect "cd DIR && PR"                       0 "cd $T/wt && $PR"
expect "cd DIR; PR"                         0 "cd $T/wt; $PR"
expect "cd \"DIR\" && PR"                   0 "cd \"$T/wt\" && $PR"
expect "cd 'DIR' && PR"                     0 "cd '$T/wt' && $PR"
expect "cd DIR && other && PR"              0 "cd $T/wt && git status && $PR"
expect "PR with env prefix"                 0 "cd $T/wt && FOO=1 $PR"
expect "a cd AFTER the PR is ignored"       2 "$PR && cd $T/wt"
expect "cd to a missing dir falls back"     2 "cd $T/nope && $PR"
expect "the last cd wins"                   2 "cd $T/wt && cd $T/main && $PR"
expect "the last cd wins (other way)"       0 "cd $T/main && cd $T/wt && $PR"
cd "$T" && expect "relative cd from the session dir" 0 "cd wt && $PR"; cd "$T/main"

echo "-- a stale marker"
git -C "$T/wt" commit -q --allow-empty -m newer
expect "worktree moved on after review"     2 "cd $T/wt && $PR"
record "$T/wt"
expect "re-recorded"                        0 "cd $T/wt && $PR"

echo "-- path with a space, home-relative"
record "$T/wt with space/x"
expect "quoted path with a space"           0 "cd \"$T/wt with space/x\" && $PR"
HOME_SAVE=$HOME
export HOME="$T"
expect "~/ path"                            0 "cd ~/wt && $PR"
expect "\$HOME/ path"                       0 "cd \$HOME/wt && $PR"
export HOME=$HOME_SAVE

echo "-- the escape hatch still works"
expect "skip env var"                       0 "CLAUDE_SKIP_CODE_REVIEW=1 $PR"
expect "skip text in a body does not skip"  2 "$PR --body 'CLAUDE_SKIP_CODE_REVIEW=1 gh pr create'"

echo "-- session checkout reviewed, no cd"
record "$T/main"
expect "no cd, session HEAD recorded"       0 "$PR"

echo
echo "passed $pass, failed $fail"
[ "$fail" = 0 ]
