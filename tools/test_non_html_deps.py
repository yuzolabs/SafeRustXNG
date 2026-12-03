"""Guard against re-introducing HTML-scraping, page-fetching, or MCP dependencies/paths."""

from __future__ import annotations

import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

FORBIDDEN_CRATES = {
    "scraper",
    "rmcp",
    "tiktoken",
    "html5ever",
    "markup5ever",
    "selectors",
    "cssparser",
    "self-replace",
}

FORBIDDEN_DIRECT_DEPS = FORBIDDEN_CRATES | {"tantivy-fst", "encoding_rs"}

FORBIDDEN_PATHS = (
    "src/fetch",
    "src/content.rs",
    "src/extract.rs",
    "src/crawl.rs",
    "src/robots.rs",
    "src/mcp",
    "src/update.rs",
    "src/wikitext.rs",
    "src/bin/rustxng-wikidump.rs",
    "src/localindex/schedule.rs",
)


class NonHtmlDependencyGuardTests(unittest.TestCase):
    def test_cargo_toml_excludes_forbidden_direct_dependencies(self) -> None:
        manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        direct = set(manifest.get("dependencies", {})) | set(
            manifest.get("dev-dependencies", {})
        )
        overlap = sorted(direct & FORBIDDEN_DIRECT_DEPS)
        self.assertEqual(overlap, [], f"forbidden direct dependencies present: {overlap}")

    def test_cargo_lock_excludes_forbidden_crates(self) -> None:
        lockfile = tomllib.loads((ROOT / "Cargo.lock").read_text(encoding="utf-8"))
        locked = {pkg["name"] for pkg in lockfile.get("package", [])}
        overlap = sorted(locked & FORBIDDEN_CRATES)
        self.assertEqual(overlap, [], f"forbidden crates present in Cargo.lock: {overlap}")

    def test_forbidden_page_fetching_and_mcp_paths_stay_absent(self) -> None:
        present = [rel for rel in FORBIDDEN_PATHS if (ROOT / rel).exists()]
        self.assertEqual(present, [], f"forbidden source paths exist: {present}")


if __name__ == "__main__":
    unittest.main()
