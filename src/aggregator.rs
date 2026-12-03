//! Search orchestration, ported from `searx/search/processors/online.py` and
//! `searx/search/__init__.py`: engine selection, concurrent execution,
//! per engine timeouts, suspensions, caching and result merging.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::cache::Cache;
use crate::engine::state::{CircuitAdmission, CircuitState, EngineSnapshot, EngineStates};
use crate::engine::{EngineHandle, EngineItem, EngineRegistry, FailureKind};
use crate::metrics::Metrics;
use crate::network::Network;
use crate::plugins::{PluginContext, PluginManager, UserInfo};
use crate::query::{Query, TimeRange};
use crate::results::{
    DedupPolicy, Infobox, RankingOptions, ResultContainer, SearchResult, Timing, UnresponsiveEngine,
};
use crate::settings::Settings;

/// Largest per-request `timeout_limit`, in seconds, that the HTTP layer
/// accepts. The default search deadline is 3.0 seconds; 60 seconds matches
/// the largest timeout already present in the settings (the research and
/// LLM timeouts) and leaves ample headroom without letting one request
/// hold a search open indefinitely.
pub(crate) const MAX_TIMEOUT_LIMIT: f64 = 60.0;

/// Whether a caller-supplied `timeout_limit` (in seconds) may be honoured:
/// finite, positive and within the server cap.
pub(crate) fn is_valid_timeout_limit(value: f64) -> bool {
    value.is_finite() && value > 0.0 && value <= MAX_TIMEOUT_LIMIT
}

/// Resolve the effective search timeout in seconds. A non-finite or
/// non-positive override — reachable through the library API, which
/// bypasses the HTTP validation — falls back to the configured limit.
fn resolve_timeout_limit(requested: Option<f64>, configured: f64) -> f64 {
    requested
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(configured)
}

/// Everything the searcher needs to know about one search request.
#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: Query,
    pub pageno: u32,
    pub categories: Vec<String>,
    pub engines: Vec<String>,
    pub disabled_engines: Vec<String>,
    pub time_range: Option<TimeRange>,
    pub safesearch: u8,
    pub language: String,
    pub timeout_limit: Option<f64>,
    pub enabled_plugins: Vec<String>,
    pub disabled_plugins: Vec<String>,
    pub locale: String,
    pub user: UserInfo,
    /// Keep at most this many results (agent-facing extension).
    pub max_results: Option<usize>,
    /// Keep only results whose host matches one of these domains.
    pub include_domains: Vec<String>,
    /// Drop results whose host matches one of these domains.
    pub exclude_domains: Vec<String>,
    /// How the selected engines are started.
    pub strategy: crate::settings::SearchStrategy,
    /// Set once the site-scoped second pass already ran, so it cannot recurse.
    pub site_retry_done: bool,
    /// Fail the request when explicit engine names do not exist, instead of
    /// SearXNG-compatible silent fallback to the default set.
    pub strict_engines: bool,
}

impl SearchRequest {
    /// A request with the defaults for a query, used by the API and tests.
    pub fn new(query: Query) -> Self {
        Self {
            pageno: 1,
            categories: query.selected_categories(),
            engines: Vec::new(),
            disabled_engines: query.disabled_engines.clone(),
            time_range: None,
            safesearch: query.safesearch,
            language: query.engine_language(),
            timeout_limit: query.timeout_limit,
            enabled_plugins: Vec::new(),
            disabled_plugins: Vec::new(),
            locale: query.locale.clone(),
            user: UserInfo::default(),
            max_results: None,
            include_domains: Vec::new(),
            exclude_domains: Vec::new(),
            strategy: crate::settings::SearchStrategy::Parallel,
            site_retry_done: false,
            strict_engines: false,
            query,
        }
    }

    fn explicit_engines(&self) -> Vec<String> {
        if self.engines.is_empty() {
            self.query.engine_ref_names()
        } else {
            self.engines.clone()
        }
    }

    fn is_single_source(&self) -> bool {
        let engines = self.explicit_engines();
        engines
            .first()
            .is_some_and(|first| engines.iter().all(|name| name.eq_ignore_ascii_case(first)))
    }

    fn is_general_search(&self) -> bool {
        self.engines.is_empty()
            && !self.query.specific
            && self.query.engine_refs.is_empty()
            && self.categories.iter().all(|category| {
                crate::categories::normalize(category) == crate::categories::GENERAL
            })
    }
}

/// The result of a search, mirroring the fields of upstream's JSON response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub query: String,
    pub search_query: String,
    pub number_of_results: u64,
    pub results: Vec<SearchResult>,
    /// Upstream's JSON API emits an array of `{"answer": ...}` objects.
    #[serde(serialize_with = "serialize_answers")]
    pub answers: Vec<String>,
    pub corrections: Vec<String>,
    pub infoboxes: Vec<Infobox>,
    pub suggestions: Vec<String>,
    /// Upstream's JSON API emits `[engine, translated error]` pairs.
    #[serde(serialize_with = "serialize_unresponsive")]
    pub unresponsive_engines: Vec<UnresponsiveEngine>,
    pub timings: Vec<Timing>,
    pub redirect_url: Option<String>,
    pub engine_data: BTreeMap<String, BTreeMap<String, String>>,
    pub engines: Vec<String>,
    pub pageno: u32,
    pub paging: bool,
    /// Set when the request itself could not be served (no engine, ...).
    pub error: Option<String>,
}

impl SearchResponse {
    pub fn new(query: &Query) -> Self {
        Self {
            query: query.full_query(),
            search_query: query.query_text(),
            number_of_results: 0,
            results: Vec::new(),
            answers: Vec::new(),
            corrections: Vec::new(),
            infoboxes: Vec::new(),
            suggestions: Vec::new(),
            unresponsive_engines: Vec::new(),
            timings: Vec::new(),
            redirect_url: None,
            engine_data: BTreeMap::new(),
            engines: Vec::new(),
            pageno: 1,
            paging: false,
            error: None,
        }
    }
}

/// The outcome of one engine run.
struct EngineOutcome {
    engine: String,
    weight: f64,
    items: Result<Vec<EngineItem>, FailureKind>,
    elapsed: Duration,
    suspended: bool,
    /// Overrides the reported error type. The circuit breaker skips an engine
    /// without a `FailureKind` of its own, and "unexpected error" would hide
    /// the reason from the result page.
    reason: Option<&'static str>,
}

/// Result label for an engine the circuit breaker left out of the rotation.
fn circuit_reason(state: CircuitState) -> &'static str {
    match state {
        CircuitState::HalfOpen => "circuit half-open",
        _ => "circuit open",
    }
}

/// Runs searches against the configured engines.
pub struct Searcher {
    pub settings: Arc<Settings>,
    pub registry: Arc<EngineRegistry>,
    pub network: Arc<Network>,
    embed_client: reqwest::Client,
    pub cache: Arc<Cache>,
    pub states: Arc<EngineStates>,
    pub metrics: Arc<Metrics>,
    pub plugins: Arc<PluginManager>,
    /// Our own BM25 index, when one is configured and opened.
    pub local_index: Option<Arc<crate::localindex::LocalIndex>>,
}

/// Extra weight for a source the query names ("... arxiv", "... npm").
const ROUTED_WEIGHT: f64 = 2.0;

/// Longest wait for the Wikidata official-site lookup.
const OFFICIAL_SITE_BUDGET: Duration = Duration::from_millis(1500);

/// Open the configured local index, if any.
fn open_local_index(settings: &Settings) -> Option<Arc<crate::localindex::LocalIndex>> {
    let path = settings.search.local_index_path.trim();
    if path.is_empty() {
        return None;
    }
    match crate::localindex::LocalIndex::open(std::path::Path::new(path)) {
        Ok(index) => {
            tracing::info!(
                path,
                documents = index.document_count(),
                "local index opened"
            );
            Some(Arc::new(index))
        }
        Err(error) => {
            tracing::warn!(path, %error, "local index could not be opened");
            None
        }
    }
}

impl Searcher {
    pub fn new(mut settings: Settings) -> Result<Self, String> {
        settings.ensure_secret_key()?;
        let registry = EngineRegistry::from_settings(&settings)?;
        let network = Network::from_settings(&settings).map_err(|error| error.to_string())?;
        let cache = match settings.cache.backend.as_str() {
            "valkey" | "redis" => Cache::valkey(
                &settings.cache.url,
                Duration::from_secs(settings.cache.ttl.max(1)),
            ),
            _ => Cache::memory(
                Duration::from_secs(settings.cache.ttl.max(1)),
                settings.cache.max_bytes.max(1024),
            ),
        };
        let embed_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            embed_client,
            local_index: open_local_index(&settings),
            plugins: Arc::new(PluginManager::from_settings(&settings)),
            settings: Arc::new(settings),
            registry: Arc::new(registry),
            network: Arc::new(network),
            cache: Arc::new(cache),
            states: Arc::new(EngineStates::new()),
            metrics: Arc::new(Metrics::new()),
        })
    }

    /// Engines that answer a request, in registry order.
    pub fn select_engines(&self, request: &SearchRequest) -> Vec<EngineHandle> {
        let explicit: Vec<String> = if !request.engines.is_empty() {
            request.engines.clone()
        } else {
            request.query.engine_ref_names()
        };
        let wanted_categories: Vec<String> = if !request.categories.is_empty() {
            request.categories.clone()
        } else {
            vec![crate::categories::GENERAL.to_string()]
        };

        // SearXNG ignores unknown engine names: fall back to the default set
        // when nothing matched, instead of failing the request.
        let run = |explicit: &[String]| {
            let mut selected = Vec::new();
            for engine in self.registry.iter() {
                let name = engine.name().to_string();
                if request.disabled_engines.contains(&name) {
                    continue;
                }
                if !explicit.is_empty() {
                    if explicit
                        .iter()
                        .any(|wanted| wanted.eq_ignore_ascii_case(&name))
                    {
                        selected.push(engine.clone());
                    }
                    continue;
                }
                let matches = engine.categories().iter().any(|category| {
                    let normalised = crate::categories::normalize(category);
                    wanted_categories
                        .iter()
                        .any(|wanted| crate::categories::normalize(wanted) == normalised)
                });
                if matches {
                    selected.push(engine.clone());
                }
            }
            selected
        };
        let selected = run(&explicit);
        if selected.is_empty() && !explicit.is_empty() {
            return run(&[]);
        }
        selected
    }

    /// Run a search: this is the entry point used by the web layer.
    pub async fn search(&self, request: SearchRequest) -> SearchResponse {
        let started = Instant::now();
        let response = self.search_inner(request).await;
        self.metrics.record_search_duration(started.elapsed());
        response
    }

    /// Specialised engines a general search names by their own name
    /// ("attention is all you need arxiv", "tokio-rs tokio github"), with the
    /// request they should get: the same query without the site's name.
    /// Only engines of developer and science categories are routed, so a
    /// common word that happens to be an engine name does not add requests.
    fn site_routes(
        &self,
        request: &SearchRequest,
        selected: &[EngineHandle],
    ) -> Option<(Vec<EngineHandle>, SearchRequest)> {
        const ROUTABLE: &[&str] = &[
            "it",
            "repos",
            "packages",
            "q&a",
            "science",
            "scientific publications",
        ];
        const MAX_ROUTED: usize = 2;
        if !request.is_general_search() {
            return None;
        }
        let words: Vec<String> = request
            .query
            .user_query_parts
            .iter()
            .map(|word| word.to_lowercase())
            .collect();
        let mut routed: Vec<EngineHandle> = Vec::new();
        let mut matched: Vec<usize> = Vec::new();
        for engine in self.registry.iter() {
            if routed.len() >= MAX_ROUTED {
                break;
            }
            let name = engine.name().to_lowercase();
            if request
                .disabled_engines
                .iter()
                .any(|disabled| disabled.eq_ignore_ascii_case(&name))
                || selected.iter().any(|known| known.name() == engine.name())
                || !engine.categories().iter().any(|category| {
                    ROUTABLE.contains(&crate::categories::normalize(category).as_str())
                })
            {
                continue;
            }
            let name_words: Vec<&str> = name.split_whitespace().collect();
            if name_words.is_empty() || name.chars().count() < 3 || words.len() <= name_words.len()
            {
                continue;
            }
            let found = words
                .windows(name_words.len())
                .position(|window| window.iter().zip(&name_words).all(|(a, b)| a == b));
            if let Some(start) = found {
                routed.push(engine.clone());
                matched.extend(start..start + name_words.len());
            }
        }
        if routed.is_empty() {
            return None;
        }
        // Words that only say what kind of thing is wanted ("serde crate",
        // "react package") match unrelated entries inside the source itself.
        const KIND_WORDS: &[&str] = &[
            "crate",
            "crates",
            "package",
            "packages",
            "repo",
            "repository",
            "library",
            "paper",
        ];
        let kept: Vec<String> = request
            .query
            .user_query_parts
            .iter()
            .enumerate()
            .filter(|(index, _)| !matched.contains(index))
            .map(|(_, word)| word.clone())
            .collect();
        let without_kind: Vec<String> = kept
            .iter()
            .filter(|word| !KIND_WORDS.contains(&word.to_lowercase().as_str()))
            .cloned()
            .collect();
        let mut routed_request = request.clone();
        routed_request.query.user_query_parts = if without_kind.is_empty() {
            kept
        } else {
            without_kind
        };
        routed_request.query.raw = routed_request.query.full_query();
        Some((routed, routed_request))
    }

    async fn search_inner(&self, mut request: SearchRequest) -> SearchResponse {
        Metrics::incr(&self.metrics.searches, 1);
        let context = PluginContext {
            search_query: request.query.query_text(),
            locale: if request.locale.is_empty() {
                self.settings.search.default_lang.clone()
            } else {
                request.locale.clone()
            },
            base_url: self.settings.base_url(),
            user: request.user.clone(),
        };
        self.plugins.pre_search(
            &mut request.query,
            &context,
            &request.enabled_plugins,
            &request.disabled_plugins,
        );

        let mut response = SearchResponse::new(&request.query);
        response.pageno = request.pageno;

        // External bang: hand the query over to another service.
        if let Some(bang) = request.query.external_bang.clone() {
            if let Some(definition) = crate::external_bangs::lookup(&bang) {
                response.redirect_url = Some(crate::external_bangs::expand_url(
                    definition.url,
                    &request.query.query_text(),
                ));
                response.engines = Vec::new();
                return response;
            }
        }
        let mut engines = self.select_engines(&request);
        if request.strict_engines {
            let explicit = request.explicit_engines();
            let unknown: Vec<&str> = explicit
                .iter()
                .filter(|name| self.registry.get(name).is_none())
                .map(String::as_str)
                .collect();
            if !unknown.is_empty() {
                response.error = Some(format!("unknown engines: {}", unknown.join(", ")));
                return response;
            }
        }
        if engines.is_empty() {
            response.error = Some("no engine selected for this request".to_string());
            return response;
        }
        // Some upstream online processors only apply when the query carries
        // their own syntax (for example currency conversion or a translation
        // language pair). Skip those engines before requests and failure
        // accounting instead of reporting an unrelated general query as an
        // engine failure.
        engines.retain(|engine| engine.is_applicable(&request.query));

        // 全 engine の完了を待つ（join_all）。
        //
        // 以前はここで timeout_limit を engine ごとに一律適用していたため、
        // **速い engine が締め切りに巻き込まれて結果を捨てていた**（実測: 45ms で
        // 終わる engine が 102ms の締め切りで Timeout 扱いになり 0 件）。
        // 締め切りは「検索全体」に対してかけ、完了済みの結果は必ず活かす。
        // `try_from_secs_f64` keeps an unrepresentable configured value
        // (settings validation normally rejects those) from panicking here.
        let deadline = Instant::now()
            + Duration::try_from_secs_f64(
                resolve_timeout_limit(request.timeout_limit, self.settings.search.timeout_limit)
                    .max(0.1),
            )
            .unwrap_or(Duration::from_millis(100));
        // A general search that names a specialised source ("... arxiv",
        // "... github") also asks that source, without the site's name.
        let routed = self.site_routes(&request, &engines);
        // The official-site lookup starts as soon as Wikipedia has answered,
        // not after the slowest engine.
        let official_tasks = std::sync::Mutex::new(tokio::task::JoinSet::new());
        let start_official = |outcome: &EngineOutcome| {
            if let Ok(mut tasks) = official_tasks.lock() {
                self.start_official_lookup(&request, outcome, &mut tasks);
            }
        };
        let main = async {
            match request.strategy {
                crate::settings::SearchStrategy::Parallel
                    if self.settings.search.early_stop_grace > 0.0 =>
                {
                    self.run_parallel_bounded(&engines, &request, deadline, &start_official)
                        .await
                }
                crate::settings::SearchStrategy::Parallel => {
                    futures::future::join_all(engines.iter().map(|engine| async {
                        let outcome = self.run_engine_catching(engine, &request, deadline).await;
                        start_official(&outcome);
                        outcome
                    }))
                    .await
                }
                crate::settings::SearchStrategy::Staged => {
                    self.run_staged(&engines, &request, deadline).await
                }
            }
        };
        let extra =
            async {
                match &routed {
                    Some((routed_engines, routed_request)) => {
                        futures::future::join_all(routed_engines.iter().map(|engine| {
                            self.run_engine_catching(engine, routed_request, deadline)
                        }))
                        .await
                    }
                    None => Vec::new(),
                }
            };
        let (mut outcomes, extra_outcomes) = futures::join!(main, extra);
        // The query named these sources: their own results are what was asked for.
        outcomes.extend(extra_outcomes.into_iter().map(|mut outcome| {
            outcome.weight *= ROUTED_WEIGHT;
            outcome
        }));

        // Staged searches did not start the lookup while running.
        for outcome in &outcomes {
            start_official(outcome);
        }
        let mut official_tasks = official_tasks
            .into_inner()
            .unwrap_or_else(|error| error.into_inner());

        // Remember which engines answered before the outcomes are consumed;
        // the deep-page pass only asks those again.
        let healthy: Vec<String> = outcomes
            .iter()
            .filter(|outcome| outcome.items.is_ok())
            .map(|outcome| outcome.engine.clone())
            .collect();

        let mut container = ResultContainer::new();
        container.set_dedup(DedupPolicy {
            url_variants: self.settings.search.dedup_fuzzy,
            near_duplicates: self.settings.search.dedup_fuzzy,
        });
        for outcome in outcomes {
            response.engines.push(outcome.engine.clone());
            match outcome.items {
                Ok(items) => container.extend(&outcome.engine, outcome.weight, items),
                Err(kind) => {
                    let error_type = outcome.reason.unwrap_or_else(|| kind.error_type());
                    container.add_unresponsive_engine(
                        &outcome.engine,
                        error_type,
                        outcome.suspended,
                    );
                }
            }
            container.add_timing(&outcome.engine, outcome.elapsed.as_secs_f64(), 0.0);
        }

        // Extra result pages: coverage, not ranking, is what limits recall for
        // documentation questions, so page 2 is worth fetching when asked for.
        let deep_pages = self.settings.search.deep_pages;
        if deep_pages > 0 && request.engines.len() != 1 && Instant::now() < deadline {
            let paging: Vec<EngineHandle> = engines
                .iter()
                .filter(|engine| engine.paging() && healthy.contains(&engine.name().to_string()))
                .cloned()
                .collect();
            for extra in 1..=deep_pages {
                if paging.is_empty() || Instant::now() >= deadline {
                    break;
                }
                let mut deeper = request.clone();
                deeper.pageno = request.pageno + extra;
                let page_outcomes = futures::future::join_all(
                    paging
                        .iter()
                        .map(|engine| self.run_engine_catching(engine, &deeper, deadline)),
                )
                .await;
                for outcome in page_outcomes {
                    if let Ok(items) = outcome.items {
                        container.extend_from_page(&outcome.engine, outcome.weight, items, extra);
                    }
                }
            }
        }

        let query_terms = crate::results::query_terms(&request.query.query_text());
        // Relevance re-ranking only applies when the response merges several
        // engines (the general search). A single pinned engine keeps the
        // engine's own order, which preserves exact SearXNG overlap@10.
        let single_source = request.is_single_source();
        let relevance_weight = if single_source {
            0.0
        } else {
            self.settings.search.relevance_weight
        };
        // Canonical-site boost: naming a site means "that site's own page".
        let query_text = request.query.query_text();
        let authority_weight = if single_source {
            0.0
        } else {
            self.settings.search.authority_weight
        };
        // Agreement and title/snippet match are merged-result terms: a single
        // pinned engine keeps its own order, exactly like relevance above.
        let ranking = RankingOptions {
            relevance: relevance_weight,
            authority: authority_weight,
            consensus: if single_source {
                0.0
            } else {
                self.settings.search.consensus_weight
            },
            text_match: if single_source {
                0.0
            } else {
                self.settings.search.text_match_weight
            },
        };
        // The local index is just another source of pages.
        if self.settings.search.local_index_merge {
            if let Some(index) = self.local_index.as_ref() {
                if !single_source {
                    let text = request.query.query_text();
                    if let Ok(hits) = index.search(&text, 20) {
                        let items: Vec<EngineItem> = hits
                            .into_iter()
                            .map(|hit| {
                                let mut result = SearchResult::new(hit.url, hit.title);
                                result.score = f64::from(hit.score);
                                EngineItem::Result(result)
                            })
                            .collect();
                        container.extend("local_index", 1.0, items);
                    }
                }
            }
        }

        if !official_tasks.is_empty() {
            let wait = Duration::from_millis(self.settings.search.official_sites_wait_ms);
            let found = tokio::time::timeout(wait, official_tasks.join_next()).await;
            if let Ok(Some(Ok(found))) = found {
                let items: Vec<EngineItem> = found.into_iter().map(EngineItem::Result).collect();
                response.engines.push("official site".to_string());
                container.extend(
                    "official site",
                    self.settings.search.official_sites_weight,
                    items,
                );
            } else {
                official_tasks.abort_all();
            }
        }

        container.close_with(
            |engine| self.registry.weight_of(engine),
            &query_terms,
            &query_text,
            &ranking,
        );

        let mut results = container.ordered().to_vec();
        for result in &mut results {
            self.plugins.on_result(
                result,
                &context,
                &request.enabled_plugins,
                &request.disabled_plugins,
            );
        }

        // Semantic re-ranking (embeddings) for merged multi-engine results.
        // Matches neural rankers like Exa; single-engine keeps upstream order.
        if request.engines.len() != 1 && !self.settings.search.embedding_url.is_empty() {
            results = self.rerank_by_embedding(&request.query, results).await;
        }

        // Site-scoped second pass: when the query names a known site but that
        // site barely shows up, search within it explicitly. Metasearch engines
        // answer "python dict get method" with a tutorial page; asking for a
        // site-scoped query surfaces the reference page itself.
        if !request.site_retry_done {
            results = self.site_scoped_retry(&request, results).await;
        }

        crate::results::filter_results(
            &mut results,
            &request.include_domains,
            &request.exclude_domains,
            request.max_results,
        );

        response.number_of_results = container.number_of_results();
        response.paging = container.paging;
        response.answers = container.answers.clone();
        response.corrections = container.corrections.iter().cloned().collect();
        response.infoboxes = container.infoboxes.clone();
        response.suggestions = container.suggestions.iter().cloned().collect();
        response.unresponsive_engines = container.unresponsive_engines.clone();
        response.timings = container.timings.clone();
        response.engine_data = container.engine_data.clone();
        response.results = results;

        if request.query.redirect_to_first_result {
            if let Some(first) = response.results.first() {
                response.redirect_url = Some(first.url.clone());
            }
        }

        self.plugins.post_search(
            &mut response,
            &context,
            &request.enabled_plugins,
            &request.disabled_plugins,
        );
        // Upstream answerers (statistics, random, weather) answer in front of
        // the results; they run after the plugins like upstream's answerers.
        let answer_context = crate::answerers::AnswerContext {
            locale: context.locale.clone(),
            base_url: context.base_url.clone(),
            network: Some(self.network.clone()),
        };
        let answers = crate::answerers::ask(
            &crate::answerers::all(),
            &response.search_query,
            &answer_context,
        )
        .await;
        response.answers.extend(answers);
        Metrics::incr(&self.metrics.results, response.results.len() as u64);
        response
    }

    /// Start the official-site lookup for the articles Wikipedia returned.
    fn start_official_lookup(
        &self,
        request: &SearchRequest,
        outcome: &EngineOutcome,
        tasks: &mut tokio::task::JoinSet<Vec<SearchResult>>,
    ) {
        if !self.settings.search.official_sites
            || !request.is_general_search()
            || outcome.engine != "wikipedia"
            || !tasks.is_empty()
        {
            return;
        }
        let Ok(items) = &outcome.items else {
            return;
        };
        let articles: Vec<crate::official::Article> = items
            .iter()
            .filter_map(|item| match item {
                EngineItem::Result(result) => crate::official::article_of(&result.url),
                _ => None,
            })
            .take(crate::official::MAX_ARTICLES)
            .collect();
        if articles.is_empty() {
            return;
        }
        let network = Arc::clone(&self.network);
        let kinds = crate::official::kinds_for(&request.query.query_text());
        let cache = Arc::clone(&self.cache);
        tasks.spawn(async move {
            crate::official::lookup_cached(
                &network,
                &cache,
                &articles,
                &kinds,
                OFFICIAL_SITE_BUDGET,
            )
            .await
        });
    }

    /// Run one engine, turning a panic into a recorded failure instead of
    /// losing the whole search.
    async fn run_engine_catching(
        &self,
        engine: &EngineHandle,
        request: &SearchRequest,
        deadline: Instant,
    ) -> EngineOutcome {
        use futures::FutureExt;
        let outcome = std::panic::AssertUnwindSafe(self.run_engine(engine, request, deadline))
            .catch_unwind()
            .await;
        match outcome {
            Ok(outcome) => outcome,
            Err(_) => {
                tracing::warn!(engine = %engine.name(), "engine run panicked");
                self.states.record_failure(
                    engine.name(),
                    FailureKind::Other,
                    &self.settings.search,
                );
                EngineOutcome {
                    engine: engine.name().to_string(),
                    weight: engine.weight(),
                    items: Err(FailureKind::Other),
                    elapsed: Duration::ZERO,
                    suspended: false,
                    reason: Some("engine panicked"),
                }
            }
        }
    }

    async fn run_engine(
        &self,
        engine: &EngineHandle,
        request: &SearchRequest,
        deadline: Instant,
    ) -> EngineOutcome {
        let name = engine.name().to_string();
        let weight = engine.weight();

        if let Some((remaining, reason)) = self.states.suspension(&name) {
            let kind = failure_kind_from_error_type(reason.as_deref().unwrap_or("suspended"));
            tracing::debug!(engine = %name, remaining = ?remaining, "engine suspended, skipping");
            return EngineOutcome {
                engine: name,
                weight,
                items: Err(kind),
                elapsed: Duration::ZERO,
                suspended: true,
                reason: None,
            };
        }

        // engine ごとの timeout は残り時間で上限を切る。締め切りを過ぎていれば走らせない。
        let Some(timeout) = engine_budget(engine.timeout(), deadline, Instant::now()) else {
            return EngineOutcome {
                engine: name,
                weight,
                items: Err(FailureKind::Timeout),
                elapsed: Duration::ZERO,
                suspended: false,
                reason: None,
            };
        };

        // The circuit is the softer layer behind the suspension check: an
        // engine the window judged unhealthy waits here until its trial.
        match self.states.circuit_admission(&name, &self.settings.search) {
            CircuitAdmission::Allow | CircuitAdmission::Trial => {}
            CircuitAdmission::Skip { state, remaining } => {
                tracing::debug!(
                    engine = %name,
                    circuit = state.as_str(),
                    remaining = ?remaining,
                    "engine circuit open, skipping"
                );
                return EngineOutcome {
                    engine: name,
                    weight,
                    items: Err(FailureKind::Other),
                    elapsed: Duration::ZERO,
                    suspended: true,
                    reason: Some(circuit_reason(state)),
                };
            }
        }

        let started = Instant::now();

        Metrics::incr(&self.metrics.engine_requests, 1);
        let items = self.run_engine_inner(engine, request, timeout).await;
        let elapsed = started.elapsed();

        match &items {
            Ok(items) => {
                self.states
                    .record_success(&name, items.len(), elapsed, &self.settings.search)
            }
            Err(kind) => {
                Metrics::incr(&self.metrics.engine_errors, 1);
                if *kind == FailureKind::Timeout {
                    Metrics::incr(&self.metrics.engine_timeouts, 1);
                }
                self.states
                    .record_failure(&name, *kind, &self.settings.search);
            }
        }

        EngineOutcome {
            engine: name,
            weight,
            items,
            elapsed,
            suspended: false,
            reason: None,
        }
    }

    async fn run_engine_inner(
        &self,
        engine: &EngineHandle,
        request: &SearchRequest,
        timeout: Duration,
    ) -> Result<Vec<EngineItem>, FailureKind> {
        // Database backed engines do their work on a blocking thread; the HTTP
        // path below only applies to network engines.
        if engine.is_offline() {
            let handle = Arc::clone(engine);
            let query = request.query.clone();
            let pageno = request.pageno;
            let joined = tokio::time::timeout(
                timeout,
                tokio::task::spawn_blocking(move || handle.search_offline(&query, pageno)),
            )
            .await;
            return match joined {
                Ok(Ok(Ok(items))) => check_quality(engine.name(), &request.query, items),
                Ok(Ok(Err(error))) => Err(FailureKind::from(&error)),
                Ok(Err(_)) => Err(FailureKind::Other),
                Err(_) => Err(FailureKind::Timeout),
            };
        }
        let engine_request = engine
            .build_request(&request.query, request.pageno)
            .map_err(|error| FailureKind::from(&error))?;
        let response = self
            .network
            .fetch(engine_request, timeout, Some(&self.cache), engine.proxy())
            .await
            .map_err(|error| error.failure_kind())?;
        let items = engine
            .parse(&response, &request.query)
            .map_err(|error| FailureKind::from(&error))?;
        check_quality(engine.name(), &request.query, items)
    }

    /// Run every engine at once, stopping past `early_stop_grace` once enough
    /// results have already been collected.
    async fn run_parallel_bounded(
        &self,
        engines: &[EngineHandle],
        request: &SearchRequest,
        deadline: Instant,
        on_outcome: &(impl Fn(&EngineOutcome) + Sync),
    ) -> Vec<EngineOutcome> {
        use futures::StreamExt;
        let grace = Duration::try_from_secs_f64(self.settings.search.early_stop_grace.max(0.0))
            .unwrap_or(Duration::ZERO);
        let mut futures = futures::stream::FuturesUnordered::new();
        for (index, engine) in engines.iter().enumerate() {
            futures.push(async move {
                let outcome = self.run_engine_catching(engine, request, deadline).await;
                on_outcome(&outcome);
                (index, outcome)
            });
        }
        let mut done: Vec<Option<EngineOutcome>> = (0..engines.len()).map(|_| None).collect();
        let mut last_answer: Option<Instant> = None;
        let target = self.settings.search.staged_min_results.max(1);
        let mut collected = 0usize;
        loop {
            let next = match last_answer.filter(|_| collected >= target) {
                Some(answer) => {
                    let left = grace.saturating_sub(answer.elapsed());
                    if left.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(left, futures.next()).await {
                        Ok(next) => next,
                        Err(_) => break,
                    }
                }
                None => futures.next().await,
            };
            let Some((index, outcome)) = next else {
                break;
            };
            if outcome.elapsed > Duration::ZERO {
                last_answer = Some(Instant::now());
            }
            if let Ok(items) = &outcome.items {
                collected += items.len();
            }
            done[index] = Some(outcome);
        }
        done.into_iter()
            .enumerate()
            .map(|(index, outcome)| {
                outcome.unwrap_or_else(|| EngineOutcome {
                    engine: engines[index].name().to_string(),
                    weight: engines[index].weight(),
                    items: Err(FailureKind::Timeout),
                    elapsed: Duration::ZERO,
                    suspended: false,
                    reason: None,
                })
            })
            .collect()
    }

    /// Start engines tier by tier and stop once enough results were collected.
    ///
    /// SearXNG issue #6825: querying every engine at once is what makes many
    /// engines suspend together. The staged strategy starts a smaller tier,
    /// checks whether the results are already enough and only then continues.
    async fn run_staged(
        &self,
        engines: &[EngineHandle],
        request: &SearchRequest,
        deadline: Instant,
    ) -> Vec<EngineOutcome> {
        let tier = self.settings.search.staged_tier.max(1);
        let target = self.settings.search.staged_min_results.max(1);
        let ordered = self.order_engines_by_health(engines);
        let mut outcomes = Vec::new();
        let mut collected = 0usize;
        for chunk in ordered.chunks(tier) {
            if Instant::now() >= deadline {
                break;
            }
            let tier_outcomes = futures::future::join_all(
                chunk
                    .iter()
                    .map(|engine| self.run_engine_catching(engine, request, deadline)),
            )
            .await;
            for outcome in &tier_outcomes {
                if let Ok(items) = &outcome.items {
                    collected += items.len();
                }
            }
            outcomes.extend(tier_outcomes);
            if collected >= target {
                break;
            }
        }
        outcomes
    }

    /// Order engines for the staged strategy.
    ///
    /// Proven engines (requests with results) go first, fastest first; engines
    /// that have not been tried yet keep their registry order; engines that
    /// failed or are suspended go last.
    fn order_engines_by_health(&self, engines: &[EngineHandle]) -> Vec<EngineHandle> {
        use std::collections::HashMap;
        let mut ranks: HashMap<String, (u8, u64)> = HashMap::new();
        for snapshot in self.states.snapshot() {
            let stats = &snapshot.stats;
            let rank = if snapshot.suspended {
                3
            } else if snapshot.circuit == CircuitState::Open {
                // The circuit skips it anyway; do not spend a tier on it.
                4
            } else if stats.requests == 0 {
                1
            } else if stats.results > 0 {
                0
            } else {
                2
            };
            let millis = if stats.requests == 0 {
                0
            } else {
                (stats.average_time() * 1000.0) as u64
            };
            ranks.insert(snapshot.engine, (rank, millis));
        }
        let mut ordered: Vec<EngineHandle> = engines.to_vec();
        ordered.sort_by_key(|engine| ranks.get(engine.name()).copied().unwrap_or((1, 0)));
        ordered
    }

    /// Fetch readable page text for the first few results (raw content).
    /// Run a site-scoped search when the site named in the query is missing
    /// from the first pass, and splice its best pages into the results.
    async fn site_scoped_retry(
        &self,
        request: &SearchRequest,
        mut results: Vec<SearchResult>,
    ) -> Vec<SearchResult> {
        if !self.settings.search.site_scoped_retry || !request.is_general_search() {
            return results;
        }
        let text = request.query.query_text();
        let Some(host) = crate::results::canonical_host_for_query(&text) else {
            return results;
        };
        // Only the top of the list matters: a docs page buried at rank 40 does
        // not answer the query, even if the site is technically present.
        let present = results
            .iter()
            .take(3)
            .filter(|result| {
                crate::results::host_of(&result.url)
                    .is_some_and(|h| h == host || h.ends_with(&format!(".{host}")))
            })
            .count();
        if present >= 2 {
            return results;
        }

        let scoped = format!("site:{host} {text}");
        let mut second = request.clone();
        second.query = request.query.with_query(&scoped);
        second.site_retry_done = true;
        second.timeout_limit = Some(
            request
                .timeout_limit
                .unwrap_or(self.settings.search.timeout_limit)
                .min(2.0),
        );
        second.max_results = None;
        let response = Box::pin(self.search(second)).await;
        tracing::debug!(
            host,
            present,
            second_results = response.results.len(),
            "site-scoped second pass ran"
        );

        let reference = results.first().map(|result| result.score).unwrap_or(1.0);
        let terms = crate::results::query_terms(&text);
        // Pick the pages of this site that best match the original query, not
        // merely the ones the scoped pass happened to rank first.
        let mut candidates: Vec<SearchResult> = response
            .results
            .into_iter()
            .filter(|candidate| {
                crate::results::host_of(&candidate.url)
                    .is_some_and(|h| h == host || h.ends_with(&format!(".{host}")))
            })
            .collect();
        candidates.sort_by(|a, b| {
            crate::results::relevance_score(b, &terms)
                .partial_cmp(&crate::results::relevance_score(a, &terms))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut added = 0usize;
        let mut by_key: std::collections::HashMap<String, usize> = results
            .iter()
            .enumerate()
            .map(|(index, result)| (crate::results::dedup_key(&result.url), index))
            .collect();
        for candidate in candidates {
            if added >= 3 {
                break;
            }
            let key = crate::results::dedup_key(&candidate.url);
            if let Some(index) = by_key.get(&key).copied() {
                results[index].score = results[index].score.max(reference * 0.95);
                continue;
            }
            let mut promoted = candidate;
            promoted.score = reference * (0.95 - 0.10 * added as f64);
            by_key.insert(key, results.len());
            results.push(promoted);
            added += 1;
        }
        if added > 0 {
            tracing::debug!(host, added, "site-scoped second pass added pages");
            results.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        results
    }

    /// Re-rank the top results by cosine similarity between the query and each
    /// result's title + snippet, using an OpenAI-compatible embeddings endpoint.
    ///
    /// Returns the input unchanged when the endpoint fails (degrades to the
    /// position + relevance ranking).
    async fn rerank_by_embedding(
        &self,
        query: &Query,
        mut results: Vec<SearchResult>,
    ) -> Vec<SearchResult> {
        let settings = &self.settings.search;
        let topk = results.len().min(settings.embedding_topk);
        if topk < 2 {
            return results;
        }
        let mut texts = vec![query.query_text()];
        for result in &results[..topk] {
            let snippet: String = result.content.chars().take(240).collect();
            texts.push(format!("{} {snippet}", result.title));
        }
        let vectors = match self.embed(&texts).await {
            Ok(vectors) if vectors.len() == texts.len() => vectors,
            Ok(_) | Err(_) => {
                tracing::warn!("embedding re-ranking skipped (bad response)");
                return results;
            }
        };
        let query_vec = &vectors[0];
        for (index, result) in results.iter_mut().take(topk).enumerate() {
            let cosine = dot(query_vec, &vectors[index + 1]);
            result.score += settings.embedding_weight * cosine;
        }
        results[..topk].sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results
    }

    /// Ask the embeddings endpoint for one vector per input text.
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        let base = self.settings.search.embedding_url.trim_end_matches('/');
        let url = if base.ends_with("/embeddings") {
            base.to_string()
        } else if base.ends_with("/v1") {
            format!("{base}/embeddings")
        } else {
            format!("{base}/v1/embeddings")
        };
        let body = serde_json::json!({
            "model": self.settings.search.embedding_model,
            "input": texts,
        });
        let mut response = self
            .embed_client
            .post(&url)
            .header(reqwest::header::ACCEPT, "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        crate::network::validate_machine_content_type(
            response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
        )
        .map_err(|error| error.to_string())?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("embeddings http {}", status.as_u16()));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
            if chunk.len() > 16 * 1024 * 1024 - bytes.len() {
                return Err("embeddings response too large".to_string());
            }
            bytes.extend_from_slice(&chunk);
        }
        let payload: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        let mut data = payload
            .get("data")
            .and_then(|value| value.as_array())
            .cloned()
            .ok_or_else(|| "embeddings: missing data".to_string())?;
        data.sort_by_key(|item| item.get("index").and_then(|v| v.as_u64()).unwrap_or(0));
        data.iter()
            .map(|item| {
                item.get("embedding")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_f64())
                            .map(|v| v as f32)
                            .collect()
                    })
                    .ok_or_else(|| "embeddings: missing vector".to_string())
            })
            .collect()
    }

    /// Engine statistics for `/stats`.
    pub fn engine_snapshots(&self) -> Vec<EngineSnapshot> {
        self.states
            .snapshot_configured(&self.registry.names(), self.registry.failed())
    }
}

/// Reject a parsed response that looks fabricated or unrelated.
///
/// Upstream SearXNG issue #6358: a blocked upstream can answer with HTTP 200
/// and placeholder content that still parses. Dropping such an engine is
/// better than poisoning the merged result set.
fn check_quality(
    engine: &str,
    query: &crate::query::Query,
    items: Vec<crate::engine::EngineItem>,
) -> Result<Vec<crate::engine::EngineItem>, FailureKind> {
    if let Some(suspicion) = crate::quality::inspect(query, &items) {
        tracing::warn!(
            %engine,
            reason = suspicion.reason(),
            "discarding a suspicious engine response"
        );
        return Err(FailureKind::Suspicious);
    }
    Ok(items)
}

/// `[{"answer": "..."}]`, the shape upstream uses for answers.
fn serialize_answers<S>(answers: &[String], serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::Serialize;
    #[derive(Serialize)]
    struct Answer<'a> {
        answer: &'a str,
    }
    answers
        .iter()
        .map(|answer| Answer { answer })
        .collect::<Vec<_>>()
        .serialize(serializer)
}

/// Human-readable label for an unresponsive engine entry.
pub fn unresponsive_text(error_type: &str, suspended: bool) -> String {
    let mut text = match error_type {
        "timeout" => "Timeout".to_string(),
        "access denied" => "Access denied".to_string(),
        "captcha" => "CAPTCHA".to_string(),
        "too many requests" => "Too many requests".to_string(),
        "http error" => "HTTP error".to_string(),
        "parsing error" => "Parsing error".to_string(),
        "suspended" => "Suspended".to_string(),
        "resting" => "Resting: no results lately".to_string(),
        "circuit open" => "Circuit open: skipped after repeated failures".to_string(),
        "circuit half-open" => "Circuit half-open: trial in progress".to_string(),
        "engine panicked" => "Engine panicked".to_string(),
        _ => "Unexpected error".to_string(),
    };
    let explains_itself = error_type == "resting" || error_type.starts_with("circuit ");
    if suspended && !explains_itself && text != "Suspended" {
        text = format!("Suspended: {text}");
    }
    text
}

/// `[[engine, "Translated error"]]`, the shape upstream uses.
fn serialize_unresponsive<S>(
    engines: &[UnresponsiveEngine],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::Serialize;
    let mut pairs: Vec<(String, String)> = engines
        .iter()
        .map(|engine| {
            (
                engine.engine.clone(),
                unresponsive_text(&engine.error_type, engine.suspended),
            )
        })
        .collect();
    pairs.sort();
    pairs.serialize(serializer)
}

/// Cosine similarity of two equally sized vectors.
fn dot(a: &[f32], b: &[f32]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut norm_a = 0.0f64;
    let mut norm_b = 0.0f64;
    for (x, y) in a.iter().zip(b) {
        let x = *x as f64;
        let y = *y as f64;
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        0.0
    } else {
        dot / (norm_a.sqrt() * norm_b.sqrt())
    }
}

fn failure_kind_from_error_type(error_type: &str) -> FailureKind {
    match error_type {
        "timeout" => FailureKind::Timeout,
        "access denied" => FailureKind::AccessDenied,
        "captcha" => FailureKind::Captcha,
        "too many requests" => FailureKind::TooManyRequests,
        "http error" => FailureKind::Http,
        "parsing error" => FailureKind::Parse,
        "suspicious response" => FailureKind::Suspicious,
        _ => FailureKind::Other,
    }
}

/// How long an engine may run, given the whole-search deadline.
///
/// The engine's own timeout is the ceiling; the search deadline may cut it short.
/// Returns `None` when the deadline has already passed (do not run at all).
fn engine_budget(engine_timeout: Duration, deadline: Instant, now: Instant) -> Option<Duration> {
    let remaining = deadline.saturating_duration_since(now);
    if remaining.is_zero() {
        return None;
    }
    Some(engine_timeout.min(remaining))
}

#[cfg(test)]
mod orchestration_tests {
    use super::*;
    use crate::engine::{Engine, EngineError, EngineMeta, EngineRequest, EngineResponse};

    /// An engine that never touches the network: it either fails while
    /// building the request or returns synthetic results.
    type QueryPredicate = Box<dyn Fn(&Query) -> bool + Send + Sync>;

    struct FakeEngine {
        meta: EngineMeta,
        results: usize,
        build_error: bool,
        panic_on_build: bool,
        delay: Option<Duration>,
        predicate: Option<QueryPredicate>,
        queries: std::sync::Mutex<Vec<Query>>,
    }

    impl FakeEngine {
        fn build_arc(
            name: &str,
            categories: &[&str],
            results: usize,
            build_error: bool,
        ) -> Arc<Self> {
            Self::build_with_predicate_arc(name, categories, results, build_error, None)
        }

        fn build_with_predicate_arc(
            name: &str,
            categories: &[&str],
            results: usize,
            build_error: bool,
            predicate: Option<QueryPredicate>,
        ) -> Arc<Self> {
            let config = crate::settings::EngineConfig::new(name, "fake", name, categories);
            let mut meta = EngineMeta::from_config(
                &config,
                crate::engine::EngineDefaults {
                    categories: &["general"],
                    shortcut: "fake",
                    ..Default::default()
                },
            );
            meta.categories = categories.iter().map(|c| (*c).to_string()).collect();
            std::sync::Arc::new(Self {
                meta,
                results,
                build_error,
                panic_on_build: false,
                delay: None,
                predicate,
                queries: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn build(
            name: &str,
            categories: &[&str],
            results: usize,
            build_error: bool,
        ) -> EngineHandle {
            Self::build_arc(name, categories, results, build_error)
        }

        fn build_with_predicate(
            name: &str,
            categories: &[&str],
            results: usize,
            build_error: bool,
            predicate: Option<QueryPredicate>,
        ) -> EngineHandle {
            Self::build_with_predicate_arc(name, categories, results, build_error, predicate)
        }

        fn slow(name: &str, categories: &[&str], results: usize, delay: Duration) -> EngineHandle {
            let config = crate::settings::EngineConfig::new(name, "fake", name, categories);
            let mut meta = EngineMeta::from_config(
                &config,
                crate::engine::EngineDefaults {
                    categories: &["general"],
                    shortcut: "fake",
                    ..Default::default()
                },
            );
            meta.categories = categories.iter().map(|c| (*c).to_string()).collect();
            std::sync::Arc::new(Self {
                meta,
                results,
                build_error: false,
                panic_on_build: false,
                delay: Some(delay),
                predicate: None,
                queries: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn panicking(name: &str, categories: &[&str]) -> EngineHandle {
            let config = crate::settings::EngineConfig::new(name, "fake", name, categories);
            let mut meta = EngineMeta::from_config(
                &config,
                crate::engine::EngineDefaults {
                    categories: &["general"],
                    shortcut: "fake",
                    ..Default::default()
                },
            );
            meta.categories = categories.iter().map(|c| (*c).to_string()).collect();
            std::sync::Arc::new(Self {
                meta,
                results: 0,
                build_error: false,
                panic_on_build: true,
                delay: None,
                predicate: None,
                queries: std::sync::Mutex::new(Vec::new()),
            })
        }
    }

    impl Engine for FakeEngine {
        fn meta(&self) -> &EngineMeta {
            &self.meta
        }
        fn is_applicable(&self, query: &Query) -> bool {
            self.predicate
                .as_ref()
                .map(|predicate| predicate(query))
                .unwrap_or(true)
        }
        fn is_offline(&self) -> bool {
            self.delay.is_some()
        }
        fn search_offline(
            &self,
            query: &Query,
            _pageno: u32,
        ) -> Result<Vec<EngineItem>, EngineError> {
            self.queries.lock().unwrap().push(query.clone());
            if let Some(delay) = self.delay {
                std::thread::sleep(delay);
            }
            if self.build_error {
                return Err(EngineError::Message("boom".into()));
            }
            Ok((0..self.results)
                .map(|index| {
                    EngineItem::Result(SearchResult::new(
                        format!("https://example.com/{}/{index}", self.meta.name),
                        format!("{} result {index}", self.meta.name),
                    ))
                })
                .collect())
        }
        fn build_request(&self, query: &Query, _pageno: u32) -> Result<EngineRequest, EngineError> {
            self.queries.lock().unwrap().push(query.clone());
            if self.panic_on_build {
                panic!("simulated engine bug");
            }
            if self.build_error {
                return Err(EngineError::Message("boom".into()));
            }
            Ok(EngineRequest::get(format!(
                "https://fake.invalid/?q={}",
                crate::engine::util::encode(&query.query_text())
            )))
        }
        fn parse(
            &self,
            _response: &EngineResponse,
            _query: &Query,
        ) -> Result<Vec<EngineItem>, EngineError> {
            Ok((0..self.results)
                .map(|index| {
                    EngineItem::Result(SearchResult::new(
                        format!("https://example.com/{}/{index}", self.meta.name),
                        format!("{} result {index}", self.meta.name),
                    ))
                })
                .collect())
        }
    }

    fn searcher(engines: Vec<EngineHandle>) -> Searcher {
        let settings = Settings::defaults();
        let mut registry = EngineRegistry::default();
        for handle in engines {
            registry.push(handle);
        }
        let network = Network::from_settings(&settings).unwrap();
        Searcher {
            embed_client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(15))
                .build()
                .unwrap(),
            local_index: None,
            plugins: Arc::new(PluginManager::new()),
            settings: Arc::new(settings),
            registry: Arc::new(registry),
            network: Arc::new(network),
            cache: Arc::new(Cache::default()),
            states: Arc::new(EngineStates::new()),
            metrics: Arc::new(Metrics::new()),
        }
    }

    fn query(text: &str, registry: &EngineRegistry) -> Query {
        Query::parse(text, registry, &[])
    }

    #[tokio::test]
    async fn inapplicable_engines_are_skipped_without_failure() {
        let searcher = searcher(vec![
            FakeEngine::build_with_predicate(
                "syntax engine",
                &["general"],
                1,
                true,
                Some(Box::new(|query| query.query_text().starts_with("run:"))),
            ),
            FakeEngine::build("web engine", &["general"], 0, true),
        ]);
        let request = SearchRequest::new(query("ordinary query", &searcher.registry));
        let response = searcher.search(request).await;
        assert!(!response.engines.contains(&"syntax engine".to_string()));
        assert!(
            response
                .unresponsive_engines
                .iter()
                .all(|entry| entry.engine != "syntax engine")
        );
    }

    #[test]
    fn a_named_specialised_source_is_asked_without_its_name() {
        let general = FakeEngine::build("web", &["general"], 1, false);
        let arxiv = FakeEngine::build("arxiv", &["science"], 1, false);
        let steam = FakeEngine::build("steam", &["games"], 1, false);
        let searcher = searcher(vec![general.clone(), arxiv, steam]);
        let selected = vec![general];

        let request =
            SearchRequest::new(query("attention is all you need arxiv", &searcher.registry));
        let (routed, routed_request) = searcher.site_routes(&request, &selected).unwrap();
        assert_eq!(routed.len(), 1);
        assert_eq!(routed[0].name(), "arxiv");
        assert_eq!(
            routed_request.query.query_text(),
            "attention is all you need"
        );
        assert_eq!(
            request.query.query_text(),
            "attention is all you need arxiv"
        );

        let crates = FakeEngine::build("crates.io", &["it", "packages"], 1, false);
        let searcher_with_crates = searcher_for_routes(crates);
        let request = SearchRequest::new(query(
            "crates.io serde crate",
            &searcher_with_crates.registry,
        ));
        let (_, routed_request) = searcher_with_crates.site_routes(&request, &[]).unwrap();
        assert_eq!(routed_request.query.query_text(), "serde");

        let request = SearchRequest::new(query("steam engine history", &searcher.registry));
        assert!(searcher.site_routes(&request, &selected).is_none());
        let request = SearchRequest::new(query("arxiv", &searcher.registry));
        assert!(searcher.site_routes(&request, &selected).is_none());
    }

    fn searcher_for_routes(engine: EngineHandle) -> Searcher {
        searcher(vec![engine])
    }

    #[tokio::test]
    async fn official_lookups_are_started_once_and_respect_source_selection() {
        let mut searcher = searcher(vec![]);
        let outcome = EngineOutcome {
            engine: "wikipedia".to_string(),
            weight: 1.0,
            items: Ok(vec![EngineItem::Result(SearchResult::new(
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
                "Rust",
            ))]),
            elapsed: Duration::ZERO,
            suspended: false,
            reason: None,
        };
        let request = SearchRequest::new(query("rust", &searcher.registry));

        // SafeRustXNG ships with official_sites disabled by default.
        let mut tasks = tokio::task::JoinSet::new();
        searcher.start_official_lookup(&request, &outcome, &mut tasks);
        assert!(tasks.is_empty());

        Arc::make_mut(&mut searcher.settings).search.official_sites = true;
        let mut tasks = tokio::task::JoinSet::new();
        searcher.start_official_lookup(&request, &outcome, &mut tasks);
        searcher.start_official_lookup(&request, &outcome, &mut tasks);
        assert_eq!(tasks.len(), 1);
        drop(tasks);

        let mut request = request;
        request.engines = vec!["wikipedia".to_string(), "wikidata".to_string()];
        let mut tasks = tokio::task::JoinSet::new();
        searcher.start_official_lookup(&request, &outcome, &mut tasks);
        assert!(tasks.is_empty());
    }

    #[tokio::test]
    async fn routed_source_gets_routed_weight() {
        let general = FakeEngine::slow("web", &["general"], 1, Duration::ZERO);
        let arxiv = FakeEngine::slow("arxiv", &["science"], 1, Duration::ZERO);
        let mut searcher = searcher(vec![general, arxiv]);
        let settings = Arc::make_mut(&mut searcher.settings);
        settings.search.relevance_weight = 0.0;
        settings.search.authority_weight = 0.0;
        settings.search.consensus_weight = 0.0;
        settings.search.text_match_weight = 0.0;
        let request = SearchRequest::new(query("arxiv needle", &searcher.registry));
        let response = searcher.search(request).await;
        assert_eq!(response.results[0].engine, "arxiv");
        assert_eq!(response.results[0].score, ROUTED_WEIGHT);
        assert_eq!(response.results[1].score, 1.0);
    }

    #[tokio::test]
    async fn site_retry_preserves_query_options() {
        let selected = FakeEngine::build_arc("selected", &["general"], 0, true);
        let mut searcher = searcher(vec![selected.clone()]);
        Arc::make_mut(&mut searcher.settings)
            .search
            .site_scoped_retry = true;
        let mut original = query(":ja rust traits", &searcher.registry);
        original.safesearch = 2;
        original.time_range = Some(TimeRange::Week);
        original.locale = "ja-JP".into();
        let request = SearchRequest::new(original.clone());

        searcher.site_scoped_retry(&request, Vec::new()).await;

        let queries = selected.queries.lock().unwrap();
        assert_eq!(queries.len(), 1);
        let retried = &queries[0];
        assert_eq!(retried.query_text(), "site:doc.rust-lang.org rust traits");
        assert_eq!(retried.safesearch, original.safesearch);
        assert_eq!(retried.time_range, original.time_range);
        assert_eq!(retried.locale, original.locale);
        assert_eq!(retried.languages, original.languages);
        assert_eq!(retried.engine_refs, original.engine_refs);
    }

    #[tokio::test]
    async fn site_retry_does_not_expand_explicit_source_queries() {
        let selected = FakeEngine::build_arc("selected", &["general"], 0, true);
        let mut searcher = searcher(vec![selected.clone()]);
        Arc::make_mut(&mut searcher.settings)
            .search
            .site_scoped_retry = true;
        let request = SearchRequest::new(query("!selected rust traits", &searcher.registry));
        searcher.site_scoped_retry(&request, Vec::new()).await;
        assert!(selected.queries.lock().unwrap().is_empty());
    }

    #[test]
    fn engines_of_the_selected_category_are_used() {
        let searcher = searcher(vec![
            FakeEngine::build("web engine", &["general"], 1, true),
            FakeEngine::build("image engine", &["images"], 1, true),
        ]);
        let request = SearchRequest::new(query("cats", &searcher.registry));
        let selected: Vec<String> = searcher
            .select_engines(&request)
            .iter()
            .map(|engine| engine.name().to_string())
            .collect();
        assert_eq!(selected, vec!["web engine".to_string()]);
    }

    #[test]
    fn a_bang_selects_a_single_engine() {
        let searcher = searcher(vec![
            FakeEngine::build("web engine", &["general"], 1, true),
            FakeEngine::build("image engine", &["images"], 1, true),
        ]);
        let registry = searcher.registry.clone();
        let request = SearchRequest::new(query("!image_engine cats", &registry));
        let selected: Vec<String> = searcher
            .select_engines(&request)
            .iter()
            .map(|engine| engine.name().to_string())
            .collect();
        assert_eq!(selected, vec!["image engine".to_string()]);
    }

    /// The engine's own timeout is the ceiling when the deadline is far away.
    #[test]
    fn engine_budget_uses_the_engine_timeout_when_the_deadline_is_far() {
        let now = Instant::now();
        let budget = engine_budget(Duration::from_secs(4), now + Duration::from_secs(30), now);
        assert_eq!(budget, Some(Duration::from_secs(4)));
    }

    /// The search deadline cuts a slow engine short, so one slow engine cannot
    /// hold the whole request open.
    #[test]
    fn engine_budget_is_cut_by_the_search_deadline() {
        let now = Instant::now();
        let budget = engine_budget(
            Duration::from_secs(20),
            now + Duration::from_millis(300),
            now,
        );
        assert_eq!(budget, Some(Duration::from_millis(300)));
    }

    /// A request whose deadline has already passed must not start engines at all.
    /// Before this, a short `timeout_limit` was applied to every engine, so engines
    /// that had already answered in time were also reported as timeouts and their
    /// results were dropped (measured: a 45 ms engine failed under a 100 ms limit).
    #[test]
    fn engine_budget_is_none_after_the_deadline() {
        let now = Instant::now();
        assert_eq!(
            engine_budget(Duration::from_secs(4), now, now + Duration::from_millis(1)),
            None
        );
    }

    #[tokio::test]
    async fn failing_engines_are_reported_as_unresponsive() {
        let searcher = searcher(vec![FakeEngine::build("broken", &["general"], 0, true)]);
        let request = SearchRequest::new(query("cats", &searcher.registry));
        let response = searcher.search(request).await;
        assert!(response.results.is_empty());
        assert_eq!(response.unresponsive_engines.len(), 1);
        assert_eq!(response.unresponsive_engines[0].engine, "broken");
    }

    #[tokio::test]
    async fn strict_engines_fails_on_unknown_names() {
        let searcher = searcher(vec![FakeEngine::build("web engine", &["general"], 1, true)]);
        let mut request = SearchRequest::new(query("cats", &searcher.registry));
        request.engines = vec!["web engine".to_string(), "nope".to_string()];
        request.strict_engines = true;
        let response = searcher.search(request).await;
        assert_eq!(response.error.as_deref(), Some("unknown engines: nope"));
    }

    #[tokio::test]
    async fn strict_engines_passes_when_all_names_exist() {
        let searcher = searcher(vec![FakeEngine::build("web engine", &["general"], 1, true)]);
        let mut request = SearchRequest::new(query("cats", &searcher.registry));
        request.engines = vec!["web engine".to_string()];
        request.strict_engines = true;
        let response = searcher.search(request).await;
        assert!(response.error.is_none());
    }

    #[tokio::test]
    async fn unknown_engine_names_fall_back_without_strict() {
        let searcher = searcher(vec![FakeEngine::build("web engine", &["general"], 1, true)]);
        let mut request = SearchRequest::new(query("cats", &searcher.registry));
        request.engines = vec!["nope".to_string()];
        let response = searcher.search(request).await;
        assert!(response.error.is_none());
    }

    #[tokio::test]
    async fn no_engine_selected_is_an_error() {
        let searcher = searcher(vec![FakeEngine::build(
            "image engine",
            &["images"],
            1,
            true,
        )]);
        let mut request = SearchRequest::new(query("cats", &searcher.registry));
        request.categories = vec!["videos".to_string()];
        let response = searcher.search(request).await;
        assert!(response.error.is_some());
    }

    #[tokio::test]
    async fn external_bangs_redirect() {
        let searcher = searcher(vec![FakeEngine::build("web engine", &["general"], 1, true)]);
        let request = SearchRequest::new(query("!!yt cats", &searcher.registry));
        let response = searcher.search(request).await;
        assert_eq!(
            response.redirect_url.as_deref(),
            Some("https://www.youtube.com/results?search_query=cats")
        );
    }

    #[tokio::test]
    async fn straggler_is_cut_past_early_stop_grace_once_target_is_met() {
        let mut searcher = searcher(vec![
            FakeEngine::slow("fast", &["general"], 10, Duration::from_millis(10)),
            FakeEngine::slow("hung", &["general"], 5, Duration::from_secs(2)),
        ]);
        Arc::make_mut(&mut searcher.settings)
            .search
            .early_stop_grace = 0.08;
        Arc::make_mut(&mut searcher.settings)
            .search
            .staged_min_results = 10;
        let mut request = SearchRequest::new(query("cats", &searcher.registry));
        request.timeout_limit = Some(3.0);

        let started = Instant::now();
        let response = searcher.search(request).await;
        assert!(
            started.elapsed() < Duration::from_millis(600),
            "search waited for the straggler: {:?}",
            started.elapsed()
        );
        assert_eq!(response.engines, ["fast", "hung"]);
        assert_eq!(response.results.len(), 10);
        assert!(
            response
                .unresponsive_engines
                .iter()
                .any(|entry| entry.engine == "hung" && entry.error_type == "timeout")
        );
    }

    #[tokio::test]
    async fn sparse_results_wait_beyond_grace_for_slower_engines() {
        let mut searcher = searcher(vec![
            FakeEngine::slow("fast", &["general"], 1, Duration::from_millis(10)),
            FakeEngine::slow("steady", &["general"], 5, Duration::from_millis(120)),
        ]);
        Arc::make_mut(&mut searcher.settings)
            .search
            .early_stop_grace = 0.03;
        Arc::make_mut(&mut searcher.settings)
            .search
            .staged_min_results = 10;
        let mut request = SearchRequest::new(query("cats", &searcher.registry));
        request.timeout_limit = Some(2.0);

        let response = searcher.search(request).await;
        assert_eq!(response.results.len(), 6);
        assert!(response.unresponsive_engines.is_empty());
    }

    #[tokio::test]
    async fn a_panicking_engine_is_a_recorded_failure_not_a_dead_search() {
        let panic_engine = FakeEngine::panicking("kaput", &["general"]);
        let good = FakeEngine::slow("good", &["general"], 2, Duration::ZERO);
        let searcher = searcher(vec![panic_engine, good]);
        for round in 1..=2 {
            let response = searcher
                .search(SearchRequest::new(query("needle", &searcher.registry)))
                .await;
            assert!(response.error.is_none(), "round {round}: search answers");
            assert_eq!(
                response.results.len(),
                2,
                "round {round}: the healthy engine's results survive"
            );
            let dead = response
                .unresponsive_engines
                .iter()
                .find(|entry| entry.engine == "kaput")
                .expect("the panicking engine is listed as unresponsive");
            assert_eq!(dead.error_type, "engine panicked");
        }
        let snapshot = searcher
            .states
            .snapshot()
            .into_iter()
            .find(|s| s.engine == "kaput")
            .expect("the panicking engine has state");
        assert_eq!(snapshot.stats.errors, 2);
        assert_eq!(snapshot.consecutive_failures, 2);
    }

    #[tokio::test]
    async fn suspended_engines_are_skipped() {
        let searcher = searcher(vec![FakeEngine::build("broken", &["general"], 0, true)]);
        searcher.states.record_failure(
            "broken",
            FailureKind::TooManyRequests,
            &searcher.settings.search,
        );
        let request = SearchRequest::new(query("cats", &searcher.registry));
        let response = searcher.search(request).await;
        assert_eq!(response.unresponsive_engines.len(), 1);
        assert!(response.unresponsive_engines[0].suspended);
        assert_eq!(
            response.unresponsive_engines[0].error_type,
            "too many requests"
        );
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_limit_validation_rejects_non_finite_and_out_of_range_values() {
        assert!(is_valid_timeout_limit(3.0));
        assert!(is_valid_timeout_limit(MAX_TIMEOUT_LIMIT));
        for value in [
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            0.0,
            -1.0,
            MAX_TIMEOUT_LIMIT + 0.1,
            1e300,
        ] {
            assert!(
                !is_valid_timeout_limit(value),
                "timeout_limit {value} must be rejected"
            );
        }
    }

    #[test]
    fn invalid_timeout_limit_overrides_fall_back_to_the_configured_value() {
        assert_eq!(resolve_timeout_limit(Some(2.5), 3.0), 2.5);
        assert_eq!(resolve_timeout_limit(None, 3.0), 3.0);
        for value in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN, 0.0, -1.0] {
            assert_eq!(
                resolve_timeout_limit(Some(value), 3.0),
                3.0,
                "timeout_limit {value} must fall back"
            );
        }
    }

    #[test]
    fn unresponsive_text_formats_circuit_and_resting_states() {
        assert_eq!(
            unresponsive_text("parsing error", true),
            "Suspended: Parsing error"
        );
        assert_eq!(unresponsive_text("timeout", false), "Timeout");
        assert_eq!(
            unresponsive_text("engine panicked", false),
            "Engine panicked"
        );
        assert_eq!(
            unresponsive_text("resting", true),
            "Resting: no results lately"
        );
        assert_eq!(
            unresponsive_text("circuit open", true),
            "Circuit open: skipped after repeated failures"
        );
        assert_eq!(
            unresponsive_text("circuit half-open", true),
            "Circuit half-open: trial in progress"
        );
        assert_eq!(
            unresponsive_text("anything else", false),
            "Unexpected error"
        );
    }

    #[test]
    fn cosine_similarity_behaves_as_expected() {
        assert!((dot(&[1.0f32, 0.0], &[1.0f32, 0.0]) - 1.0).abs() < 1e-6);
        assert!((dot(&[1.0f32, 0.0], &[0.0f32, 1.0])).abs() < 1e-6);
        assert_eq!(dot(&[], &[1.0]), 0.0);
        assert_eq!(dot(&[1.0f32], &[1.0, 0.0]), 0.0);
    }
}
