import re
import shutil
import subprocess
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory


ROOT = Path(__file__).resolve().parents[2]
TOOL = ROOT / "scripts" / "version.mjs"


class VersionToolTests(unittest.TestCase):
    def run_tool(self, *args: str) -> str:
        result = subprocess.run(
            ["node", str(TOOL), *args],
            cwd=ROOT,
            check=True,
            capture_output=True,
            text=True,
            encoding="utf-8",
        )
        return result.stdout.strip()

    def test_decimal_rollover(self) -> None:
        self.assertEqual(self.run_tool("next", "1.0.0"), "1.0.1")
        self.assertEqual(self.run_tool("next", "1.0.9"), "1.1.0")
        self.assertEqual(self.run_tool("next", "1.9.9"), "2.0.0")

    def test_non_canonical_decimal_components_are_rejected(self) -> None:
        result = subprocess.run(
            ["node", str(TOOL), "next", "1.10.0"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("满十必须进位", result.stderr)

    def test_repository_versions_are_aligned(self) -> None:
        output = self.run_tool("check")
        self.assertIn(f"VERSION_CHECK_OK {(ROOT / 'VERSION').read_text().strip()} (", output)

    def test_check_and_bump_accept_lf_and_crlf_cargo_locks(self) -> None:
        lock_paths = (
            "core/pass_core/Cargo.lock",
            "apps/pass-web/Cargo.lock",
            "apps/codex-tauri/src-tauri/Cargo.lock",
        )
        # Copy the tool's exact inputs, not build caches or installed packages.
        tool_source = TOOL.read_text(encoding="utf-8")
        inputs = set(re.findall(r'"((?:apps|core|docs)/[^"\r\n]+|README\.md|VERSION)"', tool_source))
        inputs.add("VERSION")
        for newline in ("\n", "\r\n"):
            with self.subTest(newline=repr(newline)), TemporaryDirectory(prefix="pass-version-") as temp:
                root = Path(temp)
                (root / "scripts").mkdir()
                shutil.copyfile(TOOL, root / "scripts/version.mjs")
                for relative in inputs:
                    source = ROOT / relative
                    if source.is_file():
                        target = root / relative
                        target.parent.mkdir(parents=True, exist_ok=True)
                        shutil.copyfile(source, target)
                for relative in lock_paths:
                    text = (ROOT / relative).read_text(encoding="utf-8")
                    (root / relative).write_bytes(text.replace("\n", newline).encode("utf-8"))
                for command in ("check", "bump", "check"):
                    result = subprocess.run(
                        ["node", str(root / "scripts/version.mjs"), command],
                        cwd=root, capture_output=True, text=True, encoding="utf-8",
                    )
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertIn("VERSION_CHECK_OK", result.stdout)
                self.assertEqual(
                    (root / "VERSION").read_text().strip(),
                    self.run_tool("next", (ROOT / "VERSION").read_text().strip()),
                )
                for relative in lock_paths:
                    raw = (root / relative).read_bytes()
                    self.assertEqual(b"\r\n" in raw, newline == "\r\n")


if __name__ == "__main__":
    unittest.main()
