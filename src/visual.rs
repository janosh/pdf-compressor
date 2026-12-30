//! Decides whether a recompressed image still looks like the original. Three checks run in a
//! perceptual color space (CIELAB) at two zoom levels, each judged by its worst small tile so
//! that one damaged spot can't hide in an average.

use rayon::prelude::*;

use crate::images::Pixels;

pub struct Limits {
    /// Least structural similarity where the image has detail (blur, halos, lost lines).
    detail: f32,
    /// Largest color or brightness shift, about 1 is just noticeable.
    color: f32,
    /// Most texture added where the original is smooth (JPEG blocks, banding), in % lightness.
    smooth: f32,
}

pub const STRICT: Limits = Limits {
    detail: 0.95,
    color: 1.0,
    smooth: 0.25,
};
pub const RELAXED: Limits = Limits {
    detail: 0.90,
    color: 1.6,
    smooth: 0.35,
};
pub const ROUGH: Limits = Limits {
    detail: 0.75,
    color: 3.0,
    smooth: 0.7,
};
pub const ROUGHEST: Limits = Limits {
    detail: 0.55,
    color: 5.0,
    smooth: 1.2,
};

/// How much lower `detail` may be in color than in lightness.
const COLOR_SLACK: f32 = 0.2;

const TILE: usize = 48;

impl Limits {
    /// Lowering the resolution always loses some detail when zoomed in.
    pub fn for_resizing(&self) -> Self {
        Self {
            detail: self.detail - 0.1,
            ..*self
        }
    }
}

/// One channel of an image.
#[derive(Clone)]
struct Plane {
    width: usize,
    height: usize,
    data: Vec<f32>,
}

/// Lightness (0-100) and the two color axes.
type Lab = [Plane; 3];

/// Compares images of the same size and channel count.
pub fn looks_same(before: &Pixels, after: &Pixels, limits: &Limits) -> bool {
    // in bands of a few tiles, to stop at the first damaged one and to save memory
    let band = 4 * TILE * before.width * before.channels;
    let bands = before
        .data
        .par_chunks(band)
        .zip(after.data.par_chunks(band));
    bands.all(|bands| {
        let (before, after) = (
            to_lab(bands.0, before.width, before.channels),
            to_lab(bands.1, after.width, after.channels),
        );
        tiles_look_same(&before, &after, TILE, limits)
            && tiles_look_same(&halved(&before), &halved(&after), TILE / 2, limits)
    })
}

fn to_lab(pixels: &[u8], width: usize, channels: usize) -> Lab {
    let height = pixels.len() / channels / width;
    let linear: [f32; 256] = std::array::from_fn(|value| {
        let value = value as f32 / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    });
    let curve = |t: f32| {
        if t > 0.008_856 {
            t.cbrt()
        } else {
            7.787 * t + 16.0 / 116.0
        }
    };
    let mut lab = [(); 3].map(|()| Vec::with_capacity(width * height));
    for pixel in pixels.chunks_exact(channels) {
        // CMYK without its ink profile is approximate, but differences keep their size
        let paper =
            |ink: u8, black: u8| (u16::from(255 - ink) * u16::from(255 - black) / 255) as u8;
        let [red, green, blue] = match *pixel {
            [red, green, blue] => [red, green, blue],
            [cyan, magenta, yellow, black] => [cyan, magenta, yellow].map(|ink| paper(ink, black)),
            _ => [pixel[0]; 3],
        }
        .map(|value| linear[usize::from(value)]);
        let x = curve((0.4124 * red + 0.3576 * green + 0.1805 * blue) / 0.9505);
        let y = curve(0.2126 * red + 0.7152 * green + 0.0722 * blue);
        let z = curve((0.0193 * red + 0.1192 * green + 0.9505 * blue) / 1.089);
        lab[0].push(116.0 * y - 16.0);
        lab[1].push(500.0 * (x - y));
        lab[2].push(200.0 * (y - z));
    }
    lab.map(|data| Plane {
        width,
        height,
        data,
    })
}

fn halved(lab: &Lab) -> Lab {
    lab.each_ref().map(|plane| {
        let (width, height) = (plane.width.div_ceil(2), plane.height.div_ceil(2));
        let at = |x: usize, y: usize| {
            plane.data[y.min(plane.height - 1) * plane.width + x.min(plane.width - 1)]
        };
        let pixel = |idx: usize| {
            let (x, y) = (idx % width * 2, idx / width * 2);
            (at(x, y) + at(x + 1, y) + at(x, y + 1) + at(x + 1, y + 1)) / 4.0
        };
        Plane {
            width,
            height,
            data: (0..width * height).map(pixel).collect(),
        }
    })
}

impl Plane {
    fn with(&self, value: impl Fn(usize) -> f32) -> Self {
        let data = (0..self.data.len()).map(value).collect();
        Self { data, ..*self }
    }

    // Mean over 7 x 7 pixels, cut off at the borders.
    fn blurred(&self) -> Self {
        self.blurred_rows().transposed().blurred_rows().transposed()
    }

    fn blurred_rows(&self) -> Self {
        const RADIUS: usize = 3;
        let mut data = Vec::with_capacity(self.data.len());
        for row in self.data.chunks_exact(self.width) {
            // f64 so that errors don't build up along the row
            let mut sum: f64 = row.iter().take(RADIUS).map(|&value| f64::from(value)).sum();
            for x in 0..row.len() {
                if let Some(&value) = row.get(x + RADIUS) {
                    sum += f64::from(value);
                }
                if x > RADIUS {
                    sum -= f64::from(row[x - RADIUS - 1]);
                }
                let count = (x + RADIUS + 1).min(row.len()) - x.saturating_sub(RADIUS);
                data.push((sum / count as f64) as f32);
            }
        }
        Self { data, ..*self }
    }

    fn transposed(&self) -> Self {
        let mut data = Vec::with_capacity(self.data.len());
        for x in 0..self.width {
            data.extend((0..self.height).map(|y| self.data[y * self.width + x]));
        }
        Self {
            width: self.height,
            height: self.width,
            data,
        }
    }

    // Mean `value` of each tile, over the pixels that have one. Tiles where at most `min_share`
    // of them do are skipped.
    fn tile_means(
        &self,
        tile: usize,
        min_share: f32,
        value: impl Fn(usize) -> Option<f32>,
    ) -> impl Iterator<Item = f32> {
        let n_cols = self.width.div_ceil(tile);
        let mut tiles = vec![(0.0, 0.0, 0.0); n_cols * self.height.div_ceil(tile)];
        for idx in 0..self.data.len() {
            let (sum, count, size) =
                &mut tiles[idx / self.width / tile * n_cols + idx % self.width / tile];
            *size += 1.0;
            if let Some(value) = value(idx) {
                *sum += value;
                *count += 1.0;
            }
        }
        let kept = tiles.into_iter();
        let kept = kept.filter(move |(_, count, size)| *count > min_share * size);
        kept.map(|(sum, count, _)| sum / count)
    }
}

fn tiles_look_same(before: &Lab, after: &Lab, tile: usize, limits: &Limits) -> bool {
    let (means, new_means) = (
        before.each_ref().map(Plane::blurred),
        after.each_ref().map(Plane::blurred),
    );
    let light = &before[0];
    let shift = |idx: usize| {
        let [_, a, b] = means.each_ref().map(|mean| mean.data[idx]);
        let change = |axis: usize| new_means[axis].data[idx] - means[axis].data[idx];
        // the eye tolerates larger shifts in saturated colors (CIE94)
        let tolerance = 1.0 + 0.045 * a.hypot(b);
        Some((change(1).hypot(change(2)) / tolerance).hypot(change(0)))
    };
    let mut shifts = light.tile_means(tile / 2, 0.0, shift);
    if shifts.any(|shift| shift > limits.color) {
        return false;
    }

    let texture = light.with(|idx| light.data[idx] - means[0].data[idx]);
    let roughness = texture.with(|idx| texture.data[idx].abs()).blurred();
    let added = |idx: usize| {
        let rough = roughness.data[idx];
        let new_texture = after[0].data[idx] - new_means[0].data[idx];
        // fine texture hides small errors next to it
        let visible = (new_texture - texture.data[idx]).abs() / (1.0 + 3.0 * rough);
        (rough < 1.0).then_some(visible)
    };
    let mut added = light.tile_means(tile / 2, 0.5, added);
    if added.any(|added| added > limits.smooth) {
        return false;
    }

    // structural similarity (SSIM) of lightness and both color axes
    (0..3).all(|axis| {
        let (before, after) = (&before[axis], &after[axis]);
        let (mean, new_mean) = (&means[axis].data, &new_means[axis].data);
        let product_mean = |a: &Plane, b: &Plane| a.with(|idx| a.data[idx] * b.data[idx]).blurred();
        let square = product_mean(before, before);
        let new_square = product_mean(after, after);
        let product = product_mean(before, after);
        let similarity = |idx: usize| {
            let (mean, new_mean) = (mean[idx], new_mean[idx]);
            let variance = square.data[idx] - mean * mean;
            let new_variance = new_square.data[idx] - new_mean * new_mean;
            let covariance = product.data[idx] - mean * new_mean;
            let similarity = (2.0 * covariance + 9.0) / (variance + new_variance + 9.0);
            (variance.max(new_variance) > 4.0).then_some(similarity)
        };
        // the eye sees less detail in color than in lightness
        let least = limits.detail - if axis == 0 { 0.0 } else { COLOR_SLACK };
        let mut similarities = before.tile_means(tile, 0.02, similarity);
        similarities.all(|similarity| similarity >= least)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIDE: usize = 384;

    // Top half a smooth gradient, bottom half colored shapes and thin lines on white.
    fn picture() -> Pixels {
        let pixel = |idx: usize| {
            let (x, y) = (idx % SIDE, idx / SIDE);
            if y < SIDE / 2 {
                return [90 + x / 4, 120 + x / 6, 200 - y / 4].map(|value| value as u8);
            }
            match (x / 12 % 4, y / 8 % 3) {
                (0, 0) => [200, 30, 40],
                (2, 1) => [20, 60, 180],
                _ if x % 31 == 0 => [0; 3],
                _ => [255; 3],
            }
        };
        let data = (0..SIDE * SIDE).flat_map(pixel).collect();
        Pixels {
            width: SIDE,
            height: SIDE,
            channels: 3,
            data,
        }
    }

    // `change` gets x, y and the pixel.
    fn changed(before: &Pixels, change: impl Fn(usize, usize, [u8; 3]) -> [u8; 3]) -> Pixels {
        let mut after = before.clone();
        for (idx, pixel) in after.data.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            *pixel = change(idx % SIDE, idx / SIDE, *pixel);
        }
        after
    }

    fn verdict(limits: &Limits, change: impl Fn(usize, usize, [u8; 3]) -> [u8; 3]) -> bool {
        looks_same(&picture(), &changed(&picture(), change), limits)
    }

    #[test]
    fn invisible_changes_pass_and_visible_damage_fails() {
        let gray = |[red, green, blue]: [u8; 3]| {
            [((u16::from(red) + u16::from(green) + u16::from(blue)) / 3) as u8; 3]
        };
        let spot = |x: usize, y: usize| (100..140).contains(&x) && (250..290).contains(&y);
        for limits in [&STRICT, &RELAXED] {
            assert!(verdict(limits, |_, _, pixel| pixel));
            assert!(verdict(limits, |x, y, pixel| {
                pixel.map(|value| value.saturating_add(((x * 7 + y * 13) % 2) as u8))
            }));
            let warmer = |_, _, [red, green, blue]: [u8; 3]| [red, green, blue / 8 * 7];
            assert!(!verdict(limits, warmer), "color cast");
            assert!(!verdict(limits, |_, _, pixel| gray(pixel)), "colors lost");
            assert!(
                !verdict(limits, |_, _, pixel| pixel.map(|value| value / 16 * 16)),
                "banding"
            );
            // one damaged spot of 1% of the area must not drown in the rest
            assert!(
                !verdict(limits, |x, y, pixel| if spot(x, y) {
                    [255; 3]
                } else {
                    pixel
                }),
                "erased spot"
            );
            assert!(
                !verdict(limits, |x, y, pixel| if spot(x, y) {
                    gray(pixel)
                } else {
                    pixel
                }),
                "gray spot"
            );
            let blocks = |x: usize, y: usize, pixel: [u8; 3]| {
                let edge = y < SIDE / 2 && (x.is_multiple_of(8) || y.is_multiple_of(8));
                pixel.map(|value| value.saturating_sub(if edge { 4 } else { 0 }))
            };
            assert!(!verdict(limits, blocks), "JPEG block edges");
            // same mean lightness and color, so only the lost lines give it away. The second
            // pair is equally light, so its lines differ only in color.
            for [even, odd, mean] in [
                [[120; 3], [150; 3], [135; 3]],
                [[150; 3], [225, 121, 95], [192, 137, 122]],
            ] {
                let stripes = |_, y: usize, _| if (y / 2).is_multiple_of(2) { even } else { odd };
                let lines = changed(&picture(), stripes);
                let blurred = changed(&lines, |x, y, pixel| if spot(x, y) { mean } else { pixel });
                assert!(!looks_same(&lines, &blurred, limits), "lost lines");
            }
        }
    }

    #[test]
    fn blurring_adds_up_to_the_mean() {
        let plane = Plane {
            width: 9,
            height: 1,
            data: (0..9).map(|x| x as f32).collect(),
        };
        // cut off at the borders: the first covers 0..=3, the last 5..=8
        let expected = [1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 5.5, 6.0, 6.5];
        assert_eq!(plane.blurred().data, expected);
    }
}
