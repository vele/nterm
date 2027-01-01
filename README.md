<p align="center"><img src="docs/intro.png" width="720" alt="nterm's startup animation: a pixel logo assembling itself"></p>

# <img src="assets/icon/nterm-256.png" width="40" align="top" alt=""> nterm

A GPU-rendered terminal for Windows, written in Rust, built for working alongside coding
agents. It knows when Claude Code is running in a tab and what it's doing, shows the
GitHub PR and CI state of the repo you're in, and remembers everything every tab printed
so you can search back through days of output.

![nterm with Claude Code working in a WSL tab](docs/hero.png)

- **Claude Code aware.** A ✳ on the tab pulses while Claude works and turns into a yellow ●
  when it needs you; it stands still while a finished turn waits for agents or workflows
  in the background. The status bar shows the model, the current tool, subagents, cost and
  context. Ctrl+Shift+A lists every session in every tab, with its subagents.
- **One key to whoever needs you.** Ctrl+Shift+J goes to the Claude session that has waited
  for you longest, then to those that finished while you weren't looking. The status bar
  counts them ("2 need you · 1 done"), and their tabs are marked until you've been there.
- **Agents in their own worktrees.** Ctrl+Shift+N asks what Claude should work on, then
  opens a tab running `claude --worktree` on it, on its own branch, so several agents can
  work on one repo without stepping on each other.
- **Picks up where you left off.** Tabs, splits, their directories and names come back
  when you reopen nterm, and the Claude Code sessions in them resume.
- **GitHub in the status bar.** Branch, the branch's PR, and its CI result, for the
  directory each tab is in, including repos inside WSL.
- **History you can search.** Ctrl+Shift+F searches the scrollback; press Tab to search
  every line any tab printed over the last two weeks, with timestamps and context.
- **Split panes.** Ctrl+Shift+D splits right and Ctrl+Shift+E splits down, as in Hyper,
  starting the same shell in the same directory; Ctrl+Shift+S swaps panes, Ctrl+Shift+W
  closes one, Alt+arrows move between them, and dividers drag. Run Claude in one pane and
  your tests in another.
- **Shows what you pressed.** Key combinations such as Ctrl+Shift+S or Shift+Insert appear in
  the status bar for four seconds; plain typing never does.
- **Command palette.** Ctrl+Shift+P: every action, profile and open tab, fuzzy-matched.
- **Themes, and a theme builder.** Ten built in, from nterm's own and Hyper's to Catppuccin, Dracula,
  Gruvbox, Nord and Solarized Light. Ctrl+Shift+, opens the theme builder: step through
  the themes and the whole window previews each one, then change any of its 22 colors
  with hue, saturation and lightness sliders (or a hex value) and save it as your own.
- **Windows-native, WSL-first.** ConPTY, DX12, frameless window with tabs in the title
  bar. WSL distros, PowerShell, Git Bash and cmd are detected automatically.
- **Live resources.** CPU and memory of the whole system every second, and the processes
  and memory of each tab and the WSL VM every five; `OSC 9;4` progress bars on tabs.
- **Links that go somewhere.** URLs, `OSC 8` hyperlinks and file paths in the output
  (`src/app.rs:120:5`, as compilers and Claude print them) are links: rest the mouse on one
  to see where it goes (GitHub PRs, issues and repos show their title, state and CI),
  Ctrl+click to open it (files open in VS Code at that line, WSL files included), or
  right-click to copy it.
- **Quick select and copy mode.** Ctrl+Shift+Space puts a letter on every URL, path,
  git hash, IP and number on screen; type it to copy (WezTerm and kitty have this).
  Ctrl+Shift+M moves a cursor through the scrollback with the keyboard to select.
- **Knows your commands.** With shell integration, a header keeps the command in view
  while you scroll through its output, with its exit code and how long it took; the
  scrollbar marks every command green or red; Ctrl+Shift+H brings back commands from any
  tab. A command that ran 10 s or more tells you when it's done, and so does Claude Code
  when it needs you (desktop notifications too, if you turn them on).
- **Summon it from anywhere.** Win+` shows nterm and hides it again. Ctrl+Shift+B
  types into every pane of a tab at once.
- **Modern keyboard protocol.** Programs that ask get the kitty keyboard protocol, so
  Shift+Enter makes a new line in Claude Code and Ctrl+I is not Tab in neovim.
- **A side panel for agents, git, CI, runners, agent-32 and secrets.** Ctrl+Shift+A docks a panel listing every Claude
  Code session: its repository, branch and pull request, what it's doing or asking (the
  question and its options, to answer right there) or last answered, its model and effort level, cost and context,
  and the agents it started (running ones first, with what each is doing, and its
  model where that's another one). In each session a strip shows its last hour, two
  minutes a cell: orange while it worked, yellow while it waited for you, low and dim while
  only background agents ran, a low line while idle, so a stalled agent stands out. Your Claude plan usage
  sits on top: the 5-hour window and the week, read with Claude Code's own login, or
  taken from what running sessions last saw when that fails.
  Ctrl+Shift+G switches it to git: branch, ahead/behind, the pull request and its checks,
  changed files (click one for its diff), branches (click to switch), recent commits, and
  buttons for fetch, pull, push, diff, log, commit, stash. Commands run at the pane's
  prompt, so you see them; for a repository picked in a folder of several they name it
  (`git -C <folder> ...`), and the shell stays where it is. While Claude (or anything else)
  runs in the pane, a changed file
  opens its diff in a split instead, where any key closes it once git is done. Without
  [shell integration](#shell-integration) nterm can't be sure that there's a prompt, so it
  types nothing: status, diff, log and commits open in such a split, and the buttons that
  change something are off.
  The **CI** tab leads with the focused split: its repo, branch, PR, checks and the runs
  on that branch. Below it is GitHub Actions for the repositories open in panes, any in
  `[panels] ci_repos`, and every repository your token sees that was pushed to in the last
  30 days (`ci_all_repos = false` to skip those): what's running, each job and the step
  it's on, with Cancel; each repository's recent runs with Re-run / Re-run failed; and its
  deployments. The **Runners** tab shows the self-hosted runners of every organization
  you administer, grouped by the machine they run on (a `runN` part of the name, else the
  name without its instance number): how many are busy, each busy runner and for how
  long, busy time today per host and runner, and a sparkline of the last six hours (the
  most runners busy in each ten minutes; it turns yellow, then red, as a host fills up). GitHub keeps no cheap per-runner
  history, so nterm counts busy time itself from a sample every minute (also while the
  tab is closed; `runner_minutes = false` under `[panels]` stops that), kept across
  restarts. Click a host to list its idle and offline runners, a runner to open its
  settings page. Listing runners needs the `admin:org` scope; on Windows, if the Windows
  `gh` login lacks it, nterm uses WSL's `gh` login instead. If neither can, the tab says which
  `gh` command fixes that, and while it's open finds out by itself within five minutes once
  you've run it (or click to refresh). When GitHub can't be reached, the last list stays, with the error
  below it. The **a32**
  tab lists your agent-32 instances with CPU,
  memory, free disk space and the Claude/Codex agents running on each, buttons to start, stop, restart or
  wake them, and Shell / Chat to open `a32 shell` / `a32 chat` in a tab (the key comes
  from `A32_API_KEY` or `~/.config/a32/env`; watching never wakes an instance). The
  **Vault** tab browses HashiCorp Vault (KV v1 and v2, `VAULT_ADDR` + `VAULT_TOKEN` or
  `~/.vault-token`; no vault CLI needed) and LastPass (through `lpass`). Values are never
  shown: **Copy** puts one on the clipboard, kept out of Windows clipboard history, and
  clears it after 30 seconds; **Env** opens a tab with it in a variable. Every secret nterm
  hands out is drawn as dots wherever it appears in a pane and kept out of the history logs.
- **Tabs you can organize.** Right-click a tab to color it, move a pane into a tab of
  its own, close the others, or bring back a tab you closed. Right-click a command to
  copy it, copy just its output, or run it again.
- A cursor that glides and blinks, true color,
  ligature-free JetBrains Mono bundled, and shortcuts that work on any keyboard layout.

| | |
|---|---|
| ![Claude Code sessions panel](docs/agents.png) | ![Command palette](docs/palette.png) |
| ![History search across days](docs/history.png) | ![Split panes](docs/panes.png) |
| ![Link preview and the right-click menu](docs/links.png) | ![The built-in themes](docs/themes.png) |
| ![Quick select labels](docs/quickselect.png) | ![Command header, marked scrollbar and copy mode](docs/scrollback.png) |
| ![The theme builder](docs/themebuilder.png) | ![Claude sessions, agents and plan usage](docs/sidepanel.png) |
| ![The git panel](docs/gitpanel.png) | ![GitHub Actions runs and deployments](docs/cipanel.png) |
| ![agent-32 instances and their agents](docs/a32panel.png) | ![Vault and LastPass, with a secret masked in the pane](docs/vaultpanel.png) |
| ![Self-hosted runners by host, busy and busy time today](docs/runnerspanel.png) | |

These screenshots are rendered offscreen by `nterm --render-demo docs/`, from scripted
scenes rather than a real session.

## Install

Download from [Releases](https://github.com/vele/nterm/releases):

| Platform | File | |
|---|---|---|
| Windows 10/11 (x64) | `nterm.exe` or `nterm-…-windows-x64.zip` | A single file; run it from anywhere. |
| macOS 11+ (Apple silicon and Intel) | `nterm-…-macos-universal.zip` | Unzip, move `nterm.app` to Applications. It isn't notarized yet: the first time, right-click it and choose Open. |
| Linux (x64) | `nterm-…-linux-x64.tar.gz` | Unzip and run `./install.sh` (puts `nterm` in `~/.local/bin` with a menu entry). |

Windows is the main platform. The macOS and Linux builds are new; reports welcome.

## Build

On Windows, `cargo build --release` works as usual. nterm is mostly developed in WSL and
cross-compiled to a Windows `.exe`:

```sh
rustup target add x86_64-pc-windows-gnu
sudo apt install mingw-w64
cargo build --release --target x86_64-pc-windows-gnu
# -> target/x86_64-pc-windows-gnu/release/nterm.exe
cargo test
```

## Use

```
nterm [-p|--profile NAME]... [-e|--exec COMMAND [ARGS...]]

nterm -p Ubuntu                 # open a WSL tab
nterm -p PowerShell -p Ubuntu   # two tabs
nterm -p Ubuntu -e claude       # run Claude Code inside the distro
```

On macOS, Cmd works for all of these: Cmd+key and Cmd+Shift+key do what Ctrl+Shift+key
does (Cmd+Shift+P or Cmd+P for the palette, Cmd+C / Cmd+V, Cmd+T, Cmd+W, Cmd+D), Cmd+click
opens links, and the Mac's own Cmd+1–9, Cmd+= / Cmd+− / Cmd+0, Cmd+K (clear) and
Cmd+Shift+[ / ] switch tabs, zoom and clear. Ctrl stays the terminal's Ctrl.

| Keys | Action |
|---|---|
| Ctrl+Shift+T | New tab (default profile) |
| Ctrl+Shift+P | Command palette: actions, profiles, tabs |
| Shift+Insert / Ctrl+Insert | Paste / copy. A screenshot on the clipboard is saved as a PNG and its path pasted, so Claude Code attaches it |
| Ctrl+Shift+, | Theme builder: switch themes, edit colors, save your own |
| Ctrl+Shift+A | Side panel: Claude sessions, their agents, plan usage |
| Ctrl+Shift+G | Side panel: git status, branches, commits and git commands (its tabs also hold CI, a32 and Vault) |
| The ⌄ button | Profile menu: PowerShell, cmd, Git Bash, every WSL distro |
| Ctrl+Shift+W | Close the pane (the tab, if it's the last one) |
| Middle-click a tab, or its × | Close the tab |
| Double-click a tab | Rename it (an empty name goes back to the program's title) |
| Right-click a tab | Rename, color, duplicate, move the pane to a new tab, broadcast, close others / to the right, reopen a closed tab |
| Drag a tab | Reorder tabs |
| Ctrl+Shift+D / Ctrl+Shift+E | Split right / split down (Hyper's keys) |
| Ctrl+Shift+S | Swap the pane with the next one |
| Alt+Shift+D | Split the pane along its longer side |
| Alt+Shift+= / Alt+Shift+- | Split right / split down |
| Alt+←↑→↓, or click a pane | Move between panes |
| Alt+Shift+←↑→↓, or drag a divider | Resize panes |
| Ctrl+Shift+Enter | Zoom the pane to the full tab, and back |
| Ctrl+Tab / Ctrl+Shift+Tab | Next / previous tab |
| Ctrl+Alt+1…9 | Go to tab N |
| Ctrl+Shift+F | Search the scrollback; **Tab** switches to all history on disk |
| Ctrl+Shift+N | New Claude agent, in a git worktree of its own |
| Ctrl+Shift+J, or click "2 need you" in the status bar | Next Claude session that needs you, else one that finished unseen |
| Ctrl+Shift+Space | Quick select: type a label to copy that URL, path, hash, IP or number; Shift+label types it |
| Ctrl+Shift+O | Open a link or file on screen by its label |
| Ctrl+Shift+M | Copy mode: arrows or hjkl, w/b/e, 0/$, PgUp/PgDn, g/G, [ and ] between prompts; v / V / Ctrl+V select; y or Enter copies |
| Ctrl+Shift+H | Recent commands from every tab; Enter types one at the prompt |
| Ctrl+Shift+B | Broadcast: typing goes to every pane in the tab (toggle) |
| Win+` | Show nterm from anywhere, or hide it (Windows; `global_hotkey` changes it) |
| Drag, double-click (word, or a whole URL or path), triple-click (line), Alt+drag (block) | Select |
| Shift+click | Extend the selection (Shift also selects in apps that take the mouse) |
| Ctrl+C with a selection, Ctrl+Shift+C | Copy (without a selection, Ctrl+C interrupts as usual) |
| Ctrl+V, Ctrl+Shift+V, Shift+Insert, middle-click | Paste |
| Right-click | Menu: open or copy the link under the mouse; copy the command under it, its output, or run it again; copy, paste, search, split, read-only |
| Ctrl+click | Open a link, or a file path in VS Code at that line (folders open in Explorer) |
| Rest the mouse on a link | Preview where it goes |
| Drop a file on the window | Type its path, quoted, in the shell's own syntax (`/mnt/c/…` in WSL) |
| Shift+PageUp / PageDown, mouse wheel | Scroll |
| Ctrl+Shift+↑ / ↓ | Jump to the previous / next prompt (with shell integration), else scroll a line |
| Ctrl+Shift+Home / End | Scroll to the top / bottom |
| Ctrl+= / Ctrl+- / Ctrl+0, Ctrl+wheel | Zoom |
| F11 | Full screen |

Shortcuts go by key position, so they work the same on Cyrillic and other layouts.

Ctrl+V pastes only when the clipboard holds text; otherwise the key reaches the program,
so Claude Code can still paste images. Pasting a single line doesn't press Enter for you,
even if the copied text ended with a newline. Pasting several lines into a shell that
would run each one as it arrives (PowerShell, cmd) asks first, and offers to paste them as
one line. Set `copy_on_select = true` under `[clipboard]` to copy as soon as you finish
selecting, as Hyper can, and `right_click = "copy-paste"` for the Windows console's
right-click (copy the selection, else paste) instead of the menu.

File paths become links only when the file exists, looked up from the tab's directory
(`a/` and `b/` from `git diff` are understood). Without VS Code they open in the default
app; set `editor` under `[links]` to use another, e.g. `"subl {file}:{line}:{col}"`.

### Shell integration

When the shell marks its prompts (`OSC 133`), nterm knows where each command starts and
how it ended:
- A green or red bar beside each finished command's prompt shows whether it succeeded.
- Ctrl+Shift+↑ / ↓ jump from prompt to prompt through the scrollback.
- "Copy last command's output" (palette or right-click) copies just that output.
- Scrolled back into a command's output, a header at the top shows the command, whether
  it failed, and how long it ran; click it to jump to the prompt.
- The scrollbar marks each command green or red, so failures are easy to find.
- Ctrl+Shift+H lists the commands you typed in every tab.
- A command that runs 10 seconds or longer and finishes while you're looking at another
  tab says so with a toast in nterm, or, with desktop notifications on, a notification
  that brings you back to the tab when clicked (`command_seconds` under `[notifications]`).

PowerShell tabs do this out of the box. For bash or zsh (in WSL too), pick "Copy shell
integration for bash" (or zsh) in the palette and paste it at the end of `~/.bashrc` (or
`~/.zshrc`). It only runs inside nterm, keeps `$?` for your own prompt (starship and
friends still see failures), and doesn't change how the prompt looks.

### Notifications

Desktop notifications are off by default. With `enabled = true` under `[notifications]`,
nterm shows one (a Windows toast, `notify-send` on Linux, Notification Center on macOS)
when a long command finishes or Claude Code finishes or
needs you while you're in another window, and when a program asks for one with
`OSC 777;notify;title;body` or `OSC 9;text`. Clicking it brings up that tab. With them off,
nothing shows outside nterm: a toast in its window says the same while you're using it, and
the tab gets a dot until you've been there.
`nterm --test-notification` checks they show up; `[notifications]` in the config turns
each kind off.

### Search and history

Ctrl+Shift+F searches the scrollback: matches are highlighted, Enter / Shift+Enter (or ↑/↓)
step older and newer, and a query with capitals is case-sensitive. Alt+R makes the query
a regular expression and Alt+W matches whole words only. Press **Tab** to search
**history** instead: every line any tab printed, kept on disk as timestamped text for
`history.days` days (default 14) under `%LOCALAPPDATA%\nterm\history`. Results show when
each line was printed ("14:03:22  2h13m ago") and which profile printed it, with the
surrounding lines previewed; Enter copies the line. Full-screen apps (vim, htop) aren't
recorded, and redrawing UIs such as progress bars and Claude Code's prompt are only
recorded in their final state.

### Claude Code

Run `nterm --install-claude-hooks` once (or pick "Install Claude Code hooks" in the
command palette). It adds a small hook to `~/.claude/settings.json` (or
`$CLAUDE_CONFIG_DIR`) on macOS, Linux and Windows, and in each WSL distro, backing the
file up first and keeping your own hooks. (`settings.json.nterm-backup` holds the settings
from before nterm, `settings.json.nterm-backup-last` those from before its last change.) If you already
have a status line, nterm's runs in front of it and then shows yours unchanged (that's
where cost and context % come from). `--uninstall-claude-hooks` puts everything back.

It works wherever you run Claude Code: inside WSL (a POSIX `sh` hook), or natively on
Windows from PowerShell, with or without Git Bash. For native Windows, nterm copies
itself to `%USERPROFILE%\.claude\nterm\nterm-hook.exe`, which Claude Code runs directly,
with no shell involved. The hook makes Claude Code send
its state to nterm through a private OSC 777 sequence. That works inside WSL, over SSH and
in containers, without any networking.

When Claude runs in a tab:
- The tab shows a ✳ that pulses while it works, or a yellow ● when it needs your input. A
  question stays marked until you answer it, whatever Claude's agents do meanwhile and also
  when you send a message you had begun before it, and so does an agent's permission prompt
  after Claude's own turn has ended.
- A session that finishes while you aren't looking at its pane gets a green ✓ (a red ✕ if an
  error ended its turn) on its tab and in the Agents tab, until you go there or a new prompt
  starts. Ctrl+Shift+J, or a click on the count in the status bar, goes to the next session:
  those that need you first, the longest waiting one leading, then the finished ones,
  the oldest first. Press it again for the one after that, and after the last it starts over.
- A message you send while Claude works belongs to the same stretch of work: the tab isn't
  marked finished until Claude has answered that too, also when Esc cuts the first answer short.
- A turn that ends while subagents or workflows still run isn't finished: the ✳ stands
  still and nterm says "waiting on 2 agents, 1 workflow" until Claude picks up their results.
  Shells and monitors left running are only counted ("idle · 1 shell running").
- The status bar shows the model, what it's doing (e.g. "Edit src/app.rs"), running
  subagents, cost and context use. In a narrow window memory, processes and the like make
  room for that.
- Ctrl+Shift+A opens the side panel with every session and its agents; click one to jump to it.
  It shows "Opus 5.6 · medium", with "fast" in fast mode, and a workflow's agents as one
  line ("workflow docs-check: 3 running, 12 done").
- There, a session that asks something shows the question and its options, and you can answer
  it without leaving the pane you're in (see below). An idle one shows how Claude's last answer starts. Below the title is the
  repository with its branch, pull request and checks: click it to open the pull request.
  "same checkout as tab 3" means that two sessions work on the same files, where they can
  overwrite each other's changes; click it to go to the other. Worktrees don't count.
  A worktree that Claude made is listed under its repository's name.
- Costs are Claude Code's own estimate at the API's list prices: with a Pro or Max plan it's
  not what you pay, only a measure of how much a session used. The panel adds them up above
  the sessions, and says what each took since your last prompt ("+$0.62 since …", or "$4.12
  (+$0.62)"), work that background agents reported back included.
- A session that sends nothing for 15 minutes (a long build, or a killed Claude) says "no
  news for 16m" and stays listed; it's resumed after a restart like any other. With shell
  integration a killed Claude is noticed at once: its command ended, so the session has, too.
  Not in fish, which can't tell that from Claude suspended with Ctrl+Z.
- The taskbar can flash when a background session finishes or asks for something while nterm isn't focused: set `flash_taskbar = true` under `[notifications]` (off by default).

**After updating nterm**, the Agents tab may say "Claude hooks are out of date": sessions
there still use the hooks of an older nterm, which know less. **Update** installs the
current ones where those sessions run, on Windows itself or in their WSL distro. Nothing
changes until you click it. For a remote machine, run `nterm --install-claude-hooks` there.

**Answering questions from the side panel.** When Claude asks you to choose (its question
dialog, not a permission prompt or a plan), the Agents tab lists every question with its
options and what each one means. Click an option to pick it, or several where Claude takes
several, then click **Send**: nothing is picked for you, and nothing goes out before that.
Anywhere else in the question a click goes to the pane, and so does "Other", for an answer in
your own words. The dialog stays usable in the pane the whole time, and whichever answer comes
first counts. If other sessions' news moved the panel just before a click, nterm asks you to
click again. If Claude hasn't taken yours after three seconds, nterm withdraws it and says to
answer in the pane.

nterm never types into Claude for this. A second hook, for that dialog alone, waits next to it
and hands your choice to Claude Code as its answer. So it reaches that question and no other,
also with a half-written message in the prompt, or with an agent's permission prompt on top,
which stays unanswered. The hook reads what you picked from a file in `~/.claude/nterm/ask/`
that only you can read, and leaves when the question is over, when Claude exits, or after
almost an hour: from then on the question is only for the pane.

It works for Claude Code in WSL, and on Linux and macOS, with `jq` installed and the hooks of
this version: click **Update** in the Agents tab once if it says that they are out of date, or
run `nterm --install-claude-hooks`. The question is only for the pane when it's too long to
show in full, when Claude asks two at once, over SSH, in tmux, and with Claude Code on Windows
itself. To turn it off:

```toml
[claude]
answer_questions = false
```

The panel then only shows questions, at once; in tabs opened from then on the hook doesn't
wait either. Turned on again, it works in tabs opened after that: those opened while it was
off go on without it.

**Parallel agents.** Ctrl+Shift+N (or "New Claude agent in its own worktree" in the
palette) asks for a task, then opens a tab in the current repo running
`claude --worktree <name> "<task>"`. Claude Code creates the worktree under
`.claude/worktrees/<name>` on a branch of its own, so each agent edits its own checkout.
The tab is named after the worktree. Leave the task empty to start Claude there and tell
it yourself.

Agents start in Claude's default permission mode. If the session in the pane you're in runs
in another one, a second choice starts the agent in the same mode, and says so when that
skips all permission checks (`--dangerously-skip-permissions`). For arguments that every
agent should get, list them in the config; none are added unless you do:

```toml
[claude]
agent_args = ["--model", "opus", "--add-dir", "/home/me/notes"]
```

Each one reaches Claude as it is written: nterm quotes it for the tab's shell, so `~`,
`$HOME` and `%NAME%` aren't expanded. PowerShell and cmd can't pass a double quote on
reliably; there it becomes a single one, in the task too. For a profile of your own, nterm
goes by its `command` (`wsl.exe`, `bash`, `pwsh`, `cmd`, ...); on Windows any other program
gets double quotes, in which some shells do expand things.

**Sessions come back.** nterm saves its tabs, splits, directories and tab names every few
seconds and when the window closes, and reopens them next time. A pane that was running
Claude Code gets `claude --resume <session>` typed into it, in the same permission mode
(`--dangerously-skip-permissions` if it was started with it) and, when `wsl` was typed into
a PowerShell tab, inside WSL in the project's directory. The conversation picks up where it
was. Sessions are resumed a second apart, the tab you're in first, because Claude Code can
drop its first report to nterm when several start at once. A shell that's slow to come up, as
while WSL boots, gets up to 15 seconds to show its prompt first. A pane that waits its turn says
"resuming Claude…". Type, paste or drop something there first and nterm leaves the pane to
you: `claude --resume` in it brings the session back by hand, and otherwise the next start does.
A session stays saved until the resumed Claude reports in, so closing nterm again before it
is up loses nothing. If resuming fails, nterm stops trying: at once where the shell marks its
commands, else after three starts, not counting those where Claude's screen is up. Such a
Claude that hasn't said anything yet is listed as idle in the Agents tab, with what was saved.
Closing every tab starts the next launch fresh. Turn
either part off with `restore_session = false` or `restore_claude = false` under `[window]`.

With several windows open, the first one is the one that's saved, also when you close them all.
A minute after it closes or crashes, the next one takes over and is saved from then on; the
first one's tabs are kept, and come back in the next window you open. Once both are closed,
the one used last comes back first (with more tabs, if they closed together) and the other in
a second window, for a week. After a crash, just start nterm again: its tabs come back right
away. A window opened for one thing, with `-p` or `-e`, is never saved and leaves the saved
tabs alone.

### GitHub

When a tab's directory is inside a git repo, the status bar shows the repo and branch,
the branch's PR, and its CI state: green ✓, red ✗ failing, or yellow ● running. The data
comes from your `gh` login (or `GITHUB_TOKEN`), and WSL repos are read directly from
`\\wsl.localhost` without running git. This needs the shell to report its directory:
Bash in WSL does already, and nterm starts PowerShell with a small prompt wrapper that
does it (your own prompt, oh-my-posh included, still shows).

## Config

`%APPDATA%\nterm\config.toml`, created on first run with every option commented out.
Changes apply as soon as you save. You can set fonts (Consolas at 9 pt by default, as
in Hyper; JetBrains Mono is bundled as the fallback; Ctrl+= / Ctrl+- zoom), the
theme, padding, the status bar (`keys = false` under `[status_bar]` stops it showing the
key combination you just pressed), history retention, arguments for new Claude agents
(`agent_args` under `[claude]`), answering Claude's questions in the side panel
(`answer_questions`, there too), the cursor (`blink`, `smooth`), the
startup animation (`window.intro = false` turns it off), and extra `[[profiles]]`.
Themes you save in the theme builder go to `themes/<name>.toml` next to `config.toml`;
`[theme] name = "<name>"` picks one.

### CPU use

nterm draws when something changes: output arriving in pieces shares a frame (up to about
60 a second, or 10 while you're in another window and not scrolling this one), the ✳ pulses
at 10 (4 in another window), and minimized it draws nothing. Once an hour it logs how many frames it drew, what
for, and how long drawing took, to its log (below).

### Memory use

Most of what nterm holds is scrollback. A pane keeps the last `scrollback` lines (10,000
unless you change it), and each takes the pane's full width, however short its text: lines ×
columns × 24 bytes. So a full pane of 214 columns is about 50 MB, 107 columns half that, and
`scrollback = 100000` ten times as much; links and underline colors come on top. A pane fills
up as it prints and then stays at that. Changing its width can double it for a moment; a
second after the last change nterm starts to give that back, pane by pane over the next
seconds, or once the full-screen program in the pane ends. (On Linux the C library may keep
it for nterm's next use rather than return it to the system.)

The hourly line in the log says where memory goes: nterm's private bytes, how much of that is
its own data (on Windows: the heap; graphics memory is most of the rest), the lines of history
and columns of each pane (`10000x214`; `?` while a full-screen program hides the history), and
how many of GitHub's answers it keeps to ask again for free. Those are forgotten after two
hours without use.

Each run writes a log next to `config.toml`, `nterm-<date>-<time>-<process id>.log`. The last
five are kept, so after a crash the log that says why is still there.

## Layout

| Crate | What it does |
|---|---|
| `nterm` | Window, tabs, input, search, command palette, links, demo scenes, wiring |
| `nterm-render` | wgpu renderer: one instanced pipeline, glyph atlas, shapes and glows drawn in the shader, the intro; renders to a window or offscreen |
| `nterm-term` | Panes: ConPTY/PTY, alacritty_terminal grid, OSC scanner (progress, cwd, Claude events), history recorder |
| `nterm-config` | TOML config, theme, shell profile detection (WSL distros, PowerShell, Git Bash, cmd) |
| `nterm-sysmon` | System-wide CPU and memory; processes and memory per pane, and the WSL VM |
| `nterm-git` | Repo, branch, PR and CI status for the pane's directory (works on WSL paths) |
| `nterm-claude` | Claude Code hook protocol, session and subagent state, hook installer |

## Roadmap

- **Claude Code agents**: start parallel Claude Code sessions, each in its own git
  worktree and optionally its own container. Containers go through the Docker Engine API,
  so [Kiri](https://github.com/libracoder/kiri) (a light Rust container runtime that speaks
  that API on Windows through WSL 2), Docker Desktop and Podman all work. Plus a panel to
  watch, review and merge their work.
- Split panes and a custom tab title per pane.
- GPU usage in the status bar; an MSI installer and auto-update.

## License

MIT or Apache-2.0, at your option.

Fonts: JetBrains Mono, © The JetBrains Mono Project Authors, SIL Open Font License 1.1
(`crates/nterm-render/fonts/OFL.txt`).
