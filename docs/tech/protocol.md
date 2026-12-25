# Protocol

How apps and the server talk. The exact messages live in `crates/muxy-protocol`.

## Connection

- The connection is a reliable byte stream: a Unix socket on the same computer,
  SSH to `atur-term stdio` on another computer, encrypted UDP that ssh sets up
  for [bad networks](./udp-transport.md), or TLS for [paired phones](./mobile.md).
- Traffic is split into channels. Channel 0 carries control messages, and each
  attached session gets its own channel for screen updates and input.
- Every frame starts with a small header: length, protocol version, channel, and
  message kind. Messages are CBOR with numbered fields. Screen rows use postcard.

```mermaid
sequenceDiagram
    participant App
    participant Server
    App->>Server: Hello, with the versions I speak
    Server-->>App: Hello reply, with the chosen version and features
    App->>Server: Attach to a session
    Server-->>App: Screen and recent history, on a new channel
    loop While attached
        Server-->>App: Screen frame with changed rows
        App->>Server: Ack
    end
```

## Requests and replies

- Every request carries an ID and gets exactly one reply, in any order.
- A bad request, such as an unknown session or an invalid path, gets an error
  reply and the connection stays open.
- A request the server doesn't know gets an "unsupported" reply. That is how an
  older server answers a newer app.
- Malformed traffic closes the connection.
- For shared state, such as projects, sessions, and AI activity, the server
  sends a short "changed" notice and apps read the new state again.

## Screen updates

- A row is a list of style runs: text, its style, and its cell widths. Apps need
  no Unicode width tables.
- Frames carry only the visible rows that changed. A resize sends the whole
  screen.
- History is never pushed. Apps page through it and search it on request.

## Session size

Several apps can show one session, but it has one size. The protocol is
unchanged; the server decides whose size it is.

- Every app tells the server the grid its view has: `Attach` with a size, then
  `Resize` when that grid changes. An app sends `Resize` only for a change of its
  own grid, never because it attached, took focus or redrew. Telling the same
  size twice is a no-op, and the reply is the whole screen at the session's size.
- Only the app whose keyboard the session follows may make the session that
  big. That is the app that typed last (a key or a paste, not focus or mouse
  events), once the previous typist has been quiet for 0.8 s, so two people
  typing at once do not make the pane flip. The server keeps each app's last
  told size and applies it the moment the app takes the keyboard.
- An app that never typed only watches. Before anyone types, desktop and
  terminal apps keep the old behaviour (the last size told wins), so a lone
  desktop sizes its session as it always did. A phone (client kind `Mobile`)
  always starts as a watcher; even its first `Attach` leaves the session's
  size alone.
- A `Resize` that the session does not take is still answered, with a reset
  frame at the session's size. Apps follow a reset frame's size, so a watcher
  shows the session as it is.
- When the typing app detaches, the keyboard is free and the next app to type
  takes it.

With the herdr backend the same rule decides who controls herdr's terminal; see
[the herdr backend](herdr-backend.md#session-size-and-watchers).

## Flow control

Each attached session has a window of frames in flight to each app: at most 8
frames and about 256 KiB. Output that arrives while the window is full merges
into a single waiting frame. An ack of a frame's number also acknowledges every
earlier frame, and apps that ack each frame in order work unchanged.

```mermaid
sequenceDiagram
    participant Server
    participant App as Slow app
    Server->>App: Frame 1
    Server->>App: Frame 2
    Note over Server: Window full. Frames 3, 4, and 5 merge into one
    App-->>Server: Ack frame 2
    Server->>App: Frames 3 to 5, merged
```

Memory stays small, and a slow app jumps straight to the latest screen. The
window also keeps a link with a long round trip busy, where one frame per ack
would cap the frame rate at one per round trip. Control messages are always
written first. Wire compression is planned but not built yet.

## Screen channel

A server on Linux with a Wayland desktop can mirror that desktop to a client over
the connection it already has, whether that is ssh, [UDP](./udp-transport.md) or a
local socket. It is a separate feature, `Feature::SCREEN` (4), listed in the
handshake only by servers that can do it.

```mermaid
sequenceDiagram
    participant App
    participant Server
    participant W as wayvnc
    App->>Server: OpenScreen
    Server->>W: start if not running, connect
    Server-->>App: ScreenOpened(channel)
    W-->>Server: RFB bytes
    Server-->>App: ScreenData (16 KiB at most)
    App-->>Server: FrameAck(channel, bytes handled so far)
    App->>Server: ScreenData (keys, pointer, clipboard)
    Server->>W: the same bytes
    App->>Server: Detach(channel)
```

- `OpenScreen` (request 46, no fields) answers `ScreenOpened` (reply 41, the new
  channel) or an error whose message says why the desktop can't be mirrored: no
  Wayland session, `wayvnc` not installed, not Linux. Local and ssh connections
  may ask. A paired phone may ask only while the computer allows its screen
  (`PairedDevice.screen`); otherwise the server refuses with `Unauthorized` and
  says where to allow it. Turning the permission off, or revoking the phone,
  ends its open screen viewers at once.
- `SetDeviceScreen` (request 47: device ID, allowed) sets that permission and
  answers `RemoteAccess` with the new state. Only local connections may ask:
  a phone can't grant itself the screen. The permission is saved with the
  device and is off for every phone until the computer allows it.
- `ScreenData` (message 24) is raw bytes, like `Input`, in both directions: the
  RFB conversation of one viewer. The server never interprets it. `ScreenClosed`
  (message 25, a reason that is empty for a normal end) follows the last bytes
  when `wayvnc` ends or stops reading.
- **Flow control.** The server queues a limited number of a viewer's bytes, counting
  bytes on the wire that the client has not reported: 512 KiB until it has measured the
  link, then the highest rate at which the client reported bytes over the last ten
  seconds times one and a half round trips and a tenth of a second, between 160 KiB and
  1 MiB. A fast, long link gets room to stay busy; a slow one is not given a queue of
  seconds. The client reports with
  `FrameAck`, whose `seq` for a screen channel is the total bytes it has handled,
  and sends it after it has parsed what it received, not when it arrived; H.264
  decoding runs on a thread of its own, so it does not hold the ack back. Beyond
  the window the server stops reading `wayvnc`, whose own socket then fills and
  makes it send only the newest picture when the client catches up. Nothing is
  ever dropped from the byte stream, so the RFB messages inside stay whole, and
  there is never more than a fraction of a second of video in flight.
- **Pictures per second on a long link.** Within the RFB conversation, the viewer
  keeps the server streaming: it enables continuous updates when the server signals
  them, so no request travels per picture. Against a server without them it keeps 8
  update requests open, one more with each update's header, which carries 50 pictures
  a second at a round trip of 150 ms. It does not ask for fences: `wayvnc` pings a
  client that does after every picture and limits the pictures in flight to the
  bandwidth it estimates from the pings, and the estimate reads the stall of one lost
  packet in an ordered stream as a full pipe, settling on one picture per round trip.
  `scripts/screen-fps-lab.sh` measures all of this on delayed and lossy links.
- `Detach(channel)` ends a viewer; a connection that closes ends all of its viewers.
- `wayvnc` starts for the first viewer and stops 15 seconds after the last one.
  It listens on a Unix socket in a private (mode 0700) folder of the runtime
  directory, or on 127.0.0.1 for a `wayvnc` too old for sockets, and never on
  another address. Several viewers share one `wayvnc`.

## Agent threads

A session can drive a coding agent through its own protocol instead of a
terminal ([agent threads](./agent-threads.md)). It is `Feature::AGENT_THREADS`
(6), listed by servers that can start at least one agent. All of it is
`RequestBody::Agent` (request 48) and `ReplyBody::Agent` (reply 42).

```mermaid
sequenceDiagram
    participant App
    participant Server
    App->>Server: Agent Start (project, folder, agent, access, first prompt)
    Server-->>App: Started (a session of the project)
    App->>Server: Agent Open (session, recent records)
    Server-->>App: Opened (channel, thread info, latest records)
    loop While open
        Server-->>App: ThreadRecords on the channel
        App->>Server: FrameAck (last record's seq)
    end
    App->>Server: Agent Prompt / Interrupt / Answer
    Server-->>App: Accepted
```

- A thread is a session of its project. `ProjectSession.thread` (field 4)
  names its agent and title; servers without threads never send it, and a
  session without it is a terminal. Closing and ending work as for terminals,
  and thread state shows in AI activity.
- `ListAgents` answers which agents the server can start now, and why not.
- `Open` answers the thread's state (agent, title, agent session ID, model,
  approvals waiting) and up to `recent` of its latest records. Later records
  arrive as `ThreadRecords` (message 26) on the returned channel, with no gap
  and no overlap. An app that reconnects passes `after`, the last record it
  has, and gets the records after it instead; if that record lies in a part
  the server has merged since, `restart` tells the app to drop its records
  from that number on and rebuild them from the reply. `Detach` with the channel closes
  it; the server closes it with `ThreadClosed` (message 27, a reason that is
  empty for a normal end), such as when its records can't be saved. Older
  records are paged with `History`, newest last.
- Records are numbered from 1 in order. Once a turn ends, the server merges
  each item's text, reasoning and output deltas into one record and keeps only
  the turn's last diff, so stored history skips the numbers it merged; a
  `Text` event replaces the text its item's deltas built up. Each record holds
  a time and one event:
  the user's prompts, the agent's text and reasoning, tool calls and their
  output, file changes and diffs, approvals asked and resolved (with the
  decision, whichever client answered), usage, title, warnings, the end of
  each turn and the agent's exit.
- Titles (agent request 19): `SetTitle {session, title}` renames a thread
  and answers `Accepted`. The title is one line of 1 to 200 bytes
  (`MAX_THREAD_TITLE`), not only blanks and without control characters
  (`BadRequest` otherwise). The server saves it in `meta.json` with
  `title_set_by_user`, renames the session in the catalog for every client's
  list, and records a `Title` event (event 14, the one agents report) so open
  channels update. From then on titles the agent reports are dropped, not
  recorded; setting the title it has records nothing. A server without it
  answers `SetTitle` as an unknown request.
- Scheduled tasks (agent request 24, reply 11): `ListScheduledTasks` asks for
  another app's scheduled tasks on the server's computer (T3 Code's), read
  only, and answers `ScheduledTasks`, at most 100, each with its schedule,
  agent, model, access, how it uses threads, and the thread and project here
  that match (only a project of exactly the task's folder, and whether it is
  Home), its worktree's base and whether it starts from origin, and whether
  the project runs a setup script in new worktrees. `next_run` is
  worked out by the server from the schedule. Prompts are cut at 100,000
  bytes, and no webhook token or secret is carried. A server without it
  answers it as an unknown request.
- Questions (agent request 18, events 24 and 25): `QuestionRequested` holds an
  `id`, the tool call and one to 16 questions, each with a header, a text,
  up to 64 options (label and description), a multi-select flag and whether
  typed text is welcome. `AnswerQuestion { session, question, answers }`
  sends one `QuestionAnswer { selected, text }` per question in order, or
  `None` to decline, and is answered `Accepted`; `QuestionResolved { id,
  answered }` follows for every client (`answered` is false for a decline, a
  withdrawal and the end of the turn). `ThreadInfo.pending_questions`
  (field 12) lists the questions still waiting when a thread is opened. Texts
  are up to 8 KiB; a wrong number of answers is `BadRequest`. Older builds
  skip the events as `Unrecognized` and never send the request.
- Plan mode (event 26): `ThreadSettings.plan` (field 4, off when absent) and
  `StartThread.plan` (field 13) put a thread in plan mode: the agent proposes a
  plan and changes nothing. `PlanProposed { item, text }` (the same struct as
  message text, so `text` is up to 256 KiB of Markdown like any event text)
  records the plan for every client. Older builds skip the event as
  `Unrecognized`, read settings without the field as "plan off" and ignore it
  when sent. `AgentOption.plan` (field 5, false when absent) says whether the
  agent has a plan mode (Claude Code, Z.ai and Codex; not Antigravity): apps
  offer the toggle only then, and the server answers `Unsupported` to plan
  mode for an agent without it. A Codex thread in plan mode can't be handed to
  a terminal (`BadRequest`: `codex resume` can't start in plan mode); a Claude
  Code or Z.ai thread is handed over with `--permission-mode plan`.
- Going back and forking (agent requests 20 and 21, events 29 and 30):
  `Rewind {session, prompt, restore_files, text}` takes a thread back to just
  before the user's prompt at record `prompt`; `restore_files` (default false)
  also restores the folder's files, and `text` (default none, a non-blank
  prompt of at most `MAX_PROMPT` bytes) is sent from there. It answers
  `Accepted`; open channels get `Rewound {to, files, saved}` (event 30):
  records from `to` up to the `Rewound` record stay on disk but are no longer
  part of the conversation, and clients hide them. `saved` names the Git
  reference that holds the files as they were before a restore. `Fork
  {session, at_record}` starts a new thread that continues from the end of
  the turn that holds `at_record`, with the records up to there, and answers
  `Started` with the new session; the original is not changed. `Checkpoint
  {prompt, files, rewind, fork}` (event 29, flags default false) follows each
  prompt that starts a turn, and again when the turn ends cleanly, and says
  what the prompt allows: `rewind` (go back to before it), `files` (the
  folder was saved before it, so `restore_files` works), `fork` (its turn
  ended and can be forked from). Both requests are refused (`BadRequest`)
  while the agent works or prompts wait, `Rewind` for a prompt whose
  checkpoint doesn't allow it, and for a terminal that has the conversation;
  agents without it answer `Unsupported`. `AgentOption.history` (field 6, a struct
  `{rewind, fork}` of flags that are false when absent) says which agents have
  them (Claude Code, Z.ai and Codex). `Checkpoint.prompt` and `Rewound.to` name
  a record before their own (`validate_records` checks it). Older builds skip
  both events as `Unrecognized`, so they show the thread without the
  rewound-over records hidden, and never send the requests; a server before
  them sends no checkpoints, so apps show no buttons.
- Context and limits: `Usage` gains `context_tokens` (field 3) and
  `context_window` (field 4), both 0 when absent, so unknown; with the window
  known, apps show `context_tokens` over it as the thread's context meter.
  `Compacted { automatic, tokens_before }` (event 27) says the agent compacted
  its context; `UsageLimit { reached, used_percent, resets_at }` (event 28:
  `used_percent` 0 to 100, `resets_at` in Unix seconds, either 0 when unknown)
  says the agent's account limit is near or reached; the server sends it for
  warnings and rejections only, not for every rate-limit report. Older builds
  skip both events as `Unrecognized` and read `Usage` without the new fields.
- Subagents: `ToolKind` gains `Subagent` (value 7), the tool call that runs a
  subagent (Claude Code's `Task`, `Agent` in newer CLIs), and `ToolStarted`
  gains `parent` (field 3, `None` when absent): the item of the subagent call
  the tool call runs inside. `ToolOutput`, `ToolFinished`, `FilesChanged` and
  `Image` of such a call name it by their own item, so only `ToolStarted`
  carries the parent. A subagent's text, reasoning and usage are not events.
  Older builds show a subagent's calls at the top level (they skip `parent`)
  and the call itself as an unknown kind. "Worked for" and "You stopped after"
  are computed by the app from record times; the protocol has nothing for them.
- Background work (event 31): `Background { count, tasks }` says what the
  agent runs in the background now, after the turn that started it: how many,
  and up to 32 (`MAX_BACKGROUND_TASKS`) of them as `{id, kind, title}` (`kind`
  is a `ToolKind`, a title at most 1024 bytes). Each event holds the whole
  list; a `Rewound` or `Exited` record means none runs. The agent goes on by
  itself when one ends: a turn then starts with no `Prompt` before it.
  `ThreadInfo.background` (field 13, the same struct, none when absent) holds
  it when a thread opens, and `ThreadListing.background` (field 6, 0 when
  absent) the count. The state stays `Done` or `Idle` meanwhile, so apps that
  know the fields should not show such a thread as finished. Older builds skip
  the event as `Unrecognized` and ignore the fields.
- Threads that work with other threads (agent requests 23 and 25, reply 10,
  events 32 and 33):
  `AsThread {thread, call}` is what a thread's agent does through
  [Atur's own tools](./agent-threads.md#aturs-tools-for-agents), and the
  server limits it to what that thread may do. The call is one of:
  - `Start` (0): a thread with the caller's agent, access and plan mode, in
    `project` (the caller's when absent) or in a new worktree of it
    (`worktree`, always a `WorktreeAction::Create`; the base `HEAD` is the
    commit of the caller's folder when both are the same repository). `child`
    makes it report back. Answered with `Started`.
  - `Send {to, text, steer}` (1): a prompt for another thread. Refused with
    `BadRequest` when that thread's access is above the caller's.
  - `Stop {child, cancel}` (2), refused while the child works on something
    the user or another thread asked it: stops the turn of a child, which then owes no
    report for that task; `cancel` also stops its agent and what it runs in
    the background.
  - `Status {threads, take}` (3), of 1 to 32 threads (`MAX_STATUS_THREADS`):
    answered with `Statuses`, a `ThreadStatus {thread, state, background,
    settled, reports, above}` each, in order. A report is `{outcome, detail,
    reply}`, the texts at most 8 KB (`MAX_REPORT_TEXT`); outcomes are open:
    finished, failed, interrupted, waiting for a person, never started, gone
    (no such thread). Without `take`, `reports` stays empty, for a caller
    that asks again and again. With it, reports of the caller's children are
    taken by its running turn, so they aren't sent to it as a prompt unless
    that turn is interrupted or fails. `above` marks a thread the caller
    works for, which it must not wait for.

  `PromptEvent.from` (field 3, `None` for the user's own prompts) says that
  another thread sent a prompt: `{origin, threads: [{session, title,
  report}]}` with the origins task, message and report. A report's number
  names it among its thread's reports. `Delegated {session, title}` records
  in the parent that a child started. `Held {held: {reason, waiting}}` says
  that something from other threads waits for the user and why (the user
  stopped the thread, other threads started too many turns in a row, the
  server before this one may have died; open), and `{held: None}` that nothing does any more;
  `ThreadInfo.held` (field 15) has it when a thread opens. The user's next
  prompt or `GoOn(session)` (request 25, answered with `Accepted`) lets it
  in. `ThreadInfo.family` (field 14) holds
  the parent and the children when a thread opens and `ThreadListing.parent`
  (field 7) a listed thread's parent. All of these are left out when empty,
  so older peers read and write the same arrays as before; older builds show
  another thread's prompt as the user's and skip `Delegated` and `Held`.
- Pull requests of a thread (agent request 26, `ThreadCall` 4, replies 12
  and 13, event 34, `ThreadListing` field 8, prompt origin 3; see
  [Pull requests](./agent-threads.md#pull-requests)): a pull request is
  `PullRequestRef [repository, number]`, the repository always
  `host/owner/name` of the pull request's own repository. `PullRequests
  {session, call}` is the app's side, `AsThread {thread, PullRequest(call)}`
  the agent's; the call (`PullRequestCall`) is one of `Status {refresh}` (0),
  `Link {pr, watch}` (1), `Unlink(pr)` (2), `Watch {pr, on}` (3), each
  answered with `PullRequests` (reply 12, `ThreadPullRequests
  {pull_requests: [{linked: {pr, source, watch}, status}], problem, detail,
  again}`), and `Merge {pr, method, expected_head, operation, delete_branch,
  expected_base, despite_checks}` (4; fields 5 and 6 default to none and
  false, so an older app's merge checks no base and an agent's from an older
  `atur-term` waits for the checks), `Create {title, body, base, draft, watch}` (5), `List {repository,
  filter, limit}` (6), `Read {pr, diff}` (7), `Logs {pr, bytes}` (8),
  `Rerun(pr)` (9), `Update {pr, update}` (10) and `Comment {pr, body}` (11),
  answered with `Text` (reply 13, at most 128 KB, for an agent or a notice).
  A status (`PullRequestStatus`) holds the title, state (open, draft, merged,
  closed; open), branches, head commit, the head's repository, checks `[name,
  state, url]` (pending, passed, failed, skipped; open; at most 256), review
  decision (open), unresolved review threads, `mergeable`, the merge methods
  the repository allows and when it was read; `problem` is open (`gh` missing,
  signed out, offline, rate limited, failed). `expected_head` is a whole SHA
  (40 or 64 hex digits). `PullRequests` (event 34, `{linked}`) records the
  whole list of links whenever it changes, and `ThreadListing.pull_request`
  (field 8, `{number, state, checks}`) the latest one as last read. A watch's
  news arrives as a `Prompt` whose `from.origin` is `PullRequest` (3) and
  whose source is the thread itself. All of it is new, so older apps skip the
  event, ignore the field and show the prompt as another thread's; a server
  before it answers the request "unsupported", and the app then shows no pull
  requests.
- Events and turn outcomes are open: a build keeps an event it doesn't know as
  `Unrecognized` and skips it, so a newer server can add kinds of events.
  Every event's value is a struct, so events can also gain fields.
- Switching (agent requests 7 and 8): `OpenInTerminal(thread)` stops the
  thread's agent and starts a terminal session in the thread's project and
  folder that continues the agent's session in its own interface (`claude
  --resume`, `codex resume`, typed into the shell); it answers `Started` with
  the terminal. `FromTerminal(terminal)` answers `Started` with the thread:
  the thread the terminal was opened for (the terminal ends if the agent
  still runs in it), or a new thread that resumes the Claude Code or Codex
  session running there, which ends the terminal; when that session can't be
  told apart from another, the request fails and the terminal stays.
  `ThreadInfo.terminal` (field 6) names the terminal while it has the
  conversation, and `HandedOff` (event 18, `{terminal}`, `None` when the
  thread took it back) tells open channels of each switch. The thread refuses
  prompts and answers while a terminal has it; when that terminal ends, the
  thread takes the conversation back. Agents whose
  interface can't resume (Antigravity) are refused with `Unsupported`, and a
  thread without an agent session yet with `BadRequest`.
- Links (agent request 9): a thread may name what it works on outside it, such
  as an issue, as a `ThreadLink`, the array `[label, title, url]` (for
  example `ATUR-11`, the issue's title and its page). `StartThread.link`
  (field 8) sets it at the start; `SetLink {session, link}` answers
  `Accepted` and changes it, or removes it with `None`. `ThreadInfo.link`
  (field 7) holds it when a thread opens, and `Linked` (event 19, `{link}`,
  `None` when removed) tells open channels of each change; setting the link
  a thread has records nothing. Both new fields are optional, so older peers
  read and write the same arrays as before. A server without links answers
  `SetLink` as an unknown request.
- Origins: a thread that an automation of Atur Cloud started carries a
  `ThreadOrigin`, the array `[label, trigger, url]`: the automation's name
  (1 to 200 bytes), how it fired (`schedule`, `webhook`, `issue` or
  `manual`, the last for Run now) and, optionally, an `https://` page for it
  (up to 2048 bytes). `StartThread.origin` (field 12) sets it at the start
  and `ThreadInfo.origin` (field 11) returns it when a thread opens. It
  never changes afterwards, so there is no event and no request. With no
  origin nothing is written for the field, so older peers read and write the
  same arrays as before; an origin an older peer sent along is ignored by it.
- Images (agent request 10, reply 5): an image the agent saw or showed is the
  record `Image` (event 20, `{item, hash, size, width, height,
  thumbnail_size}`), never its bytes. `hash` is the lowercase hex SHA-256 of
  the image as the agent reported it. `Blob {session, hash, thumbnail,
  offset}` answers `Blob {offset, total, bytes}` with up to 1 MiB of the
  image, or of its thumbnail (at most 480 pixels a side), both WebP; the
  client asks again from `offset + bytes` until it has `total`. Only images
  the session's records refer to can be read; others fail with
  `SavedContentUnavailable`. A hash that isn't 64 lowercase hex digits is
  refused with `BadRequest`, in requests and in records. Older builds keep
  the event as `Unrecognized` and never send `Blob`.
- Limits: prompts up to 1 MiB and not blank; model names and agent session IDs
  up to 1024 bytes of letters, digits and `._:/@+[]-`, never starting with
  `-` (they become the agent's command-line arguments); approval IDs up to
  1024 bytes; at most 512 records per message or page, and no event text over
  256 KiB (`truncate_event_text` cuts longer text and says so). The server
  also packs messages by encoded size. A link's label is 1 to 64 bytes, its
  title up to 512 and its URL up to 2048, starting with `https://`; others are
  refused with `BadRequest`, in requests and in what a server sends; an
  origin follows the same rule with the limits above. A value a server doesn't know (agent,
  access, decision) is refused with `Unsupported`, never guessed.

## Git

`RequestBody::Git` (request 24) and `ReplyBody::Git` (reply 24) carry every
repository action; `atur-term git` sends them as JSON. Actions are numbered and
only ever added to, so an older server answers a newer action as "unsupported"
and an older app reads a newer reply as unreadable, leaving the request
correlated and the connection open.

- `UpstreamStat` (action 37, no fields) answers `UpstreamStat` (reply 21):
  `None`, or `{reference, files, additions, deletions}`, what the checked-out
  branch's commits add up to against its upstream
  (`git diff --numstat <reference>...HEAD`, so only what the branch added since
  it left that branch; binary files count as a file with no lines). `reference`
  is the branch's own upstream, else the remote's default branch. `None` for a
  detached or unborn HEAD, with no upstream and no remote default branch, or
  with histories that share no commit. It is a read, so it runs beside other
  reads. A new thread's card shows it as **Changes vs <reference>**.
- `RemoteUrl` (action 38, no fields) answers `RemoteUrl` (reply 22): `None`,
  or the URL of the `origin` remote exactly as the repository stores it
  (`git remote get-url origin`). A thread's header builds the host's
  compare page from it for **Create PR**, so no program such as `gh` runs.
  It is a read. A server before it answers "unsupported" and the app leaves
  Create PR out.

## Versions

Two builds can talk when they share a protocol version, currently V2. Only a
breaking change bumps the version. Fields and enum values have permanent numbers
that are never reused, so a build skips fields it doesn't know and shows unknown
values neutrally.

| Change | Bumps the version? |
| --- | --- |
| Add an optional field or one with a default | No |
| Add an enum value | No |
| Add a request | No. Older servers reply "unsupported" |
| Add something the server must act on | No. Add it as a new request or feature, since older servers ignore unknown fields |
| Remove something | No. Stop using it and keep its number reserved |
| Change a type or meaning, make a field required, or change screen rows or the header | Yes |

Encoded samples of each version are kept in
`crates/muxy-protocol/tests/fixtures/v<N>` and are only ever added to. CI
checks that the current build reads every sample and that the last release
reads the current ones. Saved user data must never be lost when a format
changes.
