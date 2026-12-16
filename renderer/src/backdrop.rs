use cssimpler_core::{CornerRadius, LayoutBox, LinearRgba};

use super::shapes::{
    clip_pixel_bounds, layout_clip, rounded_rect_coverage, rounded_rect_full_coverage_row_span,
    transformed_rounded_rect_coverage,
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
        let (full_start, full_end) =
            rounded_rect_full_coverage_row_span(layout, radius, destination_bounds, y, x0, x1)
                .unwrap_or((x0, x0));
        for x in x0..x1 {
            let coverage = if (full_start..full_end).contains(&x) {
                u8::MAX
            } else {
                rounded_rect_coverage(layout, radius, destination_bounds, x, y)
            };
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

    let mut pixels = vec![LinearRgba::TRANSPARENT; snapshot_width * snapshot_height];
    box_blur(
        &mut pixels,
        snapshot_width,
        snapshot_height,
        kernel_radius,
        |y, row| {
            let start = (y0 as usize + y) * width + x0 as usize;
            for (dst, &src) in row.iter_mut().zip(&buffer[start..start + snapshot_width]) {
                *dst = unpack_rgb(src).to_linear_rgba();
            }
        },
    );
    Some(BackdropSnapshot {
        origin_x: x0,
        origin_y: y0,
        width: snapshot_width,
        height: snapshot_height,
        pixels,
    })
}

fn box_blur(
    pixels: &mut [LinearRgba],
    width: usize,
    height: usize,
    radius: usize,
    prepare_row: impl Fn(usize, &mut [LinearRgba]) + Sync,
) {
    if width == 0 || height == 0 || radius == 0 {
        return;
    }

    // Keep small snapshots serial and limit scratch space for very wide images.
    const MIN_PIXELS_PER_TASK: usize = 32 * 1024;
    const MAX_PREFIX_PIXELS: usize = 8192; // 128 KiB across all horizontal tasks.
    let tasks = (pixels.len() / MIN_PIXELS_PER_TASK)
        .min(MAX_PREFIX_PIXELS / (width + 1))
        .min(height)
        .min(4);
    let tasks = if tasks > 1 {
        tasks.min(super::global_worker_pool().threads.len() + 1)
    } else {
        1
    };
    let mut scratch = vec![LinearRgba::TRANSPARENT; ((width + 1) * tasks).max(height + 1)];
    let rows = height.div_ceil(tasks);
    let horizontal = |first: usize, band: &mut [LinearRgba], prefix: &mut [LinearRgba]| {
        for (offset, row) in band.chunks_exact_mut(width).enumerate() {
            prepare_row(first + offset, row);
            blur_line(row, 1, radius, prefix);
        }
    };

    let parallel = tasks > 1
        && super::global_worker_pool().try_scope(|scope| {
            for (i, (band, prefix)) in pixels
                .chunks_mut(rows * width)
                .zip(scratch.chunks_exact_mut(width + 1))
                .enumerate()
            {
                let horizontal = &horizontal;
                scope.spawn(move || horizontal(i * rows, band, prefix));
            }
        });
    if !parallel {
        horizontal(0, pixels, &mut scratch[..=width]);
    }

    // Columns depend on all row bands. Reuse the first prefix after the join.
    for x in 0..width {
        blur_line(&mut pixels[x..], width, radius, &mut scratch[..=height]);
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
    fn uneven_row_bands_match_serial_blur_even_inside_a_render_task() {
        let (width, height, radius) = (503, 271, 17);
        let prepare = |y: usize, row: &mut [LinearRgba]| {
            for (x, pixel) in row.iter_mut().enumerate() {
                pixel.r = (x % 37) as f32 / 37.0;
                pixel.g = (y % 29) as f32 / 29.0;
                pixel.b = ((x + y) % 17) as f32 / 17.0;
                pixel.a = 1.0;
            }
        };
        let mut expected = vec![LinearRgba::TRANSPARENT; width * height];
        let mut prefix = vec![LinearRgba::TRANSPARENT; width + 1];
        for (y, row) in expected.chunks_exact_mut(width).enumerate() {
            prepare(y, row);
            blur_line(row, 1, radius, &mut prefix);
        }
        for x in 0..width {
            blur_line(&mut expected[x..], width, radius, &mut prefix[..=height]);
        }

        let check = || {
            let mut actual = vec![LinearRgba::TRANSPARENT; width * height];
            box_blur(&mut actual, width, height, radius, prepare);
            assert!(actual == expected);
        };
        check();
        super::super::global_worker_pool().scope(|scope| scope.spawn(check));
    }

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
        box_blur(&mut pixels, 3, 2, 0, |_, _| {});
        assert_eq!(pixels, source);

        box_blur(&mut pixels, 3, 2, 1, |_, _| {});
        assert_eq!(pixels, [0.375, 0.5, 0.625, 0.375, 0.5, 0.625].map(pixel));

        let mut column = source;
        box_blur(&mut column, 1, 6, 8, |_, _| {});
        assert_eq!(column, [pixel(0.5); 6]);
    }
}
