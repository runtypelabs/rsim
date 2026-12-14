"""Prepare a single rsim workspace release from pending Changesets-style notes."""

import argparse
import re
import sys
import textwrap
import tomllib
from collections import defaultdict
from pathlib import Path

BUMP = {"patch": 2, "minor": 1, "major": 0}
SECTIONS = {"major": "Breaking changes", "minor": "Features", "patch": "Fixes"}
VERSION = re.compile(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)")
VERSION_LINE = re.compile(r"""(?m)^([ \t]*version[ \t]*=[ \t]*)(["'])([^"'\n]+)\2([ \t]*(?:#.*)?)$""")
FRONTMATTER = re.compile(r"\A---[ \t]*\nrsim:[ \t]*(patch|minor|major)[ \t]*\n---[ \t]*\n")
CHANGELOG_HEADING = re.compile(r"(?m)^## ([^\n]+)(?:\n|$)")


def next_version(current, levels):
    if not VERSION.fullmatch(current):
        raise ValueError(f"expected a stable workspace version, got {current}")
    position = min(BUMP[level] for level in levels)
    parts = list(map(int, current.split(".")))
    parts[position] += 1
    parts[position + 1:] = [0] * (2 - position)
    return ".".join(map(str, parts))


def read_fragments(root):
    directory = root / ".changeset"
    if directory.is_symlink():
        raise ValueError(".changeset must not be a symlink")
    for file in sorted(directory.glob("*.md")):
        if file.name == "README.md":
            continue
        if file.is_symlink() or not file.is_file():
            raise ValueError(f"{file.name}: expected a regular Markdown changeset")
        content = file.read_text(encoding="utf-8")
        match = FRONTMATTER.match(content)
        if not match or not (notes := content[match.end():].strip()):
            raise ValueError(f"{file.name}: use rsim: patch, minor, or major and write a release note")
        yield file, match[1], notes


def replace_version(table, before, after):
    matches = list(VERSION_LINE.finditer(table))
    if len(matches) != 1 or matches[0][3] != before:
        raise ValueError(f"expected one version assignment for {before}")
    match = matches[0]
    return table[:match.start(3)] + after + table[match.end(3):]


def bump_manifest(content, before, after):
    pieces = re.split(r"(?m)(?=^\[)", content)
    index = next((i for i, value in enumerate(pieces) if value.startswith("[workspace.package]\n")), None)
    if index is None:
        raise ValueError("expected a [workspace.package] table")
    pieces[index] = replace_version(pieces[index], before, after)
    result = "".join(pieces)
    expected = tomllib.loads(content)
    expected["workspace"]["package"]["version"] = after
    if tomllib.loads(result) != expected:
        raise ValueError("manifest version edit affected unexpected fields")
    return result


def workspace_packages(root, manifest):
    inherited = []
    for member in manifest["workspace"]["members"]:
        path = (root / member / "Cargo.toml").resolve()
        if not path.is_relative_to(root):
            raise ValueError(f"workspace member outside root: {member}")
        package = tomllib.loads(path.read_text(encoding="utf-8"))["package"]
        if package["version"] == {"workspace": True}:
            inherited.append(package["name"])
    if not inherited or len(set(inherited)) != len(inherited):
        raise ValueError("expected distinct workspace-versioned packages")
    return set(inherited)


def bump_lock(content, packages, before, after):
    pieces = re.split(r"(?m)(?=^\[\[package\]\][ \t]*$)", content)
    expected = tomllib.loads(content)
    found = set()
    for index, (section, package) in enumerate(zip(pieces[1:], expected["package"], strict=True), 1):
        name = package["name"]
        if name not in packages or "source" in package:
            continue
        if name in found or package["version"] != before:
            raise ValueError(f"unexpected lockfile version for {name}")
        pieces[index] = replace_version(section, before, after)
        package["version"] = after
        found.add(name)
    if found != packages:
        raise ValueError(f"lockfile missing workspace packages: {', '.join(sorted(packages - found))}")
    result = "".join(pieces)
    if tomllib.loads(result) != expected:
        raise ValueError("lockfile version edit affected unexpected fields")
    return result


def render_changelog(changelog, notes, version):
    headings = list(CHANGELOG_HEADING.finditer(changelog))
    if not headings or headings[0][1] != "Unreleased" or sum(h[1] == "Unreleased" for h in headings) != 1:
        raise ValueError("expected one leading ## Unreleased section in CHANGELOG.md")
    if any(h[1].split(maxsplit=1)[0] == version for h in headings):
        raise ValueError(f"changelog already contains {version}")
    end = headings[1].start() if len(headings) > 1 else len(changelog)
    pending = changelog[headings[0].end():end].strip()
    sections = [pending] if pending else []
    by_level = defaultdict(list)
    for _, level, note in notes:
        by_level[level].append(note)
    for level, heading in SECTIONS.items():
        if by_level[level]:
            bullets = "\n".join("- " + textwrap.indent(note, "  ")[2:] for note in by_level[level])
            sections.append(f"### {heading}\n\n{bullets}")
    release = "\n\n".join(sections)
    tail = changelog[end:]
    return changelog[:headings[0].end()] + f"\n## {version}\n\n{release}\n" + ("\n" + tail if tail else "")


def render_pr_body(changelog, version):
    headings = list(CHANGELOG_HEADING.finditer(changelog))
    if not VERSION.fullmatch(version) or len(headings) < 2 or [h[1] for h in headings[:2]] != ["Unreleased", version]:
        raise ValueError(f"expected {version} to be the proposed release in CHANGELOG.md")
    end = headings[2].start() if len(headings) > 2 else len(changelog)
    notes = changelog[headings[1].end():end].strip()
    return f"""<!-- rsim-version-packages -->

This PR bumps the Cargo workspace version, updates workspace lockfile entries, and rolls pending changesets into the changelog. It refreshes as changes merge to main.

Review the proposed version and changelog before merging. Merging a stable version bump hands off to the Release version bumps workflow; this PR generator never tags or publishes.

To change the contents, update notes in `.changeset/` on main rather than editing this generated branch.

## Changelog for {version}

{notes}"""


def prepare(root, *, apply=False):
    root = root.resolve()
    notes = list(read_fragments(root))
    if not notes:
        return None
    files = [root / name for name in ("Cargo.toml", "Cargo.lock", "CHANGELOG.md")]
    if any(file.is_symlink() for file in files):
        raise ValueError("release manifest, lockfile and changelog must not be symlinks")
    manifest, lock, changelog = (file.read_text(encoding="utf-8") for file in files)
    metadata = tomllib.loads(manifest)
    before = metadata["workspace"]["package"]["version"]
    version = next_version(before, (level for _, level, _ in notes))
    updated = (
        bump_manifest(manifest, before, version),
        bump_lock(lock, workspace_packages(root, metadata), before, version),
        render_changelog(changelog, notes, version),
    )
    if apply:
        for file, contents in zip(files, updated, strict=True):
            file.write_text(contents, encoding="utf-8")
        for file, _, _ in notes:
            file.unlink()
    return version


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--apply", action="store_true", help="write the version and consume fragments")
    mode.add_argument("--pr-body", metavar="VERSION", help="render the proposed release from the generated changelog")
    args = parser.parse_args()
    try:
        if args.pr_body is not None:
            result = render_pr_body(Path("CHANGELOG.md").read_text(encoding="utf-8"), args.pr_body)
        else:
            result = prepare(Path.cwd(), apply=args.apply)
    except (KeyError, OSError, TypeError, ValueError) as exc:
        print(f"Version Packages: {exc}", file=sys.stderr)
        return 1
    if result is not None:
        print(result)
    return 0


if __name__ == "__main__":
    sys.exit(main())
