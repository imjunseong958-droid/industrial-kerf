//! Text burn-ins: Metadata & Timecode Burn-in.

use crate::video::project::EffectInstance;
use kerf_text::{layout, render, Align, ParagraphStyle, TextStyle};

use super::*;
use crate::video::graphics::paint_mask;

/// Draw `text` with its first baseline's cap height centred on `pos` (layer pixels), aligned
/// left/centre/right on `pos.x`, over an optional black box.
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a separate setting of a burn-in: its text, face, place, size, alignment, colour and box"
)]
pub(crate) fn draw_text(
    img: &mut Image,
    text: &str,
    family: &str,
    pos: Vec2,
    px: f32,
    align: u32,
    color: [f32; 4],
    box_alpha: f32,
) {
    if text.is_empty() || !pos.x.is_finite() || !pos.y.is_finite() {
        return;
    }
    let al = match align {
        0 => Align::Left,
        2 => Align::Right,
        _ => Align::Center,
    };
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
            align: al,
            ..Default::default()
        },
    );
    let vm = kerf_text::fonts::face(kerf_text::resolve(family, "Regular").face).metrics(px);
    let (bx, by) = (pos.x as f32, pos.y as f32 + vm.cap_height / 2.0);
    let b = l.bounds;
    if box_alpha > 0.0 {
        let pad = px * 0.25;
        let boxp = kerf_text::Path::rect(
            bx + b[0] - pad,
            by + b[1] - pad,
            bx + b[2] + pad,
            by + b[3] + pad,
        );
        if let Some(bb) = boxp.bounds() {
            let (x0, y0) = (bb.0.floor() as i32, bb.1.floor() as i32);
            let m = kerf_text::raster::fill(
                &boxp,
                (bb.2.ceil() as i32 - x0).max(1) as usize,
                (bb.3.ceil() as i32 - y0).max(1) as usize,
                -x0 as f32,
                -y0 as f32,
            );
            paint_mask(
                img,
                &m,
                x0,
                y0,
                [0.0, 0.0, 0.0, 1.0],
                box_alpha.clamp(0.0, 1.0),
            );
        }
    }
    let (m, x0, y0) = render::rasterize(&l, &render::at(bx, by.round()));
    paint_mask(
        img,
        &m,
        x0,
        y0,
        crate::video::graphics::premul_linear(color),
        1.0,
    );
}

/// The text a Metadata & Timecode Burn-in shows.
pub(crate) fn burnin_text(e: &EffectInstance, cx: &FxCtx) -> String {
    let body = match chv(e, "source") {
        0 => cx.timecode.to_string(),
        1 => cx
            .env
            .map_or_else(|| cx.timecode.to_string(), |env| env.media_timecode()),
        2 => cx.clip_name.to_string(),
        3 => cx
            .env
            .map_or_else(|| cx.clip_name.to_string(), |env| env.file_name()),
        4 => {
            let fps = cx.env.map_or(30.0, |env| env.frame_rate());
            format!("{}", (cx.seconds * fps).round() as i64)
        }
        _ => cx.env.map(|env| env.sequence_name()).unwrap_or_default(),
    };
    let prefix = tv(e, "prefix");
    if prefix.is_empty() {
        body
    } else {
        format!("{prefix} {body}")
    }
}

/// Metadata & Timecode Burn-in: sequence / media timecode, names or frame count in a box.
pub fn metadata_burnin(img: &mut Image, e: &EffectInstance, cx: &FxCtx) {
    let text = burnin_text(e, cx);
    let size = (fv(e, "size", cx) / 100.0 * img.h as f32).max(6.0);
    let (w, h) = (img.w as f64, img.h as f64);
    let margin = (size as f64) * 1.2;
    let (pos, align) = match chv(e, "alignment") {
        0 => (Vec2::new(w / 2.0, h - margin), 1),
        1 => (Vec2::new(margin, h - margin), 0),
        2 => (Vec2::new(w - margin, h - margin), 2),
        3 => (Vec2::new(w / 2.0, margin), 1),
        4 => (Vec2::new(margin, margin), 0),
        5 => (Vec2::new(w - margin, margin), 2),
        _ => (pv(e, "position", cx, img), 1),
    };
    let family = if matches!(chv(e, "source"), 0 | 1 | 4) {
        "JetBrains Mono"
    } else {
        "Inter"
    };
    draw_text(
        img,
        &text,
        family,
        pos,
        size,
        align,
        cv(e, "color", cx),
        fv(e, "opacity", cx) / 100.0,
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors draw_text parameters to build a tight GPU overlay patch"
)]
fn draw_text_patch(
    canvas: (usize, usize),
    text: &str,
    family: &str,
    pos: Vec2,
    px: f32,
    align: u32,
    color: [f32; 4],
    box_alpha: f32,
) -> Option<(Image, i32, i32)> {
    if text.is_empty() || !pos.x.is_finite() || !pos.y.is_finite() {
        return None;
    }
    let al = match align {
        0 => Align::Left,
        2 => Align::Right,
        _ => Align::Center,
    };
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
            align: al,
            ..Default::default()
        },
    );
    let vm = kerf_text::fonts::face(kerf_text::resolve(family, "Regular").face).metrics(px);
    let (bx, by) = (pos.x as f32, pos.y as f32 + vm.cap_height / 2.0);
    let b = l.bounds;
    let box_mask = if box_alpha > 0.0 {
        let pad = px * 0.25;
        let boxp = kerf_text::Path::rect(
            bx + b[0] - pad,
            by + b[1] - pad,
            bx + b[2] + pad,
            by + b[3] + pad,
        );
        boxp.bounds().map(|bb| {
            let (x0, y0) = (bb.0.floor() as i32, bb.1.floor() as i32);
            let m = kerf_text::raster::fill(
                &boxp,
                (bb.2.ceil() as i32 - x0).max(1) as usize,
                (bb.3.ceil() as i32 - y0).max(1) as usize,
                -x0 as f32,
                -y0 as f32,
            );
            (m, x0, y0)
        })
    } else {
        None
    };
    let (tm, tx0, ty0) = render::rasterize(&l, &render::at(bx, by.round()));
    crate::video::graphics::masks_to_patch(
        canvas,
        box_mask
            .as_ref()
            .map(|(m, x, y)| (m, *x, *y, box_alpha.clamp(0.0, 1.0))),
        Some((&tm, tx0, ty0, crate::video::graphics::premul_linear(color))),
    )
}

/// Tight GPU overlay patch for `text.burnin` (`metadata_burnin`), `text.timecode`, or `text.clipname`.
pub fn burnin_gpu_patch(
    size: (usize, usize),
    e: &EffectInstance,
    cx: &FxCtx,
) -> Option<(Image, i32, i32, String)> {
    let (w, h) = size;
    if w == 0 || h == 0 {
        return None;
    }
    let pos_of = |use_def: bool| {
        let raw = e
            .param("position")
            .map(|p| p.vec2_at(cx.t))
            .or_else(|| {
                use_def
                    .then(|| def_value(e, "position").and_then(|v| v.as_vec2()))
                    .flatten()
            })
            .unwrap_or(Vec2::new(f64::NAN, f64::NAN));
        Vec2::new(
            if raw.x.is_nan() {
                w as f64 / 2.0
            } else {
                raw.x * f64::from(cx.px_scale)
            },
            if raw.y.is_nan() {
                h as f64 / 2.0
            } else {
                raw.y * f64::from(cx.px_scale)
            },
        )
    };
    match e.effect.as_str() {
        "timecode" | "clip_name" => {
            let (text, family) = if e.effect == "timecode" {
                (cx.timecode.to_string(), "JetBrains Mono")
            } else {
                (cx.clip_name.to_string(), "Inter")
            };
            let pos = pos_of(false);
            let px = (fv(e, "size", cx) / 100.0 * h as f32 * 0.5).max(6.0);
            let box_alpha = if e.effect == "timecode" {
                (fv(e, "opacity", cx) / 100.0).clamp(0.0, 1.0) * 0.8
            } else {
                0.8
            };
            let (patch, x0, y0) =
                crate::video::graphics::burn_text_patch(size, &text, family, pos, px, box_alpha)?;
            let key = format!(
                "burn|{}|{w}x{h}|{text:?}|{family}|{:x}|{:x}|{:x}|{:x}",
                e.effect,
                pos.x.to_bits(),
                pos.y.to_bits(),
                px.to_bits(),
                box_alpha.to_bits()
            );
            Some((patch, x0, y0, key))
        }
        "metadata_burnin" => {
            let text = burnin_text(e, cx);
            let px = (fv(e, "size", cx) / 100.0 * h as f32).max(6.0);
            let margin = f64::from(px) * 1.2;
            let (pos, align) = match chv(e, "alignment") {
                0 => (Vec2::new(w as f64 / 2.0, h as f64 - margin), 1),
                1 => (Vec2::new(margin, h as f64 - margin), 0),
                2 => (Vec2::new(w as f64 - margin, h as f64 - margin), 2),
                3 => (Vec2::new(w as f64 / 2.0, margin), 1),
                4 => (Vec2::new(margin, margin), 0),
                5 => (Vec2::new(w as f64 - margin, margin), 2),
                _ => (pos_of(true), 1),
            };
            let family = if matches!(chv(e, "source"), 0 | 1 | 4) {
                "JetBrains Mono"
            } else {
                "Inter"
            };
            let color = cv(e, "color", cx);
            let box_alpha = fv(e, "opacity", cx) / 100.0;
            let (patch, x0, y0) =
                draw_text_patch(size, &text, family, pos, px, align, color, box_alpha)?;
            let key = format!(
                "burn|meta|{w}x{h}|{text:?}|{family}|{align}|{:x}|{:x}|{:x}|{:x}|{:x}|{:x}|{:x}|{:x}",
                pos.x.to_bits(),
                pos.y.to_bits(),
                px.to_bits(),
                color[0].to_bits(),
                color[1].to_bits(),
                color[2].to_bits(),
                color[3].to_bits(),
                box_alpha.to_bits()
            );
            Some((patch, x0, y0, key))
        }
        _ => None,
    }
}
