# SearXNG → Rust 移植メモ

このドキュメントは、SearXNG（<https://github.com/searxng/searxng>、AGPL-3.0-or-later）のどの部分を Rust に移植したか、どこで上流と意図的に違うかを記録したものです。上流のファイル名をそのまま引用しているので、差分を追うときはこの表を起点にしてください。

## 移植方針

1. **振る舞いを引き継ぐ**。クエリ構文、結果の統合・並び替え、設定の形式、API のパラメータ名とレスポンス項目は上流に合わせています。
2. **Python のコードはコピーしない**。エンジンの URL・パラメータ・抽出項目といった「事実」だけを参照し、実装は Rust で書き直しています。データとして移植したのはロケール表（`searx/sxng_locales.py`）と外部 bang の縮小版のみです。
3. **当初は API キー不要のエンジンを優先**しました（当時の上流は 253 エンジンモジュール）。現在の範囲は下記「エンジン対応」を参照してください。
4. **違反・逸脱は隠さない**。上流と違う点はこのファイルに明記します。

## モジュール対応

| このリポジトリ | 上流 |
| --- | --- |
| `src/settings.rs`, `settings.toml` | `searx/settings_defaults.py`, `searx/settings_loader.py`, `searx/settings.yml` |
| `src/query.rs` | `searx/query.py` |
| `src/results/mod.rs`, `src/results/rank.rs` | `searx/results.py`, `searx/result_types/` |
| `src/engine/mod.rs` | `searx/engines/__init__.py` |
| `src/engine/state.rs` | `searx/engines/__init__.py` の suspend / error 処理 |
| `src/engine/util.rs` | `searx/utils.py` 相当の補助（API・フィード要約のタグ/エンティティ除去、URL 展開。`src/engine/xpath.rs` と `src/engine/xml.rs` は削除済み） |
| `src/engines/*.rs` | `searx/engines/*.py` |
| `src/network.rs` | `searx/network/` |
| `src/cache.rs` | `searx/cache.py` |
| `src/metrics.rs` | `searx/metrics/` |
| `src/aggregator.rs` | `searx/search/__init__.py`, `searx/search/processors/online.py` |
| `src/plugins/*.rs` | `searx/plugins/*.py` |
| `src/autocomplete.rs` | `searx/autocomplete.py` |
| `src/locales.rs` | `searx/sxng_locales.py`（生成データ） |
| `src/external_bangs.rs` | `searx/external_bang.py`, `searx/data/external_bangs.json` |
| `src/web/mod.rs`, `src/web/handlers.rs`, `src/web/feeds.rs` | `searx/webapp.py`, `searx/webutils.py` |
| `templates/*.html`, `static/style.css` | `searx/templates/simple/*` |

## 機能ごとの対応状況

凡例: **移植済み** = 上流と同じ目的で動作 / **部分** = 動くが範囲や精度が狭い / **未移植** = 今回の対象外。

| 機能 | 状態 | 補足 |
| --- | --- | --- |
| クエリ構文（bang / category / language / timeout / feeling lucky） | 移植済み | `src/query.rs`。`!engine`、`!category`、`:lang`、`<3`、`!!`、`!!bang` |
| 外部 bang | 部分 | 上流は圧縮トライ（約 13,000 件）。本実装は主要 40 件の表 |
| 言語・ロケール | 移植済み | `searx/sxng_locales.py` を等価な表として移植（110 ロケール） |
| 結果の重複排除・スコア・グループ化 | 移植済み | `searx/results.py` の `calculate_score` / `get_ordered_results` と同じ式 |
| エンジンフレームワーク（paging / time_range / safesearch / language / weight / timeout） | 移植済み | `Engine` トレイト |
| エンジンのサスペンドと統計 | 移植済み | `ban_time_on_fail`、`max_ban_time_on_fail`、`suspended_times` を反映 |
| HTTP クライアント（UA ローテーション、プロキシ、リトライ、タイムアウト） | 移植済み | `outgoing` 設定に対応 |
| 時間範囲フィルタ（`time_range`） | 移植済み | UI のセレクタと API の両方から指定可能。エンジン側はネイティブな日付フィルタへ変換（Crossref `from-pub-date`、GitHub `pushed:>`、arXiv の日付順ソート、Stack Exchange `fromdate`、Hacker News `numericFilters`、Dailymotion の期間指定） |
| 応答キャッシュ | 部分 | プロセス内の TTL + LRU メモリキャッシュ（`backend = "memory"`）と Valkey / Redis バックエンド（`backend = "valkey"`、`src/cache.rs`）に対応。上流の SQLite キャッシュ等は未移植 |
| メトリクス | 移植済み | メモリ内カウンタ、`/stats` と `/metrics`（OpenMetrics / Prometheus）。エンジン指標は上流と同じ `searxng_engines_*` 名 |
| レート制限・bot 検出（`limiter.toml`、botdetection） | 部分 | 信頼プロキシ配下の実 IP 解決、許可/拒否 IP リスト（CIDR 対応）、バースト・長期・API のスライディング窓 IP 制限、ステートレス HMAC Cookie による link token チャレンジを実装（`src/web/limiter.rs`）。Valkey 共有カウンタや一部のヘッダプローブ等は未移植であり、上流との完全な同一性は保証しない |
| 検索 API（html / json / csv / rss） | 移植済み | `format=` で切り替え |
| `/autocompleter` | 移植済み | duckduckgo（既定） / wikipedia / mwmbl。google は削除済み。未知・削除済みのバックエンドは外部通信せず空の候補を返す |
| `/config`、`/preferences`、`/stats`、`/stats/errors`、`/healthz`、`/readyz`、`/metrics`、`/opensearch.xml` | 移植済み | 設定は Cookie 保存（上流と同じ発想）。`/readyz`・`/stats/errors` は運用監視向け JSON 拡張 |
| HTML UI（検索フォーム、結果一覧、ページ送り、設定画面） | 部分 | simple テーマ相当の 1 テーマのみ。テーマ切り替えは Cookie に保存するだけ |
| 多言語 UI（babel 翻訳） | 未移植 | UI 文言は英語のみ |
| プラグイン | 部分 | 11 件を移植（下表）。上流は 13 件 |
| アンサー（answerers: 通貨、天気、単位変換など） | 未移植 | `searx/answerers/` は対象外 |
| インフォボックス | 部分 | 型と描画は実装済み。生成するエンジンは未実装 |
| 結果タイプ（image / video / paper / file などの型付き結果） | 部分 | `SearchResult` + `metadata` で表現。型付きサブクラスは未移植 |
| 画像プロキシ（`image_proxy`） | 移植済み | HMAC-SHA256 署名（`server.secret_key`）と `/image_proxy?url=&h=`。上流に加えて私設アドレス・非 http(s) を拒否する SSRF ガードつき |
| ファビコン収集（`searx/favicons`） | 未移植 | |
| ベンチマーク（上流には無い） | 追加 | `examples/benchmark.rs` と `bench/compare.py`。[docs/BENCHMARK.md](BENCHMARK.md) |

### プラグイン対応

| 上流 | 状態 |
| --- | --- |
| `hostnames` | 移植済み（ホスト名の metadata 付与） |
| `tracker_url_remover` | 移植済み（内蔵のトラッキングパラメータ表。上流は ClearURLs ルールを取得） |
| `calculator` | 移植済み（四則演算・べき乗・sqrt などの簡易評価器） |
| `hash_plugin` | 移植済み（MD5 / SHA-1 / SHA-256 / SHA-384 / SHA-512 / CRC-32） |
| `time_zone` | 部分（都市名と固定オフセットの表。上流は地理 API を使用） |
| `oa_doi_rewrite` | 移植済み（既定無効） |
| `self_info` | 移植済み（既定無効） |
| `infinite_scroll` | 登録のみ（UI のみの機能で、実装は持たない。設定画面と `/config` に表示される。既定無効） |
| `ahmia_filter` | 移植済み（同梱の小さな一覧で onion の結果を除外する簡易版。上流の約 5.9 万件のデータは同梱しない。既定有効） |
| `tor_check` | 移植済み（簡易版。外部へは問い合わせず、Tor の exit 確認用のリンクを答える。既定無効） |
| `unit_converter` | 移植済み（指数表記を含むロケール別小数点対応） |

## エンジン対応

人向け HTML ページを取得・解析する計 78 エンジン（汎用 `xpath` エンジン、および HTML 内の埋め込み JSON を使うものを含む）は削除しました。あわせて、検索結果ページの HTML 本文取得（`include_raw_content` / `raw_content`、`src/content.rs`）、エンジン向け HTML/XPath パーサ（`src/engine/xpath.rs` / `src/engine/xml.rs`、`scraper` 依存）、および `rustxng-index crawl` の HTML クローラーも削除済みです（現在の `saferustxng-index`［旧 `rustxng-index`］は既存インデックスの `search` / `stats` のみ対応し、`/research` は API・フィードの `result.content` のみを使用します。Web の HTML UI と API・フィード要約のマークアップ除去は維持しています）。さらに利用規約上の制約に基づく非 HTML の 30 型を削除しました（型・shortcut・理由は [CHANGELOG](../CHANGELOG.md#unreleased)）。以下は残っているエンジンの例です。登録の全体は `src/engines/mod.rs`、同梱設定は `settings.toml` を参照してください。非 HTML レスポンスを扱う構成であり、公式 API 限定や利用規約への適合を保証するものではありません。また、エンジン削除前後での同時期・同一環境の比較や商用プロバイダーとの再比較は行っておらず、履歴数値を現在の性能保証として扱うことはできません。

| エンジン | 上流 | 逸脱・補足 |
| --- | --- | --- |
| mwmbl | `mwmbl.py` | JSON API |
| wikipedia | `wikipedia.py` | MediaWiki API。上流の REST サマリ取得（インフォボックス）は未移植 |
| wikidata | `wikidata.py` | `wbsearchentities` のみ |
| openlibrary | `openlibrary.py` | `search.json` |
| hackernews | `hackernews.py` | Algolia API。上流と同じ Algolia チューニング（`restrictSearchableAttributes` など）と HN のコメント URL を既定に使用。`link_to_item = false` で記事 URL に切り替え可能 |
| github | `github.py` | `api.github.com`。`api_key` があれば Authorization を付与 |
| stackexchange | `stackexchange.py` | `api_site` でサイトを選択（既定 stackoverflow） |
| crates.io | `crates.py` | `/api/v1/crates` |
| npm | `npm.py` | 公式 npm レジストリ（`https://registry.npmjs.org/-/v1/search`）を使用 |
| docker hub | `docker_hub.py` | `/api/search/v3/catalog/search` |
| arxiv | `arxiv.py` | Atom XML を quick-xml で解析。時間範囲指定時は `sortBy=submittedDate`（日付フィルタではなく並び順） |
| 時間範囲の扱い | — | `time_range` 指定時: crossref=`from-pub-date` + 新しい順、github=`sort=updated` + `pushed:>日付`、stackexchange=`sort=creation` + `fromdate`、hackernews=`numericFilters` |
| crossref | `crossref.py` | `/works`。JATS アブストラクトはタグ除去のみ |
| semantic scholar | `semantic_scholar.py` | 上流は内部 POST API（`X-S2-UI-Version` 必須）。本実装はキー不要の Graph API |
| openstreetmap | `openstreetmap.py` | Nominatim。wikidata 連携や経路アンサーは未移植 |
| photon | `photon.py` | `/api/` の GeoJSON |
| dailymotion | `dailymotion.py` | REST API。説明文は取得しない |
| deezer | `deezer.py` | 1 ページ 10 件（上流は 25 件） |
| openverse | `openverse.py` | 1 ページ 10 件（上流は 20 件） |
| wikicommons | `wikicommons.py` | MediaWiki API。`gsrprop=snippet` は使わず `extmetadata` から説明・作者・ライセンスを取得 |

### 削除したエンジンの範囲

- **HTML ページ依存の実装**: DuckDuckGo・Google・Bing の HTML 検索、Brave、Mojeek、PyPI、YouTube noapi など。Flickr noapi、Quark、Startpage、Sogou images、System1 rampjs のように HTML 内の JSON を抽出する実装も含みます。
- **XPath ベースの汎用エンジン**（`engine: xpath`）: XML 用も含めて削除しました。arXiv（Atom XML）は残していますが、Google News / Bing News（RSS）は利用規約上の制約に基づく追加削除の対象です。
- API キーの要否やサービスの用途による一律の除外ではありません。`braveapi`、`kagi`、`flickr`、`youtube_api` などの公式キー必須 API は既定無効のまま残っています。`google_cse` は追加削除の対象です。

## 既知の制約

- **上流のテスト**: 本移植のテストは独自のものです。過去の記録では上流は 1 万件規模、本移植はユニット 95 件 + 統合 9 件でした。これらは現在のテスト数ではありません。
- **パフォーマンス**: 上流のプロセッサ分離（`online.py` のスレッドプール）に相当する仕組みは `tokio` の非同期タスクで代替しています。

## ライセンス上の配慮

- 本リポジトリは上流と同じ **AGPL-3.0-or-later**（[LICENSE](../LICENSE)）です。派生作品である以上、互換な条件を選ぶのが妥当と判断しました。
- 帰属は [NOTICE](../NOTICE) に、参照した上流ファイルと移植範囲を明記しています。
- データとして流用したのはロケール表と外部 bang（縮小版）のみで、いずれも上流と同じライセンスの下にあります。
- 上流のコード（Python）はコピーしていません。エンジンの URL・パラメータ・レスポンス項目は仕様情報として参照し、Rust で再実装しました。

## 今後の課題

1. botdetection の未移植部分（Valkey 共有のレート制限カウンタ・トークン保存、追加の HTTP ヘッダプローブ）
2. favicon 収集（画像プロキシは実装済み）
3. アンサー（通貨・天気・単位変換）とインフォボックスの生成側
4. UI の多言語化（上流の翻訳カタログの取り込み。現在は英語 UI のみ）
5. 上流テストスイートの取り込み（過去の課題記録では独自テスト 120 件。現在の件数ではありません）

## 上流 RustXNG `v0.40.1` までの選択的移植記録

分岐点 `b283cc48155f6c89832cf73375971ba3b9c1cbd5` からミラー `https://gitlab.com/sahenjp/rustxng-mirror` のタグ `v0.40.1`（コミット `86d190c3d956c2b5ab81e5633f5ef0bb1716af40`、タグオブジェクト `d184ca6`、公開鍵未公開のため EDDSA 署名は未検証）までの 134 コミットのうち、非 HTML 移植対象と分類した 64 コミット（および既存バックポート済みの残り差分）の扱いを分野ごとに次の表に記録します。ページ取得・MCP・クロール・プロファイル・提供元監査台帳・HTML 抽出・ローカル索引の書き込み（schema v3）は SafeRustXNG の非 HTML 設計方針に従いすべて対象外です。

| 範囲 | 取り込んだ主な上流コミット | 備考・対象外判断 |
| :--- | :--- | :--- |
| 監査基準線・CI | （SafeRustXNG 固有修正） | `.github/security-baseline.json` 更新、`cargo audit` ゲート復旧 |
| 依存関係・MSRV 1.89 | `9e77a13`, `856ba22`, `c0f5b18`, `3fa85f0`, `c07945e`, `ec94a38`, `2f70206` | `yaml_serde 0.10.7`・`askama 0.16`・`rusqlite 0.43`・MSRV 1.89・`libz-sys`/`rustix`/`url`/`cookie` 更新。不要なメジャー更新（`8c624f2` `getrandom 0.4`、`51bd480` `toml 1.2`、`667caa5` `base64 0.23`、`9e77a13` の `sha2 0.11`）と、上流の依存グループ更新（`a51913b`、`a2ed82c`。`Cargo.lock` には適用していない）は見送り |
| 非 HTML 表面ガード | （SafeRustXNG 固有テスト） | `tests/non_html_surface.rs`、`tools/test_non_html_deps.py` 追加 |
| 未使用モジュール削除 | `cc34686` | 未使用 `src/i18n.rs`・`src/wikidata_infobox.rs` 等を削除 |
| ネットワーク強化 | `188f778`, `9fb4fbd`, `14f6228`, `a89ded3`, `627c4dc`, `b90b2a4` | エンジン宛先/リダイレクト/8 MiB 検証、混在 DNS フィルタ、メディア同時数 4 件、`ca_bundle`/OS CA、オプトイン `identified_ua`/`host_spacing_*`（既定無効） |
| キャッシュ・条件付き GET・RESP 境界 | `9811044`, `7b284c0`, `09b4e4c`, `0de4fac`, `3cd66cb`, `620a845`, `f29055d` | 同時ミス集約、条件付き GET 再検証と別 URL 再取得、`Retry-After`、Valkey 名前空間 + `SCAN`、RESP 64 MiB/深さ 8/非 ASCII ガード |
| Web / HTTP / Limiter / CSV | `81d21cc`, `f318d72`, `91a8f67`, `78eba37`, `a69f961`, `627c4dc`, `b1dad34` | `strict_engines`、`timeout_limit`/クエリ長/`pageno`/POST 64 KiB 検証、要求形式別エラー、CSV 数式無害化、API/HTML レート分離、`suspended_engines`、`image_proxy` `Referer` 除去 |
| エンジン実行・サーキットブレーカー | `e6181cb`, `627c4dc`, `c873c36`, `620a845`, `742dc97`, `f29055d` | 毒化ロック復旧、指数休止はしご、`early_stop_grace`、ローリング窓サーキットブレーカー、panic 分離 |
| 観測性・CLI・終了制御 | `81d21cc`, `651b758`, `57c00bc`, `91a8f67`, `d5ffe50`, `71388da`, `3431806`, `627c4dc`, `be8579f` | 既定ログ `info`（`stderr` 出力）、`/readyz`・`/stats/errors`・`/metrics` 拡張、`--check-config`・`--check-engines`、`SIGTERM` + `server.shutdown_grace` |
| Deep Research 強化 | `fee1a93`, `49136fa`, `4444956` | JSON クエリ配列解析、不正計画フォールバック、LLM/埋め込みクライアント強化とサブクエリ並列化（HTML 本文取得は対象外） |
| ランキング・言語・公式サイト補完 | `664f5bf`, `7fb910e`, `188f778`, `856ba22`, `f7639ce`, `72b705f`, `c4a7607`, `e511b18`, `742dc97`, `00befd2`, `b90b2a4`, `4444956`, `305943d` | `results/rank.rs` 分割、転載統合・`relevance_score`/`merged_sources`、一致数/テキスト一致/近接重複（既定無効）、`Engine::is_applicable`・`language=all`・ハングル検出・`site_routes`、Wikidata SPARQL 公式サイト補完（既定無効） |
| 非 HTML エンジンと `quick-xml 0.42` | `188f778`, `a2628a1`, `7b284c0`, `305943d`, `856ba22`, `b12d465`, `b90b2a4`, `627c4dc`, `c172c1f` | `cinii`/`qiita`/`deepseek`（検索のみ）/Wikipedia コンパニオン 2 件追加（すべて既定無効）、mwmbl v2・npm・MDN・Packagist 等更新、カテゴリ 1 文字分割修正、`quick-xml 0.42` 更新 |
| UI・プラグイン | `8d7068c`, `83c8e86`, `0833803`, `627c4dc`, `be8579f` | オートコンプリート順維持、単位変換指数表記ロケール対応、ホーム画面ラジオタブ、結果画面休止表示、統計画面サーキット列 |
| テスト・ツール・OpenAPI・Fuzz・文書 | `b5dc2a5`, `842a82a`, `3431806`, `ecbc157`, `0833803`, `c24beeb`, `4fa96dd`, `8465dcf`, `2005f1f`, `620a845` | `tests/cli.rs`・HTTP 回帰、URL 境界判定、`smoke_agent_setup.py` 再接続 + `/readyz`、`docs/openapi.yaml` + drift テスト、`fuzz/`（`resp_reply` / `proxy_signature` のみ）。`5535a15` は SafeRustXNG の `release.yml` に `release-please` や `stage`/`container` ジョブが無いため該当せず見送り。上流 35 エンジン構成向けオフライン実験（`4e0cd68`, `826bbe5`）は見送り。上流 `620a845` の多言語ベンチのうち、質問セット `bench/quality-multilingual.json` とその記録 `docs/BENCHMARK-MULTILINGUAL.md` は同梱しない。`tools/eval_quality.py` の `--by-lang` は同梱の `bench/quality-questions.json` で使える |
