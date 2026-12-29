#!/usr/bin/env python3
"""Verify that a release tag's shipped metadata is internally consistent.

Release builds run from the tag, so everything the artifacts embed must
already agree there: the version, the metainfo release notes, the
vendored sources, and the Flatpak manifest's tag. Publishing a tag whose
metadata disagrees ships a stale version string or the wrong dependencies
to users, so CI runs this before any build.

Usage:
  ./build-aux/check-release-consistency.py [--tag v4.3.1] [--manifest path]

Exit codes: 0 consistent, 1 mismatch (message on stderr), 2 usage/IO error.
Stdlib only (tomllib), so it runs anywhere Python 3.11+ exists (CI and
the SDK image both qualify).
"""

from __future__ import annotations

import argparse
import json
import pathlib
import re
import subprocess
import sys
import tomllib

from _version import version_key

ROOT = pathlib.Path(__file__).resolve().parent.parent
CARGO_TOML = ROOT / "Cargo.toml"
CARGO_LOCK = ROOT / "Cargo.lock"
MESON_BUILD = ROOT / "meson.build"
METAINFO = ROOT / "data" / "io.github.linuxuser67.Grab.metainfo.xml.in"
FLATPAK = ROOT / "build-aux" / "io.github.linuxuser67.Grab.json"
FLATHUB = ROOT / "build-aux" / "io.github.linuxuser67.Grab.flathub.json"

RELEASE_MARKER = '<release version="'


class Mismatch(Exception):
    """A consistency check failed; message is user-facing."""


def fail(msg: str) -> Mismatch:
    return Mismatch(msg)


def package_version() -> str:
    with CARGO_TOML.open("rb") as fh:
        return tomllib.load(fh)["package"]["version"]


def lock_version() -> str:
    with CARGO_LOCK.open("rb") as fh:
        lock = tomllib.load(fh)
    for pkg in lock["package"]:
        if pkg["name"] == "grab":
            return str(pkg["version"])
    raise fail("Cargo.lock has no grab package")


def meson_project_version() -> str:
    text = MESON_BUILD.read_text(encoding="utf-8")
    match = re.search(
        r"""project\(\s*['"]grab['"][\s\S]*?\bversion\s*:\s*['"]([^'"]+)['"]""",
        text,
    )
    if match is None:
        raise fail("meson.build has no readable Grab project version")
    return match.group(1)


def metainfo_release_versions() -> list[str]:
    xml = METAINFO.read_text(encoding="utf-8")
    versions = re.findall(r'<release version="([^"]+)"', xml)
    if not versions:
        raise fail("metainfo has no <release> entries")
    return versions


def _git_source_tag(node: object) -> str | None:
    """Return the tag of the first git source anywhere in a manifest tree."""
    if isinstance(node, dict):
        if node.get("type") == "git" and isinstance(node.get("tag"), str):
            return node["tag"]
        for value in node.values():
            found = _git_source_tag(value)
            if found is not None:
                return found
    elif isinstance(node, list):
        for value in node:
            found = _git_source_tag(value)
            if found is not None:
                return found
    return None


def flatpak_manifest_tag(manifest: pathlib.Path) -> str | None:
    """Read the git source tag from a manifest.

    Flatpak manifests nest sources under modules (``modules[*].sources[*]``),
    so a top-level ``tag`` lookup never matched and the cross-check below was
    dead code. Walk the tree instead.
    """
    if not manifest.is_file():
        return None
    data = json.loads(manifest.read_text(encoding="utf-8"))
    return _git_source_tag(data)


def normalize_tag(tag: str) -> str:
    return tag[1:] if tag.startswith("v") else tag


def git_commit_for_tag(tag: str) -> str | None:
    """Resolve a local tag to its commit, or None when the tag is not fetched."""
    try:
        out = subprocess.run(
            ["git", "rev-parse", "--verify", "--quiet", f"refs/tags/{tag}^{{commit}}"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    sha = out.stdout.strip()
    return sha if out.returncode == 0 and sha else None


def manifest_layout(manifest: pathlib.Path) -> tuple[dict, dict]:
    """Return a Flatpak manifest and its single module, refusing any other shape."""
    if not manifest.is_file():
        raise fail(f"missing manifest {manifest.name}")
    data = json.loads(manifest.read_text(encoding="utf-8"))
    modules = data.get("modules")
    if (
        not isinstance(modules, list)
        or len(modules) != 1
        or not isinstance(modules[0], dict)
    ):
        raise fail(f"{manifest.name} must contain exactly one module")
    return data, modules[0]


def check_flathub_manifest(
    release_manifest: pathlib.Path, flathub_manifest: pathlib.Path = FLATHUB
) -> list[str]:
    """Keep the in-tree Flathub submission copy in lockstep with the release manifest.

    The Flathub manifest points at a released git tag instead of the local
    tree, so its sources differ by design; every other setting, including the
    module build options, must match or the Flathub build stops being the
    binary the release manifest tests. The pinned commit must also match its
    tag when git can resolve that tag locally.
    """
    if not flathub_manifest.is_file():
        return []
    release, release_module = manifest_layout(release_manifest)
    flathub, flathub_module = manifest_layout(flathub_manifest)
    for key in (
        "app-id",
        "runtime",
        "runtime-version",
        "sdk",
        "command",
        "sdk-extensions",
        "finish-args",
        "build-options",
    ):
        if release.get(key) != flathub.get(key):
            raise fail(f"Flathub manifest {key} differs from the release manifest")
    for key in ("name", "buildsystem", "builddir", "config-opts", "build-options"):
        if release_module.get(key) != flathub_module.get(key):
            raise fail(f"Flathub manifest module {key} differs from the release manifest")
    sources = flathub_module.get("sources", [])
    git_source = next(
        (
            source
            for source in sources
            if isinstance(source, dict) and source.get("type") == "git"
        ),
        None,
    )
    if git_source is None:
        raise fail("Flathub manifest has no git source to pin the release")
    tag = git_source.get("tag")
    commit = git_source.get("commit")
    if (
        not isinstance(tag, str)
        or not isinstance(commit, str)
        or re.fullmatch(r"[0-9a-f]{40}", commit) is None
        or commit == "0" * 40
    ):
        raise fail(
            "Flathub manifest git source needs a tag and a real 40-hex commit"
        )
    resolved = git_commit_for_tag(tag)
    if resolved is not None and resolved != commit:
        raise fail(
            f"Flathub manifest commit {commit} != tag {tag} commit {resolved}"
        )
    return [f"flathub manifest matches release settings (pinned {tag})"]


def git_describe() -> str | None:
    try:
        out = subprocess.run(
            ["git", "describe", "--tags", "--exact-match"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    return out.stdout.strip() if out.returncode == 0 else None


def check(expected: str | None, manifest: pathlib.Path) -> list[str]:
    """Run every check; return one human-readable line per success."""
    notes: list[str] = []

    version = package_version()
    lock = lock_version()
    if version != lock:
        raise fail(f"Cargo.toml version {version} != Cargo.lock version {lock}")
    notes.append(f"cargo version {version} (toml + lock agree)")

    meson = meson_project_version()
    if meson != version:
        raise fail(f"meson.build version {meson} != Cargo.toml version {version}")
    notes.append(f"meson version {meson} matches cargo version")

    releases = metainfo_release_versions()
    newest = max(releases, key=version_key)
    # Normalize -beta. to ~beta. for comparison: metainfo uses AppStream's ~
    # while Cargo uses -.
    if version_key(newest) != version_key(version):
        raise fail(
            f"metainfo newest release {newest} != package version {version} "
            "(add or fix the release entry before tagging)"
        )
    if version_key(releases[0]) != version_key(version):
        raise fail(
            f"metainfo lists {releases[0]} first, but the newest is {version}; "
            "from_appdata reads the leading <release>"
        )
    notes.append(f"metainfo newest-first release {newest}")

    if expected is not None:
        want = normalize_tag(expected)
        if version != want:
            raise fail(f"tag {expected} (version {want}) != package version {version}")
        notes.append(f"tag {expected} matches package version")

        manifest_tag = flatpak_manifest_tag(manifest)
        if manifest_tag is not None and normalize_tag(manifest_tag) != want:
            raise fail(
                f"Flatpak manifest tag {manifest_tag} != release tag {expected}"
            )
        if manifest_tag is not None:
            notes.append(f"flatpak manifest tag {manifest_tag}")

        describe = git_describe()
        if describe is not None and normalize_tag(describe) != want:
            raise fail(
                f"HEAD is tagged {describe} but release tag is {expected}; "
                "artifacts would be built from a different commit"
            )

    notes.extend(check_flathub_manifest(manifest))
    return notes


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--tag",
        help="release tag being built (e.g. v4.3.1); omit for untagged trees",
    )
    parser.add_argument(
        "--manifest",
        default=str(FLATPAK),
        help="Flatpak manifest path to cross-check the tag against",
    )
    args = parser.parse_args(argv)

    try:
        notes = check(args.tag, pathlib.Path(args.manifest))
    except Mismatch as exc:
        print(f"release consistency check FAILED: {exc}", file=sys.stderr)
        return 1
    except (OSError, tomllib.TOMLDecodeError, json.JSONDecodeError) as exc:
        print(f"release consistency check ERROR: {exc}", file=sys.stderr)
        return 2

    for note in notes:
        print(f"ok: {note}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
