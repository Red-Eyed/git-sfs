#!/usr/bin/env python3
"""Verify GitHub release policy and PyPI-first installation instructions."""

import importlib.util
import unittest
from pathlib import Path
from types import ModuleType

ROOT = Path(__file__).resolve().parents[2]


def load_publisher() -> ModuleType:
    """Import the hyphenated release script without invoking its entry point."""
    script = ROOT / "scripts" / "publish-release.py"
    spec = importlib.util.spec_from_file_location("publish_release", script)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"could not load {script}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class PublishReleaseTests(unittest.TestCase):
    """Keep release creation and public installation guidance consistent."""

    @classmethod
    def setUpClass(cls) -> None:
        """Load the publisher once for the policy tests."""
        cls.publisher = load_publisher()

    def test_prerelease_uses_base_changelog_when_exact_section_is_absent(self) -> None:
        """An RC may reuse the base version's changelog entry."""
        release = self.publisher.parse_release_spec("v2.0.0-rc.1")
        changelog = "# Changelog\n\n## v2.0.0\n\n### Highlights\n\n- Rust release.\n"

        section = self.publisher.extract_changelog_section(changelog, release)

        self.assertIn("Rust release.", section)

    def test_prerelease_is_non_latest_and_requires_an_existing_tag(self) -> None:
        """A prerelease must not become the latest stable GitHub release."""
        release = self.publisher.parse_release_spec("v2.0.0-rc.1")

        command = self.publisher.build_release_command(release, [], "notes.md")

        self.assertIn("--prerelease", command)
        self.assertIn("--latest=false", command)
        self.assertIn("--verify-tag", command)

    def test_stable_release_is_not_marked_prerelease(self) -> None:
        """Stable tags retain GitHub's normal release policy."""
        release = self.publisher.parse_release_spec("v2.0.0")

        command = self.publisher.build_release_command(release, [], "notes.md")

        self.assertNotIn("--prerelease", command)
        self.assertNotIn("--latest=false", command)

    def test_prerelease_notes_opt_into_pypi_prereleases(self) -> None:
        """Preview instructions permit published prereleases on PyPI."""
        release = self.publisher.parse_release_spec("v2.0.0-rc.1")

        notes = self.publisher.build_notes(release, "owner/repo", "notes")

        self.assertIn("uv tool install --prerelease allow git-sfs", notes)
        self.assertIn("uv tool upgrade --prerelease allow git-sfs", notes)
        self.assertNotIn("curl", notes)

    def test_stable_notes_use_pypi_installation_and_upgrades(self) -> None:
        """Stable releases direct users to the package index and bundled tools."""
        release = self.publisher.parse_release_spec("v2.0.0")

        notes = self.publisher.build_notes(release, "owner/repo", "release changes")

        self.assertIn("uv tool install git-sfs", notes)
        self.assertIn("uv tool upgrade git-sfs", notes)
        self.assertIn("https://pypi.org/project/git-sfs/", notes)
        self.assertIn(
            "https://github.com/owner/repo/blob/main/docs/installation.md", notes
        )
        self.assertNotIn("--prerelease allow", notes)
        self.assertTrue(notes.endswith("release changes\n"))

    def test_notes_distinguish_github_artifacts_from_pypi_publication(self) -> None:
        """GitHub publication must not promise that a PyPI version is available."""
        release = self.publisher.parse_release_spec("v2.0.0")

        notes = self.publisher.build_notes(release, "owner/repo", "release changes")

        self.assertIn("PyPI publication is a separate maintainer step", notes)
        self.assertIn("may differ from the latest GitHub tag", notes)
        self.assertIn("maintainer publication or direct installation", notes)
        self.assertIn(
            "tar archives and installer support standalone installations", notes
        )

    def test_invalid_release_tag_is_rejected(self) -> None:
        """Malformed tags fail before a release can be created."""
        with self.assertRaises(ValueError):
            self.publisher.parse_release_spec("v2")


if __name__ == "__main__":
    unittest.main()
