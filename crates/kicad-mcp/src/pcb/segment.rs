//! Exact segment predicates for nanometre board geometry.

use std::cmp::Ordering;

use kicad_ipc_proto as proto;
use proto::kiapi::common::types::Vector2;

pub(super) fn on_segment(a: Vector2, b: Vector2, p: Vector2) -> bool {
    (a.x_nm.min(b.x_nm)..=a.x_nm.max(b.x_nm)).contains(&p.x_nm)
        && (a.y_nm.min(b.y_nm)..=a.y_nm.max(b.y_nm)).contains(&p.y_nm)
        && orientation(a, b, p) == Ordering::Equal
}

pub(super) fn intersects(a: Vector2, b: Vector2, c: Vector2, d: Vector2) -> bool {
    let opposite = |p, q, r, s| {
        matches!(
            (orientation(p, q, r), orientation(p, q, s)),
            (Ordering::Less, Ordering::Greater) | (Ordering::Greater, Ordering::Less)
        )
    };
    (opposite(a, b, c, d) && opposite(c, d, a, b))
        || on_segment(a, b, c)
        || on_segment(a, b, d)
        || on_segment(c, d, a)
        || on_segment(c, d, b)
}

fn orientation(a: Vector2, b: Vector2, p: Vector2) -> Ordering {
    // A difference between two i64 coordinates fits in 65 signed bits.
    // Compare products by sign and magnitude to avoid overflowing i128.
    let product = |x: i128, y: i128| (x.signum() * y.signum(), x.unsigned_abs() * y.unsigned_abs());
    let dx = |v: Vector2| i128::from(v.x_nm) - i128::from(a.x_nm);
    let dy = |v: Vector2| i128::from(v.y_nm) - i128::from(a.y_nm);
    let (ls, left) = product(dx(b), dy(p));
    let (rs, right) = product(dy(b), dx(p));
    ls.cmp(&rs).then_with(|| {
        if ls < 0 {
            right.cmp(&left)
        } else {
            left.cmp(&right)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collinearity_is_exact_even_across_the_full_coordinate_range() {
        let point = |x_nm, y_nm| Vector2 { x_nm, y_nm };
        let a = point(i64::MIN, i64::MAX);
        let b = point(i64::MAX, i64::MIN);
        assert!(on_segment(a, b, point(0, -1)));
        assert!(!on_segment(a, b, point(0, 0)));
        assert!(intersects(a, b, point(0, 0), point(0, -2)));
    }
}
