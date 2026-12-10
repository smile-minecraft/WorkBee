#!/usr/bin/env python3
"""Tests for scripts/sync_acp_registry.py (unittest, no network)."""

from __future__ import annotations

import copy
import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parents[1]
REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = SCRIPTS_DIR / "sync_acp_registry.py"
WRAPPER = SCRIPTS_DIR / "sync-acp-registry.sh"
REAL_AGENT = (
    REPO_ROOT / "packaging" / "acp-registry" / "workbee" / "agent.json"
)

PLATFORM_TRIPLES = {
    "darwin-aarch64": "aarch64-apple-darwin",
    "darwin-x86_64": "x86_64-apple-darwin",
    "linux-aarch64": "aarch64-unknown-linux-gnu",
    "linux-aarch64-musl": "aarch64-unknown-linux-musl",
    "linux-x86_64": "x86_64-unknown-linux-gnu",
    "linux-x86_64-musl": "x86_64-unknown-linux-musl",
}

EXPECTED_SHA256 = {
    platform: hashlib.sha256(f"fixture-{platform}".encode()).hexdigest()
    for platform in PLATFORM_TRIPLES
}


def _old_sha256(index: int) -> str:
    return f"{index:064x}"


BASE_AGENT = {
    "id": "workbee",
    "name": "WorkBee",
    "version": "0.4.0",
    "description": "fixture description",
    "repository": "https://github.com/smile-minecraft/WorkBee",
    "license": "MIT OR Apache-2.0",
    "distribution": {
        "binary": {
            platform: {
                "archive": (
                    "https://github.com/smile-minecraft/WorkBee/releases/"
                    f"download/v0.4.0/workbee-{triple}.tar.gz"
                ),
                "sha256": _old_sha256(index),
                "cmd": f"./workbee-{triple}/workbee",
            }
            for index, (platform, triple) in enumerate(
                PLATFORM_TRIPLES.items(), start=1
            )
        }
    },
}


def sums_text(overrides=None, omit=(), uppercase=False) -> str:
    overrides = overrides or {}
    lines = []
    for platform, triple in PLATFORM_TRIPLES.items():
        if platform in omit:
            continue
        digest = overrides.get(platform, EXPECTED_SHA256[platform])
        if uppercase:
            digest = digest.upper()
        lines.append(f"{digest}  workbee-{triple}.tar.gz")
    return "\n".join(lines) + "\n"


class SyncAcpRegistryTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmpdir = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmpdir.cleanup)
        root = Path(self._tmpdir.name)
        self.agent_path = root / "agent.json"
        self.sums_path = root / "sha256.sum"
        self._write_agent(BASE_AGENT)
        self.sums_path.write_text(sums_text(), encoding="utf-8")

    def _write_agent(self, data) -> None:
        self.agent_path.write_text(
            json.dumps(data, indent=2) + "\n", encoding="utf-8"
        )

    def _agent_bytes(self) -> bytes:
        return self.agent_path.read_bytes()

    def _run_script(self, *args) -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, str(SCRIPT), *[str(a) for a in args]],
            capture_output=True,
            text=True,
        )

    def _run_update(self, version="0.5.0") -> subprocess.CompletedProcess:
        return self._run_script(
            "--agent", self.agent_path,
            "--version", version,
            "--sums", self.sums_path,
        )

    def test_update_syncs_all_platforms_and_is_deterministic(self) -> None:
        result = self._run_update()
        self.assertEqual(result.returncode, 0, result.stderr)
        first = self._agent_bytes()

        # Re-running with the same inputs must be byte-identical.
        result = self._run_update()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self._agent_bytes(), first)

        text = first.decode("utf-8")
        self.assertTrue(text.endswith("\n"))
        self.assertFalse(text.endswith("\n\n"))
        self.assertIn('  "version": "0.5.0",\n', text)

        data = json.loads(text)
        self.assertEqual(data["version"], "0.5.0")
        # Other fields and key order are preserved verbatim.
        self.assertEqual(list(data), list(BASE_AGENT))
        self.assertEqual(
            list(data["distribution"]["binary"]),
            list(BASE_AGENT["distribution"]["binary"]),
        )
        for key in ("id", "name", "description", "repository", "license"):
            self.assertEqual(data[key], BASE_AGENT[key])

        for platform, triple in PLATFORM_TRIPLES.items():
            entry = data["distribution"]["binary"][platform]
            self.assertEqual(list(entry), ["archive", "sha256", "cmd"])
            self.assertEqual(
                entry["archive"],
                "https://github.com/smile-minecraft/WorkBee/releases/"
                f"download/v0.5.0/workbee-{triple}.tar.gz",
            )
            self.assertEqual(entry["sha256"], EXPECTED_SHA256[platform])
            self.assertEqual(entry["cmd"], f"./workbee-{triple}/workbee")

    def test_v_prefixed_version_is_normalized(self) -> None:
        result = self._run_update(version="v0.5.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        data = json.loads(self._agent_bytes())
        self.assertEqual(data["version"], "0.5.0")

    def test_uppercase_sums_are_normalized_to_lowercase(self) -> None:
        self.sums_path.write_text(
            sums_text(uppercase=True), encoding="utf-8"
        )
        result = self._run_update()
        self.assertEqual(result.returncode, 0, result.stderr)
        data = json.loads(self._agent_bytes())
        for platform in PLATFORM_TRIPLES:
            self.assertEqual(
                data["distribution"]["binary"][platform]["sha256"],
                EXPECTED_SHA256[platform],
            )

    def test_missing_platform_in_sums_fails_and_preserves_file(self) -> None:
        self.sums_path.write_text(
            sums_text(omit={"linux-x86_64-musl"}), encoding="utf-8"
        )
        before = self._agent_bytes()
        result = self._run_update()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("linux-x86_64-musl", result.stderr)
        self.assertEqual(self._agent_bytes(), before)

    def test_invalid_hex_fails_and_preserves_file(self) -> None:
        for bad_digest in ("abc123", "g" * 64, "z" * 63):
            with self.subTest(bad_digest=bad_digest):
                self.sums_path.write_text(
                    sums_text(overrides={"linux-x86_64": bad_digest}),
                    encoding="utf-8",
                )
                before = self._agent_bytes()
                result = self._run_update()
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self._agent_bytes(), before)

    def test_invalid_version_fails_and_preserves_file(self) -> None:
        before = self._agent_bytes()
        result = self._run_update(version="not-a-version")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self._agent_bytes(), before)

    def test_url_version_mismatch_fails_check_and_preserves_file(self) -> None:
        mutated = copy.deepcopy(BASE_AGENT)
        entry = mutated["distribution"]["binary"]["darwin-aarch64"]
        entry["archive"] = entry["archive"].replace("/v0.4.0/", "/v0.3.0/")
        self._write_agent(mutated)
        before = self._agent_bytes()
        result = self._run_script("--check", "--agent", self.agent_path)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self._agent_bytes(), before)

    def test_version_mismatch_fails_check(self) -> None:
        before = self._agent_bytes()
        result = self._run_script(
            "--check", "--agent", self.agent_path, "--version", "9.9.9"
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self._agent_bytes(), before)

    def test_missing_platform_in_agent_fails_check(self) -> None:
        mutated = copy.deepcopy(BASE_AGENT)
        del mutated["distribution"]["binary"]["darwin-aarch64"]
        self._write_agent(mutated)
        before = self._agent_bytes()
        result = self._run_script("--check", "--agent", self.agent_path)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self._agent_bytes(), before)

    def test_check_passes_after_update_and_does_not_write(self) -> None:
        result = self._run_update()
        self.assertEqual(result.returncode, 0, result.stderr)
        before = self._agent_bytes()
        result = self._run_script(
            "--check",
            "--agent", self.agent_path,
            "--version", "0.5.0",
            "--sums", self.sums_path,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self._agent_bytes(), before)

    def test_check_without_sums_passes_on_current_packaged_agent(self) -> None:
        result = self._run_script("--check", "--agent", REAL_AGENT)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_shell_wrapper_check_mode(self) -> None:
        before = self._agent_bytes()
        result = subprocess.run(
            ["sh", str(WRAPPER), "--check", "--agent", str(self.agent_path)],
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self._agent_bytes(), before)


if __name__ == "__main__":
    unittest.main()
