// SPDX-License-Identifier: GPL-3.0-or-later
use anyhow::{Result, ensure};
use smithay::wayland::compositor::Damage;

/// Normalize the Wayland boundary's surface/buffer damage into clipped pixels.
/// The caller accepts only Normal transforms and checks the SHM extent first.
pub(super) fn rectangles(
    damage: &[Damage],
    width: i32,
    height: i32,
    scale: i32,
    full: bool,
) -> Result<Vec<[i32; 4]>> {
    ensure!(scale > 0, "invalid SHM buffer scale {scale}");
    if full {
        return Ok(vec![[0, 0, width, height]]);
    }
    let mut rectangles = Vec::with_capacity(damage.len());
    for damage in damage {
        let (x, y, w, h, factor) = match damage {
            Damage::Surface(r) => (r.loc.x, r.loc.y, r.size.w, r.size.h, i64::from(scale)),
            Damage::Buffer(r) => (r.loc.x, r.loc.y, r.size.w, r.size.h, 1),
        };
        let x0 = (i64::from(x) * factor).clamp(0, i64::from(width));
        let y0 = (i64::from(y) * factor).clamp(0, i64::from(height));
        let x1 = ((i64::from(x) + i64::from(w)) * factor).clamp(0, i64::from(width));
        let y1 = ((i64::from(y) + i64::from(h)) * factor).clamp(0, i64::from(height));
        if x1 > x0 && y1 > y0 {
            rectangles.push([x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32]);
        }
    }
    Ok(rectangles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Rectangle;

    #[test]
    fn damage_coordinates_scale_clip_and_preserve_empty_commits() {
        let damage = [
            Damage::Surface(Rectangle::new((-3, 2).into(), (8, 5).into())),
            Damage::Buffer(Rectangle::new((18, 8).into(), (8, 5).into())),
            Damage::Buffer(Rectangle::new((i32::MAX, 0).into(), (i32::MAX, 1).into())),
        ];
        assert_eq!(
            rectangles(&damage, 20, 12, 2, false).unwrap(),
            [[0, 4, 10, 8], [18, 8, 2, 4]]
        );
        assert!(rectangles(&[], 20, 12, 2, false).unwrap().is_empty());
        assert_eq!(rectangles(&[], 20, 12, 2, true).unwrap(), [[0, 0, 20, 12]]);
        assert!(rectangles(&damage, 20, 12, 0, false).is_err());
    }
}
