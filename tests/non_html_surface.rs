//! Regression guards locking SafeRustXNG's non-HTML route surface and outbound HTTP clients.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;

const ALLOWED_ROUTES: &[&str] = &[
    "/",
    "/about",
    "/autocompleter",
    "/config",
    "/favicon.ico",
    "/favicon_proxy",
    "/healthz",
    "/image_proxy",
    "/metrics",
    "/opensearch.xml",
    "/preferences",
    "/readyz",
    "/research",
    "/robots.txt",
    "/search",
    "/static/style.css",
    "/stats",
    "/stats/errors",
];

const FORBIDDEN_ROUTES: &[&str] = &["/scrape", "/crawl", "/map", "/extract", "/mcp"];

const ALLOWED_CLIENT_MODULES: &[&str] = &[
    "src/aggregator.rs",
    "src/deep_research.rs",
    "src/engines/pubmed.rs",
    "src/media_fetch.rs",
    "src/network.rs",
];

const BODY_READING_CLIENT_MODULES: &[&str] = &[
    "src/aggregator.rs",
    "src/deep_research.rs",
    "src/engines/pubmed.rs",
    "src/network.rs",
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read src directory") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn non_test_source(content: &str) -> &str {
    // Production code in every module precedes `#[cfg(test)] mod ...` blocks.
    content
        .find("#[cfg(test)]\nmod ")
        .or_else(|| content.find("#[cfg(test)]\r\nmod "))
        .map(|idx| &content[..idx])
        .unwrap_or(content)
}

#[test]
fn router_exposes_only_the_non_html_route_surface() {
    let source = fs::read_to_string(repo_root().join("src/web/mod.rs")).expect("read web/mod.rs");
    let pattern = Regex::new(r#"\.route\(\s*"(/[^"]*)""#).expect("valid route regex");
    let actual: BTreeSet<String> = pattern
        .captures_iter(&source)
        .map(|cap| cap[1].to_string())
        .collect();
    let expected: BTreeSet<String> = ALLOWED_ROUTES.iter().map(|s| (*s).to_string()).collect();
    assert_eq!(
        actual, expected,
        "router paths drifted from non-HTML allowlist"
    );
    for forbidden in FORBIDDEN_ROUTES {
        assert!(
            !actual.contains(*forbidden),
            "forbidden page-fetching or MCP route {forbidden} was registered"
        );
    }
}

#[test]
fn outbound_reqwest_clients_stay_bounded_and_guarded_by_content_type_validation() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_rs_files(&root.join("src"), &mut files);

    let mut actual_client_modules = BTreeSet::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .expect("relative path")
            .to_string_lossy()
            .replace('\\', "/");
        if rel.ends_with("_tests.rs") {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read source file");
        let prod = non_test_source(&content);
        if prod.contains("reqwest::Client::builder") || prod.contains("reqwest::Client::new") {
            actual_client_modules.insert(rel);
        }
    }

    let expected: BTreeSet<String> = ALLOWED_CLIENT_MODULES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert_eq!(
        actual_client_modules, expected,
        "unexpected production reqwest::Client construction site"
    );

    for rel in BODY_READING_CLIENT_MODULES {
        let content = fs::read_to_string(root.join(rel)).expect("read client module");
        let prod = non_test_source(&content);
        assert!(
            prod.contains("validate_machine_content_type"),
            "{rel} constructs a reqwest::Client without calling validate_machine_content_type"
        );
    }

    let media_fetch =
        fs::read_to_string(root.join("src/media_fetch.rs")).expect("read media_fetch");
    let media_prod = non_test_source(&media_fetch);
    for forbidden_call in [".bytes(", ".text(", ".chunk(", ".json("] {
        assert!(
            !media_prod.contains(forbidden_call),
            "src/media_fetch.rs must only build validated clients, not read bodies ({forbidden_call})"
        );
    }
}
