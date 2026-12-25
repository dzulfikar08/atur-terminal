# Git

For Git projects, the status bar shows the branch, the changes, and pull
request state. Commits and pull requests are written by an AI command-line
tool you already have.

## Branch and changes

- **Branch:** switch, create, or delete branches.
- **Changes:** see changed files with line counts. Stage, unstage, or discard
  them, one at a time or all at once.

## New thread screen

A new [agent thread](../tech/agent-threads.md) shows the project's repository
under its message box and in its project card, where you can:

- pick **Current checkout** or **New worktree**: the thread then starts in a new
  worktree on a new branch named after your first message;
- pick or create a **branch**. Switching asks first when there are uncommitted
  changes, which come with you. For a new worktree the picker chooses the
  branch it starts from;
- see what the branch adds against its upstream (**Changes vs origin/main**)
  beside the uncommitted changes;
- **Commit & push** from the card: type a message, then Commit, Commit & push
  or Push. Push never forces, sets the upstream on the first push, and Git's
  errors show in the card;
- **Open in** an editor or the file manager (VS Code and Cursor also open a
  project on a server you reach over SSH), remembering your last choice.

## Thread header

A started thread's header has the same tools, at the right of its title:

- **Rename:** double-click the title (or **Rename** in the `…` menu), type, and
  press Enter; Escape cancels. A title you set stays: the agent no longer
  renames the thread.
- the current **branch**, which opens the branch picker while the agent is
  idle (it is plain text while the agent works);
- **Open in** an editor or the file manager for the thread's folder (its
  worktree, when it has one);
- **Git**: Commit, Commit & push, Push and **Create PR**, which opens GitHub's
  or GitLab's page for a pull request of the branch in your browser (hidden
  for other hosts; no `gh` needed);
- the diff panel, with the number of changed files;
- the thread's **pull requests**: the one its branch has, those its agent
  created, and any you or the agent linked, each a chip with its number,
  state and checks. A click shows its checks (each opens its page), reviews
  and conflicts, with **Open on GitHub**, **Watch**, and **Merge** by the
  methods the repository allows; Merge asks first and merges only the commit
  you saw. Watching wakes the agent when checks fail or pass, a review or
  comment arrives, a conflict appears, or the pull request is merged or
  closed. This needs `gh`, signed in, on the thread's server.

On a narrow window the less important items move into the `…` menu.

## Commit and push

**Commit** asks the AI for a commit message, then commits. Before it starts,
pick the AI tool, whether to include unstaged changes or only what's staged,
and whether to push. Atur Terminal remembers these choices for next time. You can also
add one-off instructions for the AI.

## Create a pull request

**Create PR** creates a new branch, commits your changes, pushes, and opens a
pull request with an AI-written title and description. It follows the
repository's pull request template when there is one. It needs uncommitted
changes and a GitHub remote named `origin`.

Nothing is pushed when that would put commits on the default branch or the
pull request's base: on the default branch itself, on a detached HEAD, or
from a branch that pushes to one of them. Make a branch first.

When the branch has a pull request, the status bar shows its number, state,
and checks. From there you can merge (merge commit, squash, or rebase), update
it from its base branch, close it, or open it on GitHub. In a worktree, you can
also remove the worktree after merging: Atur Terminal asks first, then switches to the
primary checkout.

Pull request features need the [`gh`](https://cli.github.com) CLI, installed and
signed in on the project's server.

The thread header's pull request link opens the compare page on `github.com`,
`gitlab.com`, and on hosts whose name starts with `github.` or `gitlab.`
(enterprise installs). The match is by host prefix, so a remote such as
`github.com.example.net` is treated as GitHub too; the remote is your own
configuration, so Atur Terminal doesn't second-guess it.

## AI tools

Atur Terminal uses the first installed of: Claude Code (`claude`), Codex (`codex`),
OpenCode (`opencode`), GitHub Copilot (`copilot`), Cursor (`cursor-agent`),
Droid (`droid`), Grok (`grok`), Kiro CLI (`kiro-cli`), Pi (`pi`), Xal (`xal`),
Antigravity (`agy`), and Oh My Pi (`omp`).

In **Settings → AI**, pick the tool for commits and for pull requests, and edit
their prompts. A project can have its own pull request prompt, set from the
**Create PR** menu.

- Sign in to the tool in a terminal first. Atur Terminal runs it without prompts.
- The tool runs on this Mac, in the project folder. For a
  [remote project](remote-servers.md), the same folder must exist here.
- Atur Terminal itself always does the staging, committing, pushing, and pull request.
  The AI only writes the text.
