//! End-to-end tests: a fake engine served over HTTP, the whole search pipeline
//! and the public HTTP API.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, Uri, header};
use axum::routing::get;
use http_body_util::BodyExt;
use tower::ServiceExt;

use saferustxng::aggregator::Searcher;
use saferustxng::engine::FailureKind;
use saferustxng::settings::{CircuitSettings, EngineConfig, LimiterSettings, Settings};
use saferustxng::web::{AppState, router};

/// The JSON payload the fake Mwmbl engine answers with.
const MWMBL_RESPONSE: &str = r#"[
  {
    "url": "https://example.com/rust",
    "title": [{"value": "The Rust "}, {"value": "Programming Language"}],
    "extract": [{"value": "A language empowering everyone."}]
  },
  {
    "url": "https://example.com/rust-book",
    "title": [{"value": "The Rust Book"}],
    "extract": [{"value": "Learn Rust."}]
  }
]"#;

/// Start the fake engine and return its base URL.
async fn start_fake_engine() -> String {
    let app = Router::new().route(
        "/api/v1/search/",
        get(|| async { ([(header::CONTENT_TYPE, "application/json")], MWMBL_RESPONSE) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{address}/api/v1")
}

/// Start a fake OpenAI-compatible endpoint that answers after `delay`.
async fn start_slow_llm(delay: std::time::Duration) -> String {
    let app = Router::new().route(
        "/chat/completions",
        axum::routing::post(move || async move {
            tokio::time::sleep(delay).await;
            axum::Json(serde_json::json!({
                "choices": [{"message": {"content": "[\"rust\"]"}}]
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

/// Settings with a single engine pointing at the fake server.
fn settings_for(base_url: &str) -> Settings {
    let mut settings = Settings::defaults();
    settings.search.local_index_path = String::new();
    let mut engine = EngineConfig::new("mwmbl", "mwmbl", "mwm", &["general"]);
    engine.base_url = Some(base_url.to_string());
    engine.timeout = Some(1.0);
    settings.engines = vec![engine];
    settings.search.autocomplete = "none".to_string();
    settings.search.timeout_limit = 1.0;
    settings.server.secret_key = "test".to_string();
    settings
}

fn app(settings: Settings) -> Router {
    let searcher = Searcher::new(settings).expect("searcher");
    router(AppState::new(searcher))
}

async fn body_text(response: axum::response::Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8_lossy(&bytes).to_string()
}

async fn get_uri(app: &Router, uri: &str) -> (StatusCode, String, axum::http::HeaderMap) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = body_text(response).await;
    (status, body, headers)
}

#[tokio::test]
async fn json_search_returns_merged_results() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));

    let (status, body, headers) = get_uri(&app, "/search?q=rust&format=json&full=1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );

    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["search_query"], "rust");
    assert_eq!(json["results"].as_array().unwrap().len(), 2);
    assert_eq!(json["results"][0]["url"], "https://example.com/rust");
    assert_eq!(json["results"][0]["title"], "The Rust Programming Language");
    assert_eq!(json["results"][0]["engines"][0], "mwmbl");
    assert!(json["number_of_results"].as_u64().unwrap() >= 2);
}

#[tokio::test]
async fn search_and_research_never_fetch_result_pages() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let page_requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&page_requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let payload = serde_json::json!([{
        "url": format!("http://{address}/document"),
        "title": [{"value": "Rust reference"}],
        "extract": [{"value": "API-provided snippet only."}]
    }]);
    let upstream = Router::new()
        .route(
            "/api/v1/search/",
            get(move || {
                let payload = payload.clone();
                async move { axum::Json(payload) }
            }),
        )
        .route(
            "/document",
            get(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                async { axum::response::Html("<html><body>Must not be fetched</body></html>") }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let app = app(settings_for(&format!("http://{address}/api/v1")));

    for uri in [
        "/search?q=rust&format=json&include_raw_content=1",
        "/search?q=rust&format=json&full=1&include_raw_content=true",
    ] {
        let (status, body, _) = get_uri(&app, uri).await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["results"][0]["content"], "API-provided snippet only.");
        assert!(json["results"][0].get("raw_content").is_none());
    }
    let (status, body, _) = get_uri(&app, "/research?q=rust").await;
    assert_eq!(status, StatusCode::OK);
    let report: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        report["sources"][0]["content"],
        "API-provided snippet only."
    );
    assert_eq!(page_requests.load(Ordering::SeqCst), 0);
    server.abort();
}

#[tokio::test]
async fn agent_facing_filters_limit_and_scope_the_results() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));

    // max_results caps the JSON payload.
    let (_, body, _) = get_uri(&app, "/search?q=rust&format=json&max_results=1").await;
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["results"].as_array().unwrap().len(), 1);

    // include_domains keeps only matching hosts (subdomains included).
    let (_, body, _) = get_uri(
        &app,
        "/search?q=rust&format=json&include_domains=example.com",
    )
    .await;
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["results"].as_array().unwrap().len(), 2);

    let (_, body, _) = get_uri(
        &app,
        "/search?q=rust&format=json&include_domains=other.test",
    )
    .await;
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["results"].as_array().unwrap().len(), 0);

    // exclude_domains drops the known host again.
    let (_, body, _) = get_uri(
        &app,
        "/search?q=rust&format=json&exclude_domains=example.com",
    )
    .await;
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["results"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn research_returns_evidence_without_an_llm() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));

    let (status, body, headers) = get_uri(&app, "/research?q=rust").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );

    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    // No LLM configured: sub-queries still run and an evidence bundle returns.
    assert!(json["llm_used"] == false);
    assert!(json["report"].is_null());
    assert!(!json["queries"].as_array().unwrap().is_empty());
    let sources = json["sources"].as_array().unwrap();
    assert!(!sources.is_empty());
    assert!(sources[0]["url"].is_string());
    assert!(sources[0]["content"].is_string());

    // A missing question is a client error.
    let (status, _, _) = get_uri(&app, "/research").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn staged_strategy_returns_the_same_results() {
    let base_url = start_fake_engine().await;
    let mut settings = settings_for(&base_url);
    settings.search.strategy = saferustxng::settings::SearchStrategy::Staged;
    settings.search.staged_tier = 1;
    settings.search.staged_min_results = 1;
    let app = app(settings);

    let (status, body, _) = get_uri(&app, "/search?q=rust&format=json").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["results"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn html_search_renders_the_result_page() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));

    let (status, body, headers) = get_uri(&app, "/search?q=rust").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert!(body.contains("The Rust Programming Language"));
    assert!(body.contains("example.com/rust"));
    assert!(body.contains("name=\"q\""));
    assert!(body.contains("mwmbl"));
}

#[tokio::test]
async fn html_search_rejects_executable_result_and_infobox_urls() {
    let upstream = Router::new()
        .route(
            "/api/v1/search/",
            get(|| async {
                axum::Json(serde_json::json!([
                    {"url": "javascript:void(0)", "title": "unsafe"},
                    {"url": "JaVaScRiPt:void(0)", "title": "unsafe case"},
                    {"url": "java\nscript:void(0)", "title": "unsafe whitespace"},
                    {"url": "https://example.com/safe", "title": "safe"},
                    {"url": "/docs/a.pdf", "title": "local document"}
                ]))
            }),
        )
        .route(
            "/",
            get(|| async {
                axum::Json(serde_json::json!({
                    "Heading": "reference",
                    "Abstract": "reference content",
                    "AbstractURL": "https://example.com/reference",
                    "AbstractSource": "safe reference",
                    "DefinitionURL": "JaVaScRiPt:void(0)",
                    "DefinitionSource": "unsafe reference"
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let mut settings = settings_for(&format!("http://{address}/api/v1"));
    let mut definitions =
        EngineConfig::new("definitions", "duckduckgo_definitions", "dd", &["general"]);
    definitions.base_url = Some(format!("http://{address}"));
    settings.engines.push(definitions);
    let app = app(settings);
    let (status, body, _) = get_uri(&app, "/search?q=example").await;
    assert_eq!(status, StatusCode::OK);
    // Inspect our fixed output template without restoring the removed HTML parser.
    let result_links = regex::Regex::new(r#"<a class="result-title" href="([^"]*)""#).unwrap();
    let infoboxes = regex::Regex::new(r#"(?s)<section class="infobox">(.*?)</section>"#).unwrap();
    let anchors = regex::Regex::new(r#"<a href="([^"]*)""#).unwrap();
    let mut links: Vec<_> = result_links
        .captures_iter(&body)
        .map(|capture| capture.get(1).unwrap().as_str())
        .collect();
    for infobox in infoboxes.captures_iter(&body) {
        links.extend(
            anchors
                .captures_iter(infobox.get(1).unwrap().as_str())
                .map(|capture| capture.get(1).unwrap().as_str()),
        );
    }
    links.sort_unstable();
    assert_eq!(
        links,
        vec![
            "/docs/a.pdf",
            "https://example.com/reference",
            "https://example.com/reference",
            "https://example.com/safe",
        ]
    );
}

#[tokio::test]
async fn csv_and_rss_formats_are_served() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));

    let (status, body, headers) = get_uri(&app, "/search?q=rust&format=csv").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("application/csv")
    );
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "attachment;Filename=saferustxng-rust.csv"
    );
    assert!(body.starts_with("title,url,content,host,engine,score,type"));
    assert!(body.contains("The Rust Programming Language"));

    let (status, body, headers) = get_uri(&app, "/search?q=rust&format=rss").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/xml")
    );
    assert!(body.contains("<rss version=\"2.0\""));
    assert!(body.contains("<link>https://example.com/rust</link>"));
}

#[tokio::test]
async fn static_pages_and_metadata_are_served() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));

    let (status, body, _) = get_uri(&app, "/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "OK");

    let (status, body, _) = get_uri(&app, "/config").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["engines"][0]["name"], "mwmbl");
    assert_eq!(json["engines"][0]["shortcut"], "mwm");
    assert_eq!(json["instance_name"], "SafeRustXNG");
    assert_eq!(json["version"], saferustxng::version::version_string());
    assert_eq!(
        json["brand"]["GIT_URL"],
        "https://github.com/yuzolabs/SafeRustXNG"
    );

    let (status, body, _) = get_uri(&app, "/opensearch.xml").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<OpenSearchDescription"));
    assert!(body.contains("<ShortName>SafeRustXNG</ShortName>"));
    assert!(body.contains("/search?q={searchTerms}"));

    let (status, _, _) = get_uri(&app, "/static/style.css").await;
    assert_eq!(status, StatusCode::OK);

    let (status, body, _) = get_uri(&app, "/about").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("AGPL-3.0-or-later"));
    assert!(body.contains("<title>About — SafeRustXNG</title>"));
    assert!(body.contains("SafeRustXNG is based on SearXNG"));

    let (status, body, _) = get_uri(&app, "/stats").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Statistics"));
}

#[tokio::test]
async fn missing_query_and_unknown_routes_are_reported() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));

    let (status, _, _) = get_uri(&app, "/search?format=json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body, _) = get_uri(&app, "/definitely/not/a/route").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("page not found"));

    let (status, _, _) = get_uri(&app, "/search?q=rust&format=xml").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn preferences_are_stored_in_cookies() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));

    let body = "action=save&language=ja&safesearch=2&category=general&enabled_engine=mwmbl&enabled_plugin=hostnames";
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/preferences")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let cookies: Vec<String> = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| value.to_str().unwrap().to_string())
        .collect();
    assert!(
        cookies
            .iter()
            .any(|cookie| cookie.starts_with("language=ja"))
    );
    assert!(
        cookies
            .iter()
            .any(|cookie| cookie.starts_with("safesearch=2"))
    );
}

#[tokio::test]
async fn an_unreachable_engine_is_reported_as_unresponsive() {
    // Port 9 is the discard service: nothing is listening there.
    let app = app(settings_for("http://127.0.0.1:9/api/v1"));
    let (status, body, _) = get_uri(&app, "/search?q=rust&format=json&full=1").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(json["results"].as_array().unwrap().is_empty());
    // Upstream shape: [[engine, "Translated error"], ...]
    let unresponsive = json["unresponsive_engines"].as_array().unwrap();
    assert_eq!(unresponsive[0][0], "mwmbl");
    assert!(
        unresponsive[0][1].as_str().unwrap().contains("rror")
            || unresponsive[0][1].as_str().unwrap().contains("imeout")
    );
}

#[tokio::test]
async fn bangs_select_engines_and_languages() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));

    let (status, body, _) = get_uri(&app, "/search?q=%21mwmbl+rust&format=json&full=1").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["results"].as_array().unwrap().len(), 2);

    // An unknown bang is not a bang: it stays part of the search terms.
    let (status, body, _) = get_uri(&app, "/search?q=%21nosuch+rust&format=json&full=1").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["search_query"], "!nosuch rust");
}

#[test]
fn the_default_settings_build_every_engine() {
    let searcher = Searcher::new(Settings::defaults()).expect("searcher");
    assert!(searcher.registry.len() >= 20);
    assert!(Arc::strong_count(&searcher.registry) >= 1);
}

#[tokio::test]
async fn metrics_endpoint_exposes_engine_counters() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));
    get_uri(&app, "/search?q=rust&format=json&full=1").await;

    let (status, body, headers) = get_uri(&app, "/metrics").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("application/openmetrics-text")
    );
    assert!(body.contains("# HELP searxng_engines_request_count_total"));
    // The exact engine count depends on how many passes ran (the site-scoped
    // retry may query the same engine twice), so assert the shape, not a value.
    let result_line = body
        .lines()
        .find(|line| line.starts_with("searxng_engines_result_count_total{engine=\"mwmbl\"}"))
        .expect("the mwmbl result counter is exported");
    let count: u64 = result_line
        .rsplit(' ')
        .next()
        .and_then(|value| value.parse().ok())
        .expect("the counter value is a number");
    assert!(count >= 2, "expected at least two results, got {count}");
    let searches: u64 = body
        .lines()
        .find(|line| line.starts_with("searxng_search_requests_total"))
        .and_then(|line| line.rsplit(' ').next())
        .and_then(|value| value.parse().ok())
        .expect("the search counter is exported");
    assert!(
        searches >= 1,
        "expected at least one search, got {searches}"
    );
    assert!(body.trim_end().ends_with("# EOF"));
}

#[tokio::test]
async fn image_proxy_refuses_unsigned_and_private_urls() {
    let base_url = start_fake_engine().await;
    let mut settings = settings_for(&base_url);
    settings.server.image_proxy = true;
    settings.server.secret_key = "test-secret".to_string();
    let app = app(settings);

    let (status, _, _) = get_uri(&app, "/image_proxy?url=https%3A%2F%2Fexample.com%2Fa.png").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "missing signature must be refused"
    );

    let (status, _, _) = get_uri(
        &app,
        "/image_proxy?url=https%3A%2F%2Fexample.com%2Fa.png&h=deadbeef",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "wrong signature must be refused"
    );

    // A correctly signed private address is still refused (SSRF guard), which
    // is stricter than upstream.
    let url = "http://127.0.0.1:9/secret";
    let signature = saferustxng::web::image_proxy::signature("test-secret", url);
    let uri = format!(
        "/image_proxy?url={}&h={signature}",
        url.replace(':', "%3A").replace('/', "%2F")
    );
    let (status, _, _) = get_uri(&app, &uri).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "private addresses must be refused"
    );
}

#[tokio::test]
async fn image_proxy_is_disabled_by_default() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));
    let (status, _, _) = get_uri(
        &app,
        "/image_proxy?url=https%3A%2F%2Fexample.com%2Fa.png&h=x",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_rate_limiter_answers_429_after_the_limit() {
    let base_url = start_fake_engine().await;
    let mut settings = settings_for(&base_url);
    settings.server.limiter = LimiterSettings::Enabled(true);
    settings.server.limiter_max = 2;
    settings.server.limiter_window = 60;
    let app = app(settings);

    let mut statuses = Vec::new();
    for _ in 0..3 {
        let (status, _, _) = get_uri(&app, "/search?q=rust&format=json&full=1").await;
        statuses.push(status);
    }
    assert_eq!(
        statuses,
        vec![
            StatusCode::OK,
            StatusCode::OK,
            StatusCode::TOO_MANY_REQUESTS
        ]
    );

    // /healthz is not limited
    let (status, _, _) = get_uri(&app, "/healthz").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn research_and_search_share_limits_before_outbound_requests() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let engine_calls = Arc::new(AtomicUsize::new(0));
    let llm_calls = Arc::new(AtomicUsize::new(0));
    let engine_counter = engine_calls.clone();
    let llm_counter = llm_calls.clone();
    let upstream = Router::new()
        .route(
            "/api/v1/search/",
            get(move || {
                engine_counter.fetch_add(1, Ordering::SeqCst);
                async { axum::Json(serde_json::json!([])) }
            }),
        )
        .route(
            "/chat/completions",
            axum::routing::post(move || {
                llm_counter.fetch_add(1, Ordering::SeqCst);
                async {
                    axum::Json(serde_json::json!({
                        "choices": [{"message": {"content": "[\"rust\"]"}}]
                    }))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let search = "/search?q=rust&format=json";
    let research = "/research?q=rust&max_queries=1";

    for first in [search, research] {
        engine_calls.store(0, Ordering::SeqCst);
        llm_calls.store(0, Ordering::SeqCst);
        let mut settings = settings_for(&format!("{origin}/api/v1"));
        settings.server.limiter = LimiterSettings::Enabled(true);
        settings.server.limiter_max = 1;
        settings.search.site_scoped_retry = false;
        settings.research.enabled = true;
        settings.research.base_url = origin.clone();
        settings.research.api_key = "test-key".into();
        let app = app(settings);

        let (status, _, _) = get_uri(&app, first).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let expected_llm_calls = if first == research { 2 } else { 0 };
        assert_eq!(engine_calls.load(Ordering::SeqCst), 1);
        assert_eq!(llm_calls.load(Ordering::SeqCst), expected_llm_calls);

        for blocked in [research, search] {
            let (status, _, headers) = get_uri(&app, blocked).await;
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{blocked}");
            assert!(headers.contains_key(header::RETRY_AFTER));
            assert_eq!(engine_calls.load(Ordering::SeqCst), 1);
            assert_eq!(llm_calls.load(Ordering::SeqCst), expected_llm_calls);
        }
    }
    server.abort();
}

#[tokio::test]
async fn the_search_form_offers_a_time_range() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));
    let (status, body, _) = get_uri(&app, "/search?q=rust&time_range=week").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("name=\"time_range\""));
    assert!(body.contains("value=\"week\" selected"));
    assert!(body.contains("Past week"));
}

#[tokio::test]
async fn invalid_requests_still_count_against_the_limiter() {
    let base_url = start_fake_engine().await;
    let mut settings = settings_for(&base_url);
    settings.server.limiter = LimiterSettings::Enabled(true);
    settings.server.limiter_max = 1;
    settings.server.limiter_window = 60;
    let app = app(settings);

    // The first request is rejected for its format but still spends the slot.
    let (status, _, _) = get_uri(&app, "/search?q=rust&format=bogus").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // The next one is refused before validation runs, so a rejection is not a
    // way to send unlimited invalid requests.
    let (status, _, _) = get_uri(&app, "/search?q=rust&format=bogus").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn media_proxies_do_not_spend_the_api_window() {
    let base_url = start_fake_engine().await;
    let mut settings = settings_for(&base_url);
    settings.server.image_proxy = true;
    settings.server.limiter = LimiterSettings::Enabled(true);
    settings.server.limiter_max = 1;
    settings.server.limiter_window = 60;
    let app = app(settings);

    let unsigned = "/image_proxy?url=https%3A%2F%2Fexample.com%2Fa.png";
    let (status, _, _) = get_uri(&app, unsigned).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body, _) = get_uri(&app, unsigned).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(
        !body.contains("API_WINDOW"),
        "media requests are not API traffic: {body}"
    );
}

#[tokio::test]
async fn readyz_reports_readiness_and_corrupt_local_index() {
    let base_url = start_fake_engine().await;
    let app_ready = app(settings_for(&base_url));
    let (status, body, _) = get_uri(&app_ready, "/readyz").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["ready"], true);

    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("meta.json"), "not json").expect("write a corrupt index");
    let mut settings = settings_for("http://127.0.0.1:1");
    settings.engines = Vec::new();
    settings.search.local_index_path = dir.path().to_string_lossy().into_owned();
    let app_not_ready = app(settings);

    let (status, body, _) = get_uri(&app_not_ready, "/readyz").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["ready"], false, "{body}");
    assert_eq!(
        json["local_index"], false,
        "a directory that cannot be opened is not an index: {body}"
    );
}

#[tokio::test]
async fn homepage_categories_select_form_values_without_empty_search_links() {
    let mut settings = settings_for("http://127.0.0.1:1");
    settings.categories_as_tabs = vec!["general".into(), "it".into()];
    let app = app(settings);
    let (status, body, _) = get_uri(&app, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#"<form id="search-form""#), "{body}");
    assert!(
        body.contains(r#"<input type="radio" name="category" value="general" form="search-form""#),
        "{body}"
    );
    assert!(
        body.contains(r#"<input type="radio" name="category" value="it" form="search-form""#),
        "{body}"
    );
    assert!(
        !body.contains(r#"<a href="/search?q=&"#),
        "home page tabs must not fire empty searches: {body}"
    );
    let (status, _, _) = get_uri(&app, "/search?q=&format=json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn html_templates_escape_text_and_quoted_form_values() {
    let base_url = start_fake_engine().await;
    let mut settings = settings_for(&base_url);
    let instance = r#"<img data-template-probe="instance"> & 日本語"#;
    settings.general.instance_name = instance.into();
    let app = app(settings);
    let query = r#"" data-template-probe="query"><img data-template-probe="query">"#;
    let mut parameters = url::form_urlencoded::Serializer::new(String::new());
    parameters.append_pair("q", query);
    parameters.append_pair("engines", "mwmbl");
    let search = format!("/search?{}", parameters.finish());

    for uri in ["/", search.as_str()] {
        let (status, body, _) = get_uri(&app, uri).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !body.contains(r#"<img data-template-probe="instance">"#),
            "instance name was not escaped in {uri}: {body}"
        );
        assert!(
            !body.contains(r#"<img data-template-probe="query">"#),
            "query was not escaped in {uri}: {body}"
        );
        assert!(
            !body.contains(r#"" data-template-probe="query""#),
            "quoted query attribute was not escaped in {uri}: {body}"
        );
        assert!(
            body.contains("&#60;img data-template-probe=")
                || body.contains("&lt;img data-template-probe="),
            "escaped instance text missing in {uri}: {body}"
        );
    }
}

#[tokio::test]
async fn client_errors_keep_the_requested_output_format() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));

    let (status, body, headers) = get_uri(&app, "/search?format=json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["error"], "missing query");

    let (status, body, headers) =
        get_uri(&app, "/search?q=rust&format=json&pageno=4294967295").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(
        json["error"]
            .as_str()
            .unwrap()
            .contains("page number is out of range"),
        "unexpected body: {body}"
    );

    let (status, body, headers) = get_uri(&app, "/search?format=csv").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .starts_with("text/plain")
    );
    assert_eq!(body, "missing query");

    let (status, body, headers) = get_uri(&app, "/search").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .starts_with("text/html")
    );
    assert!(body.contains("missing query"));
}

#[tokio::test]
async fn overlong_queries_are_rejected_before_the_engines_run() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));

    let long = "a".repeat(2049);
    let (status, body, _) = get_uri(&app, &format!("/search?q={long}&format=json")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(
        json["error"].as_str().unwrap().contains("too long"),
        "unexpected body: {body}"
    );

    let accepted = "a".repeat(2048);
    let (status, _, _) = get_uri(&app, &format!("/search?q={accepted}&format=json")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn readyz_reports_whether_the_instance_can_search() {
    let base_url = start_fake_engine().await;
    let configured = app(settings_for(&base_url));
    let (status, body, _) = get_uri(&configured, "/readyz").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["ready"], true, "{body}");
    assert_eq!(json["engines"], 1);

    let mut settings = settings_for("http://127.0.0.1:1");
    settings.engines = Vec::new();
    let empty = app(settings);
    let (status, body, _) = get_uri(&empty, "/readyz").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["ready"], false, "{body}");
    assert_eq!(json["engines"], 0);
    assert_eq!(json["local_index"], false);
    assert_eq!(json["reasons"].as_array().unwrap().len(), 2, "{body}");

    let (status, body, _) = get_uri(&empty, "/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "OK");
}

#[tokio::test]
async fn media_proxies_share_the_rate_limiter() {
    let base_url = start_fake_engine().await;
    let mut settings = settings_for(&base_url);
    settings.server.image_proxy = true;
    settings.server.limiter = LimiterSettings::Enabled(true);
    settings.server.limiter_max = 1;
    settings.server.limiter_window = 60;
    let app = app(settings);

    let unsigned = "/image_proxy?url=https%3A%2F%2Fexample.com%2Fa.png";
    let (status, _, _) = get_uri(&app, unsigned).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, body, headers) = get_uri(&app, unsigned).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(headers.contains_key(header::RETRY_AFTER));
    assert!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .starts_with("text/plain"),
        "media rejections stay plain text"
    );
    assert!(
        body.contains("too many requests"),
        "unexpected body: {body}"
    );

    let favicon = "/favicon_proxy?url=https%3A%2F%2Fexample.com";
    let (status, _, _) = get_uri(&app, favicon).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn the_rate_limiter_sets_retry_after_on_a_limited_json_request() {
    let base_url = start_fake_engine().await;
    let mut settings = settings_for(&base_url);
    settings.server.limiter = LimiterSettings::Enabled(true);
    settings.server.limiter_window = 1;
    settings.server.limiter_max = 1;
    let app = app(settings);

    let (status, _, _) = get_uri(&app, "/search?q=rust&format=json&full=1").await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, headers) = get_uri(&app, "/search?q=rust&format=json&full=1").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let retry_after = headers
        .get(header::RETRY_AFTER)
        .expect("a 429 answers with Retry-After")
        .to_str()
        .expect("Retry-After is ASCII")
        .parse::<u64>()
        .expect("Retry-After is an integer number of seconds");
    assert!(retry_after >= 1, "unexpected Retry-After: {retry_after}");
}

#[tokio::test]
async fn autocomplete_ignores_unknown_backends_and_shares_the_limiter() {
    let base_url = start_fake_engine().await;
    let mut settings = settings_for(&base_url);
    settings.server.limiter = LimiterSettings::Enabled(true);
    settings.server.limiter_max = 1;
    settings.server.limiter_window = 60;
    let app = app(settings);

    let (status, body, _) =
        get_uri(&app, "/autocompleter?q=rust&backend=unknown,also-unknown").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "[]");

    let (status, body, _) = get_uri(&app, "/autocompleter?q=rust&backend=duckduckgo").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(json["error"].is_string(), "unexpected body: {body}");
}

#[tokio::test]
async fn concurrent_research_requests_are_bounded() {
    let base_url = start_fake_engine().await;
    let llm = start_slow_llm(std::time::Duration::from_secs(2)).await;
    let mut settings = settings_for(&base_url);
    settings.search.site_scoped_retry = false;
    settings.research.enabled = true;
    settings.research.base_url = llm;
    settings.research.api_key = "test-key".into();
    settings.research.max_concurrency = 1;
    let app = app(settings);

    let first = app.clone();
    let running =
        tokio::spawn(async move { get_uri(&first, "/research?q=rust&max_queries=1").await });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let (status, body, _) = get_uri(&app, "/research?q=rust&max_queries=1").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(
        body.contains("too many concurrent research"),
        "unexpected body: {body}"
    );

    let (status, _, _) = running.await.unwrap();
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn research_stops_at_its_own_deadline() {
    let base_url = start_fake_engine().await;
    let llm = start_slow_llm(std::time::Duration::from_secs(5)).await;
    let mut settings = settings_for(&base_url);
    settings.search.site_scoped_retry = false;
    settings.research.enabled = true;
    settings.research.base_url = llm;
    settings.research.api_key = "test-key".into();
    settings.research.deadline = 1;
    let app = app(settings);

    let (status, body, _) = get_uri(&app, "/research?q=rust&max_queries=1").await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    assert!(body.contains("did not finish"), "unexpected body: {body}");
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(json["error"].is_string());
}

const YACY_RESPONSE: &str = r#"{
  "channels": [{
    "items": [
      {"link": "https://example.com/yacy", "title": "YaCy Result", "description": "A result."}
    ]
  }]
}"#;

const JSON_ENGINE_RESPONSE: &str = r#"{
  "results": [
    {"url": "https://example.com/json", "title": "JSON Result", "content": "A result."}
  ]
}"#;

async fn start_recording_engines() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_yacy = seen.clone();
    let seen_json = seen.clone();
    let app = Router::new()
        .route(
            "/yacysearch.json",
            get(move |uri: Uri| {
                let seen = seen_yacy.clone();
                async move {
                    seen.lock().unwrap().push(uri.to_string());
                    ([(header::CONTENT_TYPE, "application/json")], YACY_RESPONSE)
                }
            }),
        )
        .route(
            "/jsonsearch",
            get(move |uri: Uri| {
                let seen = seen_json.clone();
                async move {
                    seen.lock().unwrap().push(uri.to_string());
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        JSON_ENGINE_RESPONSE,
                    )
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}"), seen)
}

fn language_settings(base_url: &str) -> Settings {
    let mut settings = Settings::defaults();
    settings.search.local_index_path = String::new();
    let mut yacy = EngineConfig::new("yacy", "yacy", "ya", &["general"]);
    yacy.base_url = Some(base_url.to_string());
    yacy.timeout = Some(1.0);
    let mut json = EngineConfig::new("fakejson", "json_engine", "fj", &["general"]);
    json.search_url = Some(format!("{base_url}/jsonsearch?q={{query}}&lang={{lang}}"));
    json.timeout = Some(1.0);
    for (key, value) in [
        ("results_query", "results"),
        ("url_query", "url"),
        ("title_query", "title"),
        ("content_query", "content"),
    ] {
        json.extra
            .insert(key.to_string(), toml::Value::String(value.to_string()));
    }
    settings.engines = vec![yacy, json];
    settings.search.autocomplete = "none".to_string();
    settings.search.timeout_limit = 1.0;
    settings.server.secret_key = "test".to_string();
    settings
}

#[tokio::test]
async fn language_parameter_reaches_the_engines() {
    let (base_url, seen) = start_recording_engines().await;
    let app = app(language_settings(&base_url));

    let (status, body, _) = get_uri(&app, "/search?q=rust&format=json&language=fr").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["results"].as_array().unwrap().len(), 2);
    {
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter()
                .any(|uri| uri.starts_with("/yacysearch.json") && uri.contains("lr=lang_fr")),
            "yacy saw: {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|uri| uri.starts_with("/jsonsearch") && uri.contains("lang=fr")),
            "json engine saw: {seen:?}"
        );
    }

    seen.lock().unwrap().clear();
    let (status, _, _) = get_uri(&app, "/search?q=%3Aja+rust&format=json&language=fr").await;
    assert_eq!(status, StatusCode::OK);
    {
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter()
                .any(|uri| uri.starts_with("/yacysearch.json") && uri.contains("lr=lang_ja")),
            "yacy saw: {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|uri| uri.starts_with("/jsonsearch") && uri.contains("lang=ja")),
            "json engine saw: {seen:?}"
        );
    }

    seen.lock().unwrap().clear();
    let (status, _, _) = get_uri(
        &app,
        "/search?q=%E6%97%A5%E6%9C%AC%E8%AA%9E&format=json&language=auto",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    {
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter()
                .any(|uri| uri.starts_with("/yacysearch.json") && uri.contains("lr=lang_ja")),
            "yacy saw: {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|uri| uri.starts_with("/jsonsearch") && uri.contains("lang=ja")),
            "json engine saw: {seen:?}"
        );
    }

    let (status, _, _) = get_uri(&app, "/search?q=rust&format=json&language=not-a-language").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body, _) = get_uri(&app, "/search?q=rust&format=json&language=xyz").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["error"], "invalid language code: xyz");
}

fn resting_test_settings() -> Settings {
    let mut settings = Settings::defaults();
    settings.search.local_index_path = String::new();
    settings.engines.clear();
    settings.search.empty_result_limit = 1;
    settings.search.empty_result_cooldown = 300;
    settings.server.secret_key = "test".to_string();
    settings
}

#[tokio::test]
async fn stats_endpoint_shows_resting_engines() {
    let settings = resting_test_settings();
    let searcher = Searcher::new(settings).expect("searcher");

    searcher.states.record_success(
        "testeng",
        0,
        std::time::Duration::from_millis(50),
        &searcher.settings.search,
    );

    let app = router(AppState::new(searcher));

    let (status, body, _) = get_uri(&app, "/stats").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("<th>Resting</th>"),
        "stats should have Resting column"
    );
    assert!(
        body.contains("empty results"),
        "resting engine should show 'empty results'"
    );

    let (status, body, _) = get_uri(&app, "/stats/errors").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    let engines = json.as_array().unwrap();
    let eng = engines.iter().find(|e| e["engine"] == "testeng").unwrap();
    assert!(eng["resting"].as_bool().unwrap());
    assert!(eng["resting_for"].as_f64().unwrap() > 0.0);
    assert!(!eng["suspended"].as_bool().unwrap());
}

#[tokio::test]
async fn metrics_endpoint_reports_readiness_cache_and_limiter() {
    let base_url = start_fake_engine().await;
    let mut settings = settings_for(&base_url);
    settings.server.limiter = LimiterSettings::Enabled(true);
    settings.server.limiter_max = 5;
    let configured = app(settings);
    get_uri(&configured, "/search?q=rust&format=json&full=1").await;
    let (status, _, _) = get_uri(&configured, "/search?format=json").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body, _) = get_uri(&configured, "/metrics").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("searxng_ready 1"), "{body}");
    assert!(body.contains("searxng_engines_configured 1"), "{body}");
    assert!(body.contains("searxng_local_index 0"), "{body}");
    assert!(body.contains("searxng_cache_error_total 0"), "{body}");
    let cache_bytes = body
        .lines()
        .find(|line| line.starts_with("searxng_cache_bytes "))
        .expect("cache bytes are exported");
    assert!(
        cache_bytes
            .rsplit(' ')
            .next()
            .unwrap()
            .parse::<u64>()
            .is_ok(),
        "{cache_bytes}"
    );
    let allowed = body
        .lines()
        .find(|line| line.starts_with("searxng_limiter_requests_total{verdict=\"allowed\"}"))
        .expect("allowed requests are exported");
    let allowed: u64 = allowed
        .rsplit(' ')
        .next()
        .unwrap()
        .parse()
        .expect("counter");
    assert!(allowed >= 1, "every allowed request is counted: {allowed}");
    assert!(
        body.contains("searxng_limiter_requests_total{verdict=\"blocked\"} 0"),
        "{body}"
    );
    let tracked = body
        .lines()
        .find(|line| line.starts_with("searxng_limiter_tracked "))
        .expect("tracked clients are exported");
    let tracked: u64 = tracked.rsplit(' ').next().unwrap().parse().expect("gauge");
    assert!(tracked >= 1, "{tracked}");

    let duration_line = body
        .lines()
        .find(|line| line.starts_with("searxng_search_duration_seconds_count "))
        .expect("the search count is exported");
    let searches: u64 = duration_line
        .rsplit(' ')
        .next()
        .unwrap()
        .parse()
        .expect("counter");
    assert!(searches >= 1, "one search ran: {searches}");
    let sum_line = body
        .lines()
        .find(|line| line.starts_with("searxng_search_duration_seconds_sum "))
        .expect("the search sum is exported");
    let total: f64 = sum_line.rsplit(' ').next().unwrap().parse().expect("float");
    assert!(total > 0.0, "the search took measurable time: {total}");

    for (class, minimum) in [("2xx", 1u64), ("4xx", 1u64)] {
        let line = body
            .lines()
            .find(|line| {
                line.starts_with(&format!(
                    "searxng_http_responses_total{{status=\"{class}\"}}"
                ))
            })
            .unwrap_or_else(|| panic!("status class {class} is exported:\n{body}"));
        let value: u64 = line.rsplit(' ').next().unwrap().parse().expect("counter");
        assert!(
            value >= minimum,
            "{class} is {value}, expected at least {minimum}"
        );
    }

    let mut empty = settings_for("http://127.0.0.1:1");
    empty.engines = Vec::new();
    let empty_app = app(empty);
    let (status, body, _) = get_uri(&empty_app, "/metrics").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("searxng_ready 0"), "{body}");
    assert!(body.contains("searxng_engines_configured 0"), "{body}");
}

#[test]
fn every_configured_engine_builds_requests_within_the_page_limit() {
    use saferustxng::query::Query;

    let searcher = Searcher::new(Settings::defaults()).expect("searcher");
    let query = Query::parse("rust ownership", &searcher.registry, &[]);
    let mut built = 0usize;
    let mut failures = Vec::new();
    for handle in searcher.registry.iter() {
        for pageno in [1u32, 2, 1000] {
            match handle.build_request(&query, pageno) {
                Ok(request) => {
                    let parsed = url::Url::parse(&request.url)
                        .unwrap_or_else(|error| panic!("{} page {pageno}: {error}", handle.name()));
                    assert!(
                        matches!(parsed.scheme(), "http" | "https"),
                        "{} page {pageno} produced {}",
                        handle.name(),
                        request.url
                    );
                    built += 1;
                }
                Err(error) => failures.push((handle.name().to_string(), pageno, error.to_string())),
            }
        }
    }
    let config_errors: std::collections::HashSet<&str> = failures
        .iter()
        .filter(|(_, pageno, _)| *pageno == 1)
        .map(|(engine, _, _)| engine.as_str())
        .collect();
    for (engine, pageno, error) in &failures {
        assert!(
            *pageno == 1 || config_errors.contains(engine.as_str()),
            "{engine} builds page 1 but fails at page {pageno}: {error}"
        );
    }
    assert!(
        built >= 30,
        "only {built} engine requests could be built; failures: {failures:?}"
    );
}

#[tokio::test]
async fn metrics_endpoint_exposes_resting_gauges() {
    let settings = resting_test_settings();
    let searcher = Searcher::new(settings).expect("searcher");
    searcher.states.record_success(
        "testeng",
        0,
        std::time::Duration::from_millis(50),
        &searcher.settings.search,
    );

    let app = router(AppState::new(searcher));
    let (status, body, _) = get_uri(&app, "/metrics").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("searxng_engines_resting{engine=\"testeng\"} 1"),
        "the resting gauge is exported: {body}"
    );
    let seconds = body
        .lines()
        .find(|line| line.starts_with("searxng_engines_resting_seconds{engine=\"testeng\"}"))
        .expect("the remaining rest time is exported");
    let value: f64 = seconds.rsplit(' ').next().unwrap().parse().expect("gauge");
    assert!(value > 0.0, "resting seconds: {value}");
}

#[tokio::test]
async fn stats_shows_recovery_from_resting() {
    let settings = resting_test_settings();
    let searcher = Searcher::new(settings).expect("searcher");
    searcher.states.record_success(
        "testeng",
        0,
        std::time::Duration::from_millis(50),
        &searcher.settings.search,
    );
    let resting = searcher
        .engine_snapshots()
        .into_iter()
        .find(|engine| engine.engine == "testeng")
        .expect("the engine is tracked");
    assert!(resting.resting, "empty results put the engine to rest");

    searcher.states.record_success(
        "testeng",
        3,
        std::time::Duration::from_millis(50),
        &searcher.settings.search,
    );
    let recovered = searcher
        .engine_snapshots()
        .into_iter()
        .find(|engine| engine.engine == "testeng")
        .expect("the engine is tracked");
    assert!(!recovered.resting, "a result ends the rest");

    let app = router(AppState::new(searcher));
    let (status, _, _) = get_uri(&app, "/stats").await;
    assert_eq!(status, StatusCode::OK);
}

fn circuit_test_settings() -> Settings {
    let mut settings = Settings::defaults();
    settings.search.local_index_path = String::new();
    settings.engines.clear();
    settings.search.ban_time_on_fail = 0;
    settings.search.max_ban_time_on_fail = 0;
    settings.search.circuit = CircuitSettings {
        window: 2,
        minimum_samples: 2,
        failure_ratio: 1.0,
        open_seconds: 600,
        max_open_seconds: 600,
        ..CircuitSettings::default()
    };
    settings.server.secret_key = "test".to_string();
    settings
}

#[tokio::test]
async fn stats_endpoint_shows_the_circuit_breaker() {
    let searcher = Searcher::new(circuit_test_settings()).expect("searcher");
    for _ in 0..2 {
        searcher
            .states
            .record_failure("testeng", FailureKind::Timeout, &searcher.settings.search);
    }
    let app = router(AppState::new(searcher));

    let (status, body, _) = get_uri(&app, "/stats").await;
    assert_eq!(status, StatusCode::OK);
    for header in ["Circuit", "Failure rate", "Samples", "Open for"] {
        assert!(
            body.contains(&format!("<th>{header}</th>")),
            "the {header} column is rendered: {body}"
        );
    }
    // Extract <td> values from the `testeng` row without an HTML parser crate.
    let row_start = body
        .find("<td>testeng</td>")
        .expect("the engine row is rendered");
    let row_end = body[row_start..]
        .find("</tr>")
        .expect("row terminates cleanly");
    let row_html = &body[row_start..row_start + row_end];
    let cells: Vec<String> = row_html
        .split("<td>")
        .skip(1)
        .filter_map(|part| part.split("</td>").next())
        .map(|text| text.trim().to_string())
        .collect();
    assert_eq!(cells.len(), 11, "{cells:?}");
    assert_eq!(cells[7], "open", "{cells:?}");
    assert_eq!(cells[8], "100%", "{cells:?}");
    assert_eq!(cells[9], "2", "{cells:?}");
    assert!(
        cells[10]
            .strip_suffix('s')
            .is_some_and(|seconds| seconds.parse::<u64>().is_ok_and(|seconds| seconds > 0)),
        "the remaining open time is rendered in seconds: {cells:?}"
    );

    let (status, body, _) = get_uri(&app, "/stats/errors").await;
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    let engine = json
        .as_array()
        .unwrap()
        .iter()
        .find(|engine| engine["engine"] == "testeng")
        .expect("the engine is tracked");
    assert_eq!(engine["circuit"], "open");
    assert_eq!(engine["circuit_samples"], 2);
    assert_eq!(engine["circuit_failure_ratio"], 1.0);
}

#[tokio::test]
async fn metrics_endpoint_exposes_the_circuit_breaker() {
    let searcher = Searcher::new(circuit_test_settings()).expect("searcher");
    for _ in 0..2 {
        searcher
            .states
            .record_failure("testeng", FailureKind::Timeout, &searcher.settings.search);
    }
    let app = router(AppState::new(searcher));

    let (status, body, _) = get_uri(&app, "/metrics").await;
    assert_eq!(status, StatusCode::OK);
    let label = "engine=\"testeng\"";
    for phase in ["closed", "half-open", "open"] {
        let expected = if phase == "open" { 1 } else { 0 };
        assert!(
            body.contains(&format!(
                "searxng_engines_circuit_state{{{label},state=\"{phase}\"}} {expected}\n"
            )),
            "the {phase} phase is exported:\n{body}"
        );
    }
    assert!(
        body.contains(&format!(
            "searxng_engines_circuit_failure_ratio{{{label}}} 1.000000\n"
        )),
        "the window failure rate is exported:\n{body}"
    );
    assert!(
        body.contains(&format!("searxng_engines_circuit_samples{{{label}}} 2\n")),
        "the sample count is exported:\n{body}"
    );
    let open_seconds = body
        .lines()
        .find(|line| line.starts_with("searxng_engines_circuit_open_seconds{"))
        .expect("the remaining open time is exported");
    let value: f64 = open_seconds.rsplit(' ').next().unwrap().parse().unwrap();
    assert!(value > 0.0 && value <= 600.0, "{open_seconds}");
    assert!(
        body.contains(&format!(
            "searxng_engines_consecutive_failures{{{label}}} 2\n"
        )),
        "consecutive failures are exported:\n{body}"
    );
}

#[tokio::test]
async fn oversized_request_bodies_are_rejected() {
    let base_url = start_fake_engine().await;
    let app = app(settings_for(&base_url));

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/preferences")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("action=save&language=ja"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    let big = format!("q={}", "a".repeat(100_000));
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/search")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(big))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let big = format!("q={}", "a".repeat(100_000));
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/search?format=json")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(big))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    let body = body_text(response).await;
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(json["error"].is_string(), "{body}");

    let (status, body, _) = get_uri(&app, "/search?q=rust&format=json&pageno=abc").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(json["error"].is_string(), "{body}");
}
