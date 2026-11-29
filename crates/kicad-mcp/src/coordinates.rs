//! Millimetre coordinates shared by schematic and PCB tool requests.

use kicad_ipc_client::geometry;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// 2D point in millimetres (`+X` right, `+Y` down).
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PointMm {
    /// X coordinate in mm.
    pub(crate) x_mm: f64,
    /// Y coordinate in mm.
    pub(crate) y_mm: f64,
}

/// Converts integer nanometres to millimetres rounded to 1 nm precision.
pub(crate) fn rounded_mm(nm: i64) -> f64 {
    geometry::round_mm(geometry::nm_to_mm(nm))
}
