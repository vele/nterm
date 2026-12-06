#!/bin/sh
# nterm-claude status line v1. Managed by nterm: reinstalling overwrites this file.
#
# Claude Code runs this with its status line JSON on stdin and shows what it
# prints. Besides printing a compact line (model, folder, context, cost), it
# saves a small snapshot of that JSON to status/<session_id>.json next to this
# script. nterm-hook.sh adds the snapshot to the events it forwards, because a
# status line command can't send anything to the terminal itself.
#
# With --chain, the user already had a status line: after saving the snapshot,
# this runs their command (kept in statusline-chain.cmd) with the same input
# and prints its output instead, so their status line looks exactly as before.

exec 2>/dev/null
input=$(cat)
here=$(dirname "$0")
chain=
if [ "${1:-}" = --chain ] && [ -f "$here/statusline-chain.cmd" ]; then
	chain=$(cat "$here/statusline-chain.cmd")
fi

run_chain() {
	printf '%s' "$input" | sh -c "$chain"
	exit 0
}

if command -v jq >/dev/null 2>&1; then
	sid=$(printf '%s' "$input" | jq -r '.session_id // empty')
	case "$sid" in
	"" | *[!A-Za-z0-9_.-]*) ;;
	*)
		snap=$(printf '%s' "$input" | jq -c '{
			model: {id: .model.id, display_name: .model.display_name},
			cost: {total_cost_usd: .cost.total_cost_usd},
			context_window: {
				used_percentage: .context_window.used_percentage,
				context_window_size: .context_window.context_window_size,
				total_input_tokens: .context_window.total_input_tokens
			},
			session_name: .session_name
		}')
		if [ -n "$snap" ] && mkdir -p "$here/status"; then
			tmp="$here/status/.$sid.$$"
			printf '%s\n' "$snap" >"$tmp" && mv -f "$tmp" "$here/status/$sid.json"
			rm -f "$tmp"
		fi
		;;
	esac

	[ -n "$chain" ] && run_chain
	printf '%s' "$input" | jq -r '
		def money: (. * 100 | round) as $c
			| "$\($c / 100 | floor).\($c % 100 | tostring | if length < 2 then "0" + . else . end)";
		[ (.model.display_name // empty),
		  ((.workspace.current_dir // .cwd // "") | split("/") | last // "" | split("\\") | last // ""),
		  (.context_window.used_percentage | if type == "number" then "\(floor)% ctx" else empty end),
		  (.cost.total_cost_usd | if type == "number" then money else empty end)
		] | map(select(. != "")) | join(" · ")'
else
	[ -n "$chain" ] && run_chain
	model=$(printf '%s\n' "$input" |
		sed -n 's/.*"display_name"[[:space:]]*:[[:space:]]*"\([^"\\]*\)".*/\1/p' | head -n 1)
	printf '%s\n' "${model:-Claude}"
fi
exit 0
