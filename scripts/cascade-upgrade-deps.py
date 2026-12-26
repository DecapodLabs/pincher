#!/usr/bin/env python3
"""Tier 2 Dependency Cascade Receiver & Auto-Upgrader for DecapodLabs/pincher.

Independently queries crates.io (/api/v1/crates/decapod) and GitHub Releases
(DecapodLabs/decapod) for the latest stable non-draft, non-prerelease `decapod`
version, verifying exact crates.io + GitHub Release parity with zero trust in
external repository_dispatch payloads.

Enforces:
  - Fail-closed upstream completeness (exit 3, `status: "waiting_on_upstream"`,
    zero file edits whenever crates.io or GitHub Release is missing, non-stable,
    or skewed).
  - Strict monotonicity (exit 4, `status: "downgrade_refused"`, zero file edits
    whenever upstream latest is older than Pincher's pinned `decapod_kernel`).
  - Idempotency (exit 0, `status: "converged"`, zero file edits when already aligned).
  - Transactional updates on `--apply`: atomically updates `decapod_kernel`'s exact
    version pin (`=X.Y.Z`) in `Cargo.toml` preserving formatting and features, then
    runs `cargo update -p decapod` to refresh `Cargo.lock` (rolling back `Cargo.toml`
    on `cargo update` failure).

Python 3.9+ standard library only (zero third-party dependencies).
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

SCHEMA_VERSION = "pincher.cascade_upgrade.v1"
USER_AGENT = "DecapodLabs-Pincher-Cascade/1.0 (+https://github.com/DecapodLabs/pincher)"

GITHUB_API_BASE = "https://api.github.com"
CRATES_API_BASE = "https://crates.io/api/v1"

UPSTREAM_REPO = "DecapodLabs/decapod"
UPSTREAM_CRATE = "decapod"
CARGO_DEP_KEY = "decapod_kernel"

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CARGO_TOML = REPO_ROOT / "Cargo.toml"

EXIT_OK = 0
EXIT_ERROR = 1
EXIT_WAITING_ON_UPSTREAM = 3
EXIT_DOWNGRADE_REFUSED = 4

SEMVER_RE = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")


class CascadeError(RuntimeError):
    """Raised on malformed Cargo.toml, fixtures, cargo failures, or API errors."""


def parse_semver(value: str) -> Tuple[int, int, int]:
    if not isinstance(value, str):
        raise ValueError(f"Invalid semver: {value!r}")
    match = SEMVER_RE.fullmatch(value.strip())
    if not match:
        raise ValueError(f"Invalid strict semver X.Y.Z: {value!r}")
    return (int(match.group(1)), int(match.group(2)), int(match.group(3)))


def format_utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _normalize_cargo_version(raw: str) -> str:
    cleaned = raw.strip().lstrip("=^~>< ")
    parse_semver(cleaned)
    return cleaned


def parse_cargo_dep_version(content: str, key: str = CARGO_DEP_KEY) -> str:
    """Extract a dependency's strict X.Y.Z semver version from Cargo.toml."""
    escaped = re.escape(key)

    # 1) Direct string assignment: `key = "=0.203.0"`
    m_str = re.search(rf'^\s*{escaped}\s*=\s*["\']([^"\']+)["\']', content, re.M)
    if m_str:
        return _normalize_cargo_version(m_str.group(1))

    # 2) Inline table assignment: `key = { package = "decapod", version = "=0.203.0", ... }`
    m_inline = re.search(rf'^\s*{escaped}\s*=\s*\{{([^}}]+)\}}', content, re.M)
    if m_inline:
        m_ver = re.search(r'\bversion\s*=\s*["\']([^"\']+)["\']', m_inline.group(1))
        if m_ver:
            return _normalize_cargo_version(m_ver.group(1))

    # 3) Table header: `[dependencies.<key>]` or `[workspace.dependencies.<key>]`
    header_re = re.compile(
        rf'^\s*\[(?:workspace\.)?dependencies\.{escaped}\]\s*$', re.M
    )
    m_hdr = header_re.search(content)
    if m_hdr:
        rest = content[m_hdr.end():]
        next_hdr = re.search(r'^\s*\[', rest, re.M)
        section = rest[: next_hdr.start()] if next_hdr else rest
        m_ver = re.search(r'^\s*version\s*=\s*["\']([^"\']+)["\']', section, re.M)
        if m_ver:
            return _normalize_cargo_version(m_ver.group(1))

    raise CascadeError(f"Could not find Cargo.toml semver version for dependency {key!r}")


def rewrite_cargo_dep_version(
    content: str,
    new_version: str,
    key: str = CARGO_DEP_KEY,
) -> str:
    """Deterministically rewrite a dependency version pin to `=X.Y.Z`, preserving formatting."""
    parse_semver(new_version)
    pinned = f"={new_version}"
    escaped = re.escape(key)

    # 1) Inline table: `decapod_kernel = { package = "decapod", version = "=0.203.0", default-features = false }`
    inline_re = re.compile(
        rf'^(?P<head>\s*{escaped}\s*=\s*\{{)(?P<body>[^}}]+)(?P<tail>\}}.*)$',
        re.M,
    )
    inline_matches = list(inline_re.finditer(content))
    if len(inline_matches) > 1:
        raise CascadeError(f"Multiple inline definitions found for {key!r} in Cargo.toml")
    if len(inline_matches) == 1:
        match = inline_matches[0]
        body = match.group("body")
        ver_re = re.compile(r'(\bversion\s*=\s*)(["\'])([^"\']+)(["\'])')
        ver_matches = list(ver_re.finditer(body))
        if len(ver_matches) != 1:
            raise CascadeError(
                f"Expected exactly 1 version field in inline table for {key!r}, found {len(ver_matches)}"
            )
        new_body = ver_re.sub(
            lambda vm: f"{vm.group(1)}{vm.group(2)}{pinned}{vm.group(4)}",
            body,
            count=1,
        )
        updated = (
            content[: match.start()]
            + match.group("head")
            + new_body
            + match.group("tail")
            + content[match.end():]
        )
        if parse_cargo_dep_version(updated, key) != new_version:
            raise CascadeError(f"Post-rewrite verification failed for inline {key!r}")
        return updated

    # 2) Direct string assignment: `decapod_kernel = "=0.203.0"`
    str_re = re.compile(
        rf'^(\s*{escaped}\s*=\s*)(["\'])([^"\']+)(["\'])(.*)$',
        re.M,
    )
    str_matches = list(str_re.finditer(content))
    if len(str_matches) > 1:
        raise CascadeError(f"Multiple string definitions found for {key!r} in Cargo.toml")
    if len(str_matches) == 1:
        updated = str_re.sub(
            lambda m: f"{m.group(1)}{m.group(2)}{pinned}{m.group(4)}{m.group(5)}",
            content,
            count=1,
        )
        if parse_cargo_dep_version(updated, key) != new_version:
            raise CascadeError(f"Post-rewrite verification failed for string {key!r}")
        return updated

    # 3) Table header: `[dependencies.<key>]` or `[workspace.dependencies.<key>]`
    header_re = re.compile(
        rf'^\s*\[(?:workspace\.)?dependencies\.{escaped}\]\s*$', re.M
    )
    hdr_matches = list(header_re.finditer(content))
    if len(hdr_matches) > 1:
        raise CascadeError(f"Multiple table headers found for {key!r} in Cargo.toml")
    if len(hdr_matches) == 1:
        m_hdr = hdr_matches[0]
        rest = content[m_hdr.end():]
        next_hdr = re.search(r'^\s*\[', rest, re.M)
        section_end = m_hdr.end() + (next_hdr.start() if next_hdr else len(rest))
        section = content[m_hdr.end():section_end]
        ver_re = re.compile(r'^(\s*version\s*=\s*)(["\'])([^"\']+)(["\'])(.*)$', re.M)
        ver_matches = list(ver_re.finditer(section))
        if len(ver_matches) != 1:
            raise CascadeError(
                f"Expected exactly 1 version field under table for {key!r}, found {len(ver_matches)}"
            )
        new_section = ver_re.sub(
            lambda vm: f"{vm.group(1)}{vm.group(2)}{pinned}{vm.group(4)}{vm.group(5)}",
            section,
            count=1,
        )
        updated = content[: m_hdr.end()] + new_section + content[section_end:]
        if parse_cargo_dep_version(updated, key) != new_version:
            raise CascadeError(f"Post-rewrite verification failed for table {key!r}")
        return updated

    raise CascadeError(f"Could not find {key!r} definition in Cargo.toml to rewrite")


def is_stable_release(release: Dict[str, Any]) -> bool:
    if not isinstance(release, dict):
        return False
    tag = str(release.get("tag_name") or "").strip()
    return (
        not bool(release.get("draft", False))
        and not bool(release.get("prerelease", False))
        and tag.startswith("v")
        and bool(SEMVER_RE.fullmatch(tag[1:]))
    )


def select_latest_stable_release(
    releases: Sequence[Dict[str, Any]],
) -> Optional[Dict[str, Any]]:
    stable = [rel for rel in releases if is_stable_release(rel)]
    if not stable:
        return None
    return max(stable, key=lambda rel: parse_semver(str(rel["tag_name"])[1:]))


def _atomic_write_preserving_mode(target: Path, content: str) -> None:
    st = target.stat()
    fd, tmp_name = tempfile.mkstemp(
        prefix=f".{target.name}.", suffix=".tmp", dir=str(target.parent)
    )
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(content)
        shutil.copymode(target, tmp_path)
        os.chmod(tmp_path, st.st_mode)
        os.replace(tmp_path, target)
    except Exception:
        try:
            tmp_path.unlink(missing_ok=True)
        except Exception:
            pass
        raise


def _discover_github_token() -> Optional[str]:
    for env_key in ("GITHUB_TOKEN", "GH_TOKEN"):
        val = (os.environ.get(env_key) or "").strip()
        if val:
            return val
    gh_path = shutil.which("gh")
    if not gh_path:
        return None
    try:
        proc = subprocess.run(
            [gh_path, "auth", "token"],
            check=False,
            capture_output=True,
            text=True,
            timeout=5,
        )
        if proc.returncode == 0 and proc.stdout.strip():
            return proc.stdout.strip()
    except Exception:
        return None
    return None


class UpstreamResolver:
    def fetch_releases(self, repo: str) -> List[Dict[str, Any]]:
        raise NotImplementedError

    def fetch_crate_version(self, crate_name: str) -> Optional[str]:
        raise NotImplementedError


class LiveUpstreamResolver(UpstreamResolver):
    def __init__(
        self,
        github_api_base: str = GITHUB_API_BASE,
        crates_api_base: str = CRATES_API_BASE,
        token: Optional[str] = None,
        timeout: int = 20,
    ) -> None:
        self.github_api_base = github_api_base.rstrip("/")
        self.crates_api_base = crates_api_base.rstrip("/")
        self.token = token if token is not None else _discover_github_token()
        self.timeout = timeout

    def _github_headers(self) -> Dict[str, str]:
        headers = {
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": USER_AGENT,
        }
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        return headers

    def _get_json(self, url: str, headers: Dict[str, str]) -> Any:
        req = urllib.request.Request(url, headers=headers, method="GET")
        with urllib.request.urlopen(req, timeout=self.timeout) as resp:
            return json.loads(resp.read().decode("utf-8"))

    def fetch_releases(self, repo: str) -> List[Dict[str, Any]]:
        url = f"{self.github_api_base}/repos/{repo}/releases?per_page=20"
        data = self._get_json(url, self._github_headers())
        if not isinstance(data, list):
            raise CascadeError(f"Unexpected GitHub releases payload for {repo}")
        return data

    def fetch_crate_version(self, crate_name: str) -> Optional[str]:
        quoted = urllib.parse.quote(crate_name, safe="")
        url = f"{self.crates_api_base}/crates/{quoted}"
        headers = {"Accept": "application/json", "User-Agent": USER_AGENT}
        try:
            data = self._get_json(url, headers)
        except urllib.error.HTTPError as exc:
            if exc.code == 404:
                return None
            raise
        crate = data.get("crate") if isinstance(data, dict) else None
        if not isinstance(crate, dict):
            return None
        if "max_stable_version" in crate:
            ver = crate.get("max_stable_version")
        else:
            ver = crate.get("max_version")
        return str(ver).strip() if ver else None


class FixtureUpstreamResolver(UpstreamResolver):
    """Offline deterministic resolver backed by --fixtures-json for unit tests."""

    def __init__(self, fixture_data: Dict[str, Any]) -> None:
        if not isinstance(fixture_data, dict):
            raise CascadeError("Fixtures JSON root must be an object")
        self.data = fixture_data

    @classmethod
    def from_path(cls, path: Path) -> "FixtureUpstreamResolver":
        try:
            raw = json.loads(path.read_text(encoding="utf-8"))
        except Exception as exc:
            raise CascadeError(f"Failed to load fixtures JSON {path}: {exc}") from exc
        return cls(raw)

    def fetch_releases(self, repo: str) -> List[Dict[str, Any]]:
        releases_map = self.data.get("releases") or {}
        entries = releases_map.get(repo, [])
        if not isinstance(entries, list):
            raise CascadeError(f"Fixture releases for {repo} must be a list")
        return entries

    def fetch_crate_version(self, crate_name: str) -> Optional[str]:
        crates_map = self.data.get("crates") or {}
        val = crates_map.get(crate_name)
        return str(val).strip() if val is not None else None


def evaluate_upstream(
    resolver: UpstreamResolver,
) -> Tuple[Dict[str, Dict[str, Any]], List[str]]:
    """Independently verify DecapodLabs/decapod GitHub Release and crates.io parity."""
    releases = resolver.fetch_releases(UPSTREAM_REPO)
    latest = select_latest_stable_release(releases)
    tag = str(latest["tag_name"]).strip() if latest else None
    github_version = tag[1:] if tag else None
    published_at = latest.get("published_at") if latest else None
    crate_version = resolver.fetch_crate_version(UPSTREAM_CRATE)

    blockers: List[str] = []
    if latest is None:
        blockers.append(
            f"{UPSTREAM_CRATE}: no stable non-draft, non-prerelease GitHub release found in {UPSTREAM_REPO}"
        )
    if crate_version is None:
        blockers.append(f"{UPSTREAM_CRATE}: not published on crates.io")
    elif not SEMVER_RE.fullmatch(crate_version):
        blockers.append(
            f"{UPSTREAM_CRATE}: crates.io version is not strict stable semver ({crate_version})"
        )
    elif github_version and crate_version != github_version:
        blockers.append(
            f"{UPSTREAM_CRATE}: crates.io ({crate_version}) != GitHub release ({github_version})"
        )

    entry: Dict[str, Any] = {
        "repo": UPSTREAM_REPO,
        "crate": UPSTREAM_CRATE,
        "tag": tag,
        "github_version": github_version,
        "crate_version": crate_version,
        "version": github_version if (github_version and github_version == crate_version) else None,
        "published_at": published_at,
        "verified": len(blockers) == 0,
        "blockers": blockers,
    }
    return {"decapod": entry}, blockers


def _display_path(path: Path) -> str:
    try:
        return path.resolve().relative_to(REPO_ROOT.resolve()).as_posix()
    except ValueError:
        return str(path)


def run_cargo_update(cargo_toml: Path, cargo_bin: str = "cargo") -> None:
    cmd = [cargo_bin, "update", "-p", UPSTREAM_CRATE, "--manifest-path", str(cargo_toml)]
    proc = subprocess.run(
        cmd,
        cwd=str(cargo_toml.parent),
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        raise CascadeError(
            f"`{' '.join(cmd)}` failed with exit code {proc.returncode}: {detail}"
        )


def run_cascade_upgrade(
    resolver: UpstreamResolver,
    cargo_toml: Path = DEFAULT_CARGO_TOML,
    *,
    apply: bool = False,
    cargo_bin: str = "cargo",
    skip_cargo_update: bool = False,
) -> Tuple[Dict[str, Any], int]:
    """Run independent verification and optionally apply Cargo.toml + Cargo.lock upgrade."""
    if not cargo_toml.is_file():
        raise CascadeError(f"Cargo.toml not found: {cargo_toml}")

    original_toml = cargo_toml.read_text(encoding="utf-8")
    previous_version = parse_cargo_dep_version(original_toml, CARGO_DEP_KEY)
    upstream, upstream_blockers = evaluate_upstream(resolver)

    base_payload: Dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "checked_at": format_utc_now(),
        "cargo_toml": _display_path(cargo_toml),
        "dependency_key": CARGO_DEP_KEY,
        "package": UPSTREAM_CRATE,
        "applied": False,
        "cargo_lock_updated": False,
        "previous_version": previous_version,
        "upstream": upstream,
    }

    # 1. Fail closed if crates.io or GitHub Release is incomplete or skewed.
    if upstream_blockers:
        payload = dict(base_payload)
        payload.update(
            {
                "status": "waiting_on_upstream",
                "next_version": previous_version,
                "changes": {},
                "blockers": upstream_blockers,
            }
        )
        return payload, EXIT_WAITING_ON_UPSTREAM

    latest_version = str(upstream["decapod"]["version"])

    # 2. Refuse downgrades strictly (exit 4, zero file edits).
    if parse_semver(latest_version) < parse_semver(previous_version):
        msg = (
            f"{CARGO_DEP_KEY}: refusing downgrade from {previous_version} to {latest_version}"
        )
        payload = dict(base_payload)
        payload.update(
            {
                "status": "downgrade_refused",
                "next_version": previous_version,
                "changes": {},
                "downgrades": [msg],
                "blockers": [msg],
            }
        )
        return payload, EXIT_DOWNGRADE_REFUSED

    # 3. Idempotent no-op when already converged.
    if latest_version == previous_version:
        payload = dict(base_payload)
        payload.update(
            {
                "status": "converged",
                "next_version": previous_version,
                "changes": {},
                "blockers": [],
            }
        )
        return payload, EXIT_OK

    changes = {
        CARGO_DEP_KEY: {
            "from": f"={previous_version}",
            "to": f"={latest_version}",
        }
    }

    if not apply:
        payload = dict(base_payload)
        payload.update(
            {
                "status": "dry_run_update",
                "applied": False,
                "cargo_lock_updated": False,
                "next_version": latest_version,
                "changes": changes,
                "blockers": [],
            }
        )
        return payload, EXIT_OK

    # 4. Transactionally apply Cargo.toml update and refresh Cargo.lock via `cargo update -p decapod`.
    updated_toml = rewrite_cargo_dep_version(original_toml, latest_version, CARGO_DEP_KEY)
    _atomic_write_preserving_mode(cargo_toml, updated_toml)
    cargo_lock_updated = False
    if not skip_cargo_update:
        try:
            run_cargo_update(cargo_toml, cargo_bin=cargo_bin)
            cargo_lock_updated = True
        except Exception:
            # Roll back Cargo.toml atomically if lockfile update fails.
            _atomic_write_preserving_mode(cargo_toml, original_toml)
            raise

    payload = dict(base_payload)
    payload.update(
        {
            "status": "updated",
            "applied": True,
            "cargo_lock_updated": cargo_lock_updated,
            "next_version": latest_version,
            "changes": changes,
            "blockers": [],
        }
    )
    return payload, EXIT_OK


def render_markdown_summary(result: Dict[str, Any]) -> str:
    status = result.get("status", "unknown")
    prev_ver = result.get("previous_version", "?")
    next_ver = result.get("next_version", "?")
    upstream = (result.get("upstream") or {}).get("decapod") or {}
    blockers = result.get("blockers") or []

    lines: List[str] = [
        "## Pincher Dependency Cascade Evaluation",
        "",
        f"- **Status:** `{status}`",
        f"- **Applied:** `{str(bool(result.get('applied'))).lower()}`",
        f"- **Cargo.lock Updated:** `{str(bool(result.get('cargo_lock_updated'))).lower()}`",
        f"- **Embedded `decapod_kernel` Pin:** `={prev_ver}` -> `={next_ver}`",
        f"- **Upstream `DecapodLabs/decapod` Release:** `{upstream.get('tag') or 'none'}` (`crates.io`: `{upstream.get('crate_version') or 'none'}`)",
        "",
    ]
    if blockers:
        lines.append("### Blockers")
        lines.append("")
        for item in blockers:
            lines.append(f"- {item}")
        lines.append("")
    return "\n".join(lines)


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=(
            "Independently verify latest stable DecapodLabs/decapod release and crates.io "
            "parity, and deterministically upgrade Pincher's embedded decapod_kernel pin."
        )
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--dry-run",
        action="store_true",
        default=False,
        help="Evaluate upstream releases and print planned update without editing files (default).",
    )
    mode.add_argument(
        "--apply",
        action="store_true",
        default=False,
        help="Update Cargo.toml decapod_kernel pin and run `cargo update -p decapod` when ready.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        default=False,
        help="Emit structured JSON output on stdout.",
    )
    parser.add_argument(
        "--cargo-toml",
        type=Path,
        default=DEFAULT_CARGO_TOML,
        help=f"Path to Cargo.toml (default: {DEFAULT_CARGO_TOML})",
    )
    parser.add_argument(
        "--fixtures-json",
        type=Path,
        default=None,
        help="Path to offline JSON fixture replacing live GitHub/crates.io API queries.",
    )
    parser.add_argument(
        "--github-api-base",
        default=os.environ.get("GITHUB_API_BASE") or GITHUB_API_BASE,
        help=f"GitHub API base URL (default: {GITHUB_API_BASE})",
    )
    parser.add_argument(
        "--crates-api-base",
        default=os.environ.get("CRATES_API_BASE") or CRATES_API_BASE,
        help=f"crates.io API base URL (default: {CRATES_API_BASE})",
    )
    parser.add_argument(
        "--cargo-bin",
        default="cargo",
        help="Cargo executable to invoke for `cargo update -p decapod` (default: cargo).",
    )
    parser.add_argument(
        "--skip-cargo-update",
        action="store_true",
        default=False,
        help="Skip invoking `cargo update -p decapod` during --apply (for offline tests).",
    )
    parser.add_argument(
        "--summary-file",
        type=Path,
        default=None,
        help="Optional Markdown file path (e.g. $GITHUB_STEP_SUMMARY) to append a summary.",
    )
    return parser


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    try:
        if args.fixtures_json is not None:
            resolver: UpstreamResolver = FixtureUpstreamResolver.from_path(args.fixtures_json)
        else:
            resolver = LiveUpstreamResolver(
                github_api_base=args.github_api_base,
                crates_api_base=args.crates_api_base,
            )

        result, exit_code = run_cascade_upgrade(
            resolver,
            cargo_toml=args.cargo_toml,
            apply=bool(args.apply),
            cargo_bin=args.cargo_bin,
            skip_cargo_update=bool(args.skip_cargo_update),
        )
    except Exception as exc:
        err_payload = {
            "schema_version": SCHEMA_VERSION,
            "checked_at": format_utc_now(),
            "status": "error",
            "applied": False,
            "error": str(exc),
        }
        if args.json:
            print(json.dumps(err_payload, indent=2, sort_keys=True))
        else:
            print(f"error: {exc}", file=sys.stderr)
        return EXIT_ERROR

    if args.summary_file is not None:
        summary_md = render_markdown_summary(result)
        with args.summary_file.open("a", encoding="utf-8") as handle:
            handle.write(summary_md)
            if not summary_md.endswith("\n"):
                handle.write("\n")

    if args.json:
        print(json.dumps(result, indent=2, sort_keys=True))
    else:
        print(render_markdown_summary(result), end="")

    return exit_code


if __name__ == "__main__":
    sys.exit(main())
