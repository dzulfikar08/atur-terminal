#!/usr/bin/env python3
"""Exercise desktop/TUI coexistence against an isolated local runtime."""

import os
from pathlib import Path
import shlex
import shutil
import signal
import subprocess
import tempfile
import time


def remove(directory):
    """Programs the stopped server started may still write for a moment."""
    for _ in range(50):
        shutil.rmtree(directory, ignore_errors=True)
        if not directory.exists():
            return
        time.sleep(0.1)


def main():
    root = Path(__file__).resolve().parent.parent
    binary = root / "target/debug/atur-term"
    server = binary.with_name("atur-term-server")
    profile = Path(tempfile.mkdtemp(prefix="atur-tui-desktop-", dir="/tmp"))
    try:
        home = profile / "home"
        home.mkdir()
        (home / ".zshrc").write_text("PS1='tui-desktop> '\nRPS1=''\n")
        (profile / "server.toml").write_text('default_shell = "/bin/zsh"\n')
        wrapper = profile / "server-wrapper.sh"
        # Only the system's programs: agents found on the user's PATH would write to
        # the profile's home after the server ended.
        wrapper.write_text(
            '#!/bin/sh\nexport PATH=/usr/bin:/bin:/usr/sbin:/sbin\nprintf "%s\\n" "$$" > "$ATUR_TERM_DIR/server.pid"\n'
            f'exec {shlex.quote(str(server))} "$@"\n'
        )
        wrapper.chmod(0o700)
        env = {
            **os.environ,
            "CARGO_HOME": os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")),
            "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")),
            "ATUR_TERM_DIR": str(profile),
            "HOME": str(home),
            "ZDOTDIR": str(home),
            "SHELL": "/bin/zsh",
            "ATUR_TERM_TEST_TUI": str(binary),
            "ATUR_TERM_SERVER_BIN": str(wrapper),
        }
        build = subprocess.run(
            ["cargo", "test", "--locked", "-p", "muxy-app", "--no-run"],
            cwd=root, env=env, check=False,
        ).returncode
        if build:
            return build
        try:
            return subprocess.run(
                ["cargo", "test", "--locked", "-p", "muxy-app",
                 "nested_tui_and_desktop_share_a_session_with_independent_layouts",
                 "--", "--ignored", "--nocapture"],
                cwd=root, env=env, timeout=180, check=False,
            ).returncode
        finally:
            record = profile / "server.pid"
            if record.exists():
                pid = int(record.read_text())
                command = subprocess.run(
                    ["ps", "-p", str(pid), "-o", "command="],
                    capture_output=True, text=True, check=False,
                ).stdout
                if str(server) in command and str(profile) in command:
                    try:
                        os.kill(pid, signal.SIGTERM)
                    except ProcessLookupError:
                        pass
    finally:
        remove(profile)


if __name__ == "__main__":
    raise SystemExit(main())
