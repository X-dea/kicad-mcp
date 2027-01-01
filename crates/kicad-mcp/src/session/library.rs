//! Library readiness, scoped searches, ranking, and library identifiers.

use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use kicad_ipc_client::Error as ClientError;
use kicad_ipc_proto as proto;
use proto::kiapi::common::{
    ApiStatusCode,
    types::{LibraryIdentifier, LibraryLoadStatus, LibraryTableScope, LibraryType},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::debug;

use super::Session;

/// KiCad library kind for `library_search`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LibraryKind {
    /// Schematic symbol libraries.
    #[default]
    Symbol,
    /// PCB footprint libraries.
    Footprint,
    /// Reusable design block libraries.
    DesignBlock,
}

impl LibraryKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Symbol => "symbol",
            Self::Footprint => "footprint",
            Self::DesignBlock => "design_block",
        }
    }

    const fn as_library_type(self) -> LibraryType {
        match self {
            Self::Symbol => LibraryType::LtSymbol,
            Self::Footprint => LibraryType::LtFootprint,
            Self::DesignBlock => LibraryType::LtDesignBlock,
        }
    }
}

/// Request parameters for `library_search`.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LibrarySearchRequest {
    /// Library kind: `symbol`, `footprint`, or `design_block` (default
    /// `symbol`).
    #[serde(default)]
    pub(crate) kind: LibraryKind,
    /// Single substring or glob (`*`, `?`). Omit with `queries` to list library
    /// items.
    pub(crate) query: Option<String>,
    /// Batch search terms (cannot be combined with `query`, `offset`, or
    /// `libraries_only`).
    pub(crate) queries: Option<Vec<String>>,
    /// Exact library nickname filter (e.g. `"Device"`, `"Resistor_SMD"`).
    pub(crate) library: Option<String>,
    /// Match case-sensitive `nickname:entry` IDs only and return compact
    /// `found` / `missing` lists. With `library`, bare entry names are also
    /// accepted.
    #[serde(default)]
    pub(crate) exact: bool,
    /// Return a `{nickname: count}` map in `libraries` instead of individual
    /// entries (optional `query` filters nicknames; cannot combine with
    /// `queries`, `library`, or `exact`).
    #[serde(default)]
    pub(crate) libraries_only: bool,
    /// Zero-based result offset for single-query or listing pagination
    /// (default `0`; cannot combine with `queries` or `exact`).
    #[serde(default)]
    pub(crate) offset: usize,
    /// Max results per query (`1..=2000`, default `25`).
    #[serde(default = "default_search_limit")]
    pub(crate) limit: usize,
}

fn default_search_limit() -> usize {
    25
}

impl Session {
    /// Loads all KiCad libraries in headless mode and waits until loading
    /// finishes, temporarily extending the IPC socket timeout.
    ///
    /// Returns a compact `{ loaded_count, failed_count, total_count, failed }`
    /// summary by default; pass `verbose = true` to include every per-library
    /// status record.
    pub(crate) fn load_libraries(&mut self, timeout_s: f64, verbose: bool) -> Result<Value> {
        ensure!(
            timeout_s.is_finite() && (0.001..=300.0).contains(&timeout_s),
            "timeout_s must be within [0.001, 300]"
        );
        let wait_timeout = Duration::from_secs_f64(timeout_s);
        let previous_timeout = Duration::from_millis(self.config.timeout_ms);
        let effective = previous_timeout.max(wait_timeout);

        let statuses = self.client()?.with_timeout(effective, |client| {
            client.load_all_libraries(&[])?;
            client.wait_for_libraries(
                &[],
                LibraryTableScope::LtsBoth,
                wait_timeout,
                Duration::from_millis(500),
            )
        })?;
        self.libraries_loaded = true;

        let mut loaded_count: usize = 0;
        let mut failed = Vec::new();
        for entry in &statuses {
            if entry.status() == LibraryLoadStatus::LlsLoaded {
                loaded_count = loaded_count.saturating_add(1);
            } else {
                let meta = entry.entry.as_ref();
                failed.push(json!({
                    "nickname": meta.map(|m| m.nickname.as_str()).unwrap_or(""),
                    "type": meta.map(|m| m.r#type().as_str_name()).unwrap_or("LT_UNKNOWN"),
                    "scope": meta.map(|m| m.scope().as_str_name()).unwrap_or("LTS_UNKNOWN"),
                    "status": entry.status().as_str_name(),
                    "error": entry.error_message.as_deref().unwrap_or(""),
                }));
            }
        }
        let mut out = json!({
            "loaded_count": loaded_count,
            "failed_count": failed.len(),
            "total_count": statuses.len(),
            "failed": failed,
        });
        if verbose {
            let rows = statuses
                .iter()
                .map(proto::encode_typed_json)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if let Some(obj) = out.as_object_mut() {
                obj.insert("libraries".to_owned(), Value::Array(rows));
            }
        }
        Ok(out)
    }

    /// Searches or lists KiCad libraries, loading them on demand in headless
    /// mode. Standard searches return full `nickname:entry` strings in `items`
    /// (including within batch `results`). With `exact`, returns compact
    /// `found` and `missing` ID lists. With `libraries_only`, returns a
    /// `{nickname: count}` object in `libraries`.
    pub(crate) fn library_search(&mut self, req: LibrarySearchRequest) -> Result<Value> {
        ensure!(
            !(req.query.is_some() && req.queries.is_some()),
            "provide either `query` or `queries`, not both"
        );
        if let Some(batch) = req.queries.as_deref() {
            ensure!(
                !batch.is_empty(),
                "queries must contain at least one search term"
            );
        }
        ensure!(
            (1..=2_000).contains(&req.limit),
            "limit must be within 1..=2000, got {}",
            req.limit
        );
        ensure!(
            req.offset == 0 || req.queries.is_none(),
            "offset cannot be combined with batch queries"
        );
        ensure!(
            req.offset == 0 || !req.exact,
            "offset cannot be combined with exact"
        );
        let kind_name = req.kind.as_str();
        let lib_type = req.kind.as_library_type();
        let lib_filter = req
            .library
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if req.libraries_only {
            ensure!(
                req.queries.is_none(),
                "libraries_only cannot be combined with batch queries"
            );
            ensure!(!req.exact, "libraries_only cannot be combined with exact");
            ensure!(
                lib_filter.is_none(),
                "libraries_only cannot be combined with library filter"
            );
            self.ensure_libraries()?;
            let entries = self.client()?.get_library_items(lib_type, &[])?;
            return Ok(format_library_nicknames(
                kind_name,
                req.query.as_deref(),
                &entries,
                req.offset,
                req.limit,
            ));
        }

        let search_terms: Option<(Vec<&str>, bool)> = if let Some(batch) = req.queries.as_deref() {
            Some((batch.iter().map(String::as_str).collect(), true))
        } else {
            req.query.as_deref().map(|q| (vec![q], false))
        };
        if let Some((terms, is_batch)) = search_terms {
            if req.exact {
                return self.exact_library_queries(kind_name, lib_type, &terms, lib_filter);
            }
            self.ensure_libraries()?;
            let mut cached_all = match lib_filter {
                Some(nickname) => Some(
                    self.client()?
                        .get_library_items(lib_type, &[nickname.to_owned()])?,
                ),
                None => None,
            };
            let mut results = Vec::with_capacity(terms.len());
            for q in terms {
                let mut matches = self.run_single_library_query(
                    lib_type,
                    q,
                    lib_filter.is_some(),
                    &mut cached_all,
                )?;
                rank_library_matches(&mut matches, q);
                results.push(format_query_result(q, matches, req.offset, req.limit));
            }
            if is_batch {
                let mut out = json!({
                    "kind": kind_name,
                    "results": results,
                });
                if let Some(lib) = lib_filter
                    && let Some(obj) = out.as_object_mut()
                {
                    obj.insert("library".to_owned(), json!(lib));
                }
                return Ok(out);
            }
            let mut single = results.into_iter().next().unwrap_or_default();
            if let Some(obj) = single.as_object_mut() {
                obj.insert("kind".to_owned(), json!(kind_name));
                if let Some(lib) = lib_filter {
                    obj.insert("library".to_owned(), json!(lib));
                }
            }
            return Ok(single);
        }

        // Listing mode (no query/queries): list entries in `library` or all
        // libraries of `kind`.
        ensure!(!req.exact, "exact requires query or queries");
        self.ensure_libraries()?;
        let nicknames: Vec<String> = lib_filter.into_iter().map(str::to_owned).collect();
        let mut entries = self.client()?.get_library_items(lib_type, &nicknames)?;
        entries.sort_by(|a, b| {
            a.library_nickname
                .cmp(&b.library_nickname)
                .then_with(|| a.entry_name.cmp(&b.entry_name))
        });
        let (page, total, truncated) = paginate(entries, req.offset, req.limit);
        let mut out = json!({
            "kind": kind_name,
            "total_matches": total,
            "truncated": truncated,
            "items": library_ids(&page),
        });
        if let Some(obj) = out.as_object_mut() {
            if let Some(lib) = lib_filter {
                obj.insert("library".to_owned(), json!(lib));
            }
            if req.offset > 0 {
                obj.insert("offset".to_owned(), json!(req.offset));
            }
        }
        Ok(out)
    }

    fn exact_library_queries(
        &mut self,
        kind_name: &str,
        kind: LibraryType,
        terms: &[&str],
        library: Option<&str>,
    ) -> Result<Value> {
        let ids = terms
            .iter()
            .map(|term| exact_id(term, library))
            .collect::<Result<Vec<_>>>()?;
        let mut nicknames = ids
            .iter()
            .map(|id| id.library_nickname.clone())
            .collect::<Vec<_>>();
        nicknames.sort();
        nicknames.dedup();
        self.ensure_libraries()?;
        let available = self
            .client()?
            .get_library_items(kind, &nicknames)?
            .into_iter()
            .collect::<HashSet<_>>();
        Ok(format_exact_results(kind_name, library, &ids, &available))
    }

    fn run_single_library_query(
        &mut self,
        lib_type: LibraryType,
        query: &str,
        scoped_to_library: bool,
        cached_all: &mut Option<Vec<LibraryIdentifier>>,
    ) -> Result<Vec<LibraryIdentifier>> {
        if let Some(pool) = cached_all.as_ref() {
            return Ok(pool
                .iter()
                .filter(|id| matches_library_query(id, query, scoped_to_library))
                .cloned()
                .collect());
        }
        match self.client()?.search_libraries(lib_type, query) {
            Ok(items) => Ok(items),
            // KiCad 11.0.0-rc1 headless api-server does not register a
            // SearchLibraries handler; fall back to local GetLibraryItems
            // filtering.
            Err(ClientError::Api {
                code: ApiStatusCode::AsUnhandled,
                ..
            }) => {
                let all = self.client()?.get_library_items(lib_type, &[])?;
                let filtered = all
                    .iter()
                    .filter(|id| matches_library_query(id, query, false))
                    .cloned()
                    .collect();
                *cached_all = Some(all);
                Ok(filtered)
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Loads libraries automatically once in headless mode.
    pub(crate) fn ensure_libraries(&mut self) -> Result<()> {
        if self.libraries_loaded {
            return Ok(());
        }
        let _ = self.client()?;
        if self.is_headless() {
            debug!("auto-loading KiCad libraries for headless session");
            let _ = self.load_libraries(60.0, false)?;
        }
        Ok(())
    }
}

/// Parses a KiCad library identifier shared by symbol and footprint placement.
pub(crate) fn parse_library_id(raw: &str) -> Result<LibraryIdentifier> {
    let (nickname, entry) = raw
        .split_once(':')
        .filter(|(lib, name)| !lib.is_empty() && !name.is_empty())
        .with_context(|| format!("library_id `{raw}` must have the form `<nickname>:<entry>`"))?;
    Ok(LibraryIdentifier {
        library_nickname: nickname.to_owned(),
        entry_name: entry.to_owned(),
    })
}

fn library_ids(items: &[LibraryIdentifier]) -> Vec<String> {
    items
        .iter()
        .map(|id| format!("{}:{}", id.library_nickname, id.entry_name))
        .collect()
}

fn paginate<T>(items: Vec<T>, offset: usize, limit: usize) -> (Vec<T>, usize, bool) {
    let total = items.len();
    let truncated = offset.saturating_add(limit) < total;
    let page = items.into_iter().skip(offset).take(limit).collect();
    (page, total, truncated)
}

fn format_query_result(
    query: &str,
    matches: Vec<LibraryIdentifier>,
    offset: usize,
    cap: usize,
) -> Value {
    let (page, total, truncated) = paginate(matches, offset, cap);
    let mut out = json!({
        "query": query,
        "total_matches": total,
        "truncated": truncated,
        "items": library_ids(&page),
    });
    if offset > 0
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("offset".to_owned(), json!(offset));
    }
    out
}

fn format_exact_results(
    kind: &str,
    library: Option<&str>,
    ids: &[LibraryIdentifier],
    available: &HashSet<LibraryIdentifier>,
) -> Value {
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for id in ids {
        let full = format!("{}:{}", id.library_nickname, id.entry_name);
        if available.contains(id) {
            found.push(full);
        } else {
            missing.push(full);
        }
    }
    let mut out = json!({
        "kind": kind,
        "found": found,
        "missing": missing,
    });
    if let Some(lib) = library
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("library".to_owned(), json!(lib));
    }
    out
}

fn format_library_nicknames(
    kind: &str,
    query: Option<&str>,
    entries: &[LibraryIdentifier],
    offset: usize,
    limit: usize,
) -> Value {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for id in entries {
        *counts.entry(id.library_nickname.as_str()).or_default() += 1;
    }
    let filtered: Vec<(&str, usize)> = match query {
        Some(q) => counts
            .into_iter()
            .filter(|(name, _)| matches_text_query(name, q))
            .collect(),
        None => counts.into_iter().collect(),
    };
    let (page, total, truncated) = paginate(filtered, offset, limit);
    let mut libraries = serde_json::Map::with_capacity(page.len());
    for (nickname, item_count) in page {
        libraries.insert(nickname.to_owned(), json!(item_count));
    }
    let mut out = json!({
        "kind": kind,
        "total_matches": total,
        "truncated": truncated,
        "libraries": libraries,
    });
    if let Some(obj) = out.as_object_mut() {
        if let Some(q) = query {
            obj.insert("query".to_owned(), json!(q));
        }
        if offset > 0 {
            obj.insert("offset".to_owned(), json!(offset));
        }
    }
    out
}

fn matches_text_query(text: &str, query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return true;
    }
    if q.contains('*') || q.contains('?') {
        return glob_match_ci(q, text);
    }
    text.to_lowercase().contains(&q.to_lowercase())
}

fn exact_id(term: &str, library: Option<&str>) -> Result<LibraryIdentifier> {
    let id = match library {
        Some(nickname) if !term.contains(':') => parse_library_id(&format!("{nickname}:{term}"))?,
        _ => parse_library_id(term)?,
    };
    ensure!(
        library.is_none_or(|filter| filter == id.library_nickname),
        "exact query `{term}` conflicts with the library filter"
    );
    Ok(id)
}

fn matches_library_query(id: &LibraryIdentifier, query: &str, scoped_to_library: bool) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return true;
    }
    let match_full = !scoped_to_library || q.contains(':');
    if q.contains('*') || q.contains('?') {
        if glob_match_ci(q, &id.entry_name) {
            return true;
        }
        if match_full {
            let full = format!("{}:{}", id.library_nickname, id.entry_name);
            return glob_match_ci(q, &full);
        }
        return false;
    }
    let needle = q.to_lowercase();
    if id.entry_name.to_lowercase().contains(&needle) {
        return true;
    }
    if match_full {
        let full = format!("{}:{}", id.library_nickname, id.entry_name);
        return full.to_lowercase().contains(&needle);
    }
    false
}

fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.to_lowercase().chars().collect();
    let txt: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < txt.len() {
        let pc = pat.get(pi).copied();
        let tc = txt.get(ti).copied();
        if pc == Some('*') {
            star_pi = Some(pi);
            star_ti = ti;
            pi = pi.saturating_add(1);
        } else if pc == Some('?') || (pc.is_some() && pc == tc) {
            pi = pi.saturating_add(1);
            ti = ti.saturating_add(1);
        } else if let Some(sp) = star_pi {
            pi = sp.saturating_add(1);
            star_ti = star_ti.saturating_add(1);
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pat.get(pi) == Some(&'*') {
        pi = pi.saturating_add(1);
    }
    pi == pat.len()
}

fn rank_library_matches(matches: &mut [LibraryIdentifier], query: &str) {
    let cleaned = query.trim().trim_matches('*').to_lowercase();
    let use_tiers = !cleaned.is_empty() && !cleaned.contains('*') && !cleaned.contains('?');
    matches.sort_by_cached_key(|id| library_rank_key(id, &cleaned, use_tiers));
}

fn library_rank_key(
    id: &LibraryIdentifier,
    query_lower: &str,
    use_tiers: bool,
) -> (u8, usize, String, String) {
    let entry_lower = id.entry_name.to_lowercase();
    let lib_lower = id.library_nickname.to_lowercase();
    let tier = if !use_tiers {
        0
    } else {
        let full_lower = format!("{lib_lower}:{entry_lower}");
        if full_lower == query_lower {
            0
        } else if entry_lower == query_lower {
            1
        } else if entry_lower.starts_with(query_lower) {
            2
        } else if entry_lower
            .split(['_', '-', '.', '/', ':', ' ', '+'])
            .any(|tok| tok == query_lower)
        {
            3
        } else if entry_lower
            .split(['_', '-', '.', '/', ':', ' ', '+'])
            .any(|tok| tok.starts_with(query_lower))
        {
            4
        } else if entry_lower.contains(query_lower) {
            5
        } else {
            6
        }
    };
    (tier, entry_lower.len(), entry_lower, lib_lower)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_queries_preserve_literal_ids_and_format_found_and_missing() {
        let id = parse_library_id("Device:R").expect("valid ID");
        assert_eq!(exact_id("R", Some("Device")).expect("scoped name"), id);
        assert_eq!(exact_id("Device:R", None).expect("full ID"), id);
        for term in ["Device:r", "Device:R*", "Device:R_Small", "Other:R"] {
            assert_ne!(exact_id(term, None).expect("distinct literal ID"), id);
        }
        assert!(exact_id("R", None).is_err());
        assert!(exact_id("Device:R", Some("Others")).is_err());

        let available: HashSet<_> = [
            parse_library_id("Device:R").expect("R"),
            parse_library_id("Device:C").expect("C"),
        ]
        .into_iter()
        .collect();
        let ids = ["Device:R", "Device:R*", "Device:C"]
            .into_iter()
            .map(|t| exact_id(t, None).expect("id"))
            .collect::<Vec<_>>();
        let out = format_exact_results("symbol", None, &ids, &available);
        assert_eq!(out["kind"], "symbol");
        assert!(out.get("library").is_none());
        assert_eq!(out["found"], json!(["Device:R", "Device:C"]));
        assert_eq!(out["missing"], json!(["Device:R*"]));

        let scoped = format_exact_results("symbol", Some("Device"), &ids[..1], &available);
        assert_eq!(scoped["library"], "Device");
        assert_eq!(scoped["found"], json!(["Device:R"]));
        assert_eq!(scoped["missing"], json!([]));
    }

    #[test]
    fn library_search_ranks_exact_prefix_and_word_boundary_above_substring_noise() {
        let mk = |lib: &str, entry: &str| LibraryIdentifier {
            library_nickname: lib.into(),
            entry_name: entry.into(),
        };
        let mut items = vec![
            mk("Diode", "DIAC_Filled"),
            mk("Diode", "D_Schottky_Filled"),
            mk("LED", "WS2812B"),
            mk("Opto", "Dual_LED"),
            mk("Device", "LED_Small"),
            mk("Device", "LED"),
            mk("Opto", "Dual_LEDs"),
        ];
        rank_library_matches(&mut items, "LED");
        let ranked = library_ids(&items);
        assert_eq!(ranked[0], "Device:LED");
        assert_eq!(ranked[1], "Device:LED_Small");
        assert_eq!(ranked[2], "Opto:Dual_LED");
        assert_eq!(ranked[3], "Opto:Dual_LEDs");
        assert_eq!(ranked[4], "Diode:DIAC_Filled");
        assert_eq!(ranked[5], "Diode:D_Schottky_Filled");
        assert_eq!(ranked[6], "LED:WS2812B");

        assert!(matches_library_query(
            &mk("Device", "R_Small"),
            "r_*",
            false
        ));
        assert!(matches_library_query(&mk("Device", "LED"), "l?d", false));
        assert!(!matches_library_query(&mk("Device", "LED"), "c_*", false));

        // Scoped library search must not match unrelated entries via the
        // library nickname prefix ("Device" contains "D" and "e").
        assert!(!matches_library_query(&mk("Device", "R"), "D", true));
        assert!(matches_library_query(&mk("Device", "LED"), "D", true));
        assert!(matches_library_query(&mk("Device", "R"), "Device:R", true));
        assert!(matches_library_query(&mk("Device", "R"), "D", false));
    }

    #[test]
    fn library_search_paginates_and_aggregates_library_nicknames() {
        let mk = |lib: &str, entry: &str| LibraryIdentifier {
            library_nickname: lib.into(),
            entry_name: entry.into(),
        };
        let entries = vec![
            mk("Device", "R"),
            mk("Device", "C"),
            mk("Connector_Generic", "Conn_01x02"),
            mk("Connector_Generic", "Conn_01x03"),
            mk("Connector_Generic", "Conn_01x04"),
            mk("Audio_Module", "Amp"),
        ];

        let page1 = format_query_result("C", entries.clone(), 0, 2);
        assert_eq!(page1["total_matches"], 6);
        assert_eq!(page1["truncated"], true);
        assert!(page1.get("offset").is_none());
        assert_eq!(page1["items"], json!(["Device:R", "Device:C"]));

        let page2 = format_query_result("C", entries.clone(), 2, 2);
        assert_eq!(page2["offset"], 2);
        assert_eq!(page2["truncated"], true);
        assert_eq!(
            page2["items"],
            json!([
                "Connector_Generic:Conn_01x02",
                "Connector_Generic:Conn_01x03"
            ])
        );

        let page3 = format_query_result("C", entries.clone(), 4, 2);
        assert_eq!(page3["offset"], 4);
        assert_eq!(page3["truncated"], false);
        assert_eq!(
            page3["items"],
            json!(["Connector_Generic:Conn_01x04", "Audio_Module:Amp"])
        );

        let past_end = format_query_result("C", entries.clone(), 10, 2);
        assert_eq!(past_end["truncated"], false);
        assert_eq!(past_end["items"], json!([]));

        let libs = format_library_nicknames("symbol", None, &entries, 0, 2);
        assert_eq!(libs["total_matches"], 3);
        assert_eq!(libs["truncated"], true);
        assert!(libs.get("query").is_none());
        assert_eq!(
            libs["libraries"],
            json!({
                "Audio_Module": 1,
                "Connector_Generic": 3,
            })
        );

        let libs_page2 = format_library_nicknames("symbol", None, &entries, 2, 2);
        assert_eq!(libs_page2["offset"], 2);
        assert_eq!(libs_page2["truncated"], false);
        assert_eq!(libs_page2["libraries"], json!({ "Device": 2 }));

        let filtered_libs = format_library_nicknames("symbol", Some("conn*"), &entries, 0, 10);
        assert_eq!(filtered_libs["query"], "conn*");
        assert_eq!(filtered_libs["total_matches"], 1);
        assert_eq!(
            filtered_libs["libraries"],
            json!({ "Connector_Generic": 3 })
        );
    }

    #[test]
    fn library_search_rejects_invalid_pagination_and_libraries_only_combinations() {
        let mut session = Session::new(crate::Config::default()).expect("create session");
        let base = |req: Value| {
            serde_json::from_value::<LibrarySearchRequest>(req).expect("valid request")
        };
        for bad in [
            json!({ "queries": ["R"], "offset": 5 }),
            json!({ "query": "Device:R", "exact": true, "offset": 1 }),
            json!({ "queries": ["R"], "libraries_only": true }),
            json!({ "query": "Device:R", "exact": true, "libraries_only": true }),
            json!({ "library": "Device", "libraries_only": true }),
        ] {
            assert!(
                session.library_search(base(bad.clone())).is_err(),
                "must fail closed for {bad}"
            );
        }
        assert!(session.client.is_none());
    }

    #[test]
    fn load_libraries_rejects_sub_millisecond_and_out_of_range_timeouts() {
        let mut session = Session::new(crate::Config::default()).expect("create session");
        for bad in [0.0, 0.0005, -1.0, 301.0, f64::NAN, f64::INFINITY] {
            let err = session
                .load_libraries(bad, false)
                .expect_err("invalid timeout_s must fail closed");
            assert!(err.to_string().contains("0.001"), "got: {err}");
        }
    }
}
