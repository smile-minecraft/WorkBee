#!/usr/bin/env python3
"""Synchronize packaging/acp-registry/workbee/agent.json with a release.

Given a release version and a sha256sum-format checksum list (for example
the "sha256.sum" asset published with a release, whose lines look like
"<hex>  workbee-<target>.tar.gz"), this script deterministically updates:

* the top-level "version" field,
* each of the six Unix platforms' "archive" URL (embedding /v<version>/),
* each platform's "sha256" digest from the checksum list, and
* each platform's "cmd" (recomputed from the target triple).

All other fields and the existing key order are preserved, and the output
uses two-space indentation with a trailing newline. Every platform must be
present in the checksum list with a valid 64-hex digest, and the result is
validated (including being re-parsed as JSON) before anything is written;
on any error the script exits non-zero and leaves the file untouched.

Use --check to validate without writing. Combined with --sums and/or
--version, --check also verifies that the committed agent.json already
matches the expected digests/version. With neither flag it validates the
committed file structurally: all six platforms present, every archive URL
embeds the file's own version, every cmd matches its target triple, and
every sha256 is present as 64 lowercase hex characters.
"""

from __future__ import annotations

import argparse
import copy
import json
import os
import re
import sys
import tempfile
from pathlib import Path

# Platform key in agent.json -> Rust target triple used in artifact names.
PLATFORM_TRIPLES: dict[str, str] = {
    "darwin-aarch64": "aarch64-apple-darwin",
    "darwin-x86_64": "x86_64-apple-darwin",
    "linux-aarch64": "aarch64-unknown-linux-gnu",
    "linux-aarch64-musl": "aarch64-unknown-linux-musl",
    "linux-x86_64": "x86_64-unknown-linux-gnu",
    "linux-x86_64-musl": "x86_64-unknown-linux-musl",
}

ARCHIVE_BASE_URL = "https://github.com/smile-minecraft/WorkBee/releases/download"

_VERSION_RE = re.compile(
    r"^v?(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?)$"
)
_SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
_HEX_RE = re.compile(r"^[0-9a-fA-F]+$")
_SUMS_LINE_RE = re.compile(r"^(\S+)[ \t]+\*?(.*)$")


class SyncError(Exception):
    """A validation or I/O problem; reported without modifying the target."""


def default_agent_path() -> Path:
    return (
        Path(__file__).resolve().parent.parent
        / "packaging"
        / "acp-registry"
        / "workbee"
        / "agent.json"
    )


def normalize_version(value: str) -> str:
    """Return the version without an optional leading 'v', or raise."""
    match = _VERSION_RE.match(value.strip())
    if not match:
        raise SyncError(
            f"invalid version {value!r} (expected e.g. 0.5.0 or v0.5.0)"
        )
    return match.group(1)


def archive_filename(triple: str) -> str:
    return f"workbee-{triple}.tar.gz"


def expected_archive(version: str, triple: str) -> str:
    return f"{ARCHIVE_BASE_URL}/v{version}/{archive_filename(triple)}"


def expected_cmd(triple: str) -> str:
    return f"./workbee-{triple}/workbee"


def parse_sums_file(path: Path) -> dict[str, str]:
    """Parse a sha256sum-format file into {basename: lowercase digest}."""
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        raise SyncError(f"cannot read sums file {path}: {exc}") from exc

    sums: dict[str, str] = {}
    for lineno, raw_line in enumerate(text.splitlines(), start=1):
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        match = _SUMS_LINE_RE.match(line)
        if not match:
            raise SyncError(f"{path}:{lineno}: malformed sha256sum line {line!r}")
        digest, name = match.group(1), match.group(2).strip()
        if len(digest) != 64 or not _HEX_RE.match(digest):
            raise SyncError(
                f"{path}:{lineno}: invalid sha256 digest {digest!r} "
                "(expected 64 hex characters)"
            )
        basename = Path(name).name
        if not basename:
            raise SyncError(f"{path}:{lineno}: missing filename in {line!r}")
        digest = digest.lower()
        existing = sums.get(basename)
        if existing is not None and existing != digest:
            raise SyncError(
                f"{path}:{lineno}: conflicting sha256 for {basename}"
            )
        sums[basename] = digest
    return sums


def sha256_by_platform(sums: dict[str, str]) -> dict[str, str]:
    """Map each agent.json platform to its digest, requiring all six."""
    result: dict[str, str] = {}
    missing: list[str] = []
    for platform, triple in PLATFORM_TRIPLES.items():
        filename = archive_filename(triple)
        digest = sums.get(filename)
        if digest is None:
            missing.append(f"{platform} ({filename})")
        else:
            result[platform] = digest
    if missing:
        raise SyncError(
            "sha256 list is missing platform(s): " + ", ".join(missing)
        )
    return result


def load_agent(path: Path) -> dict:
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        raise SyncError(f"cannot read agent file {path}: {exc}") from exc
    try:
        data = json.loads(text)
    except json.JSONDecodeError as exc:
        raise SyncError(f"{path}: invalid JSON: {exc}") from exc
    if not isinstance(data, dict):
        raise SyncError(f"{path}: top-level JSON value must be an object")
    return data


def validate_agent(
    data: dict,
    expected_version: str | None = None,
    expected_sha256: dict[str, str] | None = None,
) -> list[str]:
    """Return a deterministic list of consistency errors (empty if valid)."""
    errors: list[str] = []

    version_value = data.get("version")
    effective_version: str | None = expected_version
    if not isinstance(version_value, str) or not version_value:
        errors.append("version: missing or not a non-empty string")
    else:
        try:
            normalized = normalize_version(version_value)
        except SyncError:
            errors.append(f"version: invalid version {version_value!r}")
            normalized = None
        if expected_version is not None and version_value != expected_version:
            errors.append(
                f"version: {version_value!r} does not match "
                f"expected {expected_version!r}"
            )
        if effective_version is None:
            effective_version = normalized

    distribution = data.get("distribution")
    if not isinstance(distribution, dict):
        errors.append("distribution: missing or not an object")
        return errors
    binary = distribution.get("binary")
    if not isinstance(binary, dict):
        errors.append("distribution.binary: missing or not an object")
        return errors

    missing = [p for p in PLATFORM_TRIPLES if p not in binary]
    if missing:
        errors.append(
            "distribution.binary: missing platform(s): " + ", ".join(missing)
        )
    extra = [p for p in binary if p not in PLATFORM_TRIPLES]
    if extra:
        errors.append(
            "distribution.binary: unexpected platform(s): " + ", ".join(extra)
        )

    for platform, triple in PLATFORM_TRIPLES.items():
        entry = binary.get(platform)
        if entry is None:
            continue
        if not isinstance(entry, dict):
            errors.append(f"{platform}: entry is not an object")
            continue
        if effective_version is not None:
            want_archive = expected_archive(effective_version, triple)
            if entry.get("archive") != want_archive:
                errors.append(
                    f"{platform}: archive {entry.get('archive')!r} "
                    f"does not match expected {want_archive!r}"
                )
        sha256 = entry.get("sha256")
        if not isinstance(sha256, str) or not _SHA256_RE.match(sha256):
            errors.append(
                f"{platform}: sha256 must be 64 lowercase hex characters, "
                f"got {sha256!r}"
            )
        elif expected_sha256 is not None and sha256 != expected_sha256.get(platform):
            errors.append(f"{platform}: sha256 does not match the sums file")
        want_cmd = expected_cmd(triple)
        if entry.get("cmd") != want_cmd:
            errors.append(
                f"{platform}: cmd {entry.get('cmd')!r} "
                f"does not match expected {want_cmd!r}"
            )
    return errors


def build_updated_agent(
    data: dict, version: str, sha256_by_platform: dict[str, str]
) -> dict:
    """Return a copy of *data* with version/archive/sha256/cmd synced."""
    updated = copy.deepcopy(data)
    distribution = updated.get("distribution")
    if not isinstance(distribution, dict):
        raise SyncError("agent.json: 'distribution' must be an object")
    binary = distribution.get("binary")
    if not isinstance(binary, dict):
        raise SyncError("agent.json: 'distribution.binary' must be an object")
    missing = [p for p in PLATFORM_TRIPLES if p not in binary]
    if missing:
        raise SyncError(
            "agent.json: distribution.binary is missing platform(s): "
            + ", ".join(missing)
        )
    updated["version"] = version
    for platform, triple in PLATFORM_TRIPLES.items():
        entry = binary[platform]
        if not isinstance(entry, dict):
            raise SyncError(f"agent.json: '{platform}' entry must be an object")
        entry["archive"] = expected_archive(version, triple)
        entry["sha256"] = sha256_by_platform[platform]
        entry["cmd"] = expected_cmd(triple)
    return updated


def dump_agent(data: dict) -> str:
    """Serialize deterministically and verify the output parses as JSON."""
    content = json.dumps(data, indent=2, ensure_ascii=False) + "\n"
    try:
        reparsed = json.loads(content)
    except json.JSONDecodeError as exc:
        raise SyncError(f"generated output is not valid JSON: {exc}") from exc
    if reparsed != data:
        raise SyncError("generated output does not round-trip as JSON")
    return content


def write_agent(path: Path, content: str) -> None:
    """Write *content* atomically, preserving the file's permission bits."""
    mode: int | None = None
    try:
        mode = path.stat().st_mode & 0o7777
    except OSError:
        mode = None
    tmp_path: Path | None = None
    try:
        fd, tmp_name = tempfile.mkstemp(
            dir=str(path.parent), prefix=f".{path.name}.", suffix=".tmp"
        )
        tmp_path = Path(tmp_name)
        if mode is not None:
            os.fchmod(fd, mode)
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(content)
        os.replace(tmp_path, path)
        tmp_path = None
    except OSError as exc:
        raise SyncError(f"cannot write agent file {path}: {exc}") from exc
    finally:
        if tmp_path is not None:
            tmp_path.unlink(missing_ok=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=(
            "Sync packaging/acp-registry/workbee/agent.json with a release "
            "version and a sha256sum-format checksum list."
        )
    )
    parser.add_argument(
        "--agent",
        type=Path,
        default=default_agent_path(),
        help="path to agent.json (default: %(default)s)",
    )
    parser.add_argument(
        "--version",
        help="release version to sync, e.g. 0.5.0 or v0.5.0 "
        "(required unless --check is used without it)",
    )
    parser.add_argument(
        "--sums",
        type=Path,
        help="sha256sum-format file with one '<hex>  <archive>' line per "
        "platform (required unless --check is used without it)",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="validate only; never modify the agent file",
    )
    args = parser.parse_args(argv)

    try:
        data = load_agent(args.agent)

        if args.check:
            expected_version = (
                normalize_version(args.version) if args.version else None
            )
            expected_sha256 = (
                sha256_by_platform(parse_sums_file(args.sums))
                if args.sums
                else None
            )
            errors = validate_agent(data, expected_version, expected_sha256)
            if errors:
                for error in errors:
                    print(f"error: {error}", file=sys.stderr)
                return 1
            print(f"OK: {args.agent} is consistent")
            return 0

        if not args.version:
            parser.error("--version is required unless --check is used")
        if not args.sums:
            parser.error("--sums is required unless --check is used")

        version = normalize_version(args.version)
        sha256_by_platform_map = sha256_by_platform(parse_sums_file(args.sums))
        updated = build_updated_agent(data, version, sha256_by_platform_map)
        errors = validate_agent(updated, version, sha256_by_platform_map)
        if errors:
            raise SyncError("; ".join(errors))
        content = dump_agent(updated)
        write_agent(args.agent, content)
        print(f"Updated {args.agent} to version {version}")
        return 0
    except SyncError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
