"""Decky host adapter for the CLI's JSON contract; no shell or service credentials here."""

from __future__ import annotations

import asyncio
import base64
import json
import os
from pathlib import Path
import shutil
import tempfile

import decky  # supplied by Decky Loader

# A command that prints nothing and moves no bytes for this long is stopped (seconds).
STALL_TIMEOUT = 60
# Commands that can move saves may run longer while they still move bytes, up to this (seconds).
TRANSFER_CEILING = 4 * 3600
TRANSFER_COMMANDS = {"pull", "restore", "answer", "mirror-sync"}
# `setup --finish` waits for the person to sign in on a phone (Google polls until the code
# expires, about 30 minutes), so it moves almost no bytes and is stopped only past this (seconds).
SIGN_IN_CEILING = 31 * 60
# The longest Dropbox sign-in code passed on (src/panel.rs MAX_CODE).
MAX_CODE = 512
PROGRESS_POLL = 1.0
PLUGIN_DIR = Path(__file__).resolve().parent
# The allowlist: every command the panel sends, with its positionals and flags, exactly as
# src/panel.rs `fields_of` (and `check_setup`) allow them. Anything else is refused before a
# process starts: no push, which, manifest, saves-dir, resolve or root (K10).
API_COMMANDS = {
    "status": (("game",), ("slot",)),
    "history": (("game",), ("slot",)),
    "restore": (("game", "entry"), ("slot",)),
    "pull": (("game",), ("anyway", "slot")),
    "answer": (("game", "answer"), ("slot",)),
    "where": ((), ()),
    "setup": ((), ("service", "no-browser", "finish")),
    "steam-games": ((), ("refresh",)),
    "install-wrap": (("app-ids",), ("remove",)),
    "launch-option": (("appid",), ("remove", "current")),
    "mirror-status": ((), ()),
    "mirror-sync": ((), ()),
}
# The panel's mirror commands (X9) run a two-word `save-relay mirror ...` command.
MIRROR_COMMANDS = {
    "mirror-status": ["mirror", "status"],
    "mirror-sync": ["mirror", "sync"],
}
# Not a panel command: only Plugin.picture runs it, with an output path the plugin owns.
PICTURE_FIELDS = (("game", "entry"), ())
SWITCHES = {"anyway", "finish", "no-browser", "refresh", "remove"}
SETUP_SERVICES = {"gdrive", "dropbox"}
MAX_APP_ID = 4294967295
WINDOWS_RESERVED = {"con", "prn", "aux", "nul"}


def failure(command, code, message):
    return json.dumps(
        {"ok": False, "command": command, "error": {"code": code, "message": message}}
    )


def sign_in_code(command, args):
    """Mirror panel::api_call: a Dropbox `setup` with `finish` takes the typed `code`, which goes
    to standard input (one line), never into the arguments. Returns (args without it, stdin)."""
    if (
        command == "setup"
        and args.get("service") == "dropbox"
        and args.get("finish") is True
        and "code" not in args
    ):
        raise ValueError("finishing a Dropbox sign-in needs the code Dropbox shows")
    if command != "setup" or "code" not in args:
        # Commands without a typed code have empty standard input.
        return args, None
    rest = {key: value for key, value in args.items() if key != "code"}
    code = args["code"]
    if (
        rest.get("finish") is not True
        or rest.get("service") != "dropbox"
        or rest.get("no-browser") is True
    ):
        raise ValueError("code is only for finishing a Dropbox sign-in")
    if not isinstance(code, str):
        raise ValueError("code must be text")
    # Rust str::trim uses Unicode White_Space; Python also strips U+001C..U+001F.
    code = code.strip(
        " \t\n\r\v\f\u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000"
    )
    if (
        not code
        or len(code.encode("utf-8")) > MAX_CODE
        or any(c in code for c in "\n\r\0")
    ):
        raise ValueError("code must be the one-line code Dropbox shows")
    return rest, (code + "\n").encode("utf-8")


def _check_game(value):
    """Mirror manifest::check_id: 1-64 of a-z, 0-9 and '-', not starting with '-'."""
    if (
        not 1 <= len(value) <= 64
        or value.startswith("-")
        or any(c not in "abcdefghijklmnopqrstuvwxyz0123456789-" for c in value)
        or value in WINDOWS_RESERVED
        or (len(value) == 4 and value[:3] in {"com", "lpt"} and value[3].isdigit())
    ):
        raise ValueError("invalid game id")


def _check_text(key, value):
    if (
        not isinstance(value, str)
        or not value
        or value.startswith("-")
        or "\0" in value
    ):
        raise ValueError(f"Missing or invalid {key}")
    if key == "game":
        _check_game(value)


def api_args(command, args, picture_out=None):
    """Mirror panel::api_args: an allowlisted command, its required positionals, its allowed
    flags, --json last. `picture` is accepted only with a plugin-owned output path."""
    if command == "picture" and picture_out is not None:
        positionals, flags = PICTURE_FIELDS
    elif command in API_COMMANDS:
        positionals, flags = API_COMMANDS[command]
    else:
        raise ValueError("Unknown command")
    if not isinstance(args, dict) or set(args) - set(positionals) - set(flags):
        raise ValueError("Unexpected command argument")
    if command == "setup" and (
        args.get("service") not in SETUP_SERVICES
        or (args.get("no-browser") is True) == (args.get("finish") is True)
    ):
        raise ValueError(
            "setup from the panel needs service gdrive or dropbox and no-browser or finish, not both"
        )
    result = list(MIRROR_COMMANDS.get(command, [command]))
    for key in positionals:
        value = args.get(key)
        if key == "app-ids":
            if key not in args:
                continue
            if not isinstance(value, list) or any(
                type(app_id) is not int or not 1 <= app_id <= MAX_APP_ID
                for app_id in value
            ):
                raise ValueError("app-ids must be positive whole numbers")
            result.extend(str(app_id) for app_id in value)
            continue
        if key == "appid":
            if type(value) is not int or not 1 <= value <= MAX_APP_ID:
                raise ValueError("appid must be a whole number")
            result.append(str(value))
            continue
        _check_text(key, value)
        result.append(value)
    for key in flags:
        if key not in args:
            continue
        value = args[key]
        if key in SWITCHES:
            if type(value) is not bool:
                raise ValueError(f"{key} must be a boolean")
            if value:
                result.append(f"--{key}")
        elif key == "current":
            if (
                not isinstance(value, str)
                or "\n" in value
                or "\r" in value
                or "\0" in value
            ):
                raise ValueError("current must be single-line text without NUL")
            result.append(f"--current={value}")
        elif key == "slot":
            if type(value) is not int or not 1 <= value <= 10:
                raise ValueError("slot must be a whole number from 1 to 10")
            result.extend(["--slot", str(value)])
        else:
            _check_text(key, value)
            result.extend([f"--{key}", value])
    if command == "picture":
        result.extend(["--out", str(picture_out)])
    return result + ["--json"]


def _progress(pid):
    """Bytes the child has read and written so far (Linux /proc), or None when unknown."""
    try:
        counters = Path(f"/proc/{pid}/io").read_text()
    except (OSError, ValueError):
        return None
    total = 0
    for line in counters.splitlines():
        if line.startswith(("rchar:", "wchar:")):
            total += int(line.split()[1])
    return total


async def _communicate(process, command, stdin=None, finishing=False):
    """Wait for the child's output, after writing `stdin` to it. A transfer is stopped only when
    its I/O has stopped moving for STALL_TIMEOUT, or when it runs past TRANSFER_CEILING; a sign-in
    finish (`finishing`) past SIGN_IN_CEILING; any other command past STALL_TIMEOUT. Raises
    asyncio.TimeoutError after killing and reaping the child."""
    loop = asyncio.get_running_loop()
    task = asyncio.ensure_future(
        process.communicate(stdin) if stdin else process.communicate()
    )
    started = moved = loop.time()
    last = _progress(process.pid)
    try:
        while True:
            done, _ = await asyncio.wait({task}, timeout=PROGRESS_POLL)
            if done:
                return task.result()
            now = loop.time()
            current = _progress(process.pid)
            if current is not None and current != last:
                last, moved = current, now
            if finishing:
                expired = now - started >= SIGN_IN_CEILING
            elif command in TRANSFER_COMMANDS:
                expired = (
                    now - moved >= STALL_TIMEOUT or now - started >= TRANSFER_CEILING
                )
            else:
                expired = now - started >= STALL_TIMEOUT
            if expired:
                raise asyncio.TimeoutError()
    except BaseException:
        if process.returncode is None:
            try:
                process.kill()
            except ProcessLookupError:
                pass
        await asyncio.wait({task})
        raise


class Plugin:
    async def _run(self, command, args, picture_out=None):
        try:
            args, stdin = sign_in_code(command, args)
            argv = api_args(command, args, picture_out)
        except (ValueError, TypeError, AttributeError):
            return failure(command, "usage", "Invalid command arguments")
        bundled = PLUGIN_DIR / "bin" / "save-relay"
        binary = (
            str(bundled) if os.access(bundled, os.X_OK) else shutil.which("save-relay")
        )
        if binary is None:
            return failure(command, "io", "save-relay binary not found")
        process = None
        try:
            process = await asyncio.create_subprocess_exec(
                binary,
                *argv,
                stdin=asyncio.subprocess.PIPE if stdin else asyncio.subprocess.DEVNULL,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.DEVNULL,
            )
            finishing = command == "setup" and args.get("finish") is True
            stdout, _ = await _communicate(process, command, stdin, finishing)
            line = stdout.decode("utf-8")
            envelope = json.loads(line)
            if (
                not isinstance(envelope, dict)
                or type(envelope.get("ok")) is not bool
                or envelope.get("command") != argv[0]
                or (envelope["ok"] and "data" not in envelope)
                or (
                    not envelope["ok"]
                    and (
                        not isinstance(envelope.get("error"), dict)
                        or not isinstance(envelope["error"].get("code"), str)
                        or not isinstance(envelope["error"].get("message"), str)
                    )
                )
            ):
                raise ValueError("Invalid envelope")
            # Preserve CLI errors and conflict/held successes, regardless of exit status.
            return line
        except asyncio.TimeoutError:
            return failure(command, "io", "save-relay timed out")
        except (OSError, ValueError, UnicodeError):
            return failure(
                command, "io", "save-relay could not run or returned invalid JSON"
            )

    async def run(self, command: str, args: dict) -> str:
        """Return the CLI envelope unchanged; only allowlisted panel commands run."""
        return await self._run(command, args, None)

    async def picture(self, game: str, entry: str) -> str | None:
        """Read a picture as a data URL without changing run's envelope contract."""
        try:
            with tempfile.TemporaryDirectory(
                dir=getattr(decky, "DECKY_PLUGIN_RUNTIME_DIR", None)
            ) as tmp:
                path = Path(tmp) / "picture"
                envelope = json.loads(
                    await self._run("picture", {"game": game, "entry": entry}, path)
                )
                if not envelope["ok"]:
                    return None
                data = path.read_bytes()
                if len(data) > 512 * 1024:
                    return None
                if data.startswith(b"\x89PNG\r\n\x1a\n"):
                    mime = "image/png"
                elif data.startswith(b"\xff\xd8\xff"):
                    mime = "image/jpeg"
                else:
                    return None
                return f"data:{mime};base64,{base64.b64encode(data).decode('ascii')}"
        except (OSError, ValueError):
            return None

    async def _main(self) -> None:
        """Decky load hook; commands run only when the panel asks."""

    async def _unload(self) -> None:
        """No persistent subprocess or temporary picture to release."""
