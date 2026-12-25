# Agent threads

A session runs either a terminal or an agent thread. A terminal shows the
agent's TUI as it is. An agent thread drives the agent through its structured
protocol, so apps show messages, tool calls, diffs and approval buttons, and a
phone can approve the next step without a keyboard.

Both kinds live in `atur-term-server`, in the same projects, with the same
worktrees, Git view, remote access and push notifications.

## Agents

| Agent | How it is driven | Adapter |
| --- | --- | --- |
| Claude Code | The protocol the Claude Agent SDK speaks to the `claude` CLI: `-p --input-format stream-json --output-format stream-json --permission-prompt-tool stdio` | `ClaudeAdapter` |
| Z.ai | Claude Code against `https://api.z.ai/api/anthropic` with GLM models, in a Claude config folder of its own | `ClaudeAdapter` |
| Codex | `codex app-server`, JSON-RPC 2.0 | `CodexAdapter` |
| Antigravity | `agy acp`, the Agent Client Protocol | `AcpAdapter` |

Other ACP agents (Gemini CLI, OpenCode, Kiro, `glm-acp-agent` as a second
Z.ai option) need only an `AgentSpec`, not a new adapter.

Z.ai needs its own `CLAUDE_CONFIG_DIR`. Claude Code applies the `env` of the
user's `settings.json` over the process environment, so a user whose settings
name another endpoint would otherwise reach that endpoint, not Z.ai.

## The `atur-agent` crate

```mermaid
flowchart LR
    SERVER["atur-term-server<br/>agent session thread"] --> RUN["AgentRun<br/>process and pipes"]
    RUN --> ADAPTER["Adapter<br/>Claude, Codex or ACP"]
    RUN <-->|"JSON lines on stdin and stdout"| AGENT["claude, codex app-server, agy acp"]
    ADAPTER -->|"ThreadEvent"| SERVER
```

- An adapter is a state machine without I/O. It is fed the agent's JSON
  messages and returns `ThreadEvent`s plus the messages to write back.
- `AgentRun` starts the process, writes the adapter's messages and delivers the
  events on a channel. Its reader thread is the only place that blocks.
- Every adapter reports the same events: `Ready` (with the session ID that
  resumes the conversation, also from a terminal), `TurnStarted`, text and
  reasoning deltas, tool calls with a kind and a short title, file changes,
  approvals, usage, title, and `TurnFinished` with completed, interrupted or
  failed.
- Context and limits: `Usage` also carries `context_tokens` (what the
  conversation takes up in the model's context now) and `context_window` (its
  size), 0 when unknown. Claude Code: the latest top-level `assistant`
  message's `usage` (`input_tokens` + both cache counts + `output_tokens`; the
  `result`'s usage sums the whole turn and is not the context), and the window
  from the result's `modelUsage.<model>.contextWindow`, else 200,000, or
  1,000,000 for a model ID ending in `[1m]`. Codex: `thread/tokenUsage/updated`
  `last.totalTokens` and `modelContextWindow`. ACP agents report neither.
  `Compacted` (Claude `system`/`compact_boundary` with `compact_metadata`
  `trigger` and `pre_tokens`; Codex `contextCompaction` item or the deprecated
  `thread/compacted`, once per turn; Codex does not say whether it was
  automatic) and `UsageLimit` (only warnings and rejections: Claude's
  `rate_limit_event` `rate_limit_info` `status` `allowed_warning`/`rejected`
  with `resetsAt` and `utilization`, whose shape is the Agent SDK's and not
  recorded here; Codex's `account/rateLimits/updated`, the fuller of
  `primary`/`secondary`, at 80% used or `rateLimitReachedType` set, repeated
  only when the 5% step or the reached state changes) are events of their own.
  The app shows the context as a meter beside the composer's controls (warning
  from 80%, error from 95%), a divider where the context was compacted and a
  notice for a limit, with the time left until it resets.
- Subagents: Claude Code's `Task` (or `Agent`) tool call is a `ToolStarted`
  of kind `Subagent`, titled by the input's `description`, else its
  `subagent_type`. The subagent's own messages arrive with
  `parent_tool_use_id` set to that call's ID (the Agent SDK's shape; no
  recording has one, the replay test in `tests/subagents.rs` builds them by
  hand). The adapter reports only their `tool_use` blocks, as `ToolStarted`
  with `parent` set, and the matching `tool_result`s as ordinary
  `ToolFinished` events; their text, stream events and usage are skipped, so
  the context meter stays the session's own. Codex has `collabAgentToolCall`
  items, but their children run as other threads whose items are not
  reported here, so Codex threads show no subagent rows; ACP agents none.
  The app folds a subagent's calls (and their file changes and images) into
  its row, which reads "· N tool calls" and is collapsed until opened.
- Background work: Claude Code's commands and subagents started with
  `run_in_background`, and its `Monitor` watches, outlive the turn that
  started them. `Background` lists what runs now (ID, kind, title), from the
  CLI's `system`/`background_tasks_changed`, which always holds the whole
  list; a CLI without that record shows none. The CLI lists a watch as a
  command; the adapter tells it apart by the call that started it (kind
  `Other`). Codex and ACP agents report
  none. See [Background work](#background-work).
- Approvals are answered with `Allow`, `AllowForSession`, `Deny` or
  `DenyAndStop`. Each adapter maps them onto its agent's own choices. For
  Claude Code, `AllowForSession` sends back the CLI's own permission
  suggestions with every `destination` set to `session`: the CLI suggests
  `localSettings`, which would write the rule to the project's
  `.claude/settings.local.json` and allow the tool for every later thread
  there. Tools a `ToolServer` lists as `asked` (Atur's tools that change
  GitHub) offer no "for this thread" (`can_allow_for_session` false), and
  `AllowForSession` for them is a plain allow; for Codex they are set to
  `approval_mode = "prompt"` in a thread with less than full access.
- Questions the agent asks the user are `QuestionRequested` events (one
  prompt of one or more questions, each with a header, a text, options with
  a label and description, a multi-select flag and whether typed text is
  welcome), answered with one `QuestionAnswer` (the chosen option labels and
  the typed text) per question, or declined with `None`:
  - Claude: the `AskUserQuestion` tool arrives as a `can_use_tool` request
    whose input holds `questions: [{question, header, options: [{label,
    description}], multiSelect}]`. An answer replies `allow` with the input
    plus `answers: {<question text>: <answer>}` (several choices and typed
    text joined with `, `); a decline replies `deny`. Claude Code's own
    "Other" option is the typed text.
  - Codex: `item/tool/requestUserInput` (`request_user_input`) takes
    `{answers: {<question id>: {answers: [..]}}}`; a decline is an error
    reply, which fails the tool call and lets the agent go on. A question
    without options, or with `isOther`, takes typed text.
  - Codex: `mcpServer/elicitation/request` of a form becomes one question per
    field of its schema (in key order): booleans offer Yes and No, enums
    their titles, arrays of enums several choices, strings and numbers typed
    text. An answer replies `{action: "accept", content: {<key>: <value>}}`
    with each value typed as its field says; a decline replies `{action:
    "decline"}`. Elicitations that open a URL, and the vendor's own form
    modes, are declined without asking.
  - Pending questions end with the turn (`QuestionResolved`, not answered).
  The Codex shapes follow the JSON schema `codex app-server
  generate-json-schema` writes; the Claude shape follows the Agent SDK's
  documentation of the tool, with no recorded transcript yet.
- Requests the adapters can't serve yet (Codex client-side tools, Claude hook
  callbacks, ACP file and terminal access) get an error reply, so the agent
  carries on instead of waiting forever.
- `tests/transcripts.rs` and `tests/background.rs` replay real, scrubbed transcripts of each agent. A
  failing transcript test after an agent update means its protocol changed.
  The Claude protocol is not formally documented, so its test is the contract.

Try an agent by hand:

```sh
cargo run -p atur-agent --example agent-run -- codex ~/src/project "Fix the typo in README"
```

## In the server

- `RequestBody::Agent` requests run on a worker of their own per connection,
  in order. `Start` makes the thread a session of its project; the session
  list names the agent and title, and AI activity shows its state (working,
  waiting for an approval or an answer, done), so notifications work as for
  terminals.
- A thread keeps the questions its agent waits for (`ThreadInfo.pending_questions`,
  so a client that reconnects sees them) and shows `Blocked` like it does for
  approvals. `AnswerQuestion` goes to the agent's adapter and answers `Accepted`;
  the thread then records `QuestionResolved` (answered or not) for every
  client. A turn's end, the agent's exit, a hand-off and a stopped agent
  withdraw what still waits. A question the server can't show (no ID, nothing
  to ask) is declined at once so the agent carries on.
- The agent process runs until something needs it to stop: new settings, going
  back, a terminal, or the server's own end. After it exits, or after the
  server restarts, the thread stays readable and the next prompt starts the
  agent again on the same agent session (`claude --resume`, `codex resume`,
  ACP `session/load`).
- `Open` replies with the latest records, or those after `after`, and adds the
  client to the thread: later records go to its channel. The reply is queued
  before any of them. Messages are packed by size (1 MiB per `ThreadRecords`,
  4 MiB per reply) and the client acknowledges them like terminal frames.
- Apps that list a thread as a terminal get "this session is an agent
  thread" when they try to attach.
- `AGENT_THREADS` is offered only when one agent can start. Claude, Codex and
  Antigravity need their CLI installed; Z.ai also needs an API key in
  `<sessions>/threads/zai/token`, and uses `threads/zai/claude` as its Claude
  config folder.

## Switching between a thread and a terminal

One side drives an agent session at a time.

### Thread to terminal (`OpenInTerminal`)

In this order:

1. The server refuses Antigravity (its CLI can't resume an ACP session), a
   thread whose agent hasn't reported a session yet, and a thread a terminal
   already has. Apps also grey the action out while a turn runs or waits for
   an approval.
2. It creates a terminal session in the thread's project and folder, owned
   like one the app created.
3. It hands the thread to it: the open turn ends (approvals withdrawn), the
   terminal's ID is saved in `meta.json`, `HandedOff` is recorded. The thread
   now refuses prompts and answers ("This conversation is open in a
   terminal"). Of two hand-offs at once, one gets this far; the other's
   terminal is discarded.
4. It stops the thread's agent and waits up to 5 s for it to exit, so two
   processes never write to the session. An agent that doesn't stop keeps the
   conversation: the thread takes it back, the terminal is discarded, and the
   request fails.
5. It types the resume command into the shell, always stating the config
   folder the thread's agent had, because the user's shell may set another
   `CLAUDE_CONFIG_DIR` or `CODEX_HOME`: `env VAR=<dir>` when the agent had
   one, `env -u VAR` when it had none. The two differ even for `~/.claude`:
   with the variable unset Claude Code reads its global config (MCP servers,
   sign-in, trusted folders) from `~/.claude.json`, with it set from
   `<dir>/.claude.json`.
   - Claude: `env … claude --resume <id> --permission-mode <mode> [--model
     <m>]`, the mode the thread's access maps to in its driver.
   - Codex: `env … codex resume --no-daemon -a <approval> -s <sandbox> [-m
     <m>] <id>`. `--no-daemon` matters: Codex's shared
     background server keeps a thread open for about a minute after its TUI
     ends, and the thread's own `codex app-server` can't open it meanwhile
     ("already has an active writer").
   - Z.ai: the Claude command under `env` with the Z.ai endpoint and
     `CLAUDE_CONFIG_DIR=<sessions>/threads/zai/claude`; `sh -c` reads
     `ANTHROPIC_AUTH_TOKEN` from `<sessions>/threads/zai/token` when it runs,
     so the token is never in the command, the shell history or the
     scrollback.
   - Every argument is quoted for a POSIX shell (also right in fish); nushell
     users see a command their shell doesn't parse.

### Back to the thread

- `FromTerminal` with the thread's terminal: if the agent still runs there
  (AI activity detects it), the terminal is ended (not discarded, so its
  screen stays in the session list); otherwise it is left as it is. Then
  `meta.json`'s terminal is cleared and `HandedOff` with none is recorded.
- A handed terminal that ends (closed, its shell exited) gives the
  conversation back at once, so open thread views unlock. A server that
  stopped without it gives it back at the thread's next `Open` or `Prompt`.
- The next prompt resumes the agent's session, which holds the turns typed in
  the terminal; the thread's records don't show them.

### A terminal of one's own (`FromTerminal`)

For a terminal whose detected agent is Claude Code or Codex:

1. The agent's process is found by the `ATUR_TERM_SERVER_ID` and
   `ATUR_TERM_SESSION_ID` it inherited from the terminal's shell, the oldest
   one that reads as the agent (`thread/process.rs`). Its environment gives
   its config folder: the `CLAUDE_CONFIG_DIR` or `CODEX_HOME` it has, or
   none, the default, whose sessions are in `~/.claude` or `~/.codex` of its
   own `HOME`. Its command line gives any session it resumes, and the
   process table when it started. Linux has all of it in `/proc`; on macOS
   the server reads it for the user's own processes with `sysctl`
   (`KERN_PROCARGS2`: arguments and environment) and `proc_pidinfo` (start
   time). macOS hides the environment of the programs it comes with
   (`/bin/zsh`, `/usr/bin/python3`), not of Claude Code's or Codex's binaries
   or of an installed Node or Bun. When no such process is found, or on other
   systems, the server's own folders are used and the start is unknown.
2. The session (`thread/discover.rs`), in the terminal's folder (the
   foreground process's, else the session's):
   - one the agent was started to resume (`claude --resume <id>`, `codex
     resume <id>`) is taken, unless a thread owns it, if it names a session
     file of the folder or looks like a session ID (a UUID): an option's
     value the command-line reading took for the ID (`--add-dir ../x`) is
     not;
   - otherwise its session files: Claude's `<config>/projects/<folder>/<id>.jsonl`,
     where `<folder>` is the path with every character but ASCII letters and
     digits turned into `-` (a session in Z.ai's folder makes a Z.ai thread);
     Codex's `rollout-*.jsonl` in the 7 newest day folders of
     `<home>/sessions`, whose first line, `session_meta`, names the folder
     (the ID is its `payload.id`);
   - sessions a thread owns are skipped (an index of every thread's agent
     session, read from the folders once and kept up to date), and so are
     files not written since the agent started;
   - one left is the session; none, or more than one (another agent of the
     same kind working in the folder), is refused with why, and the terminal
     stays. With the start unknown, the newest is taken.
3. The terminal is ended and a thread starts in that folder with `resume`,
   no prompt, titled after the terminal, and its agent given the same config
   folder: the variable set to it, or removed for the default. Its access is "ask first" and its model the agent's default: what
   the terminal ran with isn't known. The desktop asks before ending the
   terminal.
4. A `codex` started by hand uses the shared background server, which holds
   the thread for about a minute after the terminal ends. Prompts in that
   time fail with Codex's "active writer" error; Codex threads open their
   thread again on the next prompt, so a later one works.

`ATUR_REAL_AGENT=codex|claude cargo test -p muxy-server real_agent_through_a_terminal -- --ignored`
and `real_terminal_becomes_a_thread` check both ways against the real CLIs.
Run them outside an agent's own session: a Claude Code started from inside
another one doesn't save its transcript (`CLAUDE_CODE_CHILD_SESSION`).

## Continuing T3 Code's conversations (`ListImports`, `Import`)

**File → Import from T3 Code…** (on Linux in the title bar's menu; also in the
command palette) lists the
conversations T3 Code has on the server's computer and continues the chosen
one as a thread (`thread/t3.rs`):

1. The server reads T3 Code's `~/.t3/userdata/statev2.sqlite` (or
   `ATUR_T3_STATE`) with a read-only SQLite connection: it never writes to the
   database (with T3 Code closed, SQLite may create its `-wal` and `-shm`
   files). A conversation's active provider thread gives its agent
   (`claudeAgent` is Claude Code, `codex` is Codex; others aren't listed), the
   agent's own session ID (`nativeThreadRef.nativeId`), whether T3 Code still
   runs it (`status` `active`) and its provider instance; its worktree, else
   its project's folder, is where it ran. Deleted conversations, sub-agents'
   and side chats are left out; archived ones are marked. The newest 500 are
   listed, each with the thread that already continues it.
2. Importing looks for Claude Code's session file
   (`<config>/projects/<folder>/<id>.jsonl`, else under any project folder):
   first in the config folder T3 Code's `settings.json` gives the provider
   instance (`providerInstances.<id>.config.homePath`), then in the ones the
   server knows (`claude_config_dir`, its environment's, the default). The
   folder it is in becomes the thread's, so `claude --resume` finds it. Codex
   threads use the server's `CODEX_HOME`.
3. The thread starts in the app's project that holds that folder most
   closely, else the one holding the T3 project's folder (T3 Code keeps
   worktrees under `~/.t3/worktrees`), else the server's Home. It is titled as
   in T3 Code and resumes the session with full access, as T3 Code runs its
   agents. Its first records are the earlier turns read from the session file,
   at their own times: each prompt the user typed, the agent's text replies
   joined, and the turn's end; tool calls, thinking, sub-agents and Claude
   Code's own notes are left out, and only the last 200 turns are kept. Codex
   conversations start without them.
4. The thread remembers the T3 Code conversation (`imported_from`), so
   importing it again, even at the same moment from two apps, opens that
   thread.
5. The app asks before importing a conversation T3 Code still runs: both
   agents would then write to one Claude session.
6. An imported thread's agent starts at its first prompt: until then the
   thread is saved (`Ended`), as after a server restart, so importing many
   conversations starts no agents.

### Importing everything (`ImportAll`)

**File → Import Everything from T3 Code** (also in the command palette) asks
once, then the server:

1. Reads T3 Code's projects (`projection_projects`), leaving out deleted and
   archived ones and T3 Code's own folders (`~/.t3/scratch`, its "No project").
2. Adds each one whose folder exists and that no project of the server has,
   named as in T3 Code, with T3 Code's icon (`favicon_path`, relative to the
   project's folder when not absolute) as its logo: PNG, JPEG, GIF, WebP, BMP,
   ICO or SVG (drawn with resvg), centered on a transparent square of at most
   256 pixels. A project the server has already gets the icon only when it
   has no logo or icon.
3. Continues every conversation that isn't archived, running in T3 Code, or
   continued already, in the project that holds its folder most closely (as
   above, but without asking: running ones are counted and left alone).
4. Answers with what it did (`ImportSummary`); the app shows it as a toast.
   Running it again adds only what is new. Two at once wait for each other.

If a conversation's worktree is gone, the thread runs in the project's
folder; a Claude Code that only looks for `--resume` sessions under the
current folder then can't find it.

### Model, effort, fast mode and access (`Configure`)

`AgentOption::models` lists the models an agent offers, the default first,
with the reasoning efforts each takes and whether it has a fast mode. Claude
Code and Codex are asked (`atur_agent::list_models`) when the server starts
and again after an hour (ten minutes after a failure), in the background:
Claude Code through the stream-json `initialize` control request (started
with `--no-session-persistence` and hooks off, and stopped before any
prompt), Codex through `model/list` of `codex app-server` (every page),
without hidden models. Until an agent answers, `thread/agents.rs` has a built-in list;
other agents choose their own model. Claude Code doesn't say its default
efforts, so those follow T3 Code (high for Sonnet, medium otherwise). Apps
list the agents again when the model menu opens, at most every 20 seconds.

Once an agent listed its models, `StartThread` and `Configure` refuse a model
it lacks (`BadRequest`), unless the thread already has it, and an effort or
fast mode the model lacks. Imported conversations keep their model.

Codex's fast mode is a service tier: a model listing a `fast` (or
`priority`) tier offers Fast, and each `turn/start` then asks for that tier;
while Fast is off it asks for `default` where the model lists that tier, and
for none otherwise. A thread that keeps a model Codex no longer lists can't
turn Fast on, and its effort must be one some listed model takes.

`StartThread` takes the effort and fast mode besides the model and access;
`AgentRequest::Configure` replaces all four (`ThreadSettings`) for a running
thread. The server saves them in `meta.json`, records
`ThreadEvent::Configured` for open channels and returns them in
`ThreadInfo::settings`. A thread handed to a terminal refuses it. An idle
agent is stopped at once; one in a turn, or with a prompt waiting for its
turn, after the turn ends; one with [background work](#background-work) after
that ends too; the next prompt starts it again with the new command line
(`--model`, `--effort`, `--settings {"fastMode":true}` for Claude Code;
`model`, `effort` and `serviceTier` on Codex's `turn/start`), continuing the agent's session
(`--resume`, `thread/resume`).

### Plan mode and the proposed plan

`ThreadSettings::plan` (field 4, off from a peer before it; `StartThread::plan`,
field 13) puts a thread in plan mode: the agent explores read-only and proposes
a plan instead of changing anything. It is a setting like the model: `Configure`
applies it from the next turn, also mid-thread, by restarting the agent after
the turn, and `meta.json` keeps it (`plan`, written only when on).
`ThreadEvent::PlanProposed` (event 26, an item ID and the whole plan in
Markdown) is a record of the thread, so a client that opens it later sees the
plan too.

- Claude Code: the agent starts with `--permission-mode plan`, which wins over
  the access level. Its `ExitPlanMode` tool (`{plan: "<markdown>"}`) ends plan
  mode, which Atur doesn't allow by itself: the plan is reported once as
  `PlanProposed` (from the tool call or its `can_use_tool` request, whichever
  comes first; the call isn't shown as a tool call) and the request is
  answered `deny` with "The user will review the plan. Stop here and wait…", so
  the turn ends with the agent still in plan mode.
- Codex: each `turn/start` carries `collaborationMode: {mode: "plan", settings:
  {model, reasoning_effort, developer_instructions: null}}`, and `initialize`
  declares `capabilities.experimentalApi`, which the field needs. A null
  `developer_instructions` means Codex's built-in plan instructions; `model`
  is the thread's or, when none is set, the one `thread/start` reported. The
  completed `plan` item (`{type: "plan", id, text}`) is the proposed plan; its
  deltas are not used. These shapes follow the schema `codex app-server
  generate-json-schema --experimental` writes (codex-cli 0.172.0), not a
  recorded run.
- The app's composer has a **Plan** toggle beside the model, effort and access
  controls; on a draft it sets `StartThread::plan`. The transcript shows the
  plan as a "Proposed plan" card with **Copy**, **Save to workspace** and, on
  the latest plan of an idle thread, **Implement**. Save writes
  `plan-<last 8 letters and digits of the item ID>.md` into the project's folder
  through the server's file `Write` action, so it works for remote servers too
  (a thread in a worktree saves to the project's own folder, which that action
  is scoped to). Implement sends `Configure` with plan mode off, then the
  prompt "Implement the plan.".

### Going back: edit, revert and fork

Three actions, as in T3 Code, on a message's hover buttons: **Edit from here**
and **Revert to here** on one of the user's prompts, **Fork from here** on the
last reply of a turn. The protocol is in [the protocol notes](./protocol.md);
this is how the server does it.

**What each agent supports** (checked against `claude` 2.1.332 and
`codex-cli` 0.172.0, with the CLIs, not from memory):

| Agent | Go back to before a prompt | Fork at the end of a turn |
| --- | --- | --- |
| Claude Code, Z.ai | `--resume <session> --resume-session-at <uuid>`: only the messages up to and including that chain entry. A hidden option (not in `--help`, in the CLI's option table: "use with --resume in print mode"). The session id stays; the cut is a branch of the transcript (entries are a `parentUuid` chain), so the later messages stay in the file and `--resume-session-at` an earlier entry works again. An unknown uuid fails the start ("No message found with message.id …"). | the same with `--fork-session`: a new session id, the earlier messages keep their uuids |
| Codex | `thread/fork {threadId, lastTurnId}` (inclusive; the turn can't be running): a new thread with the turns up to it, which keep their turn IDs, the original untouched. A rewind makes a thread of its own and the thread continues with the new ID (`Ready`). `thread/revert {threadId, beforeTurnId}` also exists (it replaces the persisted history in place and says it reverts no files) but is not used: it destroys the later turns. There is no `thread/rollback`. | `thread/fork` as above |
| Antigravity (ACP) | no | no |

Claude Code also has `--rewind-files <user-message-id>`, which restores files
from its own file checkpointing; Atur does not use it (it needs the SDK's
checkpointing turned on and only covers files Claude's tools wrote) and takes
its own copies, below. Claude's `--resume-session-at` takes the `uuid` of any
chain entry; Atur uses the last top-level `assistant` record's `uuid` of a
turn, as stream-json prints it (each content block of one reply is a record of
its own, so the last one names the end). A turn that ends on a tool call, was
interrupted or failed names nothing: a cut after a tool call would leave it
without its result.

**What the server keeps** per thread, in `turns.json` (`thread/turns.rs`): for
each turn that began with a user prompt, the record number of the prompt, where
the agent's conversation stood just before it (`start`, the end of the turn
before, or `unknown`), the end of the turn itself (the agent's
`ThreadEvent::Checkpoint` token, checked like a session ID) and the reference
of the copy of the folder. After each prompt the server records
`ThreadEvent::Checkpoint` (what the prompt allows: rewind, files, fork) and
again when the turn ends. `unknown` (so no rewind to that prompt) when the turn
before ended on a tool call or was interrupted, when the thread continues a
conversation it didn't see (an import, a terminal's agent), and after a
terminal had the conversation. Threads of agents that can't go back keep none
of this.

**Copies of the folder** (`git/checkpoint.rs`), made right before a prompt is
given to the agent, only for a Git checkout, only of what is in the thread's
folder:

1. `git add -A -- .` into an index file of the server's own
   (`<thread>/snapshot.index`, via `GIT_INDEX_FILE`; kept between copies so the
   next one reads only what changed), `git write-tree`, `git commit-tree` with
   Atur's own author, and `git update-ref refs/atur/threads/<thread>/<n>`.
   `.gitignore` is respected. The user's index, branch, stash, `HEAD` and
   working tree are not written; the repository gets objects and the private
   reference. `core.fsmonitor` is turned off for these commands.
2. A copy that takes over 10 s (`SAVE_LIMIT`) is stopped (the index it left is
   deleted, with its lock) and the folder is not saved again until the server
   restarts: the turn can't be reverted, but can still be edited and forked.
   Not a Git checkout, or a Git failure (an unreadable file), the same.
3. Numbers are never reused in a thread, so a rewound turn's copy is not
   overwritten by the turn that replaces it. Copies stay until the thread is
   deleted, which deletes every reference of the thread
   (`refs/atur/threads/<thread>/`), the safety copies too; objects go with the
   next `git gc`.

**Restoring** (`Rewind` with `restore_files`), in this order, and refused while
the agent works or prompts wait:

1. A safety copy of how the folder is now, as
   `…/before-revert-<n>-<unix ms>` (never reused). If it can't be made,
   nothing changes.
2. `git diff-tree -r -z --raw` between the saved tree and the safety copy.
   Files only the folder has (status `A`) are deleted, the folders that leaves
   empty with them; files that differ or are gone (`M`, `D`, `T`) are written
   with `git read-tree` into a scratch index and `git checkout-index -f -z
   --stdin` of just those paths. Only paths inside the thread's folder, with no
   `.git` component, not behind a symbolic link, not submodules, not in a
   folder that holds a `.git` of its own, and never over a path that is a
   folder now (Git would remove the folder with its ignored files). Such paths
   are left as they are and listed in `Rewound.not_restored` (up to 50), shown
   in the notice. Files are written before the files to delete are deleted,
   except where a path to write is under a file to delete or the reverse. Files
   Git would ignore, and everything outside the folder, are never touched. Nothing
   runs `reset`, `checkout <branch>` or `clean`, and the user's index and
   stash are not read for writing.
3. Then the agent: stopped, and cut when it starts next (`meta.json` `cut`,
   dropped when its first turn started; a rewind to before the first prompt
   starts the agent's session over instead). The thread records
   `Rewound {to, files, saved}`, the new prompt follows.

Snapshots and restores run the repository's own clean and smudge filters
(`git add` and `checkout-index` do), the same trust as the agent working in
that repository; settings that would run a program for another reason
(`core.fsmonitor`) or change what is read (`core.splitIndex`,
`core.sparseCheckout`, `core.untrackedCache`) are turned off for these
commands. A restore that stops half way, or one that was a mistake, is
recovered from the safety reference (`Rewound.saved`, the notice's **Undo**
puts it back with `RestoreFiles`, agent request 22: it saves how the files
are then under `before-undo-<ms>` and records a warning). A restore is refused
while another live thread works in the same folder ("Another thread is
working in this folder"). A killed `update-ref` leaves a `.lock`; the one of
Atur's own reference is removed.

A `Rewound` hides the records from `to`, the rewound prompt itself, up to but
not including the `Rewound` record (apps' `transcript::visible`, a fork's
copy), and forgets the checkpoints of the hidden prompts.

Limits: it is a Git feature, so a folder that isn't a checkout, or is too big
or slow, can't be reverted; changes the user made between the copy and the
restore are overwritten (the safety copy has them); files Git ignores are
neither saved nor restored; a submodule or an embedded repository is not
restored; an edit does not carry the original prompt's images; the copy of the
folder is shared by threads working in it.

**Forking** (`Fork`): the server reads the original's records up to the end of
the turn (without what a rewind hid, and without the agent's and clients'
bookkeeping: `Ready`, queue, approvals, settings, titles, warnings), starts a
new thread of the same project, folder, settings and `home` titled "Fork of …",
records them with a checkpoint for each turn, lists the images they show
for the new thread, and keeps `meta.json` `cut` with `fork` so its agent, which
starts at its first prompt, continues the original's session cut at that turn
(Claude: `--resume --resume-session-at --fork-session`; Codex: `thread/fork`).
The original is not touched and not stopped. The fork has the original's turns
as places to go back or fork from, but no copies of the folder for them: the
copies belong to the original (revert from there). Both threads share the
folder's files.

The desktop app (`views/thread/rewind.rs`) shows the buttons from the
checkpoint records only, and only while the thread is open, idle, not handed
to a terminal and has nothing queued. **Edit from here** puts the prompt in the
message box with a strip above it (**Also restore my files** where saved,
**Cancel**); Send then goes back and sends. **Revert to here** shows "Restore
files to before this message? Your current files are saved first." with
**Restore**, **Go back, keep my files** and **Cancel**. **Fork from here**
opens the new thread. A `Rewound` record makes the pane build its entries
again from the records without the hidden range (`transcript::visible`).

### Images in prompts

`AgentRequest::Prompt` and `StartThread` carry `images` (`PromptImage`: a
media type and the bytes): at most `MAX_PROMPT_IMAGES`, together at most
`MAX_PROMPT_IMAGE_BYTES` so a prompt fits in one frame, of the types in
`PROMPT_IMAGE_TYPES`; with images the text may be empty. The server reads
each image's type from its bytes (PNG, JPEG, GIF, WebP) and refuses anything
else with `BadRequest`; it keeps a WebP copy and thumbnail in the thread's
image store, before taking the thread's lock, and records them in
`PromptEvent::images` (read with `Blob`, as the agents' images are). The
agent gets the bytes as sent (`atur_agent::UserPrompt`): Claude Code as
base64 `image` blocks before the text, Codex as `image` inputs with a `data:`
URL, ACP agents as `image` content blocks; a prompt waiting for a turn keeps
its images.

The desktop app attaches an image pasted into the message box, image files
dropped on the thread pane or picked with the **+** button. Images that
agents can't take as they are (another format, over 3.75 MB or over 8000
pixels a side) are scaled to 2048 pixels and sent as PNG, or JPEG when the
PNG is too large; it decodes at most 16384 pixels a side and reads no image
over 64 MB. Thumbnails above the message box remove an image before sending;
images added while a send is under way stay for the next one. The transcript
shows a prompt's images above its text. Images the first prompt of
`StartThread` can't carry fail the start; a first prompt refused later
(an image that doesn't decode) leaves a warning in the new thread, which an
image-only first prompt names "Image" or "N images". The server takes images
of up to 12 MB together, but Claude refuses one over 5 MB: other apps should
make large images smaller as the desktop app does.

### Queue and steer

A prompt sent while a turn runs (or a prompt waits to start) waits in the
thread's queue on the server instead of going to the agent: the server
records `ThreadEvent::Queue` (the queued prompts and whether the queue is
paused) on every change and returns the queue in `ThreadInfo::queue`, so
every app on the thread shows the same one. When the turn ends, after a
settings restart, the next queued prompt is recorded as a `Prompt` and sent.
`AgentRequest::Queued` edits a queued prompt's text, removes it, or sends it
now (as a steer while a turn runs). Stopping the turn pauses the queue; the
next prompt sent, or "Send", resumes it (a steer doesn't). The queue lives in
memory, at most `MAX_QUEUED_PROMPTS` prompts, 4 MB of text and 48 MB of
images, checked before any image is encoded; `meta.json` keeps its size,
so a server that starts again records an empty queue and a warning that the
queued messages weren't sent. A queued prompt that fails to start pauses the
rest.

`Prompt { steer: true }` sends into the running turn instead
(`Adapter::steer`), recorded as a `Prompt` with `steer`: Claude Code reads a
user message written during a turn at its next step (one `result` for both).
It runs with `--replay-user-messages`, so it echoes each message by its UUID
once it read it: a steer not echoed by the turn's `result` runs as a turn of
its own next, and prompts wait for that turn. Codex gets
`turn/steer` with the running turn's ID (a steer Codex refuses because the
turn just ended runs as a new turn), and ACP agents, which can't add to a
running turn, stop it and run the steer next. Without a running turn a steer
runs at once, past the queue. A steer to an agent that died before its exit
was recorded starts a new agent instead; steers an exiting agent never ran
end as failed turns.

The desktop app shows the queue above the message box, each prompt with
Edit (its text goes back into the message box; sending saves it), Steer and
Remove; an edit keeps its text in the message box until the server saved it,
and goes as a message of its own if another app sent or removed the prompt
meanwhile. While the agent works, Enter queues what is typed and Cmd+Enter
(Ctrl+Enter elsewhere) or the Steer button steers it; the round button stops
the turn when the message box is empty. A steered prompt shows "Sent into the
running turn" in the transcript.

### Background work

What Claude Code does when a background task ends, recorded with 2.1.353
(`tests/background.rs` replays the recordings): the turn that started the task
ends with an ordinary `result`. When the task ends, or a `Monitor` reports a
line, the CLI prints `task_notification` and the new
`background_tasks_changed` list, then starts a turn without any prompt: `init`,
`status` `requesting` without `user_message_uuids`, the messages, and a
`result` whose `origin.kind` is `task-notification`.

- **It is a real turn.** The adapter reports `Unprompted` (bookkeeping, not a
  record) and `TurnStarted` at the `requesting` after an `init`, or at the
  first top-level output, and `TurnFinished` at the `result`. The thread is
  `Working` meanwhile, a prompt waits in the queue, a steer goes into it, Stop
  interrupts it, and its end notifies like any other. A background subagent's
  own messages (they carry `parent_tool_use_id`) start no turn.
- **A prompt sent at that very moment.** The CLI finishes its own turn first,
  then runs the prompt. The adapter had started the prompt's turn already, so
  a `result` with an origin that comes before the CLI read the prompt
  (`user_message_uuids`, or its echo) does not end it: both are one turn. Stop
  in that time stops both: the CLI runs the prompt after an interrupt, so it
  is interrupted again when it gets to it.
- **Going back and forking.** The turn belongs to the prompt before it: the
  prompt's end moves to the end of that turn (or becomes unknown when it ends
  without a name), so the next prompt is gone back to after it and a fork has
  it.
- **The thread does not look finished.** `ThreadEvent::Background` is a record,
  `ThreadInfo::background` and `ThreadListing::background` hold the state. The
  state stays `Done` after the turn, and the end of the turn still notifies: a
  task may be a server that never ends. The app shows "Running in the
  background: <titles>" above the message box and in the header, and lists the
  thread under **Working** with "N in background" on its card, unless the user
  settled it.
- **Nothing stops the agent meanwhile.** Only the agent can end its tasks (see
  [Stopping an agent](#stopping-an-agent)). The server never stops an idle
  agent by itself. New settings wait until no task runs, plus up to 3 seconds
  after a result or a turn, in which the agent may start a turn (`WAKE`: it
  takes one for each result, also when two end at once). Until then the running agent is
  told of them (`set_permission_mode`, `set_model`, `apply_flag_settings`
  control requests), so they apply from the next turn all the same. One thing
  can't change that way: Claude Code doesn't stop asking unless it was started
  so, so full access runs as "edit files" until the restart, and a warning
  says so. A lower access, or plan mode, doesn't wait for anything: Claude Code
  gets it at once, also during a turn, and uses it from the next tool call on.
- **Stop** ends the running turn, not the tasks; between turns it does nothing.
  Ask the agent to stop them. What does end them, because the agent's process
  ends: going back to an earlier message, handing the thread to a terminal,
  closing it, and stopping the server. The first two wait for the agent to
  exit, and files are only restored when it ended its tasks itself. They are
  not put back either while a subagent of the thread runs in the background.
  The thread then records an empty list and a warning with their number, which
  says they may still be running when the agent crashed or had to be killed.
  `meta.json` keeps the count, so a server that died says it when the thread
  is opened again; the list of threads counts only threads that are loaded.
- **Approvals.** A background subagent may ask when no turn runs, or still wait
  when the turn ends (`can_use_tool` carries its `agent_id`): its approval
  stays, the thread is `Blocked`, and `Done` after the answer. So does one of a
  subagent that a background one runs, which `task_started` links to it by
  `parent_task_id`. It is withdrawn when the background subagent ends. The CLI
  gets a denial for every approval withdrawn, so nothing waits for good.

#### Stopping an agent

`AgentRun::stop` closes the agent's input and sends it SIGTERM at once; after 3
seconds its process group is killed. Closing the input alone is not enough:
Claude Code doesn't exit while a background command runs, and it gives each
command a process group of its own, which a kill of the CLI's group leaves
running under PID 1. On SIGTERM it ends its commands and exits with 143, within
0.1 s, or 1.6 s with a command that ignores the signal, in a turn or between
turns, and the session resumes afterwards (measured with 2.1.353). Codex's
app server exits on it too and its thread resumes (0.172.0). For ACP agents
nothing was measured: `agy` was not at hand.

A server that stops asks all agents at once, then waits for them, 5 seconds at
most together, before it exits, whether a signal, a client or an update stops
it; no agent starts meanwhile. It holds the lock of the `sessions` folder until
then, and a server started in that time waits for it.

While one thread's agent is being stopped for going back, a terminal or a
parent that cancels it, the thread is busy but not locked: it is listed and
read as usual, a prompt that comes waits in its queue, and no other agent
starts for it. A cancelled child's turn ends as interrupted without a report to
its parent, prompts the user queued in it stay paused, and the next task runs.

A server that is killed (SIGKILL, a crash, no memory) stops nothing: a Claude
Code with a background command lives on (one without exits when its input
closes). The next server ends it (`thread/orphan.rs`):

- `process.json` in the thread's folder names the agent and the server that
  started it, each by its PID and its exact start: clock ticks and the boot's
  ID on Linux (`/proc`), microseconds on macOS (`proc_pidinfo`). It is written
  right after the agent started, before its first prompt, and removed once the
  agent ended.
- An agent is ended only when it runs and its server doesn't. A server on a
  copy of the data (a restored backup, a test) so leaves the agents of the
  server that has the original alone. A file that can't be read, doesn't match
  in full, or doesn't name a server (older builds) stops nothing.
- The server does it when it loads the thread, and for all other threads
  beside its start, four at a time, after it got the lock of the `sessions`
  folder. Prompts wait meanwhile, and the thread says whether the background
  work ended or may still be running. Deleting a thread ends its agent too,
  without waiting for it.
- The agent gets SIGTERM, on which it ends its own work, and SIGKILL after 3
  seconds. What it leaves is ended as well: its descendants, and the members
  of process groups that one of them led, also after their parents exited.
  Each gets its own signal, right after its identity was checked; no group is
  signalled as a whole. A process that left both its parent and such a group
  before the server looked can't be told from others and goes on.
- An agent this very server descends from, such as one that restarted the app
  from a command, is not stopped.

Each message to the CLI has a UUID that no other run of the thread uses: a
CLI that resumes a session drops a message whose UUID the session already has
and never answers it.

### Atur's tools for agents

An agent of a thread gets Atur's own tools, so it can delegate work and talk
to other threads. They come from an MCP server, `atur-term mcp`
(`crates/muxy-cli/src/mcp`), which the agent starts and which talks to the
server over its local socket like any client (`AgentRequest::AsThread`).

- **How agents get it.** `Agents::add_tools` adds it to the agent's command
  line, beside the MCP servers the user set up: Claude Code (also against
  Z.ai) by `--mcp-config`, never `--strict-mcp-config`; Codex by `-c
  mcp_servers.atur-terminal.…` overrides. ACP agents get none. The program is
  the `atur-term` beside the running server's executable; without it the
  agent starts without the tools and the thread records a warning.
- **Who is calling** is in the environment of the MCP server, written by the
  server (`ATUR_TERM_THREAD_ID`, `ATUR_TERM_SOCKET`). No tool takes the
  caller as an argument. Calls for a thread whose agent this server doesn't
  run are refused: an agent that outlived a killed server may still make some
  before it is ended. This separates agents from each other by mistake,
  not by force: an agent that may run commands without asking can reach the
  socket itself, as every program of the user can.

| Tool | What it does |
| --- | --- |
| `list_projects`, `list_threads` | id, name or title, state, age, parent |
| `read_thread` | the latest messages, 24 KB a page at most; `before` pages back; tool calls are one line each |
| `delegate_task` | a child thread, which reports back |
| `start_thread` | a thread for the user, which doesn't |
| `wait_threads` | until all of them (or `any`) are done, at most 30 minutes |
| `send_to_thread` | a prompt, queued or with `steer` |
| `stop_child` | stops a child's turn; `cancel` also its background work; what the user queued there runs next |
| `rename_thread` | the thread's own title |
| `pull_request_create`, `_list`, `_read`, `_update`, `_comment`, `_merge`, `_link`, `_watch`, `ci_logs`, `ci_rerun` | the thread's [pull requests](#pull-requests) |

Starting takes a prompt and optionally a title, project, model, effort and
`worktree: true`: a new branch (`atur-<title>`) in the folder Settings →
Worktrees gives it, from the commit the caller's folder is at. Setup commands
of the worktree need the user's approval, so none run. Threads can't be
searched by text, as the server has no such search. Reading tools, the
rename and linking or watching the thread's own pull requests run without
asking (`AGENT_TOOLS_ALLOWED`); the others ask like any tool in a thread that
asks. To add tools, write a `&[Tool]` in a file of its own and list it in
`GROUPS` (`mcp/mod.rs`), as `mcp/pull_requests.rs` does. Every thread pays for
the descriptions (about 7 KB now, 3 of them pull requests'), and a test
limits their size. Annotations say only what differs from MCP's defaults:
`readOnlyHint` for reading tools, `destructiveHint` false for the others
except those that change GitHub (true).

**Reports.** `Meta::maker` names the thread that started a thread, its depth
and, for a child, its `Task`: whether the parent waits for its end, and the
reports the parent hasn't got (`thread/children.rs`, `thread/live/children.rs`).

- A report is made when the child finishes, fails, is stopped, or waits for
  an approval or an answer (once per question; dropped when it is answered
  before the parent heard of it). It holds the outcome and the last reply. A
  child with a queued prompt or a background subagent or watch is not
  finished; after background work ended the agent has the usual 3 seconds
  (`WAKE`) to go on.
- **Commands left running.** Only background commands left, such as a dev
  server, hold a report for a minute (`PATIENCE`). Then the child counts as
  finished and the report says "still runs in the background: <titles>". When
  such a command ends later and the agent starts a turn for it, the end of
  that turn is reported too.
- Only prompts of the parent are reported on. What the user and the child do
  afterwards is between them.
- The parent gets all reports it is owed as one prompt once it is idle: no
  turn, no queued prompt. During its turn they wait, so `wait_threads` can
  take them instead. A report a wait took belongs to the running turn: it is
  crossed off when that turn completes and comes back, marked as a possible
  repeat, when it is interrupted or fails (`Due::taken` names the parent's record it was taken at, so this
  also holds across a restart).
- **Once, also across restarts.** The child's `meta.json` holds a report until
  the parent has it. The parent's `Prompt` record names the reports in it
  (`PromptEvent.from`), so after a crash between the two saves the server
  finds the report there and only crosses it off. While a server stops,
  nothing is handed over.
- **After a restart** (`resume_delegated_threads`) children whose turn was cut
  off are reported as interrupted. A server that stopped its agents leaves a
  file `stopped` in the threads' folder: the next one hands the reports over,
  which starts the parents' agents, at most two parents at a time. Without the
  file it may have died, perhaps because the agents took all the memory: no agent is
  started, and the reports are held.

**Held for the user** (`thread/live/hold.rs`). What other threads send, steers
included, only queues in a thread, and reports wait,

- after the user stopped it (Stop, or "deny and stop"; a parent's `stop_child`
  is not the user's stop and doesn't pause what the user queued),
- after tasks and messages of other threads started 50 turns in it since the
  user's last prompt (`MAX_TURNS_FROM_THREADS`), or reports 500
  (`MAX_TURNS_FROM_REPORTS`): a long unattended run is made of reports, so
  their limit only ends a runaway loop, and
- after a server that didn't say it stopped.

The user's next prompt goes first and lets the rest in after it; **Continue**
(`GoOn`), or sending a queued message, does so without a prompt. While
something waits, a line above the message box says why and how much, and one
warning in the thread says so to apps that don't know the event. Continue at
the top of a tree also lets the threads below it go on that only such a server
holds, two at a time, never one the user stopped. A parent
that prompts a child the user holds is told once that its message waits.

**Limits.** The server holds calls to the calling thread:

- A started thread has the caller's agent, access, plan mode and config
  folder. A prompt to a thread whose access is above the caller's is refused
  (plan mode counts as the lowest), checked for each prompt, so a child the
  user gave more access takes no more prompts from its parent.
- Threads the user started are at depth 0, and depth 2 starts no more
  (`MAX_THREAD_DEPTH`), whether children or not. At most 8 threads work at
  once below one thread of the user's, on all levels together and whether
  they were delegated to or just started (`MAX_WORKING_BELOW`); a message
  that would set an idle one to work again counts too. Reports don't: they
  always reach their parent. A message into another tree counts there.
- A child takes over the caller's model and effort even when the agent doesn't
  list them (an alias such as `haiku`); others are checked, before a worktree
  is made.
- A thread can't wait for one it works for. A deleted thread counts as done.
- Only the parent stops a child, and only while the child works on its task,
  not in a turn the user or another thread started (`Task::own`). Nothing here
  deletes a thread, a worktree or a branch or answers an approval.
- The agent gets another thread's text in a frame that says which thread it
  comes from and that it is not the user (`children::attributed`); the text
  can't close the frame.

In the desktop app a child's header names its parent and a parent's header
counts its children, with a menu of them; both open the thread. A child's
card in the Threads layout says "↳" and the parent's title. Prompts from
threads are drawn apart from the user's own, in an outlined bubble headed by
who sent them (a click opens that thread).

`cargo test -p muxy-cli --test agent_tools` runs the tools against a real
server with a stand-in agent (build `muxy-server` first), and with
`-- --ignored` the real Claude Code delegates a small task on Haiku.

### Commands and file mentions

Claude Code's reply to `initialize` lists its commands and skills (the
built-in ones, the user's, and the project's of the folder it runs in). The
adapter reports them as `atur_agent::ThreadEvent::Commands`; the server
records `ThreadEvent::Commands` only when they changed, keeps them for
`ThreadInfo::commands`, and the model probe lists the ones outside any
project in `AgentOption::commands` for threads whose agent hasn't started.
Codex's app server lists none.

`AgentRequest::FindFiles` answers with up to `MAX_FOUND_FILES` paths of the
thread's folder matching a fuzzy query (`AgentReply::Files`): what
`git ls-files -co --exclude-standard` lists in a checkout, else a walk
without hidden folders, `node_modules` and `target`, kept 30 seconds. Letters
in the file name, at word starts and in a row rank first.

In the desktop app's message box, `/` at the start lists the commands (the
thread's, else the agent's) and `@` at the start of a word lists files of a
started thread; Up and Down choose, Enter or Tab puts `/name ` or `@path `
in place of what was typed, Esc closes. The agent gets the text as typed:
Claude Code runs `/name` as its command and reads `@path` mentions.

### Listing every thread (`ListThreads`)

`AgentRequest::ListThreads` answers with every thread of every project
(`ThreadListing`: session, project, agent, title, latest activity, state),
most recently active first, at most `MAX_LISTED_THREADS`. The latest activity
is `Meta::updated`, the time of the thread's newest record: an imported
thread's is the time of its last message in T3 Code. It is kept in the
in-memory index as records arrive and saved to `meta.json` when a turn ends;
a thread saved before the field takes its newest file's time. The state
comes from the activity snapshot (`Working`, `Blocked`, `Done` until someone
looks at it), `Idle` for threads without an agent.

## In the desktop app

- **Layout → Threads** (the grid button above the sidebar) lists threads
  instead of projects, as T3 Code does: a card per thread with the project's
  logo and name, its age, title, computer and agent. Threads that wait for an
  answer or finished unseen are on top; **Working** (open) and **Settled**
  (folded) follow and fold on click. The project filter above the list
  applies, and the pencil button starts a new thread. The app lists each
  server's threads with `ListThreads` on activity, session and catalog
  changes (at most once every 2 seconds per server), after an import, and every
  30 seconds while the layout is shown; a server whose listing failed waits
  10 seconds, and one that disconnects drops out until it is back. Settled
  shows 100 threads at a time, with **Show More**.
- **New Agent Thread** (Ctrl+Shift+A, Cmd+Shift+A on macOS; also in the File
  menu and the command palette) lists the agents the server offers, with why
  one can't start. The new tab is a draft; the first prompt starts the
  thread in the project's folder. A worktree is a project, so a thread opened
  there runs in the worktree.
- Under the message box, as in T3 Code: the **model** (the agent's models,
  its default first), the **reasoning effort**, **Fast** where the model has
  it, the **access** (ask first, edit files, full access) and **Plan**
  (see [Plan mode](#plan-mode-and-the-proposed-plan)). A draft starts
  with them; in a running thread a change applies from the next turn
  (`Configure`).
- Threads go over a second connection per server, so a long history never
  holds up terminals. The pane opens the thread with its latest 200 records,
  loads older ones on request, and after a reconnect asks only for the records
  after its last one.
- The conversation is a virtual list: only visible entries are laid out.
  Replies and plans are drawn from their Markdown; reasoning, tool output, file
  changes and the turn's diff fold away; a running tool shows its latest
  lines. Waiting approvals show above the composer with Allow once, Allow for
  this thread (until its agent restarts; never saved in the project), Deny
  and Deny and stop; Stop interrupts the turn. A waiting question
  shows there as a card: each part with its header and text, its options as
  buttons (toggles where several may be chosen), a "Type your answer" field
  where text is welcome, and Submit and Decline for the whole question. Every
  part needs an answer; Enter in a field submits.
- Enter sends, Shift+Enter adds a line. Prompts sent while a turn runs wait
  for it.
- **Selecting and quoting.** Text of the conversation (replies, code blocks,
  prompts, reasoning and tool output) is selectable with the mouse: a drag
  selects, a double click selects a word, a triple click the whole block. A
  selection stays inside one block; a reply's prose is one block per
  paragraph, list item or heading, and a code block is one block. Ctrl+C
  (Cmd+C on macOS) copies the selection, as plain text without markdown
  marks; the key works while the transcript has focus, which a press on its
  text gives. The selection is drawn by `muxy_ui::selectable_text`, which lays
  the text out with GPUI's `StyledText`, finds the clicked byte with the
  layout's hit test, and shares one `Selection` among all blocks of the pane.
  A click elsewhere drops it.
- A **Quote** button appears at the top right of an entry that holds a
  selection. It adds the selected text as a chip above the message box and
  moves focus to the message box. A chip shows the first two lines of the
  quote, a one-line comment field and a remove button; several chips can wait.
  On send, each quote becomes its lines behind `> `, then its comment on the
  next line; quotes are separated by a blank line, and the typed message
  follows after another blank line. A message of quotes alone is allowed.
  The chips go with the images and the queue as one prompt, and they clear
  only when the send succeeds. Prompts in the conversation show their `>`
  lines as quote blocks.
- **Message buttons.** While the pointer is over a prompt or a reply, a row of
  buttons shows under it: **Copy** puts the message on the clipboard as it was
  written (Markdown, not the drawn text) and says Copied for a moment, and
  **Quote** adds the whole message as a chip, through the same path as the
  selection's Quote button (a message already quoted is not added twice).
  Tool rows have none. The row is always laid out and only fades in, so the
  list's heights do not change on hover.
- **Find in thread.** Ctrl+F (Cmd+F on macOS) while a thread has focus opens a
  bar above the transcript: text field, "N of M", previous/next buttons and a
  close button. Enter goes to the next match, Shift+Enter to the previous one,
  Escape closes the bar; both ends wrap around. The search ignores case and
  reads the text of prompts and replies as drawn (Markdown marks taken out;
  `views/thread/find.rs`). Every match is highlighted in the text, the current
  one stronger, and its message is scrolled into view. The key is bound in
  the `ThreadView` key context, which is deeper than the terminal's find
  (`WorkspaceTabs`), so it wins inside a thread only; on Linux the terminal's
  own find is Ctrl+Shift+F and does not clash. While the bar is open the
  search runs again when messages arrive or grow, and the current match stays
  on its message.
- **Diff panel.** The button at the right of the thread's header (Ctrl+Alt+D,
  Cmd+Shift+B on macOS, when the thread has its focus) shows or hides a panel
  beside the conversation, as T3 Code does; it is kept per thread view. The
  panel takes 45% of the pane, between 360 and 680 points; in a pane narrower
  than 760 points it takes the whole width and the conversation hides until
  it is closed. It reads the turns' `TurnDiff` events, which only Codex
  sends, and for a turn without one the diffs of its `FilesChanged` events,
  joined in order: Claude Code's (built from the tool result's
  `structuredPatch`, or `content` for a created file, capped at 2000 lines or
  200 KB with a `\ (cut)` line) and ACP's (a simple diff of `oldText` and
  `newText`: shared lines at both ends kept as context, the middle replaced).
  Only diffs that start with their `---`/`diff --git` header count. A file
  edited several times in a turn shows once with each edit's hunks, and a
  `TurnDiff` arriving in the turn replaces the built diff
  (`Transcript::turns`: the turn's latest diff, its number among the turns
  of the loaded history, the first words of the prompt that began it) and
  parses them in `thread/diff.rs` (git or plain unified diffs, read by the
  counts in each `@@` header, so a removed line that reads like `--- x`
  stays a line). A turn whose agent sends no diffs has no changes to show.
  The folded `Changed N files` entry has the same "Open in panel" action as
  an inline turn diff when it began a built turn.
  - The turn picker offers **Latest turn**, each earlier turn (newest first,
    "Turn 3 · the prompt's first words") and **All turns**. A turn is named by
    the number of its first diff record, so it stays selected when earlier
    history loads; its number counts from the loaded history.
  - **All turns** lists each file once, with its counts summed over the
    turns. A turn's diff counts lines from where the turn began, so hunks of
    two turns can't be merged reliably; a file's section shows each turn's
    hunks apart, in turn order, under a "Turn N" label.
  - The file list is flat: name, the folder dimmed, `+added −removed`. The
    selected file shows below, stacked (old and new line numbers, one column)
    or side by side (a removed run beside the added run after it), at most 600
    rows, then "… more lines". **Hide test files** drops paths in a `test`,
    `tests`, `__tests__` or `spec` folder and names like `*_test.*`,
    `*.test.*`, `*.spec.*` and `test_*.py`, and the counts follow.
  - **Open in editor** asks the app (`ThreadViewEvent::OpenFile`) to open the
    file, joined to the thread's folder, as a reply's file link opens (see
    **Links**): the extension opener or the editor chosen in Settings, never
    the default application, at the first changed line where the editor goes
    to one. Files of another computer's
    server can't be opened.
  - An inline turn diff in the conversation has **Open in panel** beside its
    fold arrow: it opens the panel on that turn.
- Closing a thread's tab keeps the thread; the session picker lists threads by
  title and opens them again.
- **Open in Terminal** in the thread's header hands the thread to a terminal,
  which opens in a new tab of the project; greyed out, with the reason as its
  tooltip, for agents that can't resume there or before the agent reported a
  session. While the terminal has the conversation, a banner replaces the
  composer, with **Take Back**.
- **Open in Terminal** is also greyed out while a turn runs or waits for an
  approval.
- A thread linked to an issue (`StartThread.link`, `SetLink`) shows the
  issue's key and title in its header; a click opens its page in the system's
  browser, and the URL shows on hover. Each change of the link shows in the
  conversation.
- A thread an automation started (`StartThread.origin`, see
  [Automations](#automations)) shows a chip **Automation · name** before the
  issue link; the trigger (schedule, webhook, issue, Run now) shows on hover,
  and a click opens the automation's page when it has one.
- **Continue as Agent Thread** (command palette, while Claude Code or Codex
  runs in the active terminal) asks first, then ends the terminal and shows
  the thread: in the pane that already shows it, for a thread's own
  terminal, or in a new tab.

### Reading a thread

- **Markdown.** Headings, nested and task lists, quotes, rules, fenced code,
  GFM tables and, inside a line, bold, italic, strikethrough and code.
  `views/thread/markdown.rs` reads blocks, `inline.rs` what is inside a line,
  `rich.rs` draws them. Each entry's parse is cached; while a reply streams only
  its last two blocks are read again, so finished code is not tokenized twice.
  While a reply streams, a table is one from its first leading `|`, before its
  `|---|` row arrives. A table draws 100 rows; one of more than 64 columns or
  10,000 cells shows as written, as does inline Markdown in a line over 20 kB.
  All of one reply or plan draws at most 2,000 lines and 2,000 table cells,
  columns a row leaves out counted, and says how many more there are, with a
  **Show all** (or **Show 2,000 more**) button that draws the next step of the
  same size. A step is a click, so a very long reply never returns at once.
  No more than 16 spans of a mark open inside one another. Headings: h1 to h3
  are 1.5, 1.33 and 1.17 times the body, h4 and below the body's size in bold;
  quoted lines in a row share one bar; task items have a drawn box. Inline code
  is set in the monospace family (`SelectableText::font_families`; selection,
  copy and links go by byte offsets, which the family doesn't change) on a
  stronger background.
  Its cells wrap as columns narrow to the pane, down to a floor, past which it
  scrolls sideways.
- **Code colours.** `highlight.rs` is a small line tokenizer (no dependency) for
  Rust, TypeScript/JavaScript, JSON, Python, shell, TOML, YAML, HTML, CSS, SQL,
  Go and diff; other languages stay plain. The colours are the theme's ANSI
  colours, moved toward the text colour where they would not read
  (`Theme::syntax`). The diff panel colours code by the file's extension.
- **Links.** `[text](…)`, `<…>`, bare `http(s)` URLs and file paths
  (`src/main.rs:42`, also inside code spans) are underlined; the pointer over
  one shows where it leads, and a click without a drag follows it. Only
  `http`, `https` and `mailto` go to the system. Files are resolved against
  the thread's folder (`~name/` paths are not links) and open in the chosen editor or file extension, never
  with the system's default application: with that setting they are selected
  in the file manager. The diff panel's **Open in editor** goes the same way.
  The resolved file is checked and opened on the opener's
  worker (`opener/linked.rs`); a path with `..`, a folder, a file the system
  would run or install, or any file of another computer's thread does not
  open. Other schemes, and targets with invisible or direction characters, are
  not links.

- **Selecting text.** Every line of a reply (paragraph, heading, list item,
  quote), code block, reasoning and prompt part is one `SelectableText` block
  with styled runs, so a bold label and the text after it are one block. One
  `Selection` per thread view spans blocks: blocks order by their key read as
  dotted numbers (`entry.block.line`, a table cell `entry.block.row.column`),
  the press makes the anchor and a drag moves the head into the block under the
  pointer (the pointer's height decides, among a row's cells its x; between two blocks the nearer one; above or below all of them the
  first or last). Everything between the ends is highlighted, and Copy and
  Quote get the covered text, one block per line, a list item that is covered
  from its start with its `- ` or `1. ` marker, the cells of a table row
  apart by tabs, empty ones kept. The selection learns of a
  block only when it is drawn after something is selected, and the transcript
  is a virtual list: blocks scrolled past too fast to be drawn are missing
  from the copied text. A change in the text of any covered block (streaming)
  drops the selection.
- **Folded work rows** say what went wrong or isn't over without opening:
  "Worked for 8m 40s · 10 steps · 1 failed · 3 still running", failed in the
  danger colour with an icon, still running (a tool that never reported its
  end) in the warning colour with a clock. A running tool's own row shows the
  same clock.
- **Messages from other threads** (`PromptFrom`) are drawn left-aligned in an
  outlined bubble headed by the sender ("Sent by the thread X", "Report from
  …", "News of … from GitHub"); a click on the heading opens that thread when
  one thread sent it. The user's own messages stay on the right in a filled
  bubble. A message of images only keeps the sender as a line above them.
- **Usage limits** show once: the agent's repeats of a limit that stands (same
  reset time, or a reached one with no time to add) are left out until the
  user writes again.
- **Time of a turn.** The transcript counts seconds from the `TurnStarted`
  record's time. The first work row of a turn reads "Worked for 2m 10s" from
  the turn's start to the end of the run (the turn's end, for the last run); a
  turn without a work row that took at least 5 seconds ends with a "Worked
  for" divider. A turn that ends `Interrupted` shows "You stopped after 40s"
  (just "Interrupted" when the records begin mid-turn). The format is `less
  than a second`, `45s`, `2m 10s`, `1h 3m` (`transcript::duration`). There is
  no live "Working for" counter: a ticking timer would redraw the thread every
  second, so a running turn shows "Working…".
- **Reading settings.** `[thread]` in `settings.toml` (`ThreadReadingSettings`):
  `font_size` (default 14, the transcript body; its other text, the message
  box and diffs follow in proportion to the old 12-point body), `line_spacing`
  (1.5, 1.7 or 1.9 times the font) and `max_width` (760; 0 is full width) for
  the one centred column of conversation, approvals and message box. They are
  set under Settings → Agent Threads, or in a thread with `Cmd/Ctrl+=`,
  `Cmd/Ctrl+-` and `Cmd/Ctrl+0`, which are bound in the `ThreadView` key
  context and so win over the terminal font keys there; the view emits
  `ThreadViewEvent::Reading` and the app saves and pushes the setting to all
  threads. The message box follows the thread's text size; the terminal
  composer's own font size is separate.
- **Where a thread runs.** The app tells each view its project's name, its
  folder (home as `~`) and the project's Git branch when the Git summary is
  already loaded. A new thread shows them in a card above the agent; started
  threads show the project name in the header, with the folder on hover. A
  thread is a pane of the project that opened it. A draft's pane can move to
  its computer's Home with **or start without a project** (below), but there
  is no picker for any other project: start the thread from that project.
- **The new-thread screen** (`views/thread/draft.rs`, the repository work in
  `draft_actions.rs`) offers, as T3 Code does:
  - **or start without a project**, under the heading. The wire has no
    projectless thread (a thread is a session of a project), so this moves the
    draft to the Home project of the same server, which every server has, in
    the user's home folder: a new draft opens there with the same agent, model,
    effort, access and typed text, and the old one closes. Home's own draft
    has no such link. No wire change was needed.
  - **Current checkout / New worktree**, under the message box. With a new
    worktree the first prompt first makes the worktree on the server (the same
    `GitAction::Worktree` Create the worktree form sends, with no setup hooks,
    which need the user's approval), named `atur-<first words of the prompt>`
    and made unique among the local branches, in the place the Worktrees
    settings give, from the branch the branch picker names (the current one by
    default). The thread then starts with `StartThread.project` set to the
    **worktree's project** and `directory` to its folder, so the sidebar lists
    it under the worktree. The pane stays in the project that opened it and
    keeps the folder (`ThreadPane.directory`, saved with the layout, absent
    for a thread in its project's own folder). The worktree operation and its
    result are kept in the view, so a retry after a failed start reuses the
    worktree. Another computer's worktree is only offered once its Home is
    known, as the folder is written from it.
  - **Branch picker**, in the row and the card: the local branches
    (`GitAction::Branches`); picking one runs `SwitchBranch`, after asking
    when there are uncommitted changes (they come along), and **New branch…**
    runs `CreateBranch`. A branch another worktree has is disabled. For a new
    worktree the picker chooses the branch it starts from instead and changes
    nothing in the repository.
  - **Open in** (card): the editors found on this computer (the same
    detection as the Settings openers: VS Code, Cursor, Zed and more) and the
    file manager, with the last choice kept in `appearance.folder_opener`.
    For another computer's project, only when its server is reached over SSH
    with a plain `host` or `user@host`: VS Code and Cursor open
    `vscode://vscode-remote/ssh-remote+<host><path>` (`cursor://` for Cursor).
    Otherwise the row is left out.
  - **Changes vs <upstream>** (card): `GitAction::UpstreamStat` answers the
    files, added and removed lines of `git diff --numstat <upstream>...HEAD`.
    The upstream is the branch's own, else the remote's default branch
    (`origin/HEAD`, `origin/main`, `origin/master`). It is read for a draft
    when its project is first shown and after each change, and shown only
    when the branch differs. A server before it answers "unsupported" and the
    row is left out. It shows the numbers only: no diff view of a branch
    against its upstream exists to open. **Uncommitted changes** stays below
    it.
  - **Commit & push** (card): a chevron menu of Commit, Commit & push and Push.
    Commit opens a one-line message field (empty, with a placeholder; an empty
    message is refused) and sends `Commit { stage_all: true }`, which stages
    and commits everything; Push sends `Push { set_upstream: false }`, which
    pushes to the branch's upstream and sets `origin` as its upstream the first
    time. Nothing forces a push. The steps run on the thread's own connection,
    one after the other; the first failure stops them and Git's message is
    shown in the card ("Committed abc1234, but couldn't push: …" when only the
    push failed), and the app reads the repository again either way.

### The header of a started thread

A thread that started has a compact header, right side first to last, over the
same pieces as the new-thread card (`views/thread/header.rs`; the menus and
the commit form are `draft.rs`'s and `draft_actions.rs`'s):

- **Title.** A double-click, or **Rename** in the `…` menu, turns it into a
  text field: Enter saves, Escape cancels, and an empty or unchanged title
  sends nothing. `SetTitle` (agent request 19) saves the title in `meta.json`
  with `title_set_by_user`, renames the thread in the catalog and records a
  `Title` event, which every open client shows. After that the server drops
  the titles the agent reports (Codex and ACP agents name a thread as they
  work), so a user's name is never overwritten. A thread that was never
  renamed follows the agent as before.
- **Branch chip.** The branch of the thread's own folder, with the branch
  picker of the new-thread screen (switch asks first with uncommitted changes;
  **New branch…**). While the agent works or waits for an answer the chip is
  plain text whose tooltip says to wait or stop it, and switching is refused
  in the model too.
- **Open in.** The editor or file manager the user chose last, for the
  thread's folder (`ThreadPane.directory`: its worktree, when it has one),
  with the menu of the others; over SSH as for the card.
- **Git.** Commit, Commit & push and Push (a commit message field floats under
  the button), and **Create PR**, which opens the host's compare page for the
  current branch in the browser and is left out when the host isn't known.
  The page comes from `GitAction::RemoteUrl` (the `origin` URL; user name,
  port and `.git` are dropped): `https://github.com/<owner>/<repo>/compare/<branch>?expand=1`
  for github.com and `github.*` hosts, `https://<host>/<group>/<repo>/-/merge_requests/new?merge_request[source_branch]=<branch>`
  for gitlab.com and `gitlab.*` hosts (nested groups allowed). Other hosts,
  `file:` and plain paths give none, and a remote with anything but letters,
  digits, `.`, `_` and `-` in its path is refused. Nothing is run or asked of
  the host. What the last action said shows in a strip under the header until
  dismissed.
- **Diff.** The diff panel's button, with the number of files with
  uncommitted changes once Git has listed them.
- **Pull requests.** A chip per linked pull request (open ones first; three
  on a wide pane, two, then one): an icon with a shape for each state (open,
  draft, merged, closed; `views/pr_state.rs`, also used by the threads list)
  in the state's tone (green, quiet, purple, red), its number, the count of
  failed, running or passed checks with their own icon and colour (so an open
  pull request with failed checks is never mistaken for a closed one), a
  triangle for conflicts, and an eye while it is watched; the tooltip adds the
  state, the review decision and conflicts.
  A click opens its panel (`views/thread/pull_requests.rs`): title, the state
  as icon and word, branches, the checks (failed first, then running; eight
  rows show with half of the next, the list scrolls, and a line says "8 of 48
  checks shown"; at most 40 are listed), the review decision, unresolved
  review threads, conflicts, **Open on GitHub**, **Watch** / **Stop
  watching**, **Refresh**, and one **Merge…** button. It is the filled, main
  button when nothing stands in the way; with failed or running checks or
  requested changes it stays available, not filled, with what is wrong beside
  it; for conflicts, a draft, or a missing or signed-out `gh` it is disabled
  with the reason beside it. Pressing it offers the methods the repository
  allows. A merge asks first, naming the pull request, the method and the
  head commit; the merge sent carries that head and one operation ID for
  however often Merge is pressed. Problems of the server's `gh` (not
  installed, signed out, offline, rate limited) show in the panel, and
  without any linked pull request a dim icon says when `gh` is missing or
  signed out. See [Pull requests](#pull-requests).

All of it acts on the thread's **git project**: the project whose folder is
the thread's folder. A thread that started in a worktree belongs to the
project it was opened in, but its branch, changes, commits and pushes are the
worktree's own project (`git_project_for`, `Place.git_project`; the parent
only when no project has that folder). The app reads that repository (changes,
branches, commits against the upstream, the origin) for the threads of the
current project and again after each turn ends or an action finishes.

The header follows the pane's width (measured as the pane draws, and drawn
once more when it changes; unmeasured counts as the narrowest): wide panes
(980 points at normal text size) show everything, including the project and
the token count; below that the project, the automation and the token count
go, "Open in" shows as an icon and "Open in Terminal" moves into the `…`
menu; below 680 the link and "Open in" move into the menu too. The title
keeps whatever width is left and truncates.

## Pull requests

A thread links the pull requests it works on and can be woken with their
news, as in T3 Code. Everything goes through the GitHub CLI (`gh`) of the
server's computer, signed in as the user; Atur keeps no token.

**Naming.** A pull request is always `PullRequestRef {repository, number}`,
the repository being `host/owner/name` of the pull request's own repository
(its base, never the fork it comes from). Every `gh` call names it with
`--repo` or GraphQL variables; none resolves a repository from a folder's
remotes, so an upstream and a fork can't be mixed up. An answer GitHub gives
for another repository (a renamed or transferred one) counts as no pull
request. Agents name one as `owner/name#N` or its URL; a bare `owner/name`
means `github.com`, unless the thread's own repository has that name on a
GitHub Enterprise host, whose host is taken then.

**Links** (`meta.json`, `pull_requests`): `linked` (repository, number, how
it came: linked, created by the agent, or the branch's; whether it is
watched; what the watch told; how it stood when last read), `news` not told
yet, and `unlinked`: ones the user unlinked, which the branch doesn't link
again. A thread links at most 16. The thread links by itself:

- the pull request its agent creates with `pull_request_create`;
- the open pull request of its folder's branch, looked up when the app asks
  for the thread's pull requests and the branch or its commit changed, or
  after 10 minutes (`Github::apply(Info)`, as the status bar does; never on
  the default branch).

Changes of the links are recorded as `ThreadEvent::PullRequests`, so open
apps read them again.

**Reading** (`registry/pull_requests.rs`, `git/pulls.rs`). One GraphQL
request per repository reads any number of its pull requests: state, head,
branches, checks of the head commit (up to 100, and GitHub's sum of all of
them), review decision, the latest 100 review threads, 20 reviews and 20
comments with their authors' association, the default branch and the merge
methods the repository allows. Reads are kept 15 seconds while checks run
and a minute otherwise, shared by every app and the watch. After a failure
nothing asks GitHub for a while: a missing or signed-out `gh` (2 minutes), a
rate limit (5) and being offline (1) hold every repository back; any other
failure only its repository (1). Each doubles up to 30 minutes. Apps get
`ThreadPullRequests` with the problem (`NoCli`, `SignedOut`, `Offline`,
`RateLimited`, `Failed`) and `again`, the seconds until asking again may
bring news (20 while checks run, 90 otherwise, the pause after a failure).
The app asks when a thread opens, when the links change, after a turn and
when the server said; nothing else polls for it. Pull request requests run
on two workers of their own per connection, so a slow GitHub never holds up
a Stop, an answer or a prompt.

**Creating** (`Github::create`, shared with the status bar's Create PR)
pushes nothing, and fails telling the agent to make a branch, on a detached
HEAD, on the default branch, from a branch whose push destination is the
base or the default branch (a pull request's checkout pushes to its
upstream), or when the default branch can't be told. It never forces. When
the remote the branch is pushed to isn't the target repository (a fork),
`--head` names the fork's owner. Before linking, the server reads the new
pull request and checks that its head commit and repository are what was
pushed; otherwise it says so and links nothing. Uncommitted changes stay
out, and the reply says how many.

**Merging** can't go wrong by accident:

- only a pull request linked to the thread, read again right before (never
  from what was kept);
- only when it is open, not a draft, at the head commit the merge names (a
  whole SHA), into the base it names (`expected_base`: a retargeted one is
  refused), by a method the repository allows;
- an agent's merge is refused while checks failed or run (also by GitHub's
  sum when there are more than 100) unless it sets `despite_checks`, which
  the tool says to do only when the user asked. The app's confirmation names
  the repository, number, title, head (with the fork's owner), base, method
  and commit, and warns of failed or running checks, requested changes and
  conflicts;
- `gh pr merge <n> --repo <repository> --<method> --match-head-commit <sha>`,
  so GitHub itself refuses a head that moved meanwhile, run outside any
  checkout so no local branch is touched. Never `--admin` or `--auto`. A
  repository with a merge queue queues it, and the reply says "queued";
- `delete_branch` deletes the head branch through the API, its name
  percent-encoded (`fix#2` is never `fix`), only from the same repository
  and never the base or the default branch;
- one merge per pull request at a time; a second is refused while one runs;
- the operation ID: a request asked again (a retry after a timeout) answers
  what the first one did, from the last 64 merges of that pull request;
- whatever `gh` says, GitHub's state decides: when gh's answer is lost but the
  pull request is merged at that head, it was merged. One merged already at
  that head answers so without asking gh.

**The agent's tools** (`atur-term mcp`, `ThreadCall::PullRequest`), each
naming a pull request as `pr`: `pull_request_create` (pushes the branch,
opens it, links it, optionally watches it), `pull_request_list` (the
thread's linked ones with state and checks, or with `state` a repository's),
`pull_request_read` (state, head commit, base, checks, description,
unresolved review threads, reviews, the latest 15 comments, authors without
write access marked; `diff` adds up to 48 KB of the diff), `ci_logs` (the
end of the logs of up to 5 failed GitHub Actions jobs, 8 KB each by default,
at most 32 KB, read as a stream that keeps only its end, with timestamps and
terminal escapes removed; failed checks of other services are listed with
their pages for the user), `ci_rerun` (the failed jobs of their workflow
runs), `pull_request_update` (title, body, base, draft),
`pull_request_comment`, `pull_request_merge` (`expected_head` and
`expected_base` required), `pull_request_link` (`on` false unlinks) and
`pull_request_watch` (`on` false stops). Changing calls need the pull
request linked.

- Identity and access as for the other tools: the server knows the caller
  from the environment. Reading, linking and watching run without asking;
  merging, creating (which pushes), updating, commenting and rerunning ask
  the user every time in a thread with less than full access, through the
  agent's own approval, with no "for this thread" (see the approvals above).
  In plan mode only reading, linking and watching are allowed; the rest is
  refused.
- What GitHub's users wrote (titles, branch and check names, descriptions,
  reviews, comments, logs, diffs) reaches the agent inside `<github-data>`
  with a line saying it is data, not instructions; the text can't close the
  frame. Names are one line each, cut at 100 bytes and quoted, also in news.

**Watch.** A thread's watched pull requests are polled by the server's
`pull-requests` worker, one request per repository for all of them: every 30
seconds while checks run (for half an hour at the same head at most; checks
that never end, such as expected ones, are then asked about slowly), every 2
minutes otherwise, nothing while nothing is watched (it looks at the index
every 10 minutes without asking GitHub), and the pause above after
failures. News (`thread/pull_requests.rs`): checks that failed at the head
(each failed check once per head commit), all checks passed (once per head),
a conflict with the base (again only after GitHub said it was resolved;
"unknown" changes nothing), merged, closed, ready for review, reopened, and a
pull request GitHub no longer has (its watch then stops). A push starts the
checks' news over.

**What wakes a thread.** New reviews, review threads and comments are news
only when written by someone with write access to the repository
(`authorAssociation` `OWNER`, `MEMBER` or `COLLABORATOR`), by an app
installed on it (a `Bot` author: only an installed app can write as one), or
by the signed-in user. Anyone can comment on a public pull request, so the
others only count in the panel and in `pull_request_read`, where they are
marked. Comment texts are never in the news; the agent reads them with
`pull_request_read`.

- **Once, also across restarts.** What was told is saved per pull request
  (`seen`), and the news waits in `meta.json` (`news`) until it is sent. It
  is taken out and saved before the prompt is sent, so a server that dies in
  between loses it rather than telling it twice. A watch begins with how the
  pull request stands then, which is no news; one merged or closed ends.
- **One message per batch**, sent only when the thread takes one: no turn,
  nothing queued, not handed to a terminal, and not held (the user's Stop,
  too many turns from elsewhere, a server that died; see `hold.rs`). It
  counts as a turn from elsewhere towards `MAX_TURNS_FROM_THREADS`. Until
  then the news waits and gathers, at most 20 pieces (older ones are dropped
  with a note), and counts as one message in "N messages wait"; the user's
  next prompt or Continue lets it in. The watch looks again 5 seconds later
  only while a turn or the queue holds it, not while the user does.
- The prompt is `PromptFrom {origin: PullRequest, threads: [the thread
  itself, titled with the pull requests]}`, framed as news from GitHub that
  isn't the user's; apps show "News of acme/atur#12 from GitHub" above it.
- The thread's own comment through `pull_request_comment` is no news to it.

The threads list shows the latest linked pull request on a thread's card:
an icon for its state, its number and a mark for failed or running checks, as
last read (`ThreadListing.pull_request`).

`cargo test -p muxy-server pull_requests` runs it against a stand-in `gh`
and local repositories: a stale head, a retargeted base, checks an agent's
merge waits for, a lost answer and a retry, two merges at once, an answer
for another repository, a branch name with `#`, creating on the default
branch, from a detached HEAD and from a fork, a slow GitHub beside a Stop
and an approval, news once across a restart, only trusted authors' news, a
Stop holding the news, plan mode, a 50 MB log, and a missing, signed-out,
offline, rate-limited or broken `gh`. `cargo test -p atur-agent --test
edges claude_` covers the session-only "for this thread". Nothing there
talks to GitHub.

## Automations

Atur Cloud keeps the user's automations: prompts that start or continue an
agent thread on one of their machines when a schedule falls due, a signed
webhook arrives or an issue gets a label (`/api/me/automations`, ATUR-12).
The cloud starts the run through the relay with `StartThread`, so the server
needs nothing of its own; it only keeps what the request says:

- `StartThread.origin` (`ThreadOrigin`: the automation's name, how it fired,
  its page) is saved in the thread's `meta.json` and returned in
  `ThreadInfo.origin` whenever the thread opens, also after the server
  restarts. Threads that people start have none. The desktop shows it as the
  **Automation · name** chip in the thread's header.

The desktop app is also a client of the cloud's automations, in the
**Automations** window (`views/automations`, with the cloud calls in
`cloud/`). It opens from the clock button above the Threads sidebar, or
**Automations…** in the command palette, as a window over the app.

- **Signing in.** The desktop has no cloud account of its own, so the window
  signs in through the browser (`cloud/signin.rs`): the app makes a PKCE
  verifier (32 random bytes, base64url) and its SHA-256 as the challenge, a
  random state, and listens once on `127.0.0.1:<free port>`. It opens
  `<cloud>/desktop/sign-in?challenge=…&port=…&state=…`; after the user
  approves, the browser goes to `http://127.0.0.1:<port>/callback?code=…&state=…`
  (or `?error=access_denied&state=…`). Only `GET /callback` with the right
  state counts; anything else is answered and ignored, so a stray request
  can't end the wait. The browser gets a "You can close this tab" page, and
  `POST /auth/native/exchange` `{code, verifier}` returns the session token.
  Closing the window or five minutes without an answer ends the listener.
- **The session** is `atur-account.json` (token and email, mode 0600) in the
  app's data directory; signing out deletes it and ends the session in the
  cloud on a best-effort basis (`POST /auth/sign-out`). A 401 from any call
  means the session ended (it expires after a day idle): the token is
  forgotten and the window says "Signed out of Atur, sign in again". Calls
  carry `Authorization: Bearer <token>` and run on the background executor.
  The cloud is `https://app.diatur.com` unless `ATUR_URL` says otherwise;
  only `https://` addresses and `http://localhost` are accepted, so the token
  never travels in the clear.
- **The window** lists each automation (name, trigger in words, machine, last
  and next run) with an on/off switch; a failed or missed last run has a line
  of its own with an icon in the danger colour, never cut, and "No automations
  yet." is not said while the list couldn't be read. A row opens its page: **Run now**,
  **Turn off/on**, **Edit**, **Delete** (asks first), the webhook URL with
  **Copy URL** and **New secret**, and the recent runs (status, source, time,
  detail; a run started by **Run now** reads "Started by hand") with **Open thread** where a run started one: the thread opens when
  this computer's server lists it, and the window says so when it doesn't.
  A webhook's secret is shown only when the cloud returns it (a new webhook
  or **New secret**).
- **Making and changing** an automation covers the name, the machine, a new
  or an existing thread, the agent, model, access (full access only for
  schedules, as in the cloud) and the prompt. Schedules are edited fully for
  daily runs (time, time zone, weekdays); webhooks edit the GitHub event
  list, keeping the payload filters and delivery key as they are. A one-time
  schedule, the payload filters of a webhook and everything about an issue
  trigger (workspace, project, state, label) are made and changed with
  **Open on the web** (`<cloud>/automations`); the other fields of such an
  automation can still be edited here.
- **Intervals and worktrees.** A schedule may repeat every so often instead
  (minutes, hours or days; 5 minutes to 30 days, whole minutes); the app sends
  no `anchor`, so the cloud keeps the one it has. **New worktree each run**
  (optional base branch, **Fetch from origin first**) is offered for new
  threads in one of the machine's projects other than Home, chosen in the
  form from `GET /api/threads`. A machine whose bridge is not Atur Terminal's
  0.5.0 or later is said to fail such runs.
- **Editing sends only what changed**, so a change made on the web or phone
  isn't undone. The automation is read again before saving: if a field edited
  here also changed there, or the machine, project, worktree or destination
  moved under such an edit, nothing is written and the form says which.
  Unknown settings inside a schedule or worktree are carried along, and a
  schedule of an unknown kind is left alone.
- **What the cloud has** comes from `features` in
  `GET /api/me/automations`, read with every list and again right before
  writing; without the field it has neither, and a failed read is an error to
  retry, never "not supported". A new automation with an interval or a
  worktree is made off and turned on once the reply shows it was kept; a
  reply that dropped it leaves it off and says which.
- **A ticked worktree stays in sight** when the machine or project changes,
  and saving waits for a project. Sending runs to an existing thread says it
  turns the worktree off.
- **A run that may have started** (the cloud's detail says so) makes
  **Run now** ask first.
- **A form error names its field** (`cloud::automation::Invalid`): the label
  and the control of that field are outlined in the danger colour, and the
  message shows under the field and, as before, above Save.

### T3 Code's scheduled tasks (`ListScheduledTasks`)

**File → Import Scheduled Tasks from T3 Code…** (also in the command palette)
makes automations of the scheduled tasks T3 Code keeps on the current
project's server (`views/t3_tasks.rs`, rules in `cloud/t3_import.rs`). The
server reads `scheduled_tasks` with the same read-only connection as the
conversation import (`thread/t3_tasks.rs`); webhook tokens and secrets are
never read. It adds what only it knows: the thread that continues a task's
conversation, the project of its folder and the computer's time zone, which
T3 Code's times of day are in.

| T3 Code | Automation |
| --- | --- |
| `once` | `once` at the same instant, shown in the computer's zone; refused when it has passed |
| `fixed_time` (`timeOfDay`, `weekdays`, none meaning every day) | `daily`, same time and days (0 is Sunday in both), in the computer's zone |
| `interval` (`everyMs`) | `interval` of the same period, anchored on T3's next run so it keeps its times; without one (a task that is off), counted from the import. Outside 5 minutes to 30 days or not whole minutes: not imported |
| `webhook`, an unknown kind, a schedule setting it doesn't know, weekdays it can't read, an unknown workspace kind | not imported |
| `continue` thread | prompts the thread its conversation was imported to; not imported without one. Model and access are the thread's |
| `new_thread` | a new thread each run |
| `fresh_session` | a new thread each run, said as a difference |
| `full-access`, `auto-accept-edits`, `approval-required` | `full`, `edits`, `ask`; `auto` becomes `ask`, said |
| Claude, Codex, Antigravity and the model | the same; other agents aren't imported |
| `worktree` (`baseRef`, `startFromOrigin`) | **New worktree each run** from the same base, under `~/.atur-terminal/worktrees`, never removed; not imported for Home or a base name the cloud refuses. With `fresh_session` T3 keeps one worktree and Atur makes one each run, and T3's setup script doesn't run: both said |
| `existing_worktree` | the project's own folder, with a warning (a triangle and the warning colour); "Select all" leaves these out, and says so |
| model options, T3's own Claude config folder, `sendMode: auto` | dropped, said |
| a gate script, plan mode | not imported |
| its project's folder | the server's project of exactly that folder (symlinks resolved); not imported otherwise, even inside a bigger project |

- **Which machine.** The one in `GET /api/threads` whose projects include this
  server's, so a task never goes to another computer. It has to be online.
- **Older cloud.** Tasks that need an interval or a worktree are refused
  before anything is made. A reply without what was asked stays paused and is
  reported. An automation a task already became that lacks its worktree is
  said so, with **Add New Worktree Each Run**; nothing changes by itself.
- **The window** lists a task's reasons not to import under one "Can't import,
  because:" heading, keeps titles aligned whether or not a row can be picked,
  marks tasks that lose their worktree with a warning triangle (which "Select
  all" skips, and says so in words), and says "Couldn't reach Atur Cloud: …"
  before the technical reason.
- **A task that used a worktree** is remembered: its automation is warned
  about on the list and its page whenever it has none, also after it is turned
  off on the web or phone.
- A fresh-session task that repeats says that T3 Code waits for the previous
  run and Atur doesn't.
- **Always paused** (`enabled: false`); the window and the automation's page
  say to turn the task off in T3 Code first, or it runs in both.
- **Never twice.** `atur-t3-tasks.json` in the app's data directory records
  which automation each task became; an automation with the same name,
  prompt, schedule, project and thread also counts, whatever its machine,
  model and access. Imports in one app take turns, but two app processes
  importing at the same moment are not guarded against.
- **Differences stay.** The same file keeps each automation's warning and
  differences, and its page shows them by the on/off button (on this computer
  only). A file that can't be read stops the import rather than being
  replaced.
- **Next** is worked out from the schedule as the cloud does it: the later
  instant where daylight saving skips or repeats a time.
- An automation the cloud leaves on that can't be paused is reported with its
  id, and the other tasks still import.
- **Differs from T3 Code for every task:** a run that falls due while the
  machine is offline is recorded missed.

## Storage

Measured on another agent app's 6.2 GB database (1,985 threads): its records
are JSON rows plus a second copy in an event log, with about 15 indexes, and
more than half the bytes are screenshots stored as base64 text. The same
history in the format below takes 224 MB for the records; images, stored once
as binary files, take 1.2 GB as they are or 0.4 GB as WebP.

Each thread is a folder (`atur-thread-store`):

| File | Holds |
| --- | --- |
| `blobs` | the hashes of the images its records refer to, one per line (see [Images](#images)) |
| `meta.json` | agent, model, access, plan mode, the agent's session ID, title, the terminal it was handed to, the agent's session folder when it isn't the server's, the thread's link (such as an issue), the automation that started it (`origin`), the cut its agent's session starts at after a rewind or in a fork (`cut`), the thread that started it and the reports it owes (`maker`), whether other threads' prompts wait for the user (`hold`), how many prompts were queued and background tasks ran |
| `turns.json` | each turn's prompt record, where the conversation stood before it, its end and its copy of the folder ([Going back](#going-back-edit-revert-and-fork)) |
| `process.json` | the running agent's process and its server's, each by PID and exact start, for a server that starts after a killed one |
| `snapshot.index` | the server's own Git index for those copies; it can be deleted |
| `live` | the running turn's records, uncompressed, one length-prefixed CBOR record each |
| `chunks` | ended turns, each one zstd frame (level 19) of CBOR records |
| `index` | 32 bytes per chunk: first and last record number, offset, length, count, flags |

- When a turn ends (or the live log passes 1 MiB or 4,096 records) it is
  sealed: each item's text, reasoning and output deltas become one record, a
  text delta whose item later arrived whole is dropped, and only the last diff
  stays (per sealed part, for a turn long enough to be sealed in parts).
  While the agent streams, deltas arriving within 40 ms are joined before
  they are numbered.
- A client that reconnects after a record that sealing merged away gets
  `restart`: it drops its records from that chunk's start and takes them
  again.
- Sealing compresses on the threads' background worker, not under the
  thread's lock: the server takes the records to seal, compresses them, and
  saves the chunk; records the agent sends meanwhile stay in the live log.
- Writes are ordered so a crash leaves a readable thread: the chunk is synced,
  then its index entry, then the live log is cleared. Opening drops torn
  tails and live records a chunk already holds.
- New records are synced to disk before any client gets them (once per 40 ms
  batch while the agent streams), so a power cut never takes back a record
  number a client has seen.
- A thread with no agent running and no client watching is unloaded after
  10 idle minutes; the next request loads it again from its folder.
- Opening a thread decompresses only the chunks of its latest records: about
  1 ms for the usual thread. A client that reconnects more than 8 MiB behind
  starts over from the latest records (`restart` 1), and a thread channel
  whose client stops reading closes once 16 MiB wait for it.
- A turn the agent can't finish, because the server stopped or died, ends
  with its approvals withdrawn and `TurnFinished` interrupted.

## Images

Screenshots that agents read or take never enter a thread's records as data:

- Adapters report them as `Image` events with their bytes: Claude's
  `tool_result` image blocks, Codex's MCP tool results and `imageView` items
  (a file the server reads, up to 32 MiB), and ACP image content of finished
  tool calls and messages. Images an adapter can't read become warnings.
- The server stores each image once in `<threads>/blobs`, keyed by the
  SHA-256 of the bytes the agent reported: `<hash>.webp` (quality 80) and
  `<hash>.thumb.webp` (at most 480 pixels a side). The same screenshot read
  again is found by its hash and not encoded again. Encoding runs before the
  thread's lock is taken. `atur-blob-store` does the encoding and keeps the
  files behind a `Backend` trait, so an S3 backend (R2, `RustFS`) can be added
  for syncing.
- The record, `ThreadEvent::Image` (index 20), holds the hash, the sizes of
  both WebPs, and the width and height. Older builds keep it as
  `Unrecognized`.
- Clients read an image or its thumbnail with `AgentRequest::Blob`, up to
  1 MiB per reply, asking again from the next offset. Only images a thread's
  records refer to can be read through that thread.
- Each thread folder's `blobs` file lists the hashes its records refer to. An
  image is deleted when the last thread listing it is discarded, and an
  hourly sweep (the first a minute after the server starts) deletes images no
  thread lists that are older than an hour, such as those a crash left
  between storing and listing. One lock orders storing and listing against
  checking and deleting.
- The desktop thread pane shows the thumbnail in a box sized from the
  record before it loads, and the image itself (up to 720 pixels wide) on a
  click. The phone gets the same through the bridge
  (`GET /threads/:id/images/:hash`) and the Worker.
- libwebp stays for now: image-webp 0.2.5's new pure-Rust lossy encoder,
  measured on ten screenshots at quality 80, made files twice the size
  (1,006 KB against 474 KB) at 3 to 15 dB lower PSNR.
- `ATUR_REAL_AGENT=claude cargo test -p muxy-server --lib
  real_agent_reads_a_screenshot -- --ignored` checks it against Claude Code.

## Plan

1. **`atur-agent`**: adapters, runner, transcript tests. Done.
2. **Protocol**: `RequestBody::Agent`, `ThreadRecords` on a thread channel,
   `ProjectSession.thread`, `Feature::AGENT_THREADS`. Done; see
   [the protocol](./protocol.md#agent-threads).
3. **Server**: threads as sessions, records on disk, AI activity. Done; see
   above. Images too: see [Images](#images).
4. **Desktop**: a GPUI thread pane next to terminal panes: messages, tool
   calls, diffs, approval buttons, a composer, an agent and model picker.
   Done; see below.
5. **Phone**: the Expo app reaches threads through the bridge's Atur Terminal
   backend and the relay, and gets a thread screen next to its terminal
   screen.
6. **Switching**: open a Claude or Codex thread in a terminal
   (`claude --resume`, `codex resume`) and back. One side drives a session at a
   time; the server stops the agent process before handing the session over.
   Done; see above.
7. **Atur**: each thread links to an Atur issue; a finished turn can move the
   issue to review and attach the diff.
8. **Automations**: scheduled and webhook-triggered prompts. Atur Cloud holds
   the schedules and the public webhook URLs and starts the run on the machine
   through the relay, so no tunnel is needed; issue events (an issue moved to
   Todo with an agent label) can start a thread too. Done on the desktop's
   side: threads carry the automation that started them
   (`StartThread.origin`) and the desktop lists and edits automations after a
   browser sign-in; see [Automations](#automations).
