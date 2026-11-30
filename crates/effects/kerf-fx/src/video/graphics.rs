//! Text and vector graphics drawn with `kerf-text`: the Timecode / Clip Name burn-ins and
//! (see below) graphic clips' text and shape layers.

use kerf_color::srgb_to_linear;
use kerf_geom::Vec2;
use kerf_text::{layout, render, Align, Mask, ParagraphStyle, TextStyle};
use rayon::prelude::*;

use kerf_draw::Image;

/// Effect text is metadata-controlled; do not let its measured bounds allocate an unbounded mask.
const MAX_BURN_TEXT_PIXELS: usize = 16 << 20;

fn bounded_raster_size(w: f32, h: f32) -> Option<(usize, usize)> {
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return None;
    }
    let (w, h) = (w.ceil() as usize, h.ceil() as usize);
    (w.checked_mul(h)? <= MAX_BURN_TEXT_PIXELS).then_some((w, h))
}

/// sRGB-encoded straight colour (0..1) → premultiplied linear.
pub fn premul_linear(c: [f32; 4]) -> [f32; 4] {
    let a = c[3].clamp(0.0, 1.0);
    [
        srgb_to_linear(c[0]) * a,
        srgb_to_linear(c[1]) * a,
        srgb_to_linear(c[2]) * a,
        a,
    ]
}

/// Composite `color` (premultiplied linear) through coverage `m` placed at (`x0`, `y0`), scaled by
/// `opacity`, over `img`.
pub fn paint_mask(img: &mut Image, m: &Mask, x0: i32, y0: i32, color: [f32; 4], opacity: f32) {
    if m.w == 0 || m.h == 0 || color[3] <= 0.0 || opacity <= 0.0 {
        return;
    }
    let w = img.w;
    let ys = y0.max(0) as usize..((y0 + m.h as i32).min(img.h as i32)).max(0) as usize;
    if ys.is_empty() {
        return;
    }
    let xs = x0.max(0)..(x0 + m.w as i32).min(w as i32);
    if xs.is_empty() {
        return;
    }
    let rows = &mut img.px[ys.start * w * 4..ys.end * w * 4];
    rows.par_chunks_mut(w * 4)
        .enumerate()
        .for_each(|(ry, row)| {
            let my = (ys.start + ry) as i32 - y0;
            let mrow = &m.a[my as usize * m.w..(my as usize + 1) * m.w];
            for x in xs.clone() {
                let cov = mrow[(x - x0) as usize] * opacity;
                if cov <= 0.0 {
                    continue;
                }
                let p = &mut row[x as usize * 4..x as usize * 4 + 4];
                let k = 1.0 - color[3] * cov;
                for c in 0..4 {
                    p[c] = color[c] * cov + p[c] * k;
                }
            }
        });
}

/// Draw `text` centred on `pos` (layer pixels) at `px` pixels in white over a black box of
/// `box_alpha` (the Timecode and Clip Name effects).
pub fn burn_text(img: &mut Image, text: &str, family: &str, pos: Vec2, px: f32, box_alpha: f32) {
    if text.is_empty() || !pos.x.is_finite() || !pos.y.is_finite() || !px.is_finite() || px <= 0.0 {
        return;
    }
    let st = TextStyle {
        family: family.into(),
        style: "Regular".into(),
        size: px,
        ..Default::default()
    };
    let l = layout(
        text,
        &st,
        &ParagraphStyle {
            align: Align::Center,
            ..Default::default()
        },
    );
    let vm = kerf_text::fonts::face(kerf_text::resolve(family, "Regular").face).metrics(px);
    // centre the cap height on pos
    let (bx, by) = (pos.x as f32, pos.y as f32 + vm.cap_height / 2.0);
    let pad = px * 0.25;
    let b = l.bounds;
    let boxp = kerf_text::Path::rect(
        bx + b[0] - pad,
        by - vm.cap_height - pad,
        bx + b[2] + pad,
        by + vm.descent * 0.6 + pad,
    );
    if let Some(bb) = boxp.bounds() {
        let (x0, y0) = (bb.0.floor() as i32, bb.1.floor() as i32);
        if let Some((w, h)) = bounded_raster_size(bb.2 - x0 as f32, bb.3 - y0 as f32) {
            let m = kerf_text::raster::fill(&boxp, w, h, -x0 as f32, -y0 as f32);
            paint_mask(img, &m, x0, y0, [0.0, 0.0, 0.0, 1.0], box_alpha);
        }
    }
    let bounds = l.bounds;
    if bounded_raster_size(bounds[2] - bounds[0], bounds[3] - bounds[1]).is_none() {
        return;
    }
    let (m, x0, y0) = render::rasterize(&l, &render::at(bx, by.round()));
    paint_mask(img, &m, x0, y0, [1.0, 1.0, 1.0, 1.0], 1.0);
}

/// Composite an optional box mask and a foreground text mask into the tightest premultiplied
/// linear [`Image`] clipped to `canvas`, returning `(patch, x0, y0)` for direct GPU overlay
/// compositing (`(text over box) over dst == text over (box over dst)` by associativity).
pub(crate) fn masks_to_patch(
    canvas: (usize, usize),
    box_mask: Option<(&Mask, i32, i32, f32)>,
    text_mask: Option<(&Mask, i32, i32, [f32; 4])>,
) -> Option<(Image, i32, i32)> {
    let (cw, ch) = (canvas.0 as i32, canvas.1 as i32);
    if cw <= 0 || ch <= 0 {
        return None;
    }
    let mut x0 = cw;
    let mut y0 = ch;
    let mut x1 = 0i32;
    let mut y1 = 0i32;
    let mut include = |m: &Mask, mx: i32, my: i32| {
        if m.w == 0 || m.h == 0 {
            return;
        }
        let cx0 = mx.max(0);
        let cy0 = my.max(0);
        let cx1 = (mx + m.w as i32).min(cw);
        let cy1 = (my + m.h as i32).min(ch);
        if cx1 > cx0 && cy1 > cy0 {
            x0 = x0.min(cx0);
            y0 = y0.min(cy0);
            x1 = x1.max(cx1);
            y1 = y1.max(cy1);
        }
    };
    if let Some((m, mx, my, alpha)) = box_mask
        && alpha > 0.0
    {
        include(m, mx, my);
    }
    if let Some((m, mx, my, color)) = text_mask
        && color[3] > 0.0
    {
        include(m, mx, my);
    }
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let mut patch = Image::new((x1 - x0) as usize, (y1 - y0) as usize);
    if let Some((m, mx, my, alpha)) = box_mask
        && alpha > 0.0
    {
        paint_mask(&mut patch, m, mx - x0, my - y0, [0.0, 0.0, 0.0, 1.0], alpha);
    }
    if let Some((m, mx, my, color)) = text_mask
        && color[3] > 0.0
    {
        paint_mask(&mut patch, m, mx - x0, my - y0, color, 1.0);
    }
    Some((patch, x0, y0))
}

/// Tight premultiplied patch equivalent of [`burn_text`] for GPU compositing.
pub fn burn_text_patch(
    canvas: (usize, usize),
    text: &str,
    family: &str,
    pos: Vec2,
    px: f32,
    box_alpha: f32,
) -> Option<(Image, i32, i32)> {
    if text.is_empty() || !pos.x.is_finite() || !pos.y.is_finite() || !px.is_finite() || px <= 0.0 {
        return None;
    }
    let st = TextStyle {
        family: family.into(),
        style: "Regular".into(),
        size: px,
        ..Default::default()
    };
    let l = layout(
        text,
        &st,
        &ParagraphStyle {
            align: Align::Center,
            ..Default::default()
        },
    );
    let vm = kerf_text::fonts::face(kerf_text::resolve(family, "Regular").face).metrics(px);
    let (bx, by) = (pos.x as f32, pos.y as f32 + vm.cap_height / 2.0);
    let pad = px * 0.25;
    let b = l.bounds;
    let boxp = kerf_text::Path::rect(
        bx + b[0] - pad,
        by - vm.cap_height - pad,
        bx + b[2] + pad,
        by + vm.descent * 0.6 + pad,
    );
    let box_mask = boxp.bounds().and_then(|bb| {
        let (x0, y0) = (bb.0.floor() as i32, bb.1.floor() as i32);
        let (w, h) = bounded_raster_size(bb.2 - x0 as f32, bb.3 - y0 as f32)?;
        let m = kerf_text::raster::fill(&boxp, w, h, -x0 as f32, -y0 as f32);
        Some((m, x0, y0))
    });
    let text_mask = bounded_raster_size(b[2] - b[0], b[3] - b[1]).map(|_| {
        let (m, x0, y0) = render::rasterize(&l, &render::at(bx, by.round()));
        (m, x0, y0)
    });
    masks_to_patch(
        canvas,
        box_mask.as_ref().map(|(m, x, y)| (m, *x, *y, box_alpha)),
        text_mask
            .as_ref()
            .map(|(m, x, y)| (m, *x, *y, [1.0, 1.0, 1.0, 1.0])),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burn_in_raster_budget_rejects_huge_and_non_finite_bounds() {
        assert_eq!(bounded_raster_size(4096.0, 4096.0), Some((4096, 4096)));
        assert_eq!(bounded_raster_size(4097.0, 4096.0), None);
        assert_eq!(bounded_raster_size(f32::INFINITY, 1.0), None);
    }
}
