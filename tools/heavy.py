"""Run one foreground command under a shared, per-user heavy job slot."""

import fcntl
import os
import shutil
import sys
from pathlib import Path


def main(args):
    if len(args) < 2 or args[0] != "--":
        sys.exit("usage: python3 tools/heavy.py -- COMMAND [ARG ...]")
    command = args[1:]
    if os.environ.get("CODEX_HEAVY_OWNER"):
        os.execvp(command[0], command)
    home = Path.home()
    default = home / ".local/bin/codex-heavy"
    launcher = (
        str(default) if os.access(default, os.X_OK) else shutil.which("codex-heavy")
    )
    if launcher:
        os.execv(launcher, [launcher, *args])
    # Match the external launcher's slot, including during installation/removal.
    state = home / ".local/state/codex-heavy"
    state.mkdir(mode=0o700, parents=True, exist_ok=True)
    with (state / "slot.lock").open("a") as slot:
        fcntl.flock(slot, fcntl.LOCK_EX)
        os.set_inheritable(slot.fileno(), True)
        os.environ["CODEX_HEAVY_OWNER"] = str(os.getpid())
        os.execvp(command[0], command)


if __name__ == "__main__":
    main(sys.argv[1:])
