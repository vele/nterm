#!/bin/sh
# nterm-claude answers. Managed by nterm: reinstalling overwrites this file.
#
# Claude Code runs this (as `nterm-hook.sh --answer`, a PermissionRequest hook of
# its own) while the dialog of an AskUserQuestion call is on screen. It waits for
# the answer you pick in nterm's side panel and prints it as the hook's decision,
# which answers that very call: nothing is typed into Claude Code. Whatever else
# happens it prints nothing, and the dialog stays as it is.
#
#     ask/<session>.<random>.ask      what is asked, for nterm to show
#     ask/<session>.<random>.answer   nterm's answer:
#                                     {"sum":"<cksum of .ask>","answers":[[1],[0,2]]}
#                                     the chosen options of each question, from 0
#
# It leaves when its .ask file is gone (nterm-hook.sh removes that once the question
# is over), when Claude Code is, and in any case before its timeout.
#
# src/answer.rs is nterm's side of this. Change both together.

exec 2>/dev/null

# Leave at once where nobody will answer: nterm sets NTERM_ANSWERS=1 in its panes
# unless that's turned off, but can't reach these files from a tmux or over SSH,
# and a run without a terminal has no dialog.
[ "${NTERM_ANSWERS:-}" = 1 ] && [ "${TERM_PROGRAM:-}" = nterm ] || exit 0
[ -z "${TMUX:-}${STY:-}${ZELLIJ:-}${SSH_CONNECTION:-}${SSH_CLIENT:-}${SSH_TTY:-}" ] || exit 0
[ "${CLAUDE_CODE_ENTRYPOINT:-}" = cli ] && [ "${CLAUDE_CODE_SESSION_ATTENDED:-1}" = 1 ] || exit 0
case "${NTERM_CLAUDE:-}" in
0 | off | false | no) exit 0 ;;
esac
[ "${NTERM_CLAUDE_JQ:-1}" != 0 ] && command -v jq >/dev/null || exit 0

# When it gives up, well within ANSWER_TIMEOUT_SECS in src/install.rs. nterm knows
# this number too: WAITS_SECS in src/answer.rs.
# (NTERM_ANSWER_SECS is for testing.)
end=$(($(date +%s) + ${NTERM_ANSWER_SECS:-3400})) || exit 0

case "$0" in
*/*) here=${0%/*} ;;
*) here=. ;;
esac
input=$(cat) || exit 0

# Only what can be answered without a doubt: every question and option has a text
# of its own. Claude Code takes the answers by the question's text.
ask=$(printf '%s' "$input" | jq -c '
	def text: type == "string" and (explode | any(. > 32));
	def distinct: length == (unique | length);
	select(.hook_event_name == "PermissionRequest" and .tool_name == "AskUserQuestion" and .agent_id == null)
	| .tool_input.questions as $q
	| select(($q | type) == "array" and ($q | length) > 0
		and all($q[]; type == "object" and (.question | text)
			and (.options | type) == "array" and (.options | length) > 0
			and all(.options[]; type == "object" and (.label | text))
			and ([.options[].label] | distinct))
		and ([$q[].question] | distinct))
	| {session_id, questions: ($q | map({question, header, multiSelect: (.multiSelect == true),
		options: (.options | map({label, description}))}))}') || exit 0
[ -n "$ask" ] || exit 0
sid=${ask#'{"session_id":"'}
sid=${sid%%\"*}
case "$sid" in
"" | *[!A-Za-z0-9_.-]*) exit 0 ;;
esac
random=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
[ "${#random}" -eq 32 ] || exit 0
sum=$(printf '%s\n' "$ask" | cksum) || exit 0

umask 077
mkdir -p "$here/ask" && chmod 700 "$here/ask" || exit 0
f=$here/ask/$sid.$random
trap 'rm -f "$f.ask" "$f.answer" "$f.taken" "$f.tmp"' 0
trap 'exit 0' HUP INT TERM
printf '%s\n' "$ask" >"$f.tmp" && mv "$f.tmp" "$f.ask" || exit 0

# Claude Code itself is the parent: every shell in between is replaced with `exec`.
n=0
until [ -f "$f.answer" ]; do
	[ -f "$f.ask" ] && kill -0 "$PPID" && kill -0 "${CLAUDE_PID:-$PPID}" || exit 0
	n=$((n + 1))
	[ $((n % 60)) -ne 1 ] || [ "$(date +%s)" -lt "$end" ] || exit 0
	sleep 0.5 || sleep 1 || exit 0
done

# Taken away, so that nterm can tell whether it was.
mv "$f.answer" "$f.taken" && answer=$(cat "$f.taken") || exit 0
out=$(printf '%s' "$input" | jq -c --argjson a "$answer" --arg sum "$sum" '
	.tool_input as $input | $input.questions as $q
	| select(($a | type) == "object" and $a.sum == $sum
		and ($a.answers | type) == "array" and ($a.answers | length) == ($q | length))
	| [range(0; $q | length) as $i | $q[$i] as $one | $a.answers[$i]
		| select(type == "array" and length > 0 and (length == 1 or $one.multiSelect == true)
			and all(.[]; type == "number" and . == floor and . >= 0 and . < ($one.options | length))
			and length == (unique | length))
		# Of several, Claude Code quotes those that would read as more than one.
		| {key: $one.question, value: (unique | map($one.options[.].label
			| if $one.multiSelect == true and test("[,\"]") then tojson else . end) | join(", "))}]
	| select(length == ($q | length))
	| {hookSpecificOutput: {hookEventName: "PermissionRequest",
		decision: {behavior: "allow", updatedInput: ($input + {answers: from_entries})}}}') || exit 0
# Still open?
[ -n "$out" ] && [ -f "$f.ask" ] && printf '%s\n' "$out"
exit 0
