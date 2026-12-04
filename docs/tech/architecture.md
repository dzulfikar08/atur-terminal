# Architecture

The processes, the crates, and how data moves between them.

## Processes

```mermaid
flowchart LR
    DESKTOP["Desktop app"] <-->|"Unix socket"| LOCAL
    TUI["atur-term terminal UI"] <-->|"Unix socket"| LOCAL
    DESKTOP <-->|"SSH or UDP · atur-term stdio<br/>from another computer"| LOCAL
    TUI <-->|"SSH or UDP · atur-term stdio<br/>from another computer"| LOCAL
    PHONE["Phone app"] <-->|"TLS · after pairing"| NETWORK
    PHONE <-->|"SSH · atur-term stdio"| LOCAL
    subgraph SERVER["atur-term-server · one per profile"]
        LOCAL["Local listener"]
        NETWORK["Network listener · opt-in"]
        CONNECTION["Client connections"]
        CATALOG["Projects"]
        S1["Session thread"]
        S2["Session thread"]
        LOCAL --> CONNECTION
        NETWORK --> CONNECTION
        CONNECTION <--> CATALOG
        CONNECTION <--> S1
        CONNECTION <--> S2
    end
```

- The desktop app ships the `atur-term` and `atur-term-server` executables, which are
  also released on their own. Either app starts the server if it isn't running.
- A server entry with `main = true` replaces this computer's: the desktop app then
  starts no local worker, never starts the local server, reads that server's
  catalog without waiting for a local one, and lists its Home in place of the
  local Home (`AppState::main_home`). See
  [Remote Servers](../features/remote-servers.md#using-another-computers-server-only).
- The server keeps projects and which sessions belong to them. Apps keep tabs,
  panes, order, and workspaces.
- The desktop app keeps a connection per server: this computer's, and one per
  remote device. A second connection to each carries extension work and remote
  file transfers, so they never wait behind terminal traffic.
- Apps never include server code. They only speak the [protocol](./protocol.md).
- To another computer, ssh starts `atur-term stdio`, whose stdin and stdout carry
  the protocol. With UDP on, the bridge also offers a port and a secret, and the
  protocol moves to encrypted UDP while the server and its sessions stay as they
  are. See [UDP transport](./udp-transport.md).

## Saved layout and window view

The desktop app saves two kinds of file in the profile:

| File | Holds | Shared by |
| --- | --- | --- |
| `desktop-state.json` | The layout: projects, tabs, panes, splits, tab groups, workspaces, and what the app keeps per server. | Every window of the profile |
| `desktop-state.view.json` | One window's view: the project and tab it shows, the focused pane, zoomed panes, the tab each tab group shows, and the window's bounds. | That window. Another window uses `desktop-state.view-<name>.json`. |

- A view only refers to the layout. If another window closed a tab or pane
  the view names, loading drops that reference and the window shows the first
  tab, or the pane next to the closed one. A missing or unreadable view file
  is not an error; the window starts on the first tab of Home.
- Saving writes a file only when its content changes. Moving focus, zooming,
  selecting a tab, or moving the window never rewrites the layout file, so a
  window that only did that can't undo another window's layout change.
- `store::sync_window` adopts a layout another window saved and keeps the
  caller's view. The desktop app runs one window per profile today, and
  doesn't call it.
- Version 4 of `desktop-state.json` has no `window`. Earlier versions, and
  files a backup restore writes, still hold one. Loading uses that window once
  and the next save moves it into the view file. Older releases can't read
  version 4, so that first save keeps the file it replaces as
  `desktop-state.v3.json`, unless that file already exists. **To roll back to
  2.2.0-12 or earlier, quit the app and rename `desktop-state.v3.json` to
  `desktop-state.json`.** Changes made since the upgrade are lost, and the
  `desktop-state.view*.json` files can stay or be deleted.
- Backups carry the layout with the window of the computer that made them, as
  before; view files aren't part of a backup.

## Crates

```mermaid
flowchart TB
    APP["atur-terminal"] --> UI["muxy-ui"]
    APP --> APPCORE["atur-terminal-core"]
    APP --> CLIENT["muxy-client"]
    CLI["muxy-cli"] --> APPCORE
    CLI --> CLIENT
    MOBILE["atur-mobile"] --> CLIENT
    CLIENT --> PROTOCOL["muxy-protocol"]
    APPCORE --> PROTOCOL
    SERVER["atur-term-server"] --> TERMINAL["muxy-terminal"]
    SERVER --> PROTOCOL
    TERMINAL --> PROTOCOL
```

| Crate | Role |
| --- | --- |
| `atur-terminal` | The desktop app. |
| `muxy-ui` | Reusable GPUI components and native web views. No app state. |
| `atur-terminal-core` | The app model without UI, shared by desktop and terminal UI: layouts, workspaces, settings, extensions. |
| `muxy-cli` | The `atur-term` command: CLI and terminal UI. |
| `muxy-client` | Connects to a server, starting a local one if needed. |
| `atur-mobile` | The client library for phones, with Swift and Kotlin bindings. |
| `muxy-protocol` | Messages, encoding, screen types, and transports. |
| `atur-term-server` | The server: projects, sessions, history, Git, files, and mobile access. |
| `muxy-terminal` | Wraps the Ghostty terminal and the PTY. |
| `muxy-core` | Shared basics, such as folders, locks, the shortcut catalog, and the app language. |
| `atur-agent` | Drives coding agents through their structured protocols. See [agent threads](./agent-threads.md). |
| `atur-thread-store` | Keeps an agent thread's records on disk: a live log for the running turn, zstd chunks once it ends. See [agent threads](./agent-threads.md#storage). |
| `atur-blob-store` | Keeps the images of agent threads once each by hash, as WebP with a thumbnail, behind a backend trait. See [agent threads](./agent-threads.md#images). |

## Typing a key

```mermaid
sequenceDiagram
    participant App
    participant Connection as Server connection
    participant Session as Session thread
    participant Shell
    App->>Connection: Input
    Connection->>Session: Forward right away
    Session->>Shell: Write to the PTY
    Shell-->>Session: Output
    Note over Session: At once, or at the next 16 ms tick after a recent frame
    Session-->>Connection: Rows that changed
    Connection-->>App: Screen frame
    App->>Connection: Ack, ready for the next frame
```

## Inside a session

```mermaid
flowchart LR
    PTY["PTY"] -->|"output"| READER["PTY reader thread"]
    READER --> OWNER["Session thread<br/>owns the Ghostty terminal"]
    REQUESTS["Input · resize · attach"] --> OWNER
    OWNER -->|"input"| PTY
    OWNER -->|"changed rows"| OUTBOX["Outbox of each attached app"]
    OWNER -->|"checkpoints"| DISK["Saved screen and history"]
```

- One thread owns each terminal for its whole life. The Ghostty terminal isn't
  thread-safe, so everything else sends that thread messages.
- A separate thread only reads the PTY and forwards bytes. Chatty programs
  produce many tiny reads.
- Every tick, if anything changed, the session sends the changed rows and the
  cursor. If nothing changed, nothing is sent.
- When output goes quiet after a burst, history is compressed.
- A background writer saves the screen and history, so they survive the program
  and the server. Saving walks every retained row on the session thread, so a
  session saves two seconds after its output goes quiet, and at most every 30
  seconds while output never pauses. It also saves when the program exits, the
  server stops or the screen is cleared. Sessions whose saves are slow wait
  longer, keeping saves under 1% of the session thread.

## Inside a connection

```mermaid
flowchart LR
    READ["Reader"] -->|"input, acks, pings"| FAST["Handled right away"]
    READ -->|"everything else"| WORKER["Ordered background worker"]
    OUTBOX["Outbox<br/>control messages first<br/>one merged frame per session"] --> WRITE["Writer"]
```

- Each app has its own connection and outbox, so a slow app never slows a fast
  one.
- The reader never waits on disk or on starting processes.
- Screen updates merge: a newer frame folds into the one not yet sent, which
  goes out once the app acknowledges the previous one.
- Replies and other control messages never wait behind screen data.

## Drawing in the app

- For each visible terminal, the app keeps the screen rows as styled runs, plus
  any history it has fetched.
- It repaints a pane only when a frame arrives or the view changes: one text
  line per row and one rectangle per color run.
- Hidden terminal panes detach but keep their last screen and scroll position
  in memory, and the server still counts them as showing their session. They
  attach again when shown, displaying cached content first, even while offline.
- The UI is built from `muxy-ui` components. Every app shortcut comes from one
  catalog, resolved through the keymap. Terminal preferences and key
  bindings live in `terminal.toml`, and the Quick Terminal's global shortcut is its own setting.

## Extensions and web views

- Web views are native WebKit views and stay alive while hidden. They have no
  terminal or server state.
- The app loads extensions, enforces their permissions, and asks before
  sensitive actions. Their scripts run in JavaScriptCore on their own threads.
- File, Git, and process work goes through the server. Extension web requests
  run in the app and can't reach the local machine or private networks.
- Marketplace packages are verified before they are installed: the sha256 must
  match and the Ed25519 signature over the archive must verify against the
  public key built into the app.
- Language packs are resource-only bundles. The app reads their catalogs, checks
  that each translation keeps its key's placeholders, and runs nothing from them.

## The browser

- Browser panes embed [polybrowser](https://github.com/saeedvaziry/polybrowser),
  which wraps the system WebKit view and keeps profiles and history.
- A page sits in the same native host as extension web views, so it hides under
  app content and shares the keyboard with Atur Terminal's shortcuts.
- The server knows nothing about browsers. `atur-term browser` reaches the desktop
  app over its own socket in the profile folder, `app.sock`, which only this
  user can open. One JSON request gets one JSON reply.

## AI activity

- Each session thread checks the running program, the title, and the screen
  against built-in rules to find agents and their state.
- Apps get agent status from the server. They never read terminal output
  themselves.
- One desktop app delivers system notifications, so alerts are never doubled.

## Updates

- If the new app speaks the running server's protocol version, the server keeps
  running and is replaced once no terminals are left.
- Otherwise the update waits for every terminal to end, or ends them after the
  user confirms.
- The old app bundle is kept until its server exits.
- Linux user installs switch one symlink between complete version directories.
  Runtime leases keep old helpers available while apps, CLIs or servers use
  them; one previous version is also retained for rollback. Download checksums,
  package manifests and all three executable build identities are verified
  before activation. Package-manager paths are never replaced by this updater.
