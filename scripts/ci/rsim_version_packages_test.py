import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

from rsim_version_packages import next_version, prepare

MANIFEST = """[workspace]
members = ["crates/rsim", "crates/xtask"]

[workspace.package]
version = "0.7.0" # canonical version
publish = false

[workspace.dependencies]
serde = "1.0"
"""
LOCK = """version = 4

[[package]]
name = "rsim"
version = "0.7.0"
dependencies = ["rsim 0.7.0 (registry+test)"]

[[package]]
name = "rsim"
version = "0.7.0"
source = "registry+test"

[[package]]
name = "xtask"
version = "0.0.0"
"""
CHANGELOG = """# Changelog

## Unreleased

- Older pending note.

## 0.7.0

- Shipped feature.
"""
SYNCHRONIZE = Path(__file__).with_name("rsim_sync_version_pr.sh").resolve()


class WorkspaceFixture:
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.root = self.directory / "work"
        self.root.mkdir()
        self.write("Cargo.toml", MANIFEST)
        self.write("Cargo.lock", LOCK)
        self.write("CHANGELOG.md", CHANGELOG)
        self.write("crates/rsim/Cargo.toml", '[package]\nname = "rsim"\nversion.workspace = true\n')
        self.write("crates/xtask/Cargo.toml", '[package]\nname = "xtask"\nversion = "0.0.0"\n')
        self.write(".changeset/README.md", "# Changesets\n")

    def write(self, name, content):
        path = self.root / name
        path.parent.mkdir(exist_ok=True, parents=True)
        path.write_text(content, encoding="utf-8")
        return path

    def note(self, filename, bump, text):
        return self.write(f".changeset/{filename}.md", f"---\nrsim: {bump}\n---\n\n{text}\n")

    def snapshot(self):
        return {p.relative_to(self.root): p.read_bytes() for p in self.root.rglob("*") if p.is_file()}

class Workspace(WorkspaceFixture, unittest.TestCase):
    def test_highest_bump_and_reset(self):
        self.assertEqual(next_version("0.7.9", ["minor", "patch"]), "0.8.0")
        self.assertEqual(next_version("0.7.9", ["major", "minor", "patch"]), "1.0.0")
        self.assertEqual(next_version("0.7.9", ["patch"]), "0.7.10")
        with self.assertRaisesRegex(ValueError, "stable"):
            next_version("0.7.9-preview.1", ["patch"])

    def test_no_pending_changesets_does_not_write(self):
        before = self.snapshot()
        self.assertIsNone(prepare(self.root, apply=True))
        self.assertEqual(self.snapshot(), before)

    def test_validation_without_apply_is_read_only(self):
        self.note("feature", "minor", "Document replay scope.")
        before = self.snapshot()
        self.assertEqual(prepare(self.root), "0.8.0")
        self.assertEqual(self.snapshot(), before)

    def test_apply_updates_only_workspace_version_and_preserves_changelog(self):
        fix = self.note("a-fix", "patch", "Avoid reading the cache.\n\nRetain stale entries.")
        feature = self.note("z-feature", "minor", "Document replay scope.")
        self.assertEqual(prepare(self.root, apply=True), "0.8.0")
        self.assertFalse(fix.exists())
        self.assertFalse(feature.exists())
        self.assertTrue((self.root / ".changeset/README.md").exists())
        self.assertEqual(
            (self.root / "Cargo.toml").read_text(), MANIFEST.replace('"0.7.0"', '"0.8.0"'),
        )
        self.assertEqual(
            (self.root / "Cargo.lock").read_text(),
            LOCK.replace('version = "0.7.0"\ndependencies', 'version = "0.8.0"\ndependencies', 1),
        )
        self.assertEqual((self.root / "CHANGELOG.md").read_text(), """# Changelog

## Unreleased

## 0.8.0

- Older pending note.

### Features

- Document replay scope.

### Fixes

- Avoid reading the cache.

  Retain stale entries.

## 0.7.0

- Shipped feature.
""")
        self.assertIsNone(prepare(self.root, apply=True))

    def test_wrong_lockfile_does_not_partially_update(self):
        self.note("patch", "patch", "Fix an edge case.")
        self.write("Cargo.lock", LOCK.replace('version = "0.7.0"', 'version = "0.6.0"', 1))
        before = self.snapshot()
        with self.assertRaisesRegex(ValueError, "lockfile version"):
            prepare(self.root, apply=True)
        self.assertEqual(self.snapshot(), before)

    def test_bad_fragment_is_rejected_before_writes(self):
        self.note("first", "patch", "Fix an edge case.")
        self.note("second", "trivial", "Another fix.")
        before = self.snapshot()
        with self.assertRaisesRegex(ValueError, "second.md"):
            prepare(self.root, apply=True)
        self.assertEqual(self.snapshot(), before)

    def test_existing_version_and_invalid_changelog_are_refused(self):
        self.note("patch", "patch", "Fix an edge case.")
        self.write("CHANGELOG.md", CHANGELOG.replace("## 0.7.0", "## 0.7.1"))
        before = self.snapshot()
        with self.assertRaisesRegex(ValueError, "already contains"):
            prepare(self.root, apply=True)
        self.assertEqual(self.snapshot(), before)
        self.write("CHANGELOG.md", CHANGELOG.replace("## Unreleased", "## Next"))
        with self.assertRaisesRegex(ValueError, "Unreleased"):
            prepare(self.root, apply=True)

    def test_symlink_fragment_is_refused(self):
        (self.root / ".changeset/not-a-note.md").symlink_to(self.root / ".changeset/README.md")
        with self.assertRaisesRegex(ValueError, "regular Markdown"):
            prepare(self.root, apply=True)


class Synchronize(WorkspaceFixture, unittest.TestCase):
    def setUp(self):
        super().setUp()
        self.remote = self.directory / "remote.git"
        self.branch = "automation/version-packages"
        self.prs = self.directory / "prs.json"
        self.creates = self.directory / "created"
        self.edits = self.directory / "edited"
        self.prs.write_text("[]")
        mock = self.directory / "gh"
        mock.write_text(
            '#!/bin/sh\n'
            'for argument do last=$argument; done\n'
            'case "$1 $2" in\n'
            '  "api --method")\n'
            '    case "$3" in\n'
            '      GET) cat "$TEST_PRS" ;;\n'
            '      PATCH) [ "$4" = "repos/runtypelabs/rsim/pulls/42" ] || exit 1\n'
            '        printf "%s" "${last#body=}" > "$TEST_EDITS" ;;\n'
            '      *) exit 1 ;;\n'
            '    esac ;;\n'
            '  "pr create") printf "%s" "$last" > "$TEST_CREATES" ;;\n'
            '  *) exit 1 ;;\n'
            'esac\n'
        )
        mock.chmod(0o700)
        self.env = {
            **os.environ, "GITHUB_ACTIONS": "true", "GITHUB_REF": "refs/heads/main",
            "GITHUB_REPOSITORY": "runtypelabs/rsim", "VERSION": "0.8.0",
            "TEST_PRS": str(self.prs), "TEST_CREATES": str(self.creates),
            "TEST_EDITS": str(self.edits),
            "PATH": f"{self.directory}{os.pathsep}{os.environ['PATH']}",
        }
        self.git("init", "-q", "--bare", str(self.remote))
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "Fixture maintainer")
        self.git("config", "user.email", "fixture@example.com")
        self.git("remote", "add", "origin", str(self.remote))
        self.note("feature", "minor", "Early feature.")
        self.commit_main()

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.root, text=True).strip()

    def commit_main(self):
        self.git("add", ".")
        self.git("commit", "-qm", "merge a change")
        self.git("push", "-q", "origin", "HEAD:refs/heads/main")
        return self.git("rev-parse", "HEAD")

    def sync(self):
        return subprocess.run(
            ["bash", SYNCHRONIZE], cwd=self.root, env=self.env, text=True, capture_output=True,
        )

    def sync_ok(self):
        result = self.sync()
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def generated_ref(self):
        return self.git("--git-dir", str(self.remote), "rev-parse", f"refs/heads/{self.branch}")

    def existing_pr(self, body="<!-- rsim-version-packages -->", repo="runtypelabs/rsim"):
        self.prs.write_text(json.dumps([{
            "number": 42, "body": body,
            "head": {"ref": self.branch, "repo": {"full_name": repo}},
        }]))

    def test_create_refresh_and_idempotent_repeat(self):
        base = self.git("rev-parse", "HEAD")
        self.assertEqual(prepare(self.root, apply=True), "0.8.0")
        self.sync_ok()
        first = self.generated_ref()
        body = self.creates.read_text()
        self.assertIn("<!-- rsim-version-packages -->", body)
        self.assertIn("## Changelog for 0.8.0", body)
        self.assertIn("- Older pending note.", body)
        self.assertIn("### Features\n\n- Early feature.", body)
        self.assertNotIn("Shipped feature.", body)

        self.existing_pr()
        self.git("switch", "-q", "--detach", base)
        prepare(self.root, apply=True)
        self.assertIn("already up to date", self.sync_ok())
        self.assertEqual(self.generated_ref(), first)
        self.assertEqual(self.edits.read_text(), body)

        self.existing_pr(body=body)
        self.edits.unlink()
        self.sync_ok()
        self.assertFalse(self.edits.exists())

        self.git("restore", "--source", base, "--staged", "--worktree", ".")
        self.note("breaking", "major", "Later breaking change.")
        latest = self.commit_main()
        prepare(self.root, apply=True)
        self.env["VERSION"] = "1.0.0"
        self.assertIn("#42", self.sync_ok())
        refreshed = self.generated_ref()
        self.assertNotEqual(refreshed, first)
        self.assertEqual(self.git("rev-parse", f"{refreshed}^"), latest)
        notes = self.git("show", f"{refreshed}:CHANGELOG.md").split("## 1.0.0\n\n")[1].split("\n\n## 0.7.0")[0]
        self.assertIn("## Changelog for 1.0.0\n\n" + notes, self.edits.read_text())
        self.assertNotIn("## Changelog for 0.8.0", self.edits.read_text())
        self.assertEqual(self.creates.read_text(), body)

    def test_unowned_pr_is_refused_before_pushing(self):
        self.existing_pr(body="Not an automated PR")
        prepare(self.root, apply=True)
        result = self.sync()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not owned", result.stderr)
        self.assertEqual(self.git("ls-remote", "--heads", "origin", self.branch), "")

    def test_fork_pr_is_refused_even_with_bot_marker(self):
        self.existing_pr(repo="runtypelabs/rsim-fork")
        prepare(self.root, apply=True)
        result = self.sync()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not owned", result.stderr)
        self.assertEqual(self.git("ls-remote", "--heads", "origin", self.branch), "")

    def test_human_release_branch_is_not_overwritten(self):
        original = self.git("rev-parse", "HEAD")
        self.git("push", "-q", "origin", f"HEAD:refs/heads/{self.branch}")
        prepare(self.root, apply=True)
        result = self.sync()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("hand-edited", result.stderr)
        self.assertEqual(self.generated_ref(), original)

    def test_mismatched_changelog_is_refused_before_pushing(self):
        prepare(self.root, apply=True)
        self.env["VERSION"] = "0.9.0"
        result = self.sync()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("expected 0.9.0 to be the proposed release", result.stderr)
        self.assertEqual(self.git("ls-remote", "--heads", "origin", self.branch), "")
        self.assertFalse(self.creates.exists())

    def test_main_advanced_is_a_no_op(self):
        old = self.git("rev-parse", "HEAD")
        self.note("patch", "patch", "Later fix.")
        self.commit_main()
        self.git("switch", "-q", "--detach", old)
        prepare(self.root, apply=True)
        self.assertIn("Main advanced", self.sync_ok())
        self.assertEqual(self.git("ls-remote", "--heads", "origin", self.branch), "")


if __name__ == "__main__":
    unittest.main()
