# AI Agents

Atur Terminal recognizes AI coding agents running in its terminals and shows whether
each one is working, waiting for you, or done. It needs no setup, hooks, or
plugins, and works while no app is open.

## Supported agents

Antigravity, Claude Code, Codex, Copilot, Cursor, Droid, Grok, Kiro, Oh My Pi,
OpenCode, Pi, and Xal.

The server spots them from the running program and what's on screen.
Recognition is best effort.

Oh My Pi detection reads its OSC terminal-title run state: a spinner while
working, `!` when waiting, and `>` when idle. It also recognizes optional OSC
progress reports, `⎋` working messages, and the older `Working… [esc]` spinner.
In `omp --print` sessions, a final non-empty
`Working...` line signals work; once output follows it, that progress line
no longer keeps the session busy. Detection uses terminal escape sequences
and screen text, so disabling or customizing these signals can affect recognition.

For foreground `omp` and `oh-my-pi` processes, automatic terminal titles omit
the leading `π ` prefix. The provider icon remains visible, and custom tab
titles are unchanged.

## States

| State | Meaning |
| --- | --- |
| Working | The agent is busy. |
| Waiting | The agent needs your input. |
| Idle | The agent is done or not doing anything. |

Tabs, worktrees, and projects show the agent's icon and state. When several
agents run, "waiting" wins.

## Going back in an agent thread

In an [agent thread](../tech/agent-threads.md#going-back-edit-revert-and-fork)
(Claude Code, Z.ai and Codex), hovering over one of your messages shows:

- **Edit from here**: puts the message back in the message box. Sending it
  takes the conversation back to just before that message and sends your
  edit from there; the messages after it are hidden, not deleted. You can
  also tick **Also restore my files to before this message**.
- **Revert to here**: asks "Restore files to before this message? Your current
  files are saved first." **Restore** puts the files back as they were before
  that message and takes the conversation back too; **Go back, keep my files**
  only takes the conversation back.

Under the last reply of a finished turn, **Fork from here** starts a new
thread that continues from that reply. The original thread stays as it is.
Both threads work in the same folder, so they share its files: a fork does
not copy them.

Restoring files needs the thread's folder to be a Git checkout that is not
too big to save quickly. Atur saves the files before every turn without
touching your branch, index or stash, and saves how they are right before a
restore; the safety copy is named in the thread
(`refs/atur/threads/…/before-revert-…`). Deleting a thread deletes its saved
copies. The buttons are hidden while the agent works, for agents that can't do
it (Antigravity) and for messages Atur has no safe way back to (for example a
conversation a terminal also added to).

## Notifications

The desktop app sends a macOS notification when an agent needs your attention
or finishes working.

- No notification is shown for the pane you are looking at, or for detached
  terminals.
- Looking at the terminal clears the alert in every app.
- Clicking a notification jumps to its pane.
- Only one app notifies, so alerts are never doubled.
- Turn notifications off in **System Settings → Notifications → Atur Terminal**.

Alerts live in memory on the server, at most one per terminal. Restarting the
server clears them.

## Agents panel

`Cmd+Opt+A` shows the agents panel, focuses it, and hides it once it has
focus. Use the arrow keys and Return to open a row.

- It sits at the bottom of the expanded sidebar; drag its top edge to make it
  taller or shorter. With the sidebar collapsed it
  opens as a popup that closes when you click elsewhere. Once you have shown
  the panel, the collapsed sidebar keeps a button for it until you hide it.
- **Move to Right** docks it in the right panel, even when the left sidebar is
  collapsed. Drag its left edge to resize it; Atur Terminal remembers the side and width.
  It shares this area with extension panels and the panel-mode composer: opening
  one replaces the other. Use `Cmd+Opt+A` to bring Agents back. **Move to Left
  Sidebar** returns it to the sidebar.
- **Detach** floats it over the workspace. Drag its header to move it and its
  edges or corner to resize it; Atur Terminal remembers where. **Reattach to Sidebar** or
  **Reattach to Right Panel** docks it on its last side. The other side's move
  button is also available while floating.
- **Settings → Appearance → Agents panel rows** lists each agent, grouped as
  needs input, completed, working, and idle (most urgent first), where Return
  opens its pane; or
  each project and worktree running agents, with counts, where Return opens
  the worktree.
- The pin button on a row keeps it at the top under **Pinned**, whatever its
  status. Click a status heading to fold that section to its heading and count;
  click again to unfold. Pins and folds last until you quit.

## Agents Focused sidebar

Choose **Agents Focused** from the sidebar layout menu to list only the tabs
that run an agent.

## From a shell and extensions

- `atur-term activity list --json` prints agent status and unread alerts as JSON.
  `atur-term activity ack <event-id>` clears alerts.
- Extensions get the `agent.status` event and `atur-term.agents.list()`. See
  [Events](../extensions/events.md).
