#!/usr/bin/env python3
"""Unit tests for scripts/cascade-upgrade-deps.py and Pincher release/cascade workflows.

Run via:
  python3 -m unittest discover -s scripts -p 'test_*.py' -v
"""
from __future__ import annotations

import http.server
import importlib.util
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / "scripts" / "cascade-upgrade-deps.py"
CARGO_TOML_SRC = REPO_ROOT / "Cargo.toml"
RELEASE_TOML = REPO_ROOT / ".github" / "release.toml"
RELEASE_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "release.yml"
CASCADE_UPGRADE_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "cascade-upgrade.yml"
DECAPOD_VALIDATE_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "decapod-validate.yml"
RETIRED_PUBLISH_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "publish-crates.yml"


def _load_module():
    spec = importlib.util.spec_from_file_location("cascade_upgrade_deps", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


cascade = _load_module()


def _make_fixture(
    *,
    github_ver: Optional[str] = "0.204.0",
    crate_ver: Optional[str] = "0.204.0",
    extra_releases: Optional[List[Dict[str, Any]]] = None,
) -> Dict[str, Any]:
    releases: List[Dict[str, Any]] = [
        {
            "tag_name": "v9.9.9-rc.1",
            "draft": False,
            "prerelease": True,
            "published_at": "2026-12-24T00:00:00Z",
        },
        {
            "tag_name": "v9.9.9",
            "draft": True,
            "prerelease": False,
            "published_at": "2026-12-24T01:00:00Z",
        },
    ]
    if github_ver is not None:
        releases.append(
            {
                "tag_name": f"v{github_ver}",
                "draft": False,
                "prerelease": False,
                "published_at": "2026-12-25T00:00:00Z",
            }
        )
    if extra_releases:
        releases.extend(extra_releases)

    crates: Dict[str, Optional[str]] = {}
    if crate_ver is not None:
        crates["decapod"] = crate_ver

    return {
        "releases": {
            "DecapodLabs/decapod": releases,
        },
        "crates": crates,
    }


def _copy_cargo_toml(tmp_dir: Path) -> Path:
    dst = tmp_dir / "Cargo.toml"
    shutil.copy2(CARGO_TOML_SRC, dst)
    return dst


def _make_mock_cargo(tmp_dir: Path, *, exit_code: int = 0) -> Tuple[Path, Path]:
    log_path = tmp_dir / "mock_cargo_args.json"
    mock_cargo = tmp_dir / "mock-cargo"
    mock_cargo.write_text(
        f"#!{sys.executable}\n"
        "import json, sys\n"
        f"open({str(log_path)!r}, 'w', encoding='utf-8').write(json.dumps(sys.argv[1:]))\n"
        f"if {exit_code} != 0:\n"
        "    sys.stderr.write('simulated cargo update failure\\n')\n"
        f"sys.exit({exit_code})\n",
        encoding="utf-8",
    )
    mock_cargo.chmod(mock_cargo.stat().st_mode | stat.S_IXUSR)
    return mock_cargo, log_path


def _run_cli(args: List[str]) -> Tuple[int, Dict[str, Any], str]:
    proc = subprocess.run(
        [sys.executable, str(SCRIPT_PATH)] + args,
        capture_output=True,
        text=True,
        check=False,
    )
    payload = json.loads(proc.stdout) if proc.stdout.strip().startswith("{") else {}
    return proc.returncode, payload, proc.stderr


class TestCascadeUpgradeDeps(unittest.TestCase):
    def test_converged_noop_makes_zero_edits_and_skips_cargo_update(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            cargo_toml = _copy_cargo_toml(tmp_dir)
            current_ver = cascade.parse_cargo_dep_version(
                cargo_toml.read_text(encoding="utf-8")
            )
            before_bytes = cargo_toml.read_bytes()
            mock_cargo, log_path = _make_mock_cargo(tmp_dir)

            fixture_path = tmp_dir / "converged.json"
            fixture_path.write_text(
                json.dumps(_make_fixture(github_ver=current_ver, crate_ver=current_ver)),
                encoding="utf-8",
            )

            rc, payload, stderr = _run_cli(
                [
                    "--apply",
                    "--json",
                    "--fixtures-json",
                    str(fixture_path),
                    "--cargo-toml",
                    str(cargo_toml),
                    "--cargo-bin",
                    str(mock_cargo),
                ]
            )
            self.assertEqual(rc, 0, msg=stderr)
            self.assertEqual(payload["status"], "converged")
            self.assertFalse(payload["applied"])
            self.assertFalse(payload["cargo_lock_updated"])
            self.assertEqual(payload["previous_version"], current_ver)
            self.assertEqual(payload["next_version"], current_ver)
            self.assertEqual(payload["changes"], {})
            self.assertEqual(cargo_toml.read_bytes(), before_bytes)
            self.assertFalse(log_path.exists(), "cargo update must not run when converged")

    def test_clean_upgrade_preserves_formatting_runs_cargo_update_and_converges(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            cargo_toml = _copy_cargo_toml(tmp_dir)
            orig_text = cargo_toml.read_text(encoding="utf-8")
            orig_ver = cascade.parse_cargo_dep_version(orig_text)
            major, minor, patch = cascade.parse_semver(orig_ver)
            next_ver = f"{major}.{minor + 1}.0"

            mock_cargo, log_path = _make_mock_cargo(tmp_dir, exit_code=0)
            summary_path = tmp_dir / "summary.md"
            fixture_path = tmp_dir / "upgrade.json"
            fixture_path.write_text(
                json.dumps(_make_fixture(github_ver=next_ver, crate_ver=next_ver)),
                encoding="utf-8",
            )

            # 1. Dry run leaves Cargo.toml untouched and skips cargo update.
            rc_dry, dry_payload, stderr_dry = _run_cli(
                [
                    "--dry-run",
                    "--json",
                    "--fixtures-json",
                    str(fixture_path),
                    "--cargo-toml",
                    str(cargo_toml),
                    "--cargo-bin",
                    str(mock_cargo),
                ]
            )
            self.assertEqual(rc_dry, 0, msg=stderr_dry)
            self.assertEqual(dry_payload["status"], "dry_run_update")
            self.assertFalse(dry_payload["applied"])
            self.assertEqual(dry_payload["next_version"], next_ver)
            self.assertEqual(cargo_toml.read_text(encoding="utf-8"), orig_text)
            self.assertFalse(log_path.exists())

            # 2. Apply updates Cargo.toml deterministically and runs `cargo update -p decapod`.
            rc_apply, payload, stderr_apply = _run_cli(
                [
                    "--apply",
                    "--json",
                    "--fixtures-json",
                    str(fixture_path),
                    "--cargo-toml",
                    str(cargo_toml),
                    "--cargo-bin",
                    str(mock_cargo),
                    "--summary-file",
                    str(summary_path),
                ]
            )
            self.assertEqual(rc_apply, 0, msg=stderr_apply)
            self.assertEqual(payload["status"], "updated")
            self.assertTrue(payload["applied"])
            self.assertTrue(payload["cargo_lock_updated"])
            self.assertEqual(payload["previous_version"], orig_ver)
            self.assertEqual(payload["next_version"], next_ver)
            self.assertEqual(
                payload["changes"]["decapod_kernel"],
                {"from": f"={orig_ver}", "to": f"={next_ver}"},
            )

            updated_text = cargo_toml.read_text(encoding="utf-8")
            self.assertIn(
                f'decapod_kernel = {{ package = "decapod", version = "={next_ver}", default-features = false }}',
                updated_text,
            )
            self.assertEqual(
                updated_text.replace(f'version = "={next_ver}"', f'version = "={orig_ver}"'),
                orig_text,
            )
            self.assertTrue(log_path.is_file())
            self.assertEqual(
                json.loads(log_path.read_text(encoding="utf-8")),
                ["update", "-p", "decapod", "--manifest-path", str(cargo_toml)],
            )
            summary_md = summary_path.read_text(encoding="utf-8")
            self.assertIn("## Pincher Dependency Cascade Evaluation", summary_md)
            self.assertIn(f"`={orig_ver}` -> `={next_ver}`", summary_md)

            # 3. Second --apply run converges idempotently with zero edits.
            log_path.unlink()
            rc_second, payload_second, stderr_second = _run_cli(
                [
                    "--apply",
                    "--json",
                    "--fixtures-json",
                    str(fixture_path),
                    "--cargo-toml",
                    str(cargo_toml),
                    "--cargo-bin",
                    str(mock_cargo),
                ]
            )
            self.assertEqual(rc_second, 0, msg=stderr_second)
            self.assertEqual(payload_second["status"], "converged")
            self.assertFalse(payload_second["applied"])
            self.assertFalse(log_path.exists())

    def test_cargo_update_failure_rolls_back_cargo_toml_atomically(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            cargo_toml = _copy_cargo_toml(tmp_dir)
            before_bytes = cargo_toml.read_bytes()
            mock_cargo, _ = _make_mock_cargo(tmp_dir, exit_code=101)
            fixture_path = tmp_dir / "upgrade.json"
            fixture_path.write_text(
                json.dumps(_make_fixture(github_ver="0.999.0", crate_ver="0.999.0")),
                encoding="utf-8",
            )

            rc, payload, _ = _run_cli(
                [
                    "--apply",
                    "--json",
                    "--fixtures-json",
                    str(fixture_path),
                    "--cargo-toml",
                    str(cargo_toml),
                    "--cargo-bin",
                    str(mock_cargo),
                ]
            )
            self.assertEqual(rc, 1)
            self.assertEqual(payload["status"], "error")
            self.assertFalse(payload["applied"])
            self.assertIn("simulated cargo update failure", payload["error"])
            self.assertEqual(
                cargo_toml.read_bytes(),
                before_bytes,
                "Cargo.toml must be rolled back verbatim if cargo update fails",
            )

    def test_downgrade_refusal_exits_4_with_zero_edits(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            cargo_toml = _copy_cargo_toml(tmp_dir)
            before_bytes = cargo_toml.read_bytes()
            mock_cargo, log_path = _make_mock_cargo(tmp_dir)
            fixture_path = tmp_dir / "downgrade.json"
            fixture_path.write_text(
                json.dumps(_make_fixture(github_ver="0.185.0", crate_ver="0.185.0")),
                encoding="utf-8",
            )

            rc, payload, _ = _run_cli(
                [
                    "--apply",
                    "--json",
                    "--fixtures-json",
                    str(fixture_path),
                    "--cargo-toml",
                    str(cargo_toml),
                    "--cargo-bin",
                    str(mock_cargo),
                ]
            )
            self.assertEqual(rc, 4)
            self.assertEqual(payload["status"], "downgrade_refused")
            self.assertFalse(payload["applied"])
            self.assertTrue(payload["downgrades"])
            self.assertEqual(cargo_toml.read_bytes(), before_bytes)
            self.assertFalse(log_path.exists())

    def test_incomplete_upstream_exits_3_with_zero_edits(self) -> None:
        cases = [
            ("crates_lagging", _make_fixture(github_ver="0.205.0", crate_ver="0.204.0")),
            ("github_lagging", _make_fixture(github_ver="0.204.0", crate_ver="0.205.0")),
            ("no_stable_github_release", _make_fixture(github_ver=None, crate_ver="0.205.0")),
            ("missing_crate", _make_fixture(github_ver="0.205.0", crate_ver=None)),
            ("prerelease_crate", _make_fixture(github_ver="0.205.0", crate_ver="0.205.0-rc.1")),
        ]
        for label, fixture in cases:
            with self.subTest(case=label), tempfile.TemporaryDirectory() as tmp:
                tmp_dir = Path(tmp)
                cargo_toml = _copy_cargo_toml(tmp_dir)
                before_bytes = cargo_toml.read_bytes()
                fixture_path = tmp_dir / f"{label}.json"
                fixture_path.write_text(json.dumps(fixture), encoding="utf-8")

                rc, payload, _ = _run_cli(
                    [
                        "--apply",
                        "--json",
                        "--skip-cargo-update",
                        "--fixtures-json",
                        str(fixture_path),
                        "--cargo-toml",
                        str(cargo_toml),
                    ]
                )
                self.assertEqual(rc, 3, msg=f"case={label} payload={payload}")
                self.assertEqual(payload["status"], "waiting_on_upstream")
                self.assertFalse(payload["applied"])
                self.assertTrue(payload["blockers"])
                self.assertEqual(cargo_toml.read_bytes(), before_bytes)

    def test_cargo_toml_parse_and_rewrite_across_all_dependency_styles(self) -> None:
        styles = {
            "inline": (
                '[dependencies]\n'
                'decapod_kernel = { package = "decapod", version = "=0.203.0", default-features = false }\n',
                'decapod_kernel = { package = "decapod", version = "=0.210.1", default-features = false }',
            ),
            "string": (
                '[dependencies]\ndecapod_kernel = "=0.203.0" # pinned\n',
                'decapod_kernel = "=0.210.1" # pinned',
            ),
            "table": (
                '[dependencies.decapod_kernel]\n'
                'package = "decapod"\n'
                'version = "=0.203.0"\n'
                'default-features = false\n',
                'version = "=0.210.1"',
            ),
        }
        for name, (src, expected_snippet) in styles.items():
            with self.subTest(style=name):
                self.assertEqual(cascade.parse_cargo_dep_version(src), "0.203.0")
                rewritten = cascade.rewrite_cargo_dep_version(src, "0.210.1")
                self.assertIn(expected_snippet, rewritten)
                self.assertEqual(cascade.parse_cargo_dep_version(rewritten), "0.210.1")

    def test_live_http_resolver_verifies_github_and_crates_io_parity(self) -> None:
        class MockApiHandler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                if self.path.startswith("/repos/DecapodLabs/decapod/releases"):
                    body = json.dumps(
                        [
                            {"tag_name": "v0.299.0-beta.1", "draft": False, "prerelease": True},
                            {"tag_name": "v0.299.0", "draft": True, "prerelease": False},
                            {"tag_name": "v0.250.2", "draft": False, "prerelease": False, "published_at": "2026-12-25T12:00:00Z"},
                            {"tag_name": "v0.250.1", "draft": False, "prerelease": False, "published_at": "2026-12-24T12:00:00Z"},
                        ]
                    ).encode("utf-8")
                elif self.path == "/crates/decapod":
                    body = json.dumps(
                        {"crate": {"id": "decapod", "max_stable_version": "0.250.2", "max_version": "0.299.0-beta.1"}}
                    ).encode("utf-8")
                else:
                    self.send_response(404)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

        server = http.server.HTTPServer(("127.0.0.1", 0), MockApiHandler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            api_base = f"http://127.0.0.1:{server.server_port}"
            with tempfile.TemporaryDirectory() as tmp:
                cargo_toml = _copy_cargo_toml(Path(tmp))
                rc, payload, stderr = _run_cli(
                    [
                        "--dry-run",
                        "--json",
                        "--cargo-toml",
                        str(cargo_toml),
                        "--github-api-base",
                        api_base,
                        "--crates-api-base",
                        api_base,
                    ]
                )
        finally:
            server.shutdown()
            server.server_close()

        self.assertEqual(rc, 0, msg=stderr)
        self.assertEqual(payload["status"], "dry_run_update")
        self.assertEqual(payload["next_version"], "0.250.2")
        self.assertTrue(payload["upstream"]["decapod"]["verified"])


class TestWorkflowContractsAndSecurity(unittest.TestCase):
    def _assert_yaml_valid(self, path: Path) -> None:
        ruby = shutil.which("ruby")
        self.assertIsNotNone(ruby, "ruby must be installed for YAML validation")
        proc = subprocess.run(
            [ruby, "-ryaml", "-e", "YAML.load_file(ARGV[0])", str(path)],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(
            proc.returncode,
            0,
            msg=f"Invalid YAML in {path.name}: {proc.stderr}",
        )

    def _assert_no_unsafe_expression_interpolation(self, path: Path) -> None:
        text = path.read_text(encoding="utf-8")
        # Never interpolate untrusted inputs, event payloads, or head_ref directly in run: scripts.
        in_run_block = False
        run_indent = 0
        for lineno, line in enumerate(text.splitlines(), start=1):
            stripped = line.lstrip(" ")
            indent = len(line) - len(stripped)
            if in_run_block:
                if stripped and indent <= run_indent:
                    in_run_block = False
                else:
                    for forbidden in ("${{ inputs.", "${{ github.event.", "${{ github.head_ref"):
                        self.assertNotIn(
                            forbidden,
                            line,
                            msg=f"Unsafe inline expression {forbidden!r} inside run block at {path.name}:{lineno}",
                        )
                    continue
            if re.match(r"^(?:-\s+)?run:\s*[|>]", stripped):
                in_run_block = True
                run_indent = indent
            elif re.match(r"^(?:-\s+)?run:\s*\S", stripped):
                for forbidden in ("${{ inputs.", "${{ github.event.", "${{ github.head_ref"):
                    self.assertNotIn(
                        forbidden,
                        line,
                        msg=f"Unsafe inline expression {forbidden!r} in single-line run at {path.name}:{lineno}",
                    )

    def test_all_workflows_valid_yaml_and_injection_safe(self) -> None:
        for wf in (RELEASE_WORKFLOW, CASCADE_UPGRADE_WORKFLOW, DECAPOD_VALIDATE_WORKFLOW):
            self.assertTrue(wf.is_file(), f"Missing workflow: {wf}")
            self._assert_yaml_valid(wf)
            self._assert_no_unsafe_expression_interpolation(wf)
        self.assertFalse(
            RETIRED_PUBLISH_WORKFLOW.exists(),
            "Bare publish-crates.yml should be retired and replaced by release.yml",
        )

    def test_release_toml_and_workflow_invariants(self) -> None:
        self.assertTrue(RELEASE_TOML.is_file(), "Missing .github/release.toml")
        toml_text = RELEASE_TOML.read_text(encoding="utf-8")
        for needle in (
            "changelog_update = true",
            'changelog_path = "CHANGELOG.md"',
            'git_tag_name = "v{{ version }}"',
            'pr_labels = ["release"]',
            "allow_dirty = true",
        ):
            self.assertIn(needle, toml_text, msg=f".github/release.toml missing {needle!r}")

        wf_text = RELEASE_WORKFLOW.read_text(encoding="utf-8")
        for needle in (
            "release-plz/action@v0.5",
            "config: .github/release.toml",
            "CARGO_REGISTRY_TOKEN",
            "CASCADE_APP_ID",
            "CASCADE_APP_PRIVATE_KEY",
            "GH_APP_ID",
            "GH_APP_PRIVATE_KEY",
            "github.token",
            "macos-15",
            "timeout-minutes: 60",
            "Swatinem/rust-cache@v2",
            'shared-key: "pincher-release-darwin-arm64"',
            "cargo build --release --locked --bin pincher",
            "./target/release/pincher --version",
            "pincher-v${VERSION}-darwin-arm64.sha256",
            "shasum -a 256",
            "gh release upload",
            "--clobber",
            "emit-release-cascade",
            "skipped_unconfigured",
            "upstream-release-published",
            "decapodlabs.release_cascade.v1",
            "DecapodLabs/darkmatter",
            "DecapodLabs/homebrew-tap",
            "release_pr_only",
        ):
            self.assertIn(needle, wf_text, msg=f"release.yml missing {needle!r}")

    def test_cascade_upgrade_workflow_invariants(self) -> None:
        wf_text = CASCADE_UPGRADE_WORKFLOW.read_text(encoding="utf-8")
        for needle in (
            "repository_dispatch:",
            "types: [upstream-release-published]",
            "schedule:",
            "cron:",
            "workflow_dispatch:",
            "dry_run:",
            "group: cascade-upgrade-deps",
            "cancel-in-progress: false",
            "github.repository == 'DecapodLabs/pincher'",
            "scripts/cascade-upgrade-deps.py",
            "cargo fmt --check",
            "cargo clippy --all-targets -- -D warnings",
            "cargo test --locked",
            "cascade/deps-upgrade",
            "CASCADE_APP_ID",
            "CASCADE_APP_PRIVATE_KEY",
            "GH_APP_ID",
            "GH_APP_PRIVATE_KEY",
            "github.token",
            "gh pr merge",
            "--auto --squash",
        ):
            self.assertIn(needle, wf_text, msg=f"cascade-upgrade.yml missing {needle!r}")

    def test_decapod_validate_release_only_classification_invariants(self) -> None:
        wf_text = DECAPOD_VALIDATE_WORKFLOW.read_text(encoding="utf-8")
        for needle in (
            "id: classify_release",
            "cascade/deps-upgrade",
            'git diff --raw --no-renames "${CHANGE_BASE}..${CHANGE_HEAD}"',
            ":100644",
            "Cargo.toml|Cargo.lock",
            "release-plz-*|release-please--*",
            "Cargo.toml|Cargo.lock|CHANGELOG.md",
            'git diff --name-only "${CHANGE_BASE}..${CHANGE_HEAD}"',
            "CHANGE_EVENT: ${{ github.event_name }}",
            "if: steps.classify_release.outputs.release_only == 'true'",
            "if: steps.classify_release.outputs.release_only != 'true'",
            "-- .decapod AGENTS.md CLAUDE.md GEMINI.md CODEX.md",
            "cargo fmt --check",
            "cargo clippy --all-targets -- -D warnings",
            "cargo test",
            "decapod validate --refresh-specs",
        ):
            self.assertIn(needle, wf_text, msg=f"decapod-validate.yml missing {needle!r}")

        # Never spoof CHANGE_EVENT=push on pull_request (Decapod enforces CHANGE_EVENT == GITHUB_EVENT_NAME).
        self.assertNotIn(
            "release_only == 'true' && 'push'",
            wf_text,
            msg="decapod-validate.yml must never spoof CHANGE_EVENT=push on pull_request events",
        )

    def test_release_only_classifier_executes_fail_closed_against_real_git_diffs(self) -> None:
        ruby = shutil.which("ruby")
        self.assertIsNotNone(ruby, "ruby must be installed to extract workflow step script")
        extract_proc = subprocess.run(
            [
                ruby,
                "-ryaml",
                "-rjson",
                "-e",
                (
                    "doc = YAML.load_file(ARGV[0]); "
                    "step = doc['jobs']['validate']['steps'].find { |s| s['id'] == 'classify_release' }; "
                    "print step['run']"
                ),
                str(DECAPOD_VALIDATE_WORKFLOW),
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        classifier_script = extract_proc.stdout
        self.assertIn("release_only=", classifier_script)

        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            repo.mkdir()
            env_git = {
                "GIT_AUTHOR_NAME": "Test",
                "GIT_AUTHOR_EMAIL": "test@example.com",
                "GIT_COMMITTER_NAME": "Test",
                "GIT_COMMITTER_EMAIL": "test@example.com",
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            }
            subprocess.run(["git", "init", "-b", "main"], cwd=repo, check=True, capture_output=True)
            (repo / "Cargo.toml").write_text('[package]\nname = "pincher"\nversion = "0.6.0"\n', encoding="utf-8")
            (repo / "Cargo.lock").write_text('name = "pincher"\nversion = "0.6.0"\n', encoding="utf-8")
            (repo / "CHANGELOG.md").write_text("# Changelog\n", encoding="utf-8")
            (repo / "src").mkdir()
            (repo / "src" / "lib.rs").write_text("pub fn ok() {}\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True, env=env_git, capture_output=True)
            subprocess.run(["git", "commit", "-m", "base"], cwd=repo, check=True, env=env_git, capture_output=True)
            base_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()

            # Commit A0: strict dependency-pin-only diff ({Cargo.toml, Cargo.lock} 100644 M).
            (repo / "Cargo.toml").write_text('[package]\nname = "pincher"\nversion = "0.6.0"\n[dependencies]\ndecapod_kernel = "=0.203.5"\n', encoding="utf-8")
            (repo / "Cargo.lock").write_text('name = "pincher"\nversion = "0.6.0"\ndecapod = "0.203.5"\n', encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True, env=env_git, capture_output=True)
            subprocess.run(["git", "commit", "-m", "fix(deps): upgrade embedded decapod_kernel to =0.203.5"], cwd=repo, check=True, env=env_git, capture_output=True)
            deps_pin_only_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()

            # Commit A: strict release-only diff ({Cargo.toml, Cargo.lock, CHANGELOG.md}).
            (repo / "Cargo.toml").write_text('[package]\nname = "pincher"\nversion = "0.6.1"\n', encoding="utf-8")
            (repo / "Cargo.lock").write_text('name = "pincher"\nversion = "0.6.1"\n', encoding="utf-8")
            (repo / "CHANGELOG.md").write_text("# Changelog\n\n## 0.6.1\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True, env=env_git, capture_output=True)
            subprocess.run(["git", "commit", "-m", "chore: release 0.6.1"], cwd=repo, check=True, env=env_git, capture_output=True)
            release_only_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()

            # Commit B: also touches src/lib.rs -> must NEVER classify as release_only.
            (repo / "src" / "lib.rs").write_text("pub fn ok() { /* code change */ }\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True, env=env_git, capture_output=True)
            subprocess.run(["git", "commit", "-m", "feat: code change"], cwd=repo, check=True, env=env_git, capture_output=True)
            mixed_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()

            # Commit C: mode change on Cargo.toml (100644 -> 100755) -> must fail closed for cascade/deps-upgrade.
            subprocess.run(["git", "checkout", "-q", base_sha], cwd=repo, check=True, env=env_git, capture_output=True)
            (repo / "Cargo.toml").write_text('[package]\nname = "pincher"\nversion = "0.6.0"\n# mode\n', encoding="utf-8")
            (repo / "Cargo.toml").chmod(0o755)
            subprocess.run(["git", "add", "Cargo.toml"], cwd=repo, check=True, env=env_git, capture_output=True)
            subprocess.run(["git", "commit", "-m", "chore: chmod Cargo.toml"], cwd=repo, check=True, env=env_git, capture_output=True)
            mode_change_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()

            # Commit D: deleting Cargo.lock (status D, dst_mode 000000) -> must fail closed for cascade/deps-upgrade.
            subprocess.run(["git", "checkout", "-q", base_sha], cwd=repo, check=True, env=env_git, capture_output=True)
            (repo / "Cargo.lock").unlink()
            subprocess.run(["git", "add", "-u"], cwd=repo, check=True, env=env_git, capture_output=True)
            subprocess.run(["git", "commit", "-m", "chore: remove Cargo.lock"], cwd=repo, check=True, env=env_git, capture_output=True)
            delete_lock_sha = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip()

            def run_classify(event: str, head_ref: str, has_label: str, head_sha: str) -> str:
                gh_out = Path(tmp) / "gh_output.txt"
                gh_out.write_text("", encoding="utf-8")
                run_env = dict(env_git)
                run_env.update(
                    {
                        "GITHUB_OUTPUT": str(gh_out),
                        "EVENT_NAME": event,
                        "HEAD_REF": head_ref,
                        "HAS_RELEASE_LABEL": has_label,
                        "CHANGE_BASE": base_sha,
                        "CHANGE_HEAD": head_sha,
                    }
                )
                proc = subprocess.run(
                    ["bash", "-c", classifier_script],
                    cwd=repo,
                    env=run_env,
                    capture_output=True,
                    text=True,
                    check=True,
                )
                self.assertEqual(proc.returncode, 0)
                for line in gh_out.read_text(encoding="utf-8").splitlines():
                    if line.startswith("release_only="):
                        return line.split("=", 1)[1].strip()
                raise AssertionError("release_only output missing")

            self.assertEqual(run_classify("pull_request", "release-plz-2026-12-25", "false", release_only_sha), "true")
            self.assertEqual(run_classify("pull_request", "release-please--branches--main", "false", release_only_sha), "true")
            self.assertEqual(run_classify("pull_request", "chore/cut-release", "true", release_only_sha), "true")
            # Positive cascade/deps-upgrade case (strictly 100644 M on Cargo.toml + Cargo.lock):
            self.assertEqual(run_classify("pull_request", "cascade/deps-upgrade", "false", deps_pin_only_sha), "true")
            # Negative controls for cascade/deps-upgrade:
            self.assertEqual(run_classify("pull_request", "cascade/deps-upgrade", "false", release_only_sha), "false")
            self.assertEqual(run_classify("pull_request", "cascade/deps-upgrade", "true", release_only_sha), "false")
            self.assertEqual(run_classify("pull_request", "cascade/deps-upgrade", "false", mixed_sha), "false")
            self.assertEqual(run_classify("pull_request", "cascade/deps-upgrade", "false", mode_change_sha), "false")
            self.assertEqual(run_classify("pull_request", "cascade/deps-upgrade", "false", delete_lock_sha), "false")
            self.assertEqual(run_classify("pull_request", "cascade/deps-upgrade", "false", base_sha), "false")
            self.assertEqual(run_classify("push", "cascade/deps-upgrade", "false", deps_pin_only_sha), "false")
            # Negative controls for release-plz / normal branches:
            self.assertEqual(run_classify("pull_request", "release-plz-2026-12-25", "true", mixed_sha), "false")
            self.assertEqual(run_classify("pull_request", "agent/feature-branch", "false", release_only_sha), "false")
            self.assertEqual(run_classify("pull_request", "agent/feature-branch", "false", deps_pin_only_sha), "false")
            self.assertEqual(run_classify("push", "main", "false", release_only_sha), "false")
            self.assertEqual(run_classify("pull_request", "release-plz-2026-12-25", "true", base_sha), "false")

    def test_public_repo_hygiene_zero_private_references(self) -> None:
        files_to_scan = [
            SCRIPT_PATH,
            Path(__file__).resolve(),
            RELEASE_TOML,
            RELEASE_WORKFLOW,
            CASCADE_UPGRADE_WORKFLOW,
            DECAPOD_VALIDATE_WORKFLOW,
        ]
        forbidden_patterns = [
            re.compile(r"/Users/[A-Za-z0-9._-]+/"),
            re.compile(r"ghp_[A-Za-z0-9]{20,}"),
            re.compile(r"-----BEGIN (?:RSA |EC )?PRIVATE KEY-----"),
        ]
        for path in files_to_scan:
            text = path.read_text(encoding="utf-8")
            for pat in forbidden_patterns:
                self.assertIsNone(
                    pat.search(text),
                    msg=f"Forbidden pattern {pat.pattern!r} matched in {path.name}",
                )


if __name__ == "__main__":
    unittest.main()
