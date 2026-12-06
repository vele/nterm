#!/bin/sh
# nterm-claude hook v1. Managed by nterm: reinstalling overwrites this file.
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

exec 2>/dev/null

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

command -v base64 >/dev/null 2>&1 || exit 0
input=$(cat) || exit 0
[ -n "$input" ] || exit 0

here=$(dirname "$0")
# Claude Code accepts at most 4096 bytes of terminalSequence; stay well below.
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
	obj= sep=
	for k in hook_event_name session_id agent_id agent_type tool_name \
		tool_use_id notification_type source reason trigger to_model; do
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
	if [ -n "${WSL_DISTRO_NAME:-}" ]; then
		outer="$outer$osep\"wsl_distro\":\"$WSL_DISTRO_NAME\""
	fi
	printf '%s}' "$outer"
}

encode() {
	printf '%s' "$1" | base64 | tr -d '\r\n'
}

event=$(field hook_event_name)
sid=$(field session_id)
case "$sid" in
"" | *[!A-Za-z0-9_.-]*) status_file= ;;
*) status_file="$here/status/$sid.json" ;;
esac

if [ "$event" = SessionStart ] && [ -d "$here/status" ]; then
	# Snapshots of sessions nobody has touched for two days.
	find "$here/status" -name '*.json' -mtime +2 -exec rm -f {} + 2>/dev/null
fi

json=
if [ "${NTERM_CLAUDE_JQ:-1}" != 0 ] && command -v jq >/dev/null 2>&1; then
	# What nterm's own status line last saw: model, cost, context use.
	sl=null
	if [ -n "$status_file" ] && [ -f "$status_file" ]; then
		sl=$(cat "$status_file")
		[ -n "$sl" ] || sl=null
	fi

	# Without that, the last token usage from the transcript.
	usage=null
	if [ "$sl" = null ]; then
		case "$event" in
		Stop | PostToolUse | SessionStart)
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
			;;
		esac
	fi

	json=$(printf '%s' "$input" | jq -c \
		--argjson sl "$sl" --argjson usage "$usage" \
		--arg distro "${WSL_DISTRO_NAME:-}" '
		def cut($n): if type == "string" and length > $n then .[0:$n] + "…" else . end;
		def str: if type == "string" then . else null end;
		def clean: with_entries(select(.value != null));
		(.tool_input | if type == "object" then . else {} end) as $ti
		| (.tool_response | if type == "object" then . else {} end) as $tr
		| {
			hook_event_name, session_id, cwd, transcript_path, permission_mode,
			agent_id, agent_type,
			source, model: (.model | str), session_title: (.session_title | cut(80)),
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
				model: ($ti.model | str)
			} | clean) end),
			tool_response: ({status: ($tr.status | str), agentId: ($tr.agentId | str)}
				| clean | if . == {} then null else . end),
			error: (.error | cut(160)), is_interrupt,
			notification_type, message: (.message | cut(160)), title: (.title | cut(80)),
			reason: (.reason | str), trigger, from_model, to_model, new_cwd,
			background_tasks: (.background_tasks
				| if type == "array" then (.[0:8] | map({id, type, status,
					description: (.description | cut(80)), agent_type} | clean))
				  else null end),
			statusline: $sl,
			usage: $usage,
			wsl_distro: (if $distro == "" then null else $distro end)
		} | clean')
fi

if [ -z "$json" ]; then
	# No jq: small events go as they are, big ones as a few extracted fields.
	if [ "${#input}" -le 2900 ]; then
		json=$input
	else
		json=$(sed_json full)
	fi
fi

b64=$(encode "$json")
if [ "${#b64}" -gt "$max_b64" ]; then
	b64=$(encode "$(sed_json minimal)")
	[ "${#b64}" -gt "$max_b64" ] && exit 0
fi
[ -n "$b64" ] || exit 0

printf '{"terminalSequence":"\\u001b]777;nterm-claude;%s\\u0007"}\n' "$b64"
exit 0
