#!/bin/sh
# nterm-claude status line. Managed by nterm: reinstalling overwrites this file.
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
case "$0" in
*/*) here=${0%/*} ;;
*) here=. ;;
esac
chain=
if [ "${1:-}" = --chain ] && [ -f "$here/statusline-chain.cmd" ]; then
	chain=$(cat "$here/statusline-chain.cmd")
fi

run_chain() {
	printf '%s' "$input" | sh -c "$chain"
	exit 0
}

if command -v jq >/dev/null 2>&1; then
	# The session id, then the snapshot, a line each. src/hook.rs saves the same.
	out=$(printf '%s' "$input" | jq -r '
		def clean: with_entries(select(.value != null and .value != {}));
		def window: {used_percentage: .used_percentage, resets_at: .resets_at} | clean;
		(.session_id | if type == "string" then . else "" end),
		({
			model: ({id: .model.id, display_name: .model.display_name} | clean),
			cost: ({total_cost_usd: .cost.total_cost_usd} | clean),
			context_window: ({
				used_percentage: .context_window.used_percentage,
				context_window_size: .context_window.context_window_size,
				total_input_tokens: .context_window.total_input_tokens
			} | clean),
			session_name: .session_name,
			effort: ({level: .effort.level} | clean),
			fast_mode: .fast_mode,
			rate_limits: ({
				five_hour: (.rate_limits.five_hour | window),
				seven_day: (.rate_limits.seven_day | window)
			} | clean),
			prompt_cache: ({
				expires_at: .prompt_cache.expires_at,
				recache_tokens_if_cold: .prompt_cache.recache_tokens_if_cold
			} | clean),
			saved_at: (now | floor)
		} | clean | tojson)')
	nl='
'
	sid=${out%%"$nl"*}
	snap=${out#*"$nl"}
	case "$sid" in
	"" | *[!A-Za-z0-9_.-]*) ;;
	*)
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
