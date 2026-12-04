# Technical design

How the [product](../product/README.md) is built.

```mermaid
flowchart LR
    subgraph APPS["Apps · one shared client library"]
        DESKTOP["atur-terminal<br/>desktop · Rust + GPUI"]
        TUI["atur-term<br/>CLI and terminal UI · Ratatui"]
        PHONE["Phone apps<br/>atur-mobile SDK"]
    end
    SERVER["atur-term-server<br/>Ghostty terminals · history · projects"]
    REMOTE["atur-term-server<br/>on another computer"]
    DESKTOP <-->|"Unix socket"| SERVER
    TUI <-->|"Unix socket"| SERVER
    DESKTOP <-->|"SSH · atur-term stdio<br/>or UDP after SSH starts it"| REMOTE
    TUI <-->|"SSH · atur-term stdio<br/>or UDP after SSH starts it"| REMOTE
    PHONE <-->|"TLS"| SERVER
    PHONE <-->|"SSH · atur-term stdio"| REMOTE
```

The big ideas:

1. **The server owns the terminals.** Each session is a Ghostty terminal on the
   server, with its history. Apps never parse terminal output. They receive rows
   of styled text and draw them.
2. **Only changes are sent.** About 60 times a second the server sends the rows
   that changed. A slow app gets one merged update, never a backlog.
3. **One client library.** The desktop app, the terminal UI, and the phone apps
   all use the same Rust client and protocol.
4. **The protocol only grows.** New fields and messages don't break older
   builds.

## Read next

1. [Architecture](./architecture.md): processes, crates, and how a keystroke
   travels.
2. [Protocol](./protocol.md): how apps and the server talk, and the
   compatibility rules.
3. [Mobile](./mobile.md): how phones pair and connect.
4. [UDP transport](./udp-transport.md): the mosh-style connection for slow and
   unreliable networks, and how it was measured.
5. [herdr backend](./herdr-backend.md): running terminals in a herdr server so they outlive the Atur Terminal server.
6. [Agent threads](./agent-threads.md): driving Claude Code, Z.ai, Codex and
   ACP agents through their protocols instead of a terminal.
7. [Decisions](./decisions.md): the key choices and why they were made.
8. [Constraints](./constraints.md): supported platforms and hard-won lessons.
