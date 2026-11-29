//! Exact nanometre/millimetre conversions, KiCad coordinate transforms, and
//! footprint move/rotate helpers.
//!
//! KiCad IPC messages represent lengths and coordinates as 64-bit integer
//! nanometres (`i64`) in a Y-down screen coordinate frame, while angles are
//! stored in degrees (`f64`, counter-clockwise on screen). All helpers here use
//! `round()` (or exact integer arithmetic for quarter turns) and saturating
//! integer operations to avoid `1 nm` truncation drift and integer overflow
//! panics.

use kicad_ipc_proto as proto;
use proto::kiapi::{
    common::types::{Distance, Vector2},
    schematic::types::{
        SchematicPinOrientation, SchematicSymbolOrientation, SchematicSymbolTransform,
    },
};

use crate::{Error, Result};

mod footprint;

pub use footprint::{rotate_footprint, translate_footprint};

/// Nanometres per millimetre (`1e6`).
pub const NM_PER_MM: f64 = 1_000_000.0;

/// Maximum safe `f64` nanometre magnitude that converts cleanly to `i64`.
const MAX_SAFE_NM_F64: f64 = 9.0e15;

/// Converts millimetres (`f64`) to rounded integer nanometres (`i64`).
pub fn mm_to_nm(mm: f64) -> Result<i64> {
    if !mm.is_finite() {
        return Err(Error::InvalidArgument(format!(
            "coordinate must be finite, got {mm}"
        )));
    }
    let scaled = (mm * NM_PER_MM).round();
    if scaled.abs() > MAX_SAFE_NM_F64 {
        return Err(Error::InvalidArgument(format!(
            "coordinate {mm} mm overflows nanometre range"
        )));
    }
    Ok(scaled as i64)
}

/// Converts integer nanometres (`i64`) to millimetres (`f64`).
pub fn nm_to_mm(nm: i64) -> f64 {
    nm as f64 / NM_PER_MM
}

/// Rounds a millimetre value to 6 decimal places (1 nm precision), normalizing
/// `-0.0` to `0.0`.
pub fn round_mm(mm: f64) -> f64 {
    let rounded = (mm * NM_PER_MM).round() / NM_PER_MM;
    if rounded == 0.0 { 0.0 } else { rounded }
}

/// Constructs a KiCad [`Vector2`] from millimetre coordinates.
pub fn vector2_mm(x_mm: f64, y_mm: f64) -> Result<Vector2> {
    Ok(Vector2 {
        x_nm: mm_to_nm(x_mm)?,
        y_nm: mm_to_nm(y_mm)?,
    })
}

/// Constructs a KiCad [`Distance`] from millimetres.
pub fn distance_mm(mm: f64) -> Result<Distance> {
    Ok(Distance {
        value_nm: mm_to_nm(mm)?,
    })
}

/// Normalizes a finite angle in degrees into `(-180.0, 180.0]`, matching
/// KiCad's `EDA_ANGLE::Normalize180`.
///
/// Fails closed with [`Error::InvalidArgument`] if `degrees` is non-finite.
pub(crate) fn normalize_angle_180(degrees: f64) -> Result<f64> {
    if !degrees.is_finite() {
        return Err(Error::InvalidArgument(format!(
            "angle in degrees must be finite, got {degrees}"
        )));
    }
    let mut angle = degrees % 360.0;
    if angle <= -180.0 {
        angle += 360.0;
    } else if angle > 180.0 {
        angle -= 360.0;
    }
    Ok(if angle == 0.0 { 0.0 } else { angle })
}

/// Normalizes a finite angle in degrees into `[0.0, 360.0)`.
///
/// Fails closed with [`Error::InvalidArgument`] if `degrees` is non-finite.
pub(crate) fn normalize_angle_360(degrees: f64) -> Result<f64> {
    if !degrees.is_finite() {
        return Err(Error::InvalidArgument(format!(
            "angle in degrees must be finite, got {degrees}"
        )));
    }
    let mut angle = degrees % 360.0;
    if angle < 0.0 {
        angle += 360.0;
    }
    Ok(if angle == 0.0 || angle >= 360.0 {
        0.0
    } else {
        angle
    })
}

/// Rotates `point` around `center` by `delta_degrees` using KiCad's Y-down
/// screen convention and `round()` (or exact integer arithmetic for multiples
/// of 90 degrees).
///
/// Fails closed with [`Error::InvalidArgument`] if `delta_degrees` is
/// non-finite.
pub(crate) fn rotate_point(
    point: &Vector2,
    delta_degrees: f64,
    center: &Vector2,
) -> Result<Vector2> {
    let norm = normalize_angle_360(delta_degrees)?;
    let dx = i128::from(point.x_nm).saturating_sub(i128::from(center.x_nm));
    let dy = i128::from(point.y_nm).saturating_sub(i128::from(center.y_nm));
    let (rx, ry) = if norm < 1e-9 || (360.0 - norm) < 1e-9 {
        (dx, dy)
    } else if (norm - 90.0).abs() < 1e-9 {
        (dy, dx.saturating_neg())
    } else if (norm - 180.0).abs() < 1e-9 {
        (dx.saturating_neg(), dy.saturating_neg())
    } else if (norm - 270.0).abs() < 1e-9 {
        (dy.saturating_neg(), dx)
    } else {
        let rad = norm.to_radians();
        let (sin_a, cos_a) = rad.sin_cos();
        let fx = dx as f64;
        let fy = dy as f64;
        (
            (fy * sin_a + fx * cos_a).round() as i128,
            (fy * cos_a - fx * sin_a).round() as i128,
        )
    };
    let x_nm = i128::from(center.x_nm)
        .saturating_add(rx)
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    let y_nm = i128::from(center.y_nm)
        .saturating_add(ry)
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    Ok(Vector2 { x_nm, y_nm })
}

/// Maps a multiple-of-90 angle in degrees to [`SchematicSymbolOrientation`].
pub fn schematic_orientation_from_deg(angle_deg: f64) -> Result<SchematicSymbolOrientation> {
    let norm = normalize_angle_360(angle_deg)?;
    if norm < 1e-6 || (360.0 - norm) < 1e-6 {
        Ok(SchematicSymbolOrientation::Sso0)
    } else if (norm - 90.0).abs() < 1e-6 {
        Ok(SchematicSymbolOrientation::Sso90)
    } else if (norm - 180.0).abs() < 1e-6 {
        Ok(SchematicSymbolOrientation::Sso180)
    } else if (norm - 270.0).abs() < 1e-6 {
        Ok(SchematicSymbolOrientation::Sso270)
    } else {
        Err(Error::InvalidArgument(
            "schematic symbol angle_deg must be a multiple of 90 (0, 90, 180, 270)".into(),
        ))
    }
}

/// Computes the absolute sheet-level `(x_mm, y_mm)` coordinates of a symbol pin
/// from the symbol's origin and transformed local pin offset.
pub fn transform_schematic_pin(
    origin: &Vector2,
    transform: &SchematicSymbolTransform,
    local: &Vector2,
) -> (f64, f64) {
    let (rx, ry) =
        transform_schematic_offset(transform, i128::from(local.x_nm), i128::from(local.y_nm));
    let abs_x = i128::from(origin.x_nm).saturating_add(rx);
    let abs_y = i128::from(origin.y_nm).saturating_add(ry);
    (
        round_mm(abs_x as f64 / NM_PER_MM),
        round_mm(abs_y as f64 / NM_PER_MM),
    )
}

/// Computes the sheet-level orientation of a schematic pin after applying the
/// symbol's rotation and sheet-axis mirrors.
pub fn transform_schematic_pin_orientation(
    orientation: SchematicPinOrientation,
    transform: &SchematicSymbolTransform,
) -> SchematicPinOrientation {
    use SchematicPinOrientation::*;
    let (dx, dy) = match orientation {
        SpoRight => (1, 0),
        SpoLeft => (-1, 0),
        SpoUp => (0, -1),
        SpoDown => (0, 1),
        SpoUnknown => return SpoUnknown,
    };
    match transform_schematic_offset(transform, dx, dy) {
        (1, 0) => SpoRight,
        (-1, 0) => SpoLeft,
        (0, -1) => SpoUp,
        (0, 1) => SpoDown,
        _ => SpoUnknown,
    }
}

fn transform_schematic_offset(
    transform: &SchematicSymbolTransform,
    x: i128,
    y: i128,
) -> (i128, i128) {
    let (mut x, mut y) = match transform.orientation() {
        SchematicSymbolOrientation::Sso90 => (y, x.saturating_neg()),
        SchematicSymbolOrientation::Sso180 => (x.saturating_neg(), y.saturating_neg()),
        SchematicSymbolOrientation::Sso270 => (y.saturating_neg(), x),
        _ => (x, y),
    };
    // KiCad mirrors around the sheet axes after applying the symbol rotation.
    if transform.mirror_y {
        x = x.saturating_neg();
    }
    if transform.mirror_x {
        y = y.saturating_neg();
    }
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mm_to_nm_rounds_cleanly_and_rejects_non_finite_values() {
        assert_eq!(mm_to_nm(1.27).expect("1.27mm"), 1_270_000);
        assert_eq!(mm_to_nm(-25.4).expect("-25.4mm"), -25_400_000);
        assert!(mm_to_nm(f64::NAN).is_err());
        assert!(mm_to_nm(f64::INFINITY).is_err());
    }

    #[test]
    fn angle_helpers_fail_closed_on_non_finite_and_non_orthogonal_inputs() {
        assert!(normalize_angle_180(f64::NAN).is_err());
        assert!(normalize_angle_180(f64::INFINITY).is_err());
        assert!(normalize_angle_360(f64::NEG_INFINITY).is_err());
        let origin = Vector2::default();
        assert!(rotate_point(&origin, f64::NAN, &origin).is_err());
        assert!(rotate_point(&origin, f64::INFINITY, &origin).is_err());
        assert!(schematic_orientation_from_deg(f64::NAN).is_err());
        assert!(schematic_orientation_from_deg(45.0).is_err());
        assert_eq!(
            schematic_orientation_from_deg(-90.0).expect("-90 deg"),
            SchematicSymbolOrientation::Sso270
        );
    }

    #[test]
    fn rotate_point_avoids_one_nanometre_truncation_on_half_turn() {
        let pt = Vector2 {
            x_nm: 54_025_000,
            y_nm: 73_500_000,
        };
        let center = Vector2 {
            x_nm: 57_000_000,
            y_nm: 75_500_000,
        };
        let rotated = rotate_point(&pt, 180.0, &center).expect("rotate 180");
        assert_eq!(rotated.x_nm, 59_975_000);
        assert_eq!(rotated.y_nm, 77_500_000);
    }

    #[test]
    fn schematic_pin_position_and_direction_use_sheet_axes_after_rotation() {
        let transform = SchematicSymbolTransform {
            mirror_x: true,
            orientation: SchematicSymbolOrientation::Sso90 as i32,
            ..Default::default()
        };
        let pos = transform_schematic_pin(
            &Vector2 {
                x_nm: 9_000_000,
                y_nm: 7_000_000,
            },
            &transform,
            &Vector2 {
                x_nm: 1_270_001,
                y_nm: 2_540_001,
            },
        );
        assert_eq!(pos, (11.540001, 8.270001));
        assert_eq!(
            transform_schematic_pin_orientation(SchematicPinOrientation::SpoDown, &transform),
            SchematicPinOrientation::SpoRight
        );
        assert_eq!(
            transform_schematic_pin_orientation(SchematicPinOrientation::SpoRight, &transform),
            SchematicPinOrientation::SpoDown
        );
    }
}
