pub(crate) const ROOT: &str = "Atur Terminal - terminal client and server management

Usage: atur-term [--host DESTINATION [--udp]] [COMMAND]

  (no command)  Open the terminal UI; Ctrl-B ? shows help
  <folder>      Open a folder as a project in the desktop app, or in the
                terminal UI without it or over SSH
  server        Start, inspect or stop the server
  project       List, add, edit or delete server projects
  session       Create terminals, send input, read output and end sessions
  worktree      List, create, register or remove Git worktree projects
  shot          Save a PNG of a terminal's current screen
  settings      Read or update server settings
  activity      Read or acknowledge agent activity
  git           Run a server Git action using JSON
  files         Run a server file action using JSON
  exec          Execute a program in a server project
  mobile        Enable access, pair, revoke and allow the screen for phones
  screen        Check or allow this Mac's permissions to share its screen
  browser       Drive browser tabs in the desktop app on this computer
  install-skills
                Install the atur-term-cli skill for AI coding agents
  stdio         Connect stdin/stdout to the server; used over SSH
  --help | --version | --build-info

Run atur-term <command> --help or atur-term help <command> for usage. Management
commands accept --json.
Commands connect directly to the server, starting it if needed, except server
status/stop, which never start it. --host uses the server on another computer
over SSH (user@host, an ssh_config alias or ssh://user@host:port); Atur Terminal must be
installed there, and directories are absolute paths on that computer.
--udp (or ATUR_TERM_UDP=1) moves the connection onto encrypted UDP once ssh has
logged in, which holds up on slow, lossy or changing networks; it falls back
to ssh when UDP does not connect. The server needs UDP ports 60001-61000 open,
or change them with ATUR_TERM_UDP_PORTS=LOW-HIGH.
ATUR_TERM_DIR selects the local profile, which also keeps the terminal UI layouts
for other computers. No desktop app is required, except by browser commands.
Tabs, panes and workspaces belong to UI clients.
Project selectors accept an exact ID, unique name or directory path.
Inside an Atur Terminal terminal, session commands default to that terminal.
Use ./NAME to open a folder named like a command.
Use -- before literal arguments that start with a dash, or before the command
of session create.";

pub(crate) const MOBILE: &str = "Usage: atur-term mobile [action]
  (no action)               Mobile access status and paired devices
  enable [--port N]         Let phones connect; --port changes the port (7419)
  disable                   Turn mobile access off
  pair [--address HOST]...  Show a pairing code and wait for the phone
  revoke <device>           Revoke a device by the start of its ID or its exact name
  screen <device> on|off    Let a phone view and control this computer's screen

Pairing codes list the server's own addresses. --address puts a DNS name or
IPv4 address first, for a server that phones reach by another name, such as a
cloud server's public name. Repeat it for more, up to 8 addresses in all.";
pub(crate) const SCREEN: &str = "Usage: atur-term screen [action]
  (no action) | status      Whether this Mac lets Atur Terminal share its screen and use its
                            mouse and keyboard
  permission                Show the permission prompts on this Mac and wait until they are
                            allowed (up to 2 minutes; Ctrl-C stops waiting)

Sharing a Mac's screen is done by a small program inside the Atur Terminal app, named
Atur Terminal Screen in System Settings. macOS asks for two permissions, once, for that
program: Screen & System Audio Recording, and Accessibility. In each prompt click Open
System Settings and turn the program on. macOS may offer to quit and reopen it; choose
Later or Quit & Reopen, nothing else is needed. Without Accessibility the screen can
be viewed but not controlled.
The command exits with 0 only when both are allowed. It works on this Mac only; on
other computers it does nothing.";
pub(crate) const BROWSER: &str = "Usage: atur-term browser <action>
  open [url] [--split] [--project PROJECT] [--worktree WORKTREE]
       [--profile PROFILE]          Open a tab and print its ID
  list [--project PROJECT] [--worktree WORKTREE] [--json]
  navigate <tab-id> <url>
  read <tab-id> [--json]            Title, URL and page text
  close <tab-id>
  reload|back|forward <tab-id>
  screenshot <tab-id>               Print the page as a base64 PNG
  eval <tab-id> <javascript>        Print the result as JSON
  click|hover|scroll-into-view|check|uncheck <tab-id> <selector>
  fill <tab-id> <selector> <text>
  type <tab-id> <selector> <text> [--submit]
  press <tab-id> <key> [selector]
  select <tab-id> <selector> <value>
  is <tab-id> visible|hidden|enabled|disabled|checked <selector>
  get-text|get-value|get-count <tab-id> <selector>
  get-attribute <tab-id> <selector> <attribute>
  get-html <tab-id> [selector]
  find <tab-id> role|text|label|placeholder|testid <value>
  snapshot <tab-id> [selector]      Interactive elements, each with a selector
  wait <tab-id> [--selector SELECTOR] [--text TEXT] [--url-contains TEXT]
       [--function JAVASCRIPT] [--timeout-ms N]
  wait-for <tab-id> <selector> [ms]
  wait-for-navigation <tab-id> [ms | --timeout-ms N]
  storage get <tab-id> <key> [local|session]
  storage set <tab-id> <key> <value> [local|session]
  storage clear <tab-id> [local|session]
  cookies get <tab-id> [url]
  cookies set <tab-id> <name> <value> <domain> [--path PATH] [--secure]
              [--http-only] [--expires UNIX-SECONDS]
  cookies delete <tab-id> <name> [domain]
  cookies clear <tab-id>

Options for every action: --engine builtin|helium|chromium|chrome drives your own
browser over its loopback debugging port instead of the built-in one (also
ATUR_TERM_BROWSER_ENGINE or Settings > Browser); --any-tab also drives tabs agents
didn't open; --restart-browser restarts a running browser that has no debugging
port, with your tabs restored (never done without --restart-browser or a y).
Browser commands talk to the Atur Terminal desktop app on this computer, not to the
server, so they don't take --host. Open starts the app if it isn't running.
Tabs open in the current project, or the one named by --project and
--worktree; --split opens the tab beside the current pane instead.
Use the tab ID that open or list prints. Page actions print their result as
JSON. Waits give up after --timeout-ms or ms (default 5000, 10000 for
wait-for-navigation; maximum 60000).
ATUR_TERM_CLI_TIMEOUT sets how many seconds the app has to answer (default 10).
Text list columns: tab-id, title, url, profile, active (tab-separated).";
pub(crate) const INSTALL_SKILLS: &str = "Usage: atur-term install-skills [--dir DIR]...
Installs the atur-term-cli skill, which teaches AI coding agents to use this command,
into each agent folder that exists: ~/.claude/skills, ~/.codex/skills and
~/.agents/skills. --dir adds another skills folder; repeat it for more.
An installed copy, including one left by an older release, is replaced.";
pub(crate) const MCP: &str = "Usage: atur-term mcp
Serves Atur's tools (list, read, start, delegate to and wait for threads) to
the agent of an agent thread, over the Model Context Protocol on standard
input and output. The server starts it for its threads; it does not run by
hand.";
pub(crate) const SHOT: &str = "Usage: atur-term shot [session] [--output FILE|-] [--saved] [--json]
Saves a PNG of the terminal's current screen, so an agent that can read images
sees colors, layout and TUI state that read-screen text loses. The session ID
defaults to the terminal this command runs in. FILE defaults to
atur-shot-<id>.png in the current directory, on the computer running this
command even with --host; - writes the PNG to standard output. --saved draws the
last checkpoint, which also works after the session ended.
Prints the file's absolute path; --json adds the session ID and pixel size. The
cursor is outlined. Text uses a built-in 8x16 font: characters it lacks, and
wide ones, appear as hollow boxes; graphics images are not drawn.";
pub(crate) const SERVER: &str = "Usage: atur-term server start|status|stop [--json]
  stop [--force]  Stop only if idle; --force ends all running terminals.";
pub(crate) const PROJECT: &str = "Usage: atur-term project <action> [--json]
  list
  add <directory> [--name NAME] [--create] [--reuse]
  rename <project> <name>
  set-color <project> <#RRGGBB>
  set-icon <project> [icon]        Omit icon to clear it
  delete <project> --yes          Ends its terminals and deletes child projects;
                                 files and worktree folders stay on disk

Add creates a distinct project even when its directory is already registered;
--reuse prints the existing one instead. --create makes the directory first.
Text list columns: id, name, directory (tab-separated).";
pub(crate) const SESSION: &str = "Usage: atur-term session <action> [--json]
  list [--project PROJECT] [--all]  Live sessions; --all includes saved/ended ones
  create [project] [--directory PATH] [--cols N] [--rows N] [-- COMMAND...]
  send [id] <text>                 Send literal text without pressing Return
  send-keys [id] <key>             Enter, Tab, Escape, Backspace, Ctrl+C/D/Z
  read-screen [id] [--lines N] [--saved]
  shot [id] [--output FILE|-] [--saved]
  history [id] [--before CURSOR] [--limit N] [--saved]
  search [id] <text> [--ignore-case] [--before CURSOR] [--limit N] [--saved]
  wait [id] --text TEXT [--ignore-case] | --exit [--timeout-ms N]
  end [id] --yes                   End the process, keeping saved output
  discard [id] --yes               End the process and delete saved output

Create prints the new session ID and types COMMAND into it, then Return.
COMMAND words are joined with spaces without shell quoting; quote the whole
command to preserve its quotes and shell syntax.
Sessions outlive this command; the apps list them under Existing Terminals.
Inside an Atur Terminal terminal, the ID defaults to that terminal and the project to its
project. Wait prints the first visible line containing TEXT, or how the session
ended; it fails after the timeout (default 30000ms, maximum 3600000ms).
Use exec in COMMAND when --exit should wait for that program to finish.
Input/output commands briefly attach to a live terminal; --saved reads its last
checkpoint instead and also works after it ends. They never close UI panes.
Ended sessions and their saved output are automatically removed after 7 days.
Read-screen returns the last N visible rows (default 50), not scrollback.
Shot draws the visible screen as a PNG (same as atur-term shot).
History/search return one page as JSON, with next for --before; 0 starts paging.
Text list columns: id, project-id, status, attached, directory.
JSON session IDs and pagination cursors are strings to preserve all 64 bits.";
pub(crate) const WORKTREE: &str = "Usage: atur-term worktree <action> [--json]
  list <project>
  create <project> <name> [--branch NAME] [--base REF | --existing]
         [--directory PATH] [--hooks]
  checkout-pr <project> <number> [--name NAME] [--directory PATH] [--hooks]
  register <project> <directory>
  remove <worktree-project> --yes [--force] [--hooks]

Create makes a new branch named after the worktree from HEAD; --existing checks
out a branch that exists. The directory defaults to the worktree location in
Settings. --hooks runs the setup or teardown commands from .atur-terminal/worktree.json
and the per-machine worktree.json, printing each one; without it none run.
Remove deletes the worktree directory and its project, ending its terminals,
and refuses uncommitted changes unless --force is given.
Text list columns: project-id, branch, directory (tab-separated).";
const SETTINGS: &str = "Usage: atur-term settings get [--json]
       atur-term settings set <key> <value> [--json]
Keys: default-shell (absolute path or 'default'), history-budget-bytes (integer),
      shell-integration (true/false). Get returns JSON; paths are UTF-8 strings.";
const ACTIVITY: &str = "Usage: atur-term activity list [--json]
       atur-term activity ack <event-id>... [--json]
Text list columns: session-id, project-id, provider, state, event-id, event
(tab-separated), one row per session. JSON returns the server's activity
snapshot, with session/event IDs as strings.";
const GIT: &str = "Usage: atur-term git <project> <action-json> [--json]
Examples: atur-term git Home '\"Summary\"'
          atur-term git MyProject '{\"Log\":{\"max_count\":20,\"skip\":0}}'
Uses the protocol GitAction JSON shape and returns GitReply JSON.
Actions can modify the repository. Watch is unavailable on a one-shot client.
Protocol ServerPath values are byte arrays, not strings.";
const FILES: &str = "Usage: atur-term files <project> <action-json> [--json]
Examples: atur-term files MyProject '{\"List\":[]}'
          atur-term files MyProject '{\"Read\":[82,69,65,68,77,69,46,109,100]}'
Uses the protocol FilesAction JSON shape and returns FilesReply JSON.
Paths are project-relative byte arrays. Actions can write or delete files.
Watch/unwatch are unavailable on a one-shot client.";
const EXEC: &str =
    "Usage: atur-term exec <project> [--json] [--timeout-ms N] -- <program> [args...]
Runs through the server in the project's directory, without a shell.
For shell syntax, explicitly use /bin/sh -c '...'. Timeout defaults to 30000ms
(maximum 300000ms). Text mode forwards stdout/stderr. JSON mode returns the
complete result. A failed, timed-out, cancelled or truncated run exits nonzero.";

pub(crate) fn topic(group: &str) -> Option<&'static str> {
    Some(match group {
        "server" => SERVER,
        "project" => PROJECT,
        "session" => SESSION,
        "shot" => SHOT,
        "worktree" => WORKTREE,
        "settings" => SETTINGS,
        "activity" => ACTIVITY,
        "git" => GIT,
        "files" => FILES,
        "exec" => EXEC,
        "mobile" => MOBILE,
        "screen" => SCREEN,
        "install-skills" => INSTALL_SKILLS,
        "browser" => BROWSER,
        "mcp" => MCP,
        _ => return None,
    })
}
