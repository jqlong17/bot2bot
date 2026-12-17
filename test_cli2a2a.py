import unittest
from cli2a2a import build_command


class TestCli2A2A(unittest.TestCase):
    def test_builtin_runners(self):
        avail = {"agy": "/usr/local/bin/agy", "claude": "/usr/bin/claude", "codex": "/usr/bin/codex", "gemini": "/usr/bin/gemini"}
        self.assertEqual(build_command("agy", "hello", avail)[:3], ["/usr/local/bin/agy", "-p", "hello"])
        self.assertEqual(build_command("claude", "hello", avail)[:3], ["/usr/bin/claude", "-p", "hello"])
        self.assertEqual(build_command("codex", "hello", avail), ["/usr/bin/codex", "exec", "hello"])
        self.assertEqual(build_command("gemini", "hello", avail), ["/usr/bin/gemini", "-p", "hello"])

    def test_custom_runner(self):
        cmd = build_command("custom", "write chapter 1", {}, custom_cmd_template="dsh run {prompt}")
        self.assertEqual(cmd, ["dsh", "run", "write chapter 1"])


if __name__ == "__main__":
    unittest.main()
