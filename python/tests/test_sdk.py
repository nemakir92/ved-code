"""SDK tests against the scripted mock provider. Run: VENUS_BIN=target/debug/venus python3 -m unittest discover python/tests"""
import json, os, subprocess, sys, tempfile, unittest, asyncio

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
from venus_sdk import VenusOptions, query, run_sync  # noqa: E402

BIN = os.environ.get("VENUS_BIN", os.path.join(os.path.dirname(__file__), "..", "..", "target", "debug", "venus"))


class SdkTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.repo = os.path.join(self.tmp, "repo")
        os.makedirs(self.repo)
        subprocess.run(["git", "init", "-q", self.repo], check=True)
        with open(os.path.join(self.repo, "a.txt"), "w") as f:
            f.write("hello\n")
        self.script = os.path.join(self.tmp, "script.json")
        with open(self.script, "w") as f:
            json.dump([
                [{"tool": "Read", "input": {"file_path": "a.txt"}}],
                [{"tool": "Edit", "input": {"file_path": "a.txt", "old_string": "hello", "new_string": "bye"}}],
                [{"text": "changed it"}],
            ], f)


    def read(self, rel):
        with open(os.path.join(self.repo, rel)) as f:
            return f.read()
    def opts(self, **kw):
        return VenusOptions(model="mock/m", cwd=self.repo, binary=BIN,
                             env={"VENUS_HOME": os.path.join(self.tmp, "home"), "VENUS_MOCK_SCRIPT": self.script}, **kw)

    def test_run_sync_edits_file(self):
        r = run_sync("change greeting", self.opts(permission_mode="accept-edits"))
        self.assertFalse(r.is_error)
        self.assertEqual(r.result, "changed it")
        self.assertEqual(self.read("a.txt"), "bye\n")
        self.assertTrue(any(e["type"] == "tool_end" and e["name"] == "Edit" for e in r.events))

    def test_default_mode_denies_edit_headless(self):
        r = run_sync("change greeting", self.opts())
        self.assertEqual(self.read("a.txt"), "hello\n")
        self.assertTrue(any(e["type"] == "permission_denied" for e in r.events))

    def test_streaming(self):
        async def go():
            types = []
            async for ev in query("x", self.opts(permission_mode="plan")):
                types.append(ev["type"])
            return types
        types = asyncio.run(go())
        self.assertEqual(types[0], "session_start")
        self.assertEqual(types[-1], "result")


if __name__ == "__main__":
    unittest.main()
