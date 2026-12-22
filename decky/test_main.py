"""Backend contract tests: fake subprocesses, no installed CLI or Decky host needed."""

import asyncio
import importlib.util
import json
import os
from pathlib import Path
import sys
import types
import unittest
from unittest.mock import AsyncMock, Mock, patch

spec = importlib.util.spec_from_file_location(
    "save_relay_decky", Path(__file__).with_name("main.py")
)
backend = importlib.util.module_from_spec(spec)
with patch.dict(sys.modules, {"decky": types.ModuleType("decky")}):
    spec.loader.exec_module(backend)


FAKE_CLI = """#!{python}
import json, os, sys, time
mode, folder = sys.argv[2], os.environ["FAKE_DIR"]
if mode in ("progress", "sync"):
    # Writes a little every 50 ms for about 2 s: longer than STALL_TIMEOUT, yet making progress.
    with open(os.path.join(folder, "out"), "ab") as out:
        for _ in range(40):
            out.write(b"x" * 4096)
            out.flush()
            time.sleep(0.05)
elif mode == "stall":
    # Silent for far longer than STALL_TIMEOUT: must be stopped.
    open(os.path.join(folder, "pid"), "w").write(str(os.getpid()))
    time.sleep(30)
print(json.dumps({{"ok": True, "command": sys.argv[1], "data": {{}}}}))
"""


class TransferProgressTests(unittest.IsolatedAsyncioTestCase):
    """Real child processes: the watchdog reads the child's I/O counters on Linux."""

    def setUp(self):
        import tempfile

        self.folder = tempfile.mkdtemp()
        self.addCleanup(__import__("shutil").rmtree, self.folder, True)
        fake = Path(self.folder) / "save-relay"
        fake.write_text(FAKE_CLI.format(python=sys.executable))
        fake.chmod(0o755)
        for target, value in [
            ("shutil.which", Mock(return_value=str(fake))),
            ("os.access", Mock(return_value=False)),
        ]:
            patcher = patch.object(
                getattr(backend, target.split(".")[0]), target.split(".")[1], value
            )
            patcher.start()
            self.addCleanup(patcher.stop)
        env = patch.dict(os.environ, {"FAKE_DIR": self.folder})
        env.start()
        self.addCleanup(env.stop)
        for name, value in [
            ("STALL_TIMEOUT", 0.5),
            ("TRANSFER_CEILING", 20),
            ("PROGRESS_POLL", 0.05),
        ]:
            patcher = patch.object(backend, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    async def test_transfer_still_making_progress_is_not_timed_out(self):
        envelope = json.loads(await backend.Plugin().run("pull", {"game": "progress"}))
        self.assertTrue(envelope["ok"], envelope)

    async def test_every_command_that_moves_saves_gets_the_progress_limit(self):
        for command, args in [
            ("answer", {"game": "progress", "answer": "keep-server"}),
            ("mirror-sync", {}),
        ]:
            with self.subTest(command=command):
                envelope = json.loads(await backend.Plugin().run(command, args))
                self.assertTrue(envelope["ok"], envelope)

    async def test_stalled_transfer_is_stopped_and_reaped(self):
        loop = asyncio.get_running_loop()
        started = loop.time()
        envelope = json.loads(await backend.Plugin().run("pull", {"game": "stall"}))
        self.assertEqual(envelope["error"]["message"], "save-relay timed out")
        self.assertLess(loop.time() - started, 10)
        pid = int((Path(self.folder) / "pid").read_text())
        self.assertFalse(
            os.path.exists(f"/proc/{pid}"), "the stalled child was not reaped"
        )


class BackendTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.plugin = backend.Plugin()
        self.line = '{"ok":true,"command":"where","data":{"games":[]},"future":42}\n'
        self.process = Mock(returncode=0)
        self.process.communicate = AsyncMock(return_value=(self.line.encode(), None))
        self.spawn = AsyncMock(return_value=self.process)
        for target, value in [
            ("asyncio.create_subprocess_exec", self.spawn),
            ("shutil.which", Mock(return_value="/fake/save-relay")),
            ("os.access", Mock(return_value=False)),
        ]:
            patcher = patch.object(
                getattr(backend, target.split(".")[0]), target.split(".")[1], value
            )
            patcher.start()
            self.addCleanup(patcher.stop)

    async def test_happy_path_preserves_exact_line_and_future_fields(self):
        self.assertEqual(await self.plugin.run("where", {}), self.line)
        self.spawn.assert_awaited_once_with(
            "/fake/save-relay",
            "where",
            "--json",
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL,
        )

    async def test_arguments_for_every_command_and_json_last(self):
        cases = [
            ("where", {}, ["where"]),
            ("status", {"game": "g"}, ["status", "g"]),
            ("history", {"game": "g"}, ["history", "g"]),
            ("restore", {"game": "g", "entry": "e"}, ["restore", "g", "e"]),
            ("pull", {"game": "g", "anyway": True}, ["pull", "g", "--anyway"]),
            ("pull", {"game": "g", "anyway": False}, ["pull", "g"]),
            (
                "answer",
                {"game": "g", "answer": "play-anyway"},
                ["answer", "g", "play-anyway"],
            ),
            ("steam-games", {"refresh": True}, ["steam-games", "--refresh"]),
            (
                "install-wrap",
                {"app-ids": [42, 43], "remove": True},
                ["install-wrap", "42", "43", "--remove"],
            ),
            (
                "launch-option",
                {"appid": 42, "remove": True, "current": "-novid %command%"},
                ["launch-option", "42", "--remove", "--current=-novid %command%"],
            ),
            ("mirror-status", {}, ["mirror", "status"]),
            ("mirror-sync", {}, ["mirror", "sync"]),
            (
                "setup",
                {"service": "gdrive", "no-browser": True},
                ["setup", "--service", "gdrive", "--no-browser"],
            ),
            (
                "setup",
                {"service": "gdrive", "no-browser": True, "finish": False},
                ["setup", "--service", "gdrive", "--no-browser"],
            ),
            (
                "setup",
                {"service": "dropbox", "no-browser": True},
                ["setup", "--service", "dropbox", "--no-browser"],
            ),
            (
                "setup",
                {"service": "gdrive", "finish": True},
                ["setup", "--service", "gdrive", "--finish"],
            ),
            (
                "setup",
                {"service": "dropbox", "finish": True, "code": "abc"},
                ["setup", "--service", "dropbox", "--finish"],
            ),
            (
                "picture",
                {"game": "g", "entry": "e"},
                ["picture", "g", "e", "--out", "owned-output"],
            ),
        ]
        for command, args, expected in cases:
            with self.subTest(command=command, args=args):
                self.process.communicate.return_value = (
                    json.dumps(
                        {"ok": True, "command": expected[0], "data": {}}
                    ).encode(),
                    None,
                )
                await self.plugin._run(command, args, "owned-output")
                self.assertEqual(
                    self.spawn.call_args.args,
                    ("/fake/save-relay", *expected, "--json"),
                )
                self.assertNotIn("shell", self.spawn.call_args.kwargs)

    async def test_slot_flag_is_passed_to_the_commands_that_take_it(self):
        cases = [
            ("status", {"game": "g", "slot": 3}, ["status", "g", "--slot", "3"]),
            ("history", {"game": "g", "slot": 10}, ["history", "g", "--slot", "10"]),
            (
                "restore",
                {"game": "g", "entry": "e", "slot": 1},
                ["restore", "g", "e", "--slot", "1"],
            ),
            (
                "pull",
                {"game": "g", "anyway": True, "slot": 2},
                ["pull", "g", "--anyway", "--slot", "2"],
            ),
            (
                "answer",
                {"game": "g", "answer": "wait", "slot": 4},
                ["answer", "g", "wait", "--slot", "4"],
            ),
        ]
        for command, args, expected in cases:
            with self.subTest(command=command, args=args):
                self.process.communicate.return_value = (
                    json.dumps({"ok": True, "command": command, "data": {}}).encode(),
                    None,
                )
                await self.plugin.run(command, args)
                self.assertEqual(
                    self.spawn.call_args.args, ("/fake/save-relay", *expected, "--json")
                )

    async def test_invalid_slot_never_spawns(self):
        for command, args in [
            ("where", {"slot": 1}),
            ("steam-games", {"slot": 1}),
            ("setup", {"service": "gdrive", "no-browser": True, "slot": 1}),
            ("status", {"game": "g", "slot": "3"}),
            ("status", {"game": "g", "slot": "--slot=-1"}),
            ("history", {"game": "g", "slot": 0}),
            ("restore", {"game": "g", "entry": "e", "slot": 11}),
            ("pull", {"game": "g", "slot": -1}),
            ("answer", {"game": "g", "answer": "wait", "slot": 1.5}),
            ("status", {"game": "g", "slot": True}),
            ("history", {"game": "g", "slot": None}),
            ("status", {"game": "g", "slot": [1]}),
            ("pull", {"game": "g", "anyway": 1}),
            ("launch-option", {"appid": 42, "current": 1}),
        ]:
            with self.subTest(command=command, args=args):
                self.assert_error(await self.plugin.run(command, args), "usage")
        self.spawn.assert_not_awaited()

    async def test_bundled_binary_precedes_path(self):
        with patch.object(backend.os, "access", return_value=True):
            await self.plugin.run("where", {})
        self.assertEqual(
            self.spawn.call_args.args[0], str(backend.PLUGIN_DIR / "bin" / "save-relay")
        )
        backend.shutil.which.assert_not_called()

    async def test_missing_binary_and_start_failure_are_io(self):
        with patch.object(backend.shutil, "which", return_value=None):
            self.assert_error(await self.plugin.run("where", {}), "io")
        self.spawn.assert_not_awaited()
        self.spawn.side_effect = FileNotFoundError()
        self.assert_error(await self.plugin.run("where", {}), "io")

    async def test_non_transfer_timeout_kills_and_reaps(self):
        finished = asyncio.Event()

        async def hang():
            await finished.wait()
            return (b"", None)

        self.process.returncode = None
        self.process.communicate.side_effect = hang
        self.process.kill.side_effect = finished.set
        with (
            patch.object(backend, "STALL_TIMEOUT", 0.05),
            patch.object(backend, "PROGRESS_POLL", 0.01),
        ):
            self.assert_error(await self.plugin.run("where", {}), "io")
        self.process.kill.assert_called_once()
        self.assertEqual(self.process.communicate.await_count, 1)

    async def test_bad_json_empty_multiple_objects_and_wrong_envelopes(self):
        for stdout in [
            b"bad",
            b"",
            b"{}\n{}",
            b"null",
            b"[]",
            b"{}",
            b"\xff",
            b'{"ok":true,"command":"push","data":{}}',
            b'{"ok":false,"command":"where","error":{}}',
        ]:
            with self.subTest(stdout=stdout):
                self.process.communicate.return_value = (stdout, None)
                self.assert_error(await self.plugin.run("where", {}), "io")

    async def test_cli_error_and_nonzero_success_pass_through(self):
        for envelope in [
            {
                "ok": False,
                "command": "pull",
                "error": {"code": "auth_failed", "message": "Sign in"},
            },
            {"ok": True, "command": "pull", "data": {"action": "held"}},
        ]:
            line = json.dumps(envelope)
            self.process.returncode = 6
            self.process.communicate.return_value = (line.encode(), None)
            self.assertEqual(await self.plugin.run("pull", {"game": "g"}), line)

    async def test_invalid_input_never_spawns(self):
        for command, args in [
            ("wrap", {}),
            ("status", {}),
            ("where", {"game": "g"}),
            ("pull", {"game": "g; echo unsafe"}),
            ("status", {"game": "Hades"}),
            ("status", {"game": "con"}),
            ("status", {"game": "x" * 65}),
            ("pull", {"game": "g", "anyway": "yes"}),
            ("status", {"game": "--json"}),
            ("setup", {}),
            ("status", {"game": "g\0"}),
            ("where", []),
        ]:
            with self.subTest(command=command, args=args):
                self.assert_error(await self.plugin.run(command, args), "usage")
        self.spawn.assert_not_awaited()

    async def test_dropbox_finish_code_goes_to_stdin_never_argv(self):
        # #440: the panel finishes a Dropbox sign-in with the code typed on the controller.
        self.process.communicate.return_value = (
            json.dumps({"ok": True, "command": "setup", "data": {}}).encode(),
            None,
        )
        await self.plugin._run(
            "setup",
            {"service": "dropbox", "finish": True, "code": "  abc-123 "},
            "owned-output",
        )
        self.assertEqual(
            self.spawn.call_args.args[1:],
            ("setup", "--service", "dropbox", "--finish", "--json"),
        )
        self.assertEqual(self.spawn.call_args.kwargs["stdin"], asyncio.subprocess.PIPE)
        self.process.communicate.assert_awaited_with(b"abc-123\n")
        for args in [
            {"service": "dropbox", "finish": True},
            {"service": "dropbox", "finish": True, "no-browser": True, "code": "abc"},
            {"service": "dropbox", "finish": True, "code": ""},
            {"service": "dropbox", "finish": True, "code": "a\nb"},
            {"service": "dropbox", "finish": True, "code": 7},
            {"service": "dropbox", "finish": True, "code": "x" * 513},
            {"service": "dropbox", "no-browser": True, "code": "abc"},
            {"service": "gdrive", "finish": True, "code": "abc"},
            {"game": "g", "code": "abc"},
        ]:
            with self.subTest(args=args):
                self.spawn.reset_mock()
                command = "status" if "game" in args else "setup"
                self.assert_error(await self.plugin.run(command, args), "usage")
                self.spawn.assert_not_awaited()

    async def test_sign_in_finish_waits_past_the_stall_timeout(self):
        finished = asyncio.Event()
        line = json.dumps({"ok": True, "command": "setup", "data": {}}).encode()

        async def slow():
            await asyncio.sleep(0.2)
            return (line, None)

        self.process.communicate.side_effect = slow
        with (
            patch.object(backend, "STALL_TIMEOUT", 0.05),
            patch.object(backend, "PROGRESS_POLL", 0.01),
        ):
            envelope = json.loads(
                await self.plugin.run("setup", {"service": "gdrive", "finish": True})
            )
        self.assertTrue(envelope["ok"], envelope)
        self.assertEqual(
            self.spawn.call_args.kwargs["stdin"], asyncio.subprocess.DEVNULL
        )
        with (
            patch.object(backend, "SIGN_IN_CEILING", 0.05),
            patch.object(backend, "PROGRESS_POLL", 0.01),
        ):
            self.process.returncode = None
            self.process.kill.side_effect = finished.set
            self.assert_error(
                await self.plugin.run("setup", {"service": "gdrive", "finish": True}),
                "io",
            )

    async def test_dropbox_code_validation_matches_rust_unicode_and_byte_limits(self):
        for code in ["x" * 512, "é" * 256, "\u2003abc\u3000", "\x1cabc\x1f"]:
            with self.subTest(code=repr(code)):
                _, stdin = backend.sign_in_code(
                    "setup", {"service": "dropbox", "finish": True, "code": code}
                )
                expected = "abc" if code.startswith("\u2003") else code
                self.assertEqual(stdin, (expected + "\n").encode("utf-8"))
        for code in ["é" * 257, "😀" * 129, "a\rb", "a\nb", "a\0b", "\u2003"]:
            with self.subTest(code=repr(code)):
                self.spawn.reset_mock()
                self.assert_error(
                    await self.plugin.run(
                        "setup", {"service": "dropbox", "finish": True, "code": code}
                    ),
                    "usage",
                )
                self.spawn.assert_not_awaited()

    async def test_commands_and_flags_the_panel_does_not_use_are_refused(self):
        """K10: the backend allows only what src/panel.rs `fields_of` allows."""
        refused = [
            # Commands the panel never sends, and picture outside Plugin.picture.
            ("push", {"game": "g"}),
            ("which", {"appid": 42}),
            ("picture", {"game": "g", "entry": "e"}),
            ("repair", {"game": "g"}),
            ("sign-out", {}),
            ("panel", {}),
            # Flags the panel audit removed.
            ("status", {"game": "g", "manifest": "m"}),
            ("status", {"game": "g", "saves-dir": "s"}),
            ("restore", {"game": "g", "entry": "e", "manifest": "m"}),
            ("restore", {"game": "g", "entry": "e", "saves-dir": "s"}),
            ("pull", {"game": "g", "manifest": "m"}),
            ("pull", {"game": "g", "saves-dir": "s"}),
            ("pull", {"game": "g", "resolve": "keep-server"}),
            ("setup", {"service": "gdrive", "no-browser": True, "finish": True}),
            ("setup", {"service": "gdrive", "no-browser": True, "root": "r"}),
            ("setup", {"service": "gdrive", "no-browser": True, "device": "d"}),
            (
                "setup",
                {
                    "service": "nextcloud",
                    "no-browser": True,
                    "server": "https://example.invalid",
                    "user": "u",
                },
            ),
            ("setup", {"service": "nextcloud", "no-browser": True}),
            ("setup", {"service": "gdrive"}),
            ("setup", {"service": "gdrive", "no-browser": False}),
            ("steam-games", {"no-steam-cloud": True}),
            ("install-wrap", {"app-ids": [42], "no-steam-cloud": True}),
            ("install-wrap", {"app-ids": [42], "dry-run": True}),
            ("launch-option", {"appid": 0}),
            ("launch-option", {"appid": "42"}),
        ]
        for command, args in refused:
            with self.subTest(command=command, args=args):
                self.assert_error(await self.plugin.run(command, args), "usage")
        self.spawn.assert_not_awaited()

    async def test_launch_option_preserves_empty_current_and_app_ids_are_numeric(self):
        for command, args, expected in [
            ("launch-option", {"appid": 42, "current": ""}, ["42", "--current="]),
            ("install-wrap", {"app-ids": [42]}, ["42"]),
        ]:
            self.process.communicate.return_value = (
                json.dumps({"ok": True, "command": command, "data": {}}).encode(),
                None,
            )
            await self.plugin._run(command, args, "owned-output")
            self.assertEqual(
                self.spawn.call_args.args[1:], (command, *expected, "--json")
            )
        for args in [
            {"appid": 42, "current": "two\nlines"},
            {"app-ids": ["42"]},
            {"app-ids": None},
            {"app-ids": 42},
            {"app-ids": [4294967296]},
        ]:
            self.assert_error(
                await self.plugin.run(
                    "launch-option" if "appid" in args else "install-wrap", args
                ),
                "usage",
            )

    async def test_picture_data_url_owned_output_and_cleanup(self):
        paths = []

        async def communicate():
            argv = self.spawn.call_args.args
            path = Path(argv[argv.index("--out") + 1])
            paths.append(path)
            path.write_bytes(b"\x89PNG\r\n\x1a\nimage")
            return json.dumps(
                {
                    "ok": True,
                    "command": "picture",
                    "data": {"path": str(path), "bytes": 13},
                }
            ).encode(), None

        self.process.communicate.side_effect = communicate
        self.assertEqual(
            await self.plugin.picture("g", "e"),
            "data:image/png;base64,iVBORw0KGgppbWFnZQ==",
        )
        self.assertFalse(paths[0].exists())
        self.spawn.side_effect = OSError()
        self.assertIsNone(await self.plugin.picture("g", "e"))

    def assert_error(self, line, code):
        envelope = json.loads(line)
        self.assertFalse(envelope["ok"])
        self.assertEqual(envelope["error"]["code"], code)
        self.assertIsInstance(envelope["error"]["message"], str)


if __name__ == "__main__":
    unittest.main()
