#!/bin/sh
# nterm-claude hook. Managed by nterm: reinstalling overwrites this file.
#
# Claude Code runs this for each hook event, with the event JSON on stdin. It
# forwards a trimmed copy of that JSON to nterm as a private OSC sequence
#
#     ESC ] 777 ; nterm-claude ; <base64 of JSON> BEL
#
# printed as the hook's JSON output, {"terminalSequence": "..."}. Claude Code
# writes that sequence to its own terminal for us: hooks run without a
# controlling terminal, so they can't write to /dev/tty themselves.
#
# The script never fails and never prints anything else: on any problem it
# prints nothing and exits 0.
#
# Environment:
#   NTERM_CLAUDE=0   never forward events
#   NTERM_CLAUDE=1   always forward events
#   (unset)          forward when TERM_PROGRAM=nterm, or when nothing says
#                    this is some other terminal
#   NTERM_CLAUDE_JQ=0  ignore jq even if installed (for testing the fallback)
#
# This runs twice for every tool call, so it starts as few programs as it can:
# with jq and a saved status line, `cat` and one jq.
#
# src/hook.rs is the same hook for Claude Code on Windows. Change both together,
# and raise hook_version here and HOOK_VERSION in src/install.rs when what they
# send changes, so nterm can offer to update hooks that are already installed.
#
# With --answer it's another hook, in a file of its own: it waits for the answer
# that you pick in nterm. (nterm up to 0.19 removes it with this one, by its name.)

exec 2>/dev/null
if [ "${1:-}" = --answer ]; then
	[ -f "${0%/*}/nterm-answer.sh" ] && exec sh "${0%/*}/nterm-answer.sh"
	exit 0
fi

case "${NTERM_CLAUDE:-}" in
0 | off | false | no) exit 0 ;;
1 | on | true | yes) ;;
*)
	if [ "${TERM_PROGRAM:-}" != nterm ]; then
		[ -n "${WT_SESSION:-}" ] && exit 0
		case "${TERM_PROGRAM:-}" in
		"" | tmux | screen) ;;
		*) exit 0 ;;
		esac
	fi
	;;
esac

hook_version=3
input=$(cat) || exit 0
[ -n "$input" ] || exit 0

case "$0" in
*/*) here=${0%/*} ;;
*) here=. ;;
esac
# Claude Code accepts at most 4096 bytes of terminalSequence; stay well below.
# The jq program's `fits` is the same limit before base64.
max_b64=4000

# field NAME: the first string value of "NAME" that has no escapes in it.
field() {
	printf '%s\n' "$input" |
		sed -n 's/.*"'"$1"'"[[:space:]]*:[[:space:]]*"\([^"\\]*\)".*/\1/p' |
		head -n 1
}

# Values pulled out by field() hold no quotes or backslashes, so they are
# valid JSON string contents as they are. Long ones are cut short.
put() {
	v=$(field "$1" | cut -c1-160)
	[ -n "$v" ] || return 0
	obj="$obj$sep\"$1\":\"$v\""
	sep=,
}

# A small JSON object built with sed alone: the fallback without jq.
sed_json() {
	obj="\"hook_version\":$hook_version" sep=,
	for k in hook_event_name session_id agent_id agent_type tool_name \
		tool_use_id notification_type source reason via trigger to_model; do
		put "$k"
	done
	[ "$1" = minimal ] || for k in cwd model prompt message error; do put "$k"; done
	outer="{$obj"
	osep=$sep
	obj= sep=
	[ "$1" = minimal ] || for k in command description file_path pattern \
		subagent_type url query; do put "$k"; done
	[ -n "$obj" ] && outer="$outer$osep\"tool_input\":{$obj}" && osep=,
	obj= sep=
	for k in status agentId; do put "$k"; done
	[ -n "$obj" ] && outer="$outer$osep\"tool_response\":{$obj}" && osep=,
	printf '%s%s}' "$outer" "$distro_json"
}

encode() {
	printf '%s' "$1" | base64 | tr -d '\r\n'
}

# is_event NAME: whether this is that hook event. Quotes inside JSON strings are
# escaped, so text that merely mentions the field doesn't match.
is_event() {
	case "$input" in
	*'"hook_event_name":"'"$1"'"'* | *'"hook_event_name": "'"$1"'"'*) return 0 ;;
	esac
	return 1
}

# The session id is Claude Code's first field; look further only if it isn't.
case "$input" in
'{"session_id":"'*)
	sid=${input#'{"session_id":"'}
	sid=${sid%%\"*}
	;;
*) sid=$(field session_id) ;;
esac
case "$sid" in
"" | *[!A-Za-z0-9_.-]*) status_file= ;;
*) status_file="$here/status/$sid.json" ;;
esac

if is_event SessionStart && [ -d "$here/status" ]; then
	# Snapshots of sessions nobody has touched for two days.
	find "$here/status" -name '*.json' -mtime +2 -exec rm -f {} + 2>/dev/null
fi

# A question that is over: its nterm-answer.sh leaves when the file is gone. It
# isn't over with UserPromptSubmit, which also comes with the dialog still open.
if [ -n "$status_file" ] && [ -d "$here/ask" ]; then
	set -- "$here/ask/$sid".*
	if [ ! -e "$1" ]; then
		:
	elif is_event Stop || is_event StopFailure || is_event Interrupt || is_event SessionEnd || is_event SessionStart; then
		rm -f "$@"
	elif is_event PostToolUse || is_event PostToolUseFailure; then
		case "$input" in
		*'"tool_name":"AskUserQuestion"'* | *'"tool_name": "AskUserQuestion"'*)
			# Another one of the same message may still be open.
			for f in "$here/ask/$sid".*.ask; do
				printf '%s' "$input" | jq -e --slurpfile ask "$f" '
					def asked: map([.question, (.options | map(.label))]);
					(.tool_input.questions | asked) == ($ask[0].questions | asked)' >/dev/null &&
					rm -f "${f%.ask}".*
			done
			;;
		esac
	fi
	# Whatever a crash left behind: none waits for that long.
	is_event SessionStart && find "$here/ask" -type f -mmin +70 -exec rm -f {} +
fi

if [ "${NTERM_CLAUDE_JQ:-1}" != 0 ] && command -v jq >/dev/null 2>&1; then
	# What nterm's own status line last saw: model, effort, cost, context use, limits.
	sl=
	[ -n "$status_file" ] && [ -f "$status_file" ] && IFS= read -r sl <"$status_file"

	# Without that, the last token usage from the transcript.
	usage=null
	if [ -z "$sl" ] && { is_event Stop || is_event PostToolUse || is_event SessionStart; }; then
		tp=$(field transcript_path)
		case "$tp" in "~/"*) tp="$HOME/${tp#\~/}" ;; esac
		if [ -n "$tp" ] && [ -f "$tp" ]; then
			usage=$(tail -c 262144 "$tp" | grep '"usage"' |
				grep -v '"isSidechain":true' | tail -n 3 |
				jq -cR 'fromjson? | .message | select(type == "object" and .usage != null)
					| {model, input_tokens: .usage.input_tokens,
					   output_tokens: .usage.output_tokens,
					   cache_creation_input_tokens: .usage.cache_creation_input_tokens,
					   cache_read_input_tokens: .usage.cache_read_input_tokens}' |
				tail -n 1)
			[ -n "$usage" ] || usage=null
		fi
	fi

	# This prints the hook's whole answer.
	printf '%s' "$input" | jq -c \
		--arg sl "$sl" --argjson usage "$usage" --argjson version "$hook_version" \
		--arg distro "${WSL_DISTRO_NAME:-}" '
		def cut($n): if type == "string" and length > $n then .[0:$n] + "…" else . end;
		def str: if type == "string" then . else null end;
		def clean: with_entries(select(.value != null));
		def objects_in($n): if type == "array" then .[0:$n] | map(select(type == "object")) else null end;
		def fits: (tojson | utf8bytelength) <= 3000;
		(.tool_input | if type == "object" then . else {} end) as $ti
		| (.tool_response | if type == "object" then . else {} end) as $tr
		| {
			hook_version: $version,
			hook_event_name, session_id, cwd, transcript_path, permission_mode,
			agent_id, agent_type,
			source, model: (.model | str), session_title: (.session_title | cut(80)),
			effort: (.effort | if type == "object" and (.level | type) == "string" then {level} else null end),
			prompt: (.prompt | cut(160)),
			tool_name, tool_use_id,
			tool_input: (if .tool_input == null then null else ({
				command: ($ti.command | cut(160)),
				description: ($ti.description | cut(100)),
				file_path: ($ti.file_path | str),
				notebook_path: ($ti.notebook_path | str),
				path: ($ti.path | str),
				pattern: ($ti.pattern | cut(100)),
				url: ($ti.url | cut(160)),
				query: ($ti.query | cut(100)),
				subagent_type: ($ti.subagent_type | str),
				run_in_background: $ti.run_in_background,
				skill: ($ti.skill | str),
				model: ($ti.model | str),
				questions: ($ti.questions | objects_in(4) | if . == null then null else map({
					question: (.question | cut(200)),
					header: (.header | cut(20)),
					multiSelect: (if .multiSelect == true then true else null end),
					options: (.options | objects_in(4)
						| if . == null then null else map({label: (.label | cut(60))} | clean) end)
				} | clean) end)
			} | clean) end),
			tool_response: ({status: ($tr.status | str), agentId: ($tr.agentId | str)}
				| clean | if . == {} then null else . end),
			error: (.error | cut(160)), is_interrupt,
			error_details: (.error_details | cut(200)),
			last_assistant_message: (if .agent_id == null then .last_assistant_message | cut(200) else null end),
			notification_type, message: (.message | cut(160)), title: (.title | cut(80)),
			reason: (.reason | str), via, trigger, from_model, to_model, new_cwd,
			# What can wake Claude up comes first, and the first eight in full.
			background_tasks: (.background_tasks | objects_in(200) | if . == null then null else
				sort_by(if .type == "workflow" or .type == "subagent" then 0 else 1 end)
				| (.[0:8] | map({id, type, status, name: (.name | cut(60)),
					description: (.description | cut(80)), agent_type} | clean))
				  + (.[8:24] | map({id, type} | clean)) end),
			session_crons: (.session_crons | objects_in(8)
				| if . == null then null else map({id, schedule, recurring} | clean) end),
			statusline: ($sl | fromjson? // null),
			usage: $usage,
			wsl_distro: (if $distro == "" then null else $distro end)
		} | clean
		# Too big: give up the least useful parts first, in the end all but the
		# fields that drive the state.
		| if fits then . else reduce range(0; 7) as $step (.;
			if fits then .
			elif $step == 0 then if .tool_input.questions then .tool_input.questions |= map(del(.options)) else . end
			elif $step <= 3 then if .tool_input.questions then .tool_input.questions |= .[0:4 - $step] else . end
			elif $step == 4 then if .background_tasks then .background_tasks |= map(del(.description)) else . end
			elif $step == 5 then del(.last_assistant_message, .error_details)
			else {hook_version, hook_event_name, session_id, agent_id, agent_type, tool_name, tool_use_id,
				notification_type, source, reason, via, trigger, to_model, effort, wsl_distro} | clean end) end
		| if fits then . else empty end
		| {terminalSequence: ("\u001b]777;nterm-claude;" + (tojson | @base64) + "\u0007")}' && exit 0
fi

# No jq (or it failed): small events go as they are, big ones as a few extracted
# fields.
command -v base64 >/dev/null 2>&1 || exit 0
case "${WSL_DISTRO_NAME:-}" in
"" | *[!A-Za-z0-9_.-]*) distro_json= ;;
*) distro_json=",\"wsl_distro\":\"$WSL_DISTRO_NAME\"" ;;
esac
case "$input" in
'{'*'"'*'}')
	json="${input%?},\"hook_version\":$hook_version$distro_json}"
	[ "${#input}" -le 2900 ] || json=$(sed_json full)
	;;
*) json=$(sed_json full) ;;
esac

b64=$(encode "$json")
if [ "${#b64}" -gt "$max_b64" ]; then
	b64=$(encode "$(sed_json minimal)")
	[ "${#b64}" -gt "$max_b64" ] && exit 0
fi
[ -n "$b64" ] || exit 0

printf '{"terminalSequence":"\\u001b]777;nterm-claude;%s\\u0007"}\n' "$b64"
exit 0
