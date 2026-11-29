//! Library readiness, scoped searches, ranking, and library identifiers.

use std::time::Duration;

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

    /// Searches or lists configured KiCad libraries (single `query`, batch
    /// `queries`, or omit both to list entries in `library` or all libraries of
    /// `kind`). Auto-loads libraries in headless mode.
    pub(crate) fn library_search(
        &mut self,
        kind: LibraryKind,
        query: Option<&str>,
        queries: Option<&[String]>,
        library: Option<&str>,
        limit: usize,
    ) -> Result<Value> {
        ensure!(
            !(query.is_some() && queries.is_some()),
            "provide either `query` or `queries`, not both"
        );
        if let Some(batch) = queries {
            ensure!(
                !batch.is_empty(),
                "queries must contain at least one search term"
            );
        }
        ensure!(
            (1..=2_000).contains(&limit),
            "limit must be within 1..=2000, got {limit}"
        );
        let kind_name = kind.as_str();
        let lib_type = kind.as_library_type();
        let lib_filter = library.map(str::trim).filter(|s| !s.is_empty());
        self.ensure_libraries()?;

        let search_terms: Option<(Vec<&str>, bool)> = if let Some(batch) = queries {
            Some((batch.iter().map(String::as_str).collect(), true))
        } else {
            query.map(|q| (vec![q], false))
        };
        if let Some((terms, is_batch)) = search_terms {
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
                results.push(format_query_result(q, matches, limit));
            }
            if is_batch {
                return Ok(json!({
                    "kind": kind_name,
                    "library": lib_filter,
                    "results": results,
                }));
            }
            let mut single = results.into_iter().next().unwrap_or_default();
            if let Some(obj) = single.as_object_mut() {
                obj.insert("kind".to_owned(), json!(kind_name));
                obj.insert("library".to_owned(), json!(lib_filter));
            }
            return Ok(single);
        }

        // Listing mode (no query/queries): list entries in `library` or all
        // libraries of `kind`.
        let nicknames: Vec<String> = lib_filter.into_iter().map(str::to_owned).collect();
        let mut entries = self.client()?.get_library_items(lib_type, &nicknames)?;
        entries.sort_by(|a, b| {
            a.library_nickname
                .cmp(&b.library_nickname)
                .then_with(|| a.entry_name.cmp(&b.entry_name))
        });
        let total = entries.len();
        let truncated = total > limit;
        entries.truncate(limit);
        Ok(json!({
            "kind": kind_name,
            "query": Value::Null,
            "library": lib_filter,
            "total_matches": total,
            "truncated": truncated,
            "items": encode_library_items(&entries),
        }))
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
        if self.config.headless && !self.libraries_loaded {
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

fn encode_library_items(items: &[LibraryIdentifier]) -> Vec<Value> {
    items
        .iter()
        .map(|id| {
            json!({
                "library_id": format!("{}:{}", id.library_nickname, id.entry_name),
                "library_nickname": id.library_nickname,
                "entry_name": id.entry_name,
            })
        })
        .collect()
}

fn format_query_result(query: &str, mut matches: Vec<LibraryIdentifier>, cap: usize) -> Value {
    let total = matches.len();
    let truncated = total > cap;
    matches.truncate(cap);
    json!({
        "query": query,
        "total_matches": total,
        "truncated": truncated,
        "items": encode_library_items(&matches),
    })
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
        let ranked: Vec<String> = items
            .iter()
            .map(|id| format!("{}:{}", id.library_nickname, id.entry_name))
            .collect();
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
