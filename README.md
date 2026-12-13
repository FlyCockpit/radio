# Radio

Radio coordinates local CLI agents across harnesses and worktrees. This first pass runs on Linux, uses the local filesystem, and waits for filesystem events without a daemon.

Build with `cargo build --locked` or install with `cargo install --path . --locked`.

```sh
radio run --name coordinator --group billing -- bash
radio invoke claude --name reviewer --cwd ../billing-api --prompt-file brief.md
radio invoke claude --model haiku --cwd ../billing-api --dry-run
radio invoke cockpit-code --prompt-file brief.md
radio harnesses
radio harnesses opencode --models
radio doctor
```

`run` wraps any command. `invoke` adds a short Radio instruction to the brief and launches an installed headless CLI. The presets are `claude`, `codex`, `grok`, `agy`, `opencode`, `droid`, and `cockpit-code`. Supply the task with `--prompt`, `--prompt-file`, or stdin. Set `--model` to a native model ID and put native options after `--`.

`invoke --dry-run` shows the executable, working directory, model, and permission settings without reading the prompt, starting the harness, or registering an agent.

`invoke` is intended for sandboxed machines. It uses each harness's unattended permission mode by default. OpenCode uses `--auto`, which honors explicit denials. Use `--native-permissions` to keep the harness's configured permission mode. For cockpit-code, Radio runs `cockpit-code -p` with `--mode yolo` by default.

| Harness | Flags added by Radio |
| --- | --- |
| Claude Code and AGY | `--dangerously-skip-permissions` |
| Codex | `--dangerously-bypass-approvals-and-sandbox` |
| Grok | `--permission-mode bypassPermissions --sandbox off` |
| OpenCode | `--auto` |
| Factory Droid | `--skip-permissions-unsafe` |
| cockpit-code | `--mode yolo` |

`harnesses` looks for executables on `PATH`. `--models` queries the native catalogs, reads visible models from Codex's local cache, or lists Claude Code aliases. Each entry identifies its source. These lists can include models that require account access or credentials. Radio uses the Linux `timeout` command to bound native catalog queries.

`doctor` checks the state directory, verifies that local delivery wakes a listener, and lists harness executables. It uses a temporary inbox and makes no model calls.

In a registered shell or agent tool call, `RADIO_ID` is your address, `RADIO_PARENT_ID` identifies your caller when present, and `RADIO_BIN` is the executable's path. Children inherit the parent's collaboration group unless given their own.

```sh
radio status --state working 'Reviewing the billing API'
radio publish 'The invoice schema is ready for frontend integration'
radio list --repo .
radio list --worktree .
radio list --cwd .
radio notes --repo . --since 1h
radio watch --tree "$RADIO_ID" --depth 2
radio wait "$CHILD_ID" --timeout 5m
```

`list` reports live agents by default. `--all` includes exited agents and their result when recorded. `--cwd` matches the exact launch directory, `--worktree` matches one worktree, and `--repo` includes its linked worktrees. `--group` and `--agent` work on lists, notes, and watches too. `--tree` matches descendants, with `--depth 1` for children only. `watch` shows current statuses and follows new notes and exits recorded by Radio's launcher. Add `--since` to include earlier notes and exits. With `--json`, exit records have `kind: "exit"` and the code is in `.exit.exit_code`.

`wait` prints and returns the current run's recorded exit code. It returns immediately for a finished run and tracks the run it first observes if the agent is resumed. A timeout returns status 124 with a diagnostic on stderr. A child that returns 124 still has its recorded code printed to stdout.

```sh
QUESTION_ID=$(radio send "$RADIO_PARENT_ID" 'Can you confirm the API shape?')
radio send "$IMPLEMENTER_ID" --cc "$REVIEWER_ID" 'The API shape is ready to review'
radio send @reviewer --group billing 'Ready for review'
radio listen --reply-to "$QUESTION_ID" --json --timeout 30s
radio ack "$MESSAGE_ID"
```

`listen` returns a batch when mail arrives and exits with status 3 on timeout. `listen --reply-to` returns replies to the specified ID and leaves other messages pending. Messages stay in the inbox until acknowledged. `send` and `publish` print the new ID, and their `--reply-to` records the ID of an earlier message or note. `send`, `publish`, and `status` accept text on stdin. JSON output is one record per line, with message IDs under `.post.id`.

Repeat `--cc` to add observers to a direct message. Each distinct recipient gets one copy with the same message ID and acknowledges it in their own inbox. For copied messages, `listen --json` reports the original recipient in `.post.to` and the observers in `.post.cc`.

`send` and `--cc` accept `@name` for a live agent. Names match exactly within the caller's group or the group supplied with `--group`. If a name matches several live agents, Radio lists their IDs so you can choose one. Use an exact ID to send to an inactive agent's inbox.

State lives under `$XDG_STATE_HOME/radio` or `~/.local/state/radio`. Set `RADIO_STATE_DIR` to use an isolated, private directory. `radio run --resume <agent-id> -- <command>` and `radio invoke <harness> --resume <agent-id>` reuse a stopped agent's ID, inbox, group, parent, and launch directory. Use the harness's own options to resume its conversation separately. Radio rejects concurrent resumes of the same agent.

```sh
radio prune --dry-run
radio prune --apply --older-than 30d
radio prune --dry-run --mail-older-than 90d
```

Pruning defaults to a preview. It removes expired shared notes and exits, temporary files older than a day, and unused registrations older than the note cutoff. Active agents and registrations needed by retained records or descendants are kept. Unacknowledged mail is kept unless you specify `--mail-older-than`, which applies to inactive recipients. Use `--apply` to perform the listed removals.
