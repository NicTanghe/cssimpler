use cssimpler_core::{CornerRadius, LayoutBox, LinearRgba};

use super::shapes::{
    clip_pixel_bounds, layout_clip, rounded_rect_coverage, transformed_rounded_rect_coverage,
};
use super::transform::{AffineTransform, ClipState, transform_layout_bounds};
use super::{ClipRect, buffer_pixel_index, pack_linear_rgb, set_current_alpha_at, unpack_rgb};

pub(crate) fn draw_backdrop_blur(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    radius: CornerRadius,
    blur_radius: f32,
    clip: ClipRect,
) {
    let kernel_radius = blur_kernel_radius(blur_radius);
    if kernel_radius == 0 {
        return;
    }

    let Some(destination_bounds) = clip.intersect(layout_clip(layout)) else {
        return;
    };
    let Some(snapshot) = blurred_snapshot(
        buffer,
        width,
        height,
        layout_clip(layout).expand(kernel_radius as f32),
        kernel_radius,
    ) else {
        return;
    };
    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(destination_bounds, width, height) else {
        return;
    };

    for y in y0..y1 {
        for x in x0..x1 {
            let coverage = rounded_rect_coverage(layout, radius, destination_bounds, x, y);
            if coverage == 0 {
                continue;
            }
            let Some(color) = snapshot.pixel_at_screen(x, y) else {
                continue;
            };
            blend_backdrop_pixel(buffer, width, height, x, y, color, coverage);
        }
    }
}

pub(crate) fn draw_backdrop_blur_transformed(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    layout: LayoutBox,
    radius: CornerRadius,
    blur_radius: f32,
    matrix: AffineTransform,
    clip_state: &ClipState,
) {
    let kernel_radius = blur_kernel_radius(blur_radius);
    if kernel_radius == 0 {
        return;
    }

    let Some(destination_bounds) = transform_layout_bounds(layout, matrix)
        .and_then(|bounds| bounds.intersect(clip_state.coarse))
    else {
        return;
    };
    let Some(snapshot) = blurred_snapshot(
        buffer,
        width,
        height,
        destination_bounds.expand(kernel_radius as f32),
        kernel_radius,
    ) else {
        return;
    };
    let Some(inverse) = matrix.invert() else {
        return;
    };
    let Some((x0, y0, x1, y1)) = clip_pixel_bounds(destination_bounds, width, height) else {
        return;
    };

    for y in y0..y1 {
        for x in x0..x1 {
            let coverage =
                transformed_rounded_rect_coverage(layout, radius, inverse, clip_state, x, y);
            if coverage == 0 {
                continue;
            }
            let Some(color) = snapshot.pixel_at_screen(x, y) else {
                continue;
            };
            blend_backdrop_pixel(buffer, width, height, x, y, color, coverage);
        }
    }
}

fn blur_kernel_radius(blur_radius: f32) -> usize {
    blur_radius.max(0.0).ceil() as usize
}

#[derive(Clone)]
struct BackdropSnapshot {
    origin_x: i32,
    origin_y: i32,
    width: usize,
    height: usize,
    pixels: Vec<LinearRgba>,
}

impl BackdropSnapshot {
    fn pixel_at_screen(&self, x: i32, y: i32) -> Option<LinearRgba> {
        if x < self.origin_x || y < self.origin_y {
            return None;
        }
        let local_x = (x - self.origin_x) as usize;
        let local_y = (y - self.origin_y) as usize;
        if local_x >= self.width || local_y >= self.height {
            return None;
        }
        Some(self.pixels[local_y * self.width + local_x])
    }
}

fn blurred_snapshot(
    buffer: &[u32],
    width: usize,
    height: usize,
    bounds: ClipRect,
    kernel_radius: usize,
) -> Option<BackdropSnapshot> {
    let (x0, y0, x1, y1) = clip_pixel_bounds(bounds, width, height)?;
    let snapshot_width = (x1 - x0).max(0) as usize;
    let snapshot_height = (y1 - y0).max(0) as usize;
    if snapshot_width == 0 || snapshot_height == 0 {
        return None;
    }

    let mut pixels = Vec::with_capacity(snapshot_width.saturating_mul(snapshot_height));
    for y in y0..y1 {
        let row_start = y as usize * width;
        for x in x0..x1 {
            pixels.push(unpack_rgb(buffer[row_start + x as usize]).to_linear_rgba());
        }
    }

    box_blur(&mut pixels, snapshot_width, snapshot_height, kernel_radius);
    Some(BackdropSnapshot {
        origin_x: x0,
        origin_y: y0,
        width: snapshot_width,
        height: snapshot_height,
        pixels,
    })
}

fn box_blur(pixels: &mut [LinearRgba], width: usize, height: usize, radius: usize) {
    if radius == 0 || width == 0 || height == 0 {
        return;
    }

    let mut prefix = vec![LinearRgba::TRANSPARENT; width.max(height) + 1];
    for row in pixels.chunks_exact_mut(width) {
        blur_line(row, 1, radius, &mut prefix[..=width]);
    }
    for x in 0..width {
        blur_line(&mut pixels[x..], width, radius, &mut prefix[..=height]);
    }
}

fn blur_line(pixels: &mut [LinearRgba], stride: usize, radius: usize, prefix: &mut [LinearRgba]) {
    // Capture the whole line before overwriting it. Only prefix[0] survives between lines.
    let len = prefix.len() - 1;
    for i in 0..len {
        let sum = prefix[i];
        let pixel = pixels[i * stride];
        prefix[i + 1] = LinearRgba {
            r: sum.r + pixel.r,
            g: sum.g + pixel.g,
            b: sum.b + pixel.b,
            a: sum.a + pixel.a,
        };
    }

    let radius = radius.min(len);
    for i in 0..len {
        let start = i.saturating_sub(radius);
        let end = (i + radius + 1).min(len);
        let count = (end - start) as f32;
        let lo = prefix[start];
        let hi = prefix[end];
        pixels[i * stride] = LinearRgba {
            r: (hi.r - lo.r) / count,
            g: (hi.g - lo.g) / count,
            b: (hi.b - lo.b) / count,
            a: (hi.a - lo.a) / count,
        };
    }
}

fn blend_backdrop_pixel(
    buffer: &mut [u32],
    width: usize,
    height: usize,
    x: i32,
    y: i32,
    color: LinearRgba,
    coverage: u8,
) {
    let Some(index) = buffer_pixel_index(width, height, x, y) else {
        return;
    };
    if coverage == 0 {
        return;
    }
    if coverage == u8::MAX {
        buffer[index] = pack_linear_rgb(color);
        set_current_alpha_at(index, u8::MAX);
        return;
    }

    let alpha = coverage as f32 / 255.0;
    let inverse_alpha = 1.0 - alpha;
    let destination = unpack_rgb(buffer[index]).to_linear_rgba();
    buffer[index] = pack_linear_rgb(LinearRgba {
        r: color.r * alpha + destination.r * inverse_alpha,
        g: color.g * alpha + destination.g * inverse_alpha,
        b: color.b * alpha + destination.b * inverse_alpha,
        a: 1.0,
    });
    set_current_alpha_at(index, u8::MAX);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_blur_clips_each_axis_and_preserves_channel_order() {
        let pixel = |v: f32| LinearRgba {
            r: v,
            g: 1.0 - v,
            b: v * 0.5,
            a: 0.75,
        };
        let source = [0.0, 0.25, 0.5, 0.5, 0.75, 1.0].map(pixel);
        let mut pixels = source;
        box_blur(&mut pixels, 3, 2, 0);
        assert_eq!(pixels, source);

        box_blur(&mut pixels, 3, 2, 1);
        assert_eq!(pixels, [0.375, 0.5, 0.625, 0.375, 0.5, 0.625].map(pixel));

        let mut column = source;
        box_blur(&mut column, 1, 6, 8);
        assert_eq!(column, [pixel(0.5); 6]);
    }
}
