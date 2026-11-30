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

/// Keep transport metadata bounded by coalescing only within local grid cells.
/// Damage is a conservative coverage region, so these envelopes remain valid.
pub(super) fn bounded(rectangles: Vec<[i32; 4]>, width: i32, height: i32) -> Vec<[i32; 4]> {
    let full = [0, 0, width, height];
    if rectangles.contains(&full) {
        return vec![full];
    }
    let packed_pixels: i64 = rectangles
        .iter()
        .map(|r| i64::from(r[2]) * i64::from(r[3]))
        .sum();
    if rectangles.len() <= 256 && packed_pixels <= i64::from(width) * i64::from(height) {
        return rectangles;
    }
    let tile_width = (width + 15) / 16;
    let tile_height = (height + 15) / 16;
    let mut tiles: [Option<[i32; 4]>; 256] = [None; 256];
    for [x, y, w, h] in rectangles {
        for row in y / tile_height..=(y + h - 1) / tile_height {
            for col in x / tile_width..=(x + w - 1) / tile_width {
                let x0 = x.max(col * tile_width);
                let y0 = y.max(row * tile_height);
                let x1 = (x + w).min((col + 1) * tile_width);
                let y1 = (y + h).min((row + 1) * tile_height);
                let tile = &mut tiles[(row * 16 + col) as usize];
                *tile = Some(match *tile {
                    Some([a, b, c, d]) => [a.min(x0), b.min(y0), c.max(x1), d.max(y1)],
                    None => [x0, y0, x1, y1],
                });
            }
        }
    }
    tiles
        .into_iter()
        .flatten()
        .map(|[x0, y0, x1, y1]| [x0, y0, x1 - x0, y1 - y0])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Rectangle;

    #[test]
    fn fragmented_damage_stays_bounded_local_and_covers_every_damaged_pixel() {
        let damage: Vec<_> = (0..300).map(|i| [i % 20 * 4, i / 20 * 4, 1, 1]).collect();
        let compact = bounded(damage.clone(), 256, 256);
        assert!(compact.len() <= 256);
        assert!(compact.iter().all(|[_, _, w, h]| *w <= 16 && *h <= 16));
        for [x, y, _, _] in damage {
            assert!(
                compact
                    .iter()
                    .any(|[a, b, w, h]| x >= *a && x < a + w && y >= *b && y < b + h)
            );
        }
        assert!(bounded(Vec::new(), 256, 256).is_empty());
    }

    #[test]
    fn repeated_overlap_never_packs_more_than_the_full_buffer() {
        let size = 512;
        let damage = vec![[0, 0, 511, 512]; 255];
        let bounded_damage = bounded(damage, size, size);
        let pixels: i32 = bounded_damage.iter().map(|r| r[2] * r[3]).sum();
        assert_eq!(pixels, 511 * 512);
        assert_eq!(
            bounded(vec![[1, 1, 2, 2], [0, 0, size, size]], size, size),
            [[0, 0, size, size]]
        );
    }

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
