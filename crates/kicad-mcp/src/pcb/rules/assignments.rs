//! Translate per-net updates and native KiCad patterns into one project merge.

use std::collections::HashSet;

use anyhow::{Result, ensure};
use kicad_ipc_proto as proto;
use proto::kiapi::{
    board::types::Net,
    common::{
        commands::NetClassAssignmentsResponse,
        project::{NetClassAssignment, NetClassPatternAssignment},
    },
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NetClassAssignmentSpec {
    /// Net name (e.g. `"DP"`, `"/DP"`, `"+3V3"`, or a future net path). Bare
    /// names auto-resolve to `/<name>` on the board when no exact board or
    /// project key exists; persistent mode escapes regex characters
    /// automatically.
    net: String,
    /// One class for persistent mode or multiple classes for direct mode.
    /// An empty list removes only the entry for the selected mode.
    netclasses: Vec<String>,
    #[serde(default)]
    mode: AssignmentMode,
}

#[derive(Debug, Default, Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum AssignmentMode {
    /// Store an escaped full-name pattern in `net_class_patterns`.
    #[default]
    Persistent,
    /// Write `net_class_assignments`. Schematic load, sync, ERC and parity
    /// DRC can replace these entries with schematic label assignments.
    Direct,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NetClassPatternSpec {
    /// Native KiCad wildcard/regex pattern matched against full net paths (e.g.
    /// `"/PWR/*"`, `"/DP"`). KiCad also evaluates patterns as regexes; prefer
    /// `net_class_assignments` for single nets (especially names with `+`).
    pattern: String,
    /// Class for matching nets. Only `""` removes the pattern.
    netclass: String,
}

#[derive(Default)]
pub(super) struct AssignmentUpdates {
    pub(super) direct: Vec<NetClassAssignment>,
    pub(super) patterns: Vec<NetClassPatternAssignment>,
}

pub(super) fn build_assignment_updates(
    by_net: &[NetClassAssignmentSpec],
    patterns: &[NetClassPatternSpec],
    nets: &[Net],
    current: &NetClassAssignmentsResponse,
    known: &HashSet<&str>,
) -> Result<AssignmentUpdates> {
    let board: HashSet<_> = nets.iter().map(|n| n.name.as_str()).collect();
    let direct: HashSet<_> = current.assignments.iter().map(|a| a.net.as_str()).collect();
    let stored_patterns: HashSet<_> = current
        .pattern_assignments
        .iter()
        .map(|p| p.pattern.as_str())
        .collect();
    let mut updates = AssignmentUpdates::default();
    let mut seen_nets = HashSet::new();
    let mut seen_patterns = HashSet::new();
    for spec in by_net {
        let net = assignment_net(&spec.net, &board, &direct, &stored_patterns)?;
        ensure!(
            seen_nets.insert(net.clone()),
            "duplicate net `{net}` in net_class_assignments"
        );
        match spec.mode {
            AssignmentMode::Persistent => {
                ensure!(
                    spec.netclasses.len() <= 1,
                    "persistent assignment for `{net}` accepts one netclass or [] to remove it. Multiple classes require mode `direct`, which KiCad can rebuild from the schematic"
                );
                let pattern = full_name_pattern(&net);
                // KiCad also tries the literal pattern text as a net name.
                ensure!(
                    !board.contains(pattern.as_str()) || spec.netclasses.is_empty(),
                    "pattern for `{net}` would also match board net `{pattern}`"
                );
                let class = match spec.netclasses.first() {
                    Some(name) => class_name(name, known)?,
                    None => "",
                };
                seen_patterns.insert(pattern.clone());
                updates.patterns.push(NetClassPatternAssignment {
                    pattern,
                    netclass: class.to_owned(),
                });
            }
            AssignmentMode::Direct => {
                let mut seen_classes = HashSet::new();
                let mut netclasses = Vec::with_capacity(spec.netclasses.len());
                for raw in &spec.netclasses {
                    let class = class_name(raw, known)?;
                    ensure!(
                        seen_classes.insert(class),
                        "duplicate netclass `{class}` assigned to net `{net}`"
                    );
                    netclasses.push(class.to_owned());
                }
                updates.direct.push(NetClassAssignment { net, netclasses });
            }
        }
    }
    for spec in patterns {
        let pattern = spec.pattern.trim();
        ensure!(
            !pattern.is_empty() && !pattern.contains(char::is_control),
            "net_class_patterns requires a non-empty pattern without control characters"
        );
        ensure!(
            seen_patterns.insert(pattern.to_owned()),
            "duplicate pattern `{pattern}` in netclass updates"
        );
        let class = if spec.netclass.is_empty() {
            ""
        } else {
            class_name(&spec.netclass, known)?
        };
        updates.patterns.push(NetClassPatternAssignment {
            pattern: pattern.to_owned(),
            netclass: class.to_owned(),
        });
    }
    Ok(updates)
}

fn assignment_net(
    raw: &str,
    board: &HashSet<&str>,
    direct: &HashSet<&str>,
    patterns: &HashSet<&str>,
) -> Result<String> {
    let name = raw.trim();
    ensure!(
        name.chars().any(|c| c != '/' && !c.is_whitespace()) && !name.contains(char::is_control),
        "net_class_assignments requires a non-empty net name without control characters or slash-only paths"
    );

    // A future net may already have a project rule. Never strip an explicit
    // leading slash or redirect an existing key to a board alias.
    if !name.starts_with('/')
        && !board.contains(name)
        && !direct.contains(name)
        && !patterns.contains(name)
        && !patterns.contains(full_name_pattern(name).as_str())
    {
        let local = format!("/{name}");
        if board.contains(local.as_str()) {
            return Ok(local);
        }
    }
    Ok(name.to_owned())
}

// KiCad also evaluates netclass patterns as regular expressions, so a raw
// "/+5V" can match "/5V". Its bus parser consumes backslash-escaped braces.
fn full_name_pattern(net: &str) -> String {
    let mut pattern = String::from("^");
    for c in net.chars() {
        match c {
            '{' => pattern.push_str("[{]"),
            '}' => pattern.push_str("[}]"),
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '^' | '$' | '|' => {
                pattern.push('\\');
                pattern.push(c);
            }
            _ => pattern.push(c),
        }
    }
    pattern.push('$');
    pattern
}

fn class_name<'a>(raw: &'a str, known: &HashSet<&str>) -> Result<&'a str> {
    let name = raw.trim();
    ensure!(!name.is_empty(), "netclass name cannot be blank");
    ensure!(
        known.contains(name),
        "unknown netclass `{name}`. Define it in `net_classes` first"
    );
    Ok(name)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn updates(
        entries: Value,
        patterns: Value,
        board: &[&str],
        current: &NetClassAssignmentsResponse,
    ) -> Result<AssignmentUpdates> {
        let entries: Vec<NetClassAssignmentSpec> = serde_json::from_value(entries)?;
        let patterns: Vec<NetClassPatternSpec> = serde_json::from_value(patterns)?;
        let nets: Vec<_> = board
            .iter()
            .map(|net| Net {
                name: (*net).into(),
                ..Default::default()
            })
            .collect();
        build_assignment_updates(
            &entries,
            &patterns,
            &nets,
            current,
            &HashSet::from(["Power", "Signal"]),
        )
    }

    #[test]
    fn per_net_updates_default_to_escaped_persistent_patterns() {
        let updates = updates(
            json!([
                {"net": "+5V", "netclasses": [" Power "]},
                {"net": "/FUTURE", "netclasses": ["Signal"]},
                {"net": "GND", "netclasses": [], "mode": "persistent"}
            ]),
            json!([{"pattern": "/PWR/*", "netclass": " Power "}]),
            &["/+5V", "GND", "/GND"],
            &Default::default(),
        )
        .expect("net names and native patterns can share one merge");
        assert!(updates.direct.is_empty());
        let patterns: Vec<_> = updates
            .patterns
            .iter()
            .map(|p| (p.pattern.as_str(), p.netclass.as_str()))
            .collect();
        assert_eq!(
            patterns,
            [
                (r"^/\+5V$", "Power"),
                ("^/FUTURE$", "Signal"),
                ("^GND$", ""),
                ("/PWR/*", "Power"),
            ]
        );
    }

    #[test]
    fn multiple_classes_require_explicit_direct_mode() {
        let mut entries = json!([{"net": "GND", "netclasses": ["Power", "Signal"]}]);
        let build = |entries| updates(entries, json!([]), &["/GND"], &Default::default());
        assert!(build(entries.clone()).is_err());
        entries[0]["mode"] = json!("direct");
        let updates = build(entries).expect("direct assignments can have multiple classes");
        assert_eq!(updates.direct[0].net, "/GND");
        assert_eq!(updates.direct[0].netclasses, ["Power", "Signal"]);
        assert!(updates.patterns.is_empty());
    }

    #[test]
    fn an_exact_project_key_takes_precedence_over_a_board_alias_when_clearing() {
        let mut current = NetClassAssignmentsResponse::default();
        for name in ["GND", "/GND"] {
            current.assignments.push(NetClassAssignment {
                net: name.into(),
                netclasses: vec!["Power".into()],
            });
        }
        let clear = |mode, current: &NetClassAssignmentsResponse| {
            updates(
                json!([{"net": "GND", "netclasses": [], "mode": mode}]),
                json!([]),
                &["/GND"],
                current,
            )
            .expect("GND is an existing project key")
        };
        let direct = clear("direct", &current);
        assert_eq!(direct.direct[0].net, "GND");
        assert!(direct.direct[0].netclasses.is_empty());
        assert!(direct.patterns.is_empty());

        current.assignments.clear();
        current.pattern_assignments.push(NetClassPatternAssignment {
            pattern: "^GND$".into(),
            netclass: "Power".into(),
        });
        let persistent = clear("persistent", &current);
        assert!(persistent.direct.is_empty());
        assert_eq!(persistent.patterns[0].pattern, "^GND$");
        assert!(persistent.patterns[0].netclass.is_empty());
    }

    #[test]
    fn explicit_paths_never_fall_back_to_global_nets() {
        let updates = updates(
            json!([{"net": "/VCC", "netclasses": ["Power"], "mode": "direct"}]),
            json!([]),
            &["VCC"],
            &Default::default(),
        )
        .expect("an explicit path can name a future net");
        assert_eq!(updates.direct[0].net, "/VCC");
    }

    #[test]
    fn invalid_net_paths_cannot_be_assigned_as_future_nets() {
        for net in ["", " ", "/", " // ", "///", "X\u{0}Y"] {
            for mode in ["direct", "persistent"] {
                assert!(
                    updates(
                        json!([{"net": net, "netclasses": ["Power"], "mode": mode}]),
                        json!([]),
                        &[],
                        &Default::default(),
                    )
                    .is_err(),
                    "accepted invalid net path {net:?}"
                );
            }
        }
    }

    #[test]
    fn invalid_classes_and_colliding_updates_are_rejected_before_the_merge() {
        let build = |entries, patterns| updates(entries, patterns, &["/GND"], &Default::default());
        for entries in [
            json!([{"net": "GND", "netclasses": ["Missing"]}]),
            json!([{"net": "GND", "netclasses": [" "]}]),
            json!([{"net": "GND", "netclasses": [""], "mode": "direct"}]),
            json!([{"net": "GND", "netclasses": ["Power", " Power "], "mode": "direct"}]),
            json!([{"net": "GND", "netclasses": ["Power"]}, {"net": "/GND", "netclasses": []}]),
        ] {
            assert!(build(entries, json!([])).is_err());
        }
        for patterns in [
            json!([{"pattern": "*", "netclass": "Missing"}]),
            json!([{"pattern": " ", "netclass": "Power"}]),
            json!([{"pattern": "*", "netclass": "Power"}, {"pattern": " * ", "netclass": ""}]),
            json!([{"pattern": "^/GND$", "netclass": "Signal"}]),
        ] {
            assert!(build(json!([{"net": "GND", "netclasses": ["Power"]}]), patterns).is_err());
        }
    }

    #[test]
    fn only_an_explicit_empty_class_removes_a_pattern() {
        let build = |name: &str| {
            updates(
                json!([]),
                json!([{"pattern": "/PWR/*", "netclass": name}]),
                &[],
                &Default::default(),
            )
        };
        assert!(build(" \t ").is_err());
        assert_eq!(
            build("").expect("explicit removal").patterns[0].netclass,
            ""
        );
    }

    #[test]
    fn full_name_patterns_escape_regex_operators_and_bus_braces() {
        assert_eq!(
            full_name_pattern(r"/~{A.B[1]}(C)|D?*^$\"),
            r"^/~[{]A\.B\[1\][}]\(C\)\|D\?\*\^\$\\$"
        );
        assert!(
            updates(
                json!([{"net": "/GND", "netclasses": ["Power"]}]),
                json!([]),
                &["/GND", "^/GND$"],
                &Default::default(),
            )
            .is_err()
        );
    }
}
