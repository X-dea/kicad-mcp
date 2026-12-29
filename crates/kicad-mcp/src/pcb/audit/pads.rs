//! Pad centers, drilled antipads and KiCad's per-layer copper outlines.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, Result};
use kicad_ipc_client::{Client, geometry};
use kicad_ipc_proto as proto;
use proto::kiapi::{
    board::types::{BoardLayer, Pad, PadType},
    common::types::{DocumentSpecifier, Kiid},
};

use super::{
    planar::{PlanarPolygon, Point, polygon_with_holes_to_planar},
    topology::{Topology, VertexKey},
};
use crate::pcb::pad_copper_layers;

pub(super) struct PadTarget {
    pub(super) id: Kiid,
    pub(super) reference: String,
    pub(super) number: String,
    pub(super) net: String,
    pub(super) center_mm: Point,
    pub(super) layers: Vec<BoardLayer>,
    pub(super) pth_radius_mm: Option<f64>,
    pub(super) shapes: HashMap<BoardLayer, PlanarPolygon>,
}

impl PadTarget {
    pub(super) fn from_pad(pad: Pad, reference: &str, fp_layer: BoardLayer) -> Option<Self> {
        let pos = pad.position?;
        let layers = pad_copper_layers(&pad, fp_layer, None);
        if layers.is_empty() {
            return None;
        }
        let ps = pad.pad_stack.as_ref()?;
        let drilled = ps
            .drill
            .as_ref()
            .and_then(|d| d.diameter)
            .is_some_and(|d| d.x_nm > 0 && d.y_nm > 0);
        let pth_radius_mm = if pad.r#type() == PadType::PtPth && drilled {
            ps.copper_layers
                .iter()
                .filter_map(|l| l.size)
                .map(|sz| sz.x_nm.max(sz.y_nm))
                .max()
                .map(|nm| geometry::nm_to_mm(nm) * 0.5)
        } else {
            None
        };
        Some(Self {
            id: pad.id.unwrap_or_default(),
            reference: reference.to_owned(),
            number: pad.number,
            net: pad.net.map(|n| n.name).unwrap_or_default(),
            center_mm: (geometry::nm_to_mm(pos.x_nm), geometry::nm_to_mm(pos.y_nm)),
            layers,
            pth_radius_mm,
            shapes: HashMap::new(),
        })
    }
}

/// Only unmatched terminals need point-in-pad tests. Batch by layer so a
/// fully centered board requires no pad geometry requests.
pub(super) fn load_terminal_shapes(
    client: &mut Client,
    board: &DocumentSpecifier,
    pads: &mut [PadTarget],
    topology: &Topology<'_>,
    covered: &HashSet<VertexKey>,
) -> Result<()> {
    let terminals: HashSet<_> = topology
        .vertices
        .iter()
        .filter(|((key, _), dirs)| dirs.len() == 1 && !covered.contains(key))
        .map(|(&(key, net), _)| (key.0, net))
        .collect();
    if terminals.is_empty() {
        return Ok(());
    }
    let mut batches = BTreeMap::<BoardLayer, Vec<Kiid>>::new();
    for pad in pads.iter() {
        for &layer in &pad.layers {
            if terminals.contains(&(layer as i32, pad.net.as_str())) {
                batches.entry(layer).or_default().push(pad.id.clone());
            }
        }
    }
    for (layer, ids) in batches {
        let mut shapes = client.pad_shapes(board, &ids, layer)?;
        for pad in pads.iter_mut() {
            if let Some(shape) = shapes.remove(&pad.id.value) {
                let polygon = polygon_with_holes_to_planar(&shape).with_context(|| {
                    format!(
                        "missing copper outline for pad {} on {}",
                        pad.id.value,
                        layer.as_str_name()
                    )
                })?;
                pad.shapes.insert(layer, polygon);
            }
        }
    }
    Ok(())
}
