//! Same-net routing connectivity in exact board coordinates.
//!
//! A track can be an unsplit trunk. Index all endpoints before cutting the
//! trunk into graph edges so a branch has the same degree in either encoding.

use std::collections::{BTreeMap, BTreeSet};

use kicad_ipc_proto as proto;
use proto::kiapi::{
    board::types::{Arc as BoardArc, Net, Track},
    common::types::Vector2,
};

use super::planar::{ArcGeometry, arc_endpoint_tangents, arc_geometry};
use crate::{kiid_str, pcb::segment::on_segment};

pub(super) type VertexKey = (i32, i64, i64);
pub(super) type Node<'a> = (VertexKey, &'a str);

#[derive(Default)]
pub(super) struct Topology<'a> {
    pub(super) edges: Vec<Edge<'a>>,
    pub(super) vertices: BTreeMap<Node<'a>, Vec<Direction>>,
}

pub(super) struct Edge<'a> {
    pub(super) id: &'a str,
    pub(super) net: &'a str,
    pub(super) layer: i32,
    pub(super) start: Vector2,
    pub(super) end: Vector2,
    pub(super) arc: Option<ArcGeometry>,
}

impl<'a> Edge<'a> {
    pub(super) fn node(&self, point: Vector2) -> Node<'a> {
        ((self.layer, point.x_nm, point.y_nm), self.net)
    }

    pub(super) fn kind(&self) -> &'static str {
        if self.arc.is_some() { "arc" } else { "track" }
    }
}

pub(super) struct Direction {
    pub(super) ux: f64,
    pub(super) uy: f64,
    edge: usize,
}

impl<'a> Topology<'a> {
    pub(super) fn new(tracks: &'a [Track], arcs: &'a [BoardArc]) -> Self {
        let mut graph = Self::default();
        let mut endpoints = BTreeSet::new();
        let key = |layer, net, p: Vector2| (layer, net, p.x_nm, p.y_nm);
        for (layer, net, start, end) in tracks
            .iter()
            .map(|t| (t.layer, t.net.as_ref(), t.start, t.end))
            .chain(
                arcs.iter()
                    .map(|a| (a.layer, a.net.as_ref(), a.start, a.end)),
            )
        {
            if let (Some(a), Some(b)) = (start, end) {
                endpoints.insert(key(layer, net_name(net), a));
                endpoints.insert(key(layer, net_name(net), b));
            }
        }
        for track in tracks {
            let (Some(a), Some(b)) = (track.start, track.end) else {
                continue;
            };
            let net = net_name(track.net.as_ref());
            let start_key = key(track.layer, net, a);
            let end_key = key(track.layer, net, b);
            // Lexicographic order along any straight track is monotonic,
            // including vertical tracks. Keep the original routing direction.
            let candidates = endpoints.range(start_key.min(end_key)..=start_key.max(end_key));
            let mut prev = a;
            let mut visit = |&(_, _, x_nm, y_nm)| {
                let next = Vector2 { x_nm, y_nm };
                if next != prev && on_segment(a, b, next) {
                    graph.add(Edge {
                        id: kiid_str(track.id.as_ref()),
                        net,
                        layer: track.layer,
                        start: prev,
                        end: next,
                        arc: None,
                    });
                    prev = next;
                }
            };
            if start_key <= end_key {
                candidates.for_each(&mut visit);
            } else {
                candidates.rev().for_each(&mut visit);
            }
        }
        for arc in arcs {
            if let (Some(start), Some(end), Some(geom)) = (arc.start, arc.end, arc_geometry(arc)) {
                graph.add(Edge {
                    id: kiid_str(arc.id.as_ref()),
                    net: net_name(arc.net.as_ref()),
                    layer: arc.layer,
                    start,
                    end,
                    arc: Some(geom),
                });
            }
        }
        graph
    }

    fn add(&mut self, item: Edge<'a>) {
        let edge = self.edges.len();
        let (first, last) = if let Some(geom) = &item.arc {
            let Some(tangents) = arc_endpoint_tangents(geom) else {
                return;
            };
            tangents
        } else {
            let dx = item.end.x_nm.saturating_sub(item.start.x_nm) as f64;
            let dy = item.end.y_nm.saturating_sub(item.start.y_nm) as f64;
            let len = dx.hypot(dy);
            ((dx / len, dy / len), (-dx / len, -dy / len))
        };
        for (point, (ux, uy)) in [(item.start, first), (item.end, last)] {
            self.vertices
                .entry(item.node(point))
                .or_default()
                .push(Direction { ux, uy, edge });
        }
        self.edges.push(item);
    }

    /// Visits maximal chains of same-net copper between terminals and
    /// branches. The flag on each edge indicates reverse traversal.
    pub(super) fn visit_chains<'g>(
        &'g self,
        layer: i32,
        mut visit: impl FnMut(&[(&'g Edge<'a>, bool)]),
    ) {
        let mut visited = BTreeSet::new();
        let mut chain = Vec::new();
        // Start at boundaries first. A second pass covers isolated cycles.
        for cycles in [false, true] {
            for (&((l, x_nm, y_nm), _), dirs) in &self.vertices {
                if l != layer || (dirs.len() == 2) != cycles {
                    continue;
                }
                for dir in dirs {
                    let mut index = dir.edge;
                    let mut from = Vector2 { x_nm, y_nm };
                    chain.clear();
                    while let Some(edge) = self.edges.get(index) {
                        if !visited.insert(index) {
                            break;
                        }
                        let reverse = edge.start != from;
                        chain.push((edge, reverse));
                        from = if reverse { edge.start } else { edge.end };
                        let Some([a, b]) = self.vertices.get(&edge.node(from)).map(Vec::as_slice)
                        else {
                            break;
                        };
                        index = if a.edge == index { b.edge } else { a.edge };
                    }
                    if !chain.is_empty() {
                        visit(&chain);
                    }
                }
            }
        }
    }
}

fn net_name(net: Option<&Net>) -> &str {
    net.map_or("", |n| n.name.as_str())
}
