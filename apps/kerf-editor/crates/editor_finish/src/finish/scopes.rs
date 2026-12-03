//! Video scopes, Finish's signal inspection section: Luma Waveform, RGB Parade,
//! and Cb/Cr Vectorscope computed from either the 16-bit BT.2020 HDR scope signal
//! (`Command::ScopeSignal` → `Bridge::signal()`) or the active 8-bit SDR playhead frame.

use super::{empty, number, FinishView};
use editor_state::model;
use editor_ui::theme::{self, radius, text};
use editor_ui::ui;
use gpui::{
    canvas, div, fill, point, prelude::*, px, size, AnyElement, Bounds, Context, PathBuilder,
    Pixels, Rgba, Window,
};
use kerf_bridge::event::SignalStatus;
use std::rc::Rc;

/// Horizontal resolution of the waveform and per-channel parade grids.
pub const SCOPE_COLS: usize = 64;
/// Vertical quantization bins of the waveform and per-channel parade grids.
pub const SCOPE_BINS: usize = 32;
/// Width and height of the square Cb/Cr vectorscope grid.
pub const VECTORSCOPE_DIM: usize = 48;

const WAVEFORM_HEIGHT: f32 = 148.0;
const VECTOR_SIZE: f32 = 164.0;

/// Pre-binned waveform, RGB parade, and vectorscope densities normalized to `0.0..=1.0`.
#[derive(Clone, Debug, PartialEq)]
pub struct ScopeTraces {
    /// `SCOPE_COLS * SCOPE_BINS` (row-major by `bin * SCOPE_COLS + col`, bin 0 = bottom / 0%).
    pub luma: Vec<f32>,
    /// Red, green, and blue parade grids, each `SCOPE_COLS * SCOPE_BINS`.
    pub parade: [Vec<f32>; 3],
    /// `VECTORSCOPE_DIM * VECTORSCOPE_DIM` (`cr_bin * VECTORSCOPE_DIM + cb_bin`, bin 0 = −0.5).
    pub vectorscope: Vec<f32>,
    pub min_luma: f32,
    pub max_luma: f32,
    pub mean_luma: f32,
    /// Peak luminance in nits when decoded from SMPTE ST 2084 (PQ, curve 1).
    pub peak_nits: Option<f32>,
    pub samples: usize,
}

impl Default for ScopeTraces {
    fn default() -> Self {
        Self {
            luma: vec![0.0; SCOPE_COLS * SCOPE_BINS],
            parade: [
                vec![0.0; SCOPE_COLS * SCOPE_BINS],
                vec![0.0; SCOPE_COLS * SCOPE_BINS],
                vec![0.0; SCOPE_COLS * SCOPE_BINS],
            ],
            vectorscope: vec![0.0; VECTORSCOPE_DIM * VECTORSCOPE_DIM],
            min_luma: 0.0,
            max_luma: 0.0,
            mean_luma: 0.0,
            peak_nits: None,
            samples: 0,
        }
    }
}

/// SMPTE ST 2084 (PQ) EOTF converting a normalized `[0, 1]` PQ code value to nits `[0, 10000]`.
fn pq_to_nits(v: f32) -> f32 {
    const M1: f64 = 2610.0 / 16384.0;
    const M2: f64 = 2523.0 / 32.0;
    const C1: f64 = 3424.0 / 4096.0;
    const C2: f64 = 2413.0 / 128.0;
    const C3: f64 = 2392.0 / 128.0;
    let e = f64::from(v.clamp(0.0, 1.0));
    if e <= 0.0 {
        return 0.0;
    }
    let ep = e.powf(1.0 / M2);
    let num = (ep - C1).max(0.0);
    let den = (C2 - C3 * ep).max(1e-12);
    ((num / den).powf(1.0 / M1) * 10_000.0) as f32
}

/// Bins an 8-bit SDR (`is_16bit_hdr = false`, Rec.709) or 16-bit LE HDR
/// (`is_16bit_hdr = true`, BT.2020) RGBA frame into waveform, RGB parade, and vectorscope traces.
pub fn compute_scope_traces(
    pixels: &[u8],
    width: u32,
    height: u32,
    is_16bit_hdr: bool,
    curve: Option<u32>,
) -> ScopeTraces {
    let mut traces = ScopeTraces::default();
    let stride_bytes = if is_16bit_hdr { 8 } else { 4 };
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || pixels.len() < w.saturating_mul(h).saturating_mul(stride_bytes) {
        return traces;
    }

    let mut luma_counts = vec![0u32; SCOPE_COLS * SCOPE_BINS];
    let mut parade_counts = [
        vec![0u32; SCOPE_COLS * SCOPE_BINS],
        vec![0u32; SCOPE_COLS * SCOPE_BINS],
        vec![0u32; SCOPE_COLS * SCOPE_BINS],
    ];
    let mut vec_counts = vec![0u32; VECTORSCOPE_DIM * VECTORSCOPE_DIM];

    // Subsample evenly up to ~256×144 samples so 4K frames bin in sub-millisecond time.
    let step_x = (w / 256).max(1);
    let step_y = (h / 144).max(1);

    let (kr, kg, kb, cb_div, cr_div) = if is_16bit_hdr {
        // Rec. ITU-R BT.2020 non-constant luminance coefficients.
        (0.2627_f32, 0.6780_f32, 0.0593_f32, 1.8814_f32, 1.4746_f32)
    } else {
        // Rec. ITU-R BT.709 coefficients.
        (0.2126_f32, 0.7152_f32, 0.0722_f32, 1.8556_f32, 1.5748_f32)
    };

    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut sum_y = 0.0_f64;
    let mut samples = 0usize;

    let bin_of = |v: f32, bins: usize| -> usize {
        ((v.clamp(0.0, 1.0) * (bins - 1) as f32).round() as usize).min(bins - 1)
    };

    for y in (0..h).step_by(step_y) {
        let row_off = y * w;
        for x in (0..w).step_by(step_x) {
            let base = (row_off + x) * stride_bytes;
            let (r, g, b) = if is_16bit_hdr {
                let r16 = u16::from_le_bytes([pixels[base], pixels[base + 1]]);
                let g16 = u16::from_le_bytes([pixels[base + 2], pixels[base + 3]]);
                let b16 = u16::from_le_bytes([pixels[base + 4], pixels[base + 5]]);
                (
                    f32::from(r16) / 65535.0,
                    f32::from(g16) / 65535.0,
                    f32::from(b16) / 65535.0,
                )
            } else {
                (
                    f32::from(pixels[base]) / 255.0,
                    f32::from(pixels[base + 1]) / 255.0,
                    f32::from(pixels[base + 2]) / 255.0,
                )
            };

            let luma = (kr * r + kg * g + kb * b).clamp(0.0, 1.0);
            let cb = ((b - luma) / cb_div).clamp(-0.5, 0.5);
            let cr = ((r - luma) / cr_div).clamp(-0.5, 0.5);

            min_y = min_y.min(luma);
            max_y = max_y.max(luma);
            sum_y += f64::from(luma);
            samples += 1;

            let col = ((x * SCOPE_COLS) / w).min(SCOPE_COLS - 1);
            luma_counts[bin_of(luma, SCOPE_BINS) * SCOPE_COLS + col] += 1;
            parade_counts[0][bin_of(r, SCOPE_BINS) * SCOPE_COLS + col] += 1;
            parade_counts[1][bin_of(g, SCOPE_BINS) * SCOPE_COLS + col] += 1;
            parade_counts[2][bin_of(b, SCOPE_BINS) * SCOPE_COLS + col] += 1;

            let cb_bin = bin_of(cb + 0.5, VECTORSCOPE_DIM);
            let cr_bin = bin_of(cr + 0.5, VECTORSCOPE_DIM);
            vec_counts[cr_bin * VECTORSCOPE_DIM + cb_bin] += 1;
        }
    }

    if samples == 0 {
        return traces;
    }

    let normalize = |counts: &[u32], out: &mut [f32]| {
        let peak = counts.iter().copied().max().unwrap_or(0);
        if peak == 0 {
            return;
        }
        let denom = (1.0 + peak as f32).ln().max(1e-6);
        for (dst, &count) in out.iter_mut().zip(counts) {
            if count > 0 {
                *dst = ((1.0 + count as f32).ln() / denom).clamp(0.0, 1.0);
            }
        }
    };

    normalize(&luma_counts, &mut traces.luma);
    for ch in 0..3 {
        normalize(&parade_counts[ch], &mut traces.parade[ch]);
    }
    normalize(&vec_counts, &mut traces.vectorscope);

    traces.min_luma = min_y;
    traces.max_luma = max_y;
    traces.mean_luma = (sum_y / samples as f64) as f32;
    traces.peak_nits = (is_16bit_hdr && curve == Some(1)).then(|| pq_to_nits(max_y));
    traces.samples = samples;
    traces
}

impl FinishView {
    /// Requests the current playhead frame's HDR/SDR scope signal from `kerf-bridge`.
    pub(super) fn request_scope_signal(&mut self, cx: &mut Context<Self>) {
        self.session.update(cx, |session, _| {
            session.request_scope_signal();
        });
    }

    /// The Scopes section: HDR/SDR signal status, Refresh action, stats, Luma Waveform,
    /// RGB Parade, and Cb/Cr Vectorscope.
    pub(super) fn scopes(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let session = self.session.read(cx);
        let connected = self.connected(cx);
        let refresh = ui::button("finish-scopes-refresh", "Refresh Signal")
            .primary()
            .disabled(!connected)
            .on_click(cx.listener(|this, _, _, cx| this.request_scope_signal(cx)))
            .into_any_element();

        let mut out = vec![self.title(
            "Scopes",
            "Luma waveform, RGB parade, and Cb/Cr vectorscope measured from the playhead signal.",
            Some(refresh),
        )];

        let (source_label, frame_time, is_hdr, traces) = if let Some(sig) = &session.signal {
            let curve_name = match sig.curve {
                1 => "BT.2020 PQ (16-bit HDR)",
                2 => "BT.2020 HLG (16-bit HDR)",
                _ => "BT.2020 HDR (16-bit)",
            };
            (
                format!("{curve_name} · {}×{}", sig.width, sig.height),
                sig.time,
                true,
                compute_scope_traces(&sig.pixels, sig.width, sig.height, true, Some(sig.curve)),
            )
        } else if let Some(pic) = &session.picture {
            let mode = match session.state.scope_status {
                Some(SignalStatus::Hdr) => "HDR sequence · previewing 8-bit SDR",
                Some(SignalStatus::Sdr) | None => "Rec.709 (8-bit SDR)",
            };
            (
                format!("{mode} · {}×{}", pic.width, pic.height),
                pic.time,
                false,
                compute_scope_traces(&pic.pixels, pic.width, pic.height, false, None),
            )
        } else {
            out.push(empty(
                "No frame signal yet",
                "Play or scrub the timeline, or click Refresh Signal to measure the active playhead frame.",
            ));
            return out;
        };

        let status_badge = match session.state.scope_status {
            Some(SignalStatus::Hdr) => ("HDR", theme::activity::gpu()),
            Some(SignalStatus::Sdr) => ("SDR", theme::pos()),
            None if is_hdr => ("HDR", theme::activity::gpu()),
            None => ("SDR", theme::ink3()),
        };

        let fps = session.timeline().rate();
        let tc = model::timecode(frame_time, fps);

        out.push(
            div()
                .flex()
                .items_center()
                .gap(px(theme::space::S8))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(radius::CONTROL))
                        .bg(theme::raised())
                        .child(ui::label(status_badge.0, text::MONO_SMALL, status_badge.1)),
                )
                .child(ui::label(source_label, text::CONTROL, theme::ink2()).flex_1())
                .child(ui::label(tc, text::MONO_SMALL, theme::ink3()))
                .into_any_element(),
        );

        let peak_stat = match traces.peak_nits {
            Some(nits) => format!("{:.0} nit", nits.round()),
            None => format!("{} IRE", number(f64::from(traces.max_luma * 100.0), 1)),
        };
        let stats = div()
            .flex()
            .gap(px(theme::space::S8))
            .child(scope_stat(
                "Min Luma",
                format!("{} IRE", number(f64::from(traces.min_luma * 100.0), 1)),
            ))
            .child(scope_stat(
                "Mean Luma",
                format!("{} IRE", number(f64::from(traces.mean_luma * 100.0), 1)),
            ))
            .child(scope_stat("Peak", peak_stat))
            .into_any_element();
        out.push(stats);

        let traces = Rc::new(traces);
        out.push(waveform_card(traces.clone()));
        out.push(
            div()
                .flex()
                .gap(px(theme::space::S12))
                .child(parade_card(traces.clone()))
                .child(vectorscope_card(traces))
                .into_any_element(),
        );
        out
    }
}

fn scope_stat(label: &'static str, value: String) -> impl IntoElement + use<> {
    div()
        .flex_1()
        .px(px(theme::space::S12))
        .py(px(theme::space::S8))
        .rounded(px(radius::CARD))
        .bg(theme::well())
        .border_1()
        .border_color(theme::line())
        .flex()
        .flex_col()
        .gap(px(theme::space::S2))
        .child(ui::label(label, text::META, theme::ink3()))
        .child(ui::label(value, text::MONO_SMALL, theme::ink()))
}

fn waveform_card(traces: Rc<ScopeTraces>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(theme::space::S6))
        .child(ui::label(
            "Luma Waveform (Y)",
            text::BODY_NAME,
            theme::ink2(),
        ))
        .child(
            div()
                .relative()
                .h(px(WAVEFORM_HEIGHT))
                .w_full()
                .rounded(px(radius::CARD))
                .bg(theme::well())
                .border_1()
                .border_color(theme::line())
                .overflow_hidden()
                .child(
                    canvas(
                        |_, _, _| {},
                        move |area, _, window, _| paint_waveform(area, &traces.luma, window),
                    )
                    .absolute()
                    .inset_0(),
                )
                .child(ire_tick("100", 4.0))
                .child(ire_tick("50", WAVEFORM_HEIGHT * 0.5 - 8.0))
                .child(ire_tick("0", WAVEFORM_HEIGHT - 16.0)),
        )
        .into_any_element()
}

fn parade_card(traces: Rc<ScopeTraces>) -> impl IntoElement + use<> {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(theme::space::S6))
        .child(ui::label("RGB Parade", text::BODY_NAME, theme::ink2()))
        .child(
            div()
                .relative()
                .h(px(VECTOR_SIZE))
                .w_full()
                .rounded(px(radius::CARD))
                .bg(theme::well())
                .border_1()
                .border_color(theme::line())
                .overflow_hidden()
                .child(
                    canvas(
                        |_, _, _| {},
                        move |area, _, window, _| paint_parade(area, &traces.parade, window),
                    )
                    .absolute()
                    .inset_0(),
                ),
        )
}

fn vectorscope_card(traces: Rc<ScopeTraces>) -> impl IntoElement + use<> {
    div()
        .w(px(VECTOR_SIZE))
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(theme::space::S6))
        .child(ui::label(
            "Vectorscope (Cb/Cr)",
            text::BODY_NAME,
            theme::ink2(),
        ))
        .child(
            div()
                .relative()
                .size(px(VECTOR_SIZE))
                .rounded(px(radius::CARD))
                .bg(theme::well())
                .border_1()
                .border_color(theme::line())
                .overflow_hidden()
                .child(
                    canvas(
                        |_, _, _| {},
                        move |area, _, window, _| {
                            paint_vectorscope(area, &traces.vectorscope, window)
                        },
                    )
                    .absolute()
                    .inset_0(),
                ),
        )
}

fn ire_tick(label: &'static str, top: f32) -> impl IntoElement + use<> {
    ui::label(label, text::MONO_SMALL, theme::ink3())
        .absolute()
        .left(px(theme::space::S6))
        .top(px(top))
}

fn paint_graticules(area: Bounds<Pixels>, window: &mut Window) {
    let line_color = theme::with_alpha(theme::line(), 0.7);
    let x0 = f32::from(area.origin.x);
    let y0 = f32::from(area.origin.y);
    let w = f32::from(area.size.width);
    let h = f32::from(area.size.height);
    for frac in [0.25_f32, 0.5, 0.75] {
        let y = y0 + h * frac;
        let mut path = PathBuilder::stroke(px(1.0));
        path.move_to(point(px(x0), px(y)));
        path.line_to(point(px(x0 + w), px(y)));
        if let Ok(built) = path.build() {
            window.paint_path(built, line_color);
        }
    }
}

fn paint_waveform(area: Bounds<Pixels>, grid: &[f32], window: &mut Window) {
    paint_graticules(area, window);
    let x0 = f32::from(area.origin.x);
    let y0 = f32::from(area.origin.y);
    let w = f32::from(area.size.width);
    let h = f32::from(area.size.height);
    if w <= 1.0 || h <= 1.0 {
        return;
    }
    let cell_w = (w / SCOPE_COLS as f32).max(1.0);
    let cell_h = (h / SCOPE_BINS as f32).max(1.0);
    let tint = Rgba {
        r: 0.42,
        g: 0.90,
        b: 0.68,
        a: 1.0,
    };
    for bin in 0..SCOPE_BINS {
        let y = y0 + h - (bin + 1) as f32 * cell_h;
        for col in 0..SCOPE_COLS {
            let density = grid[bin * SCOPE_COLS + col];
            if density > 0.01 {
                let x = x0 + col as f32 * cell_w;
                let alpha = (0.16 + 0.84 * density).min(1.0);
                window.paint_quad(fill(
                    Bounds::new(point(px(x), px(y)), size(px(cell_w), px(cell_h))),
                    theme::with_alpha(tint, alpha),
                ));
            }
        }
    }
}

fn paint_parade(area: Bounds<Pixels>, parade: &[Vec<f32>; 3], window: &mut Window) {
    paint_graticules(area, window);
    let x0 = f32::from(area.origin.x);
    let y0 = f32::from(area.origin.y);
    let w = f32::from(area.size.width);
    let h = f32::from(area.size.height);
    if w <= 3.0 || h <= 1.0 {
        return;
    }
    let third = w / 3.0;
    let cell_w = (third / SCOPE_COLS as f32).max(1.0);
    let cell_h = (h / SCOPE_BINS as f32).max(1.0);
    let colors = [
        Rgba {
            r: 0.96,
            g: 0.36,
            b: 0.34,
            a: 1.0,
        },
        Rgba {
            r: 0.34,
            g: 0.90,
            b: 0.46,
            a: 1.0,
        },
        Rgba {
            r: 0.34,
            g: 0.62,
            b: 0.98,
            a: 1.0,
        },
    ];

    // Channel separators.
    for idx in 1..3 {
        let sx = x0 + third * idx as f32;
        let mut sep = PathBuilder::stroke(px(1.0));
        sep.move_to(point(px(sx), px(y0)));
        sep.line_to(point(px(sx), px(y0 + h)));
        if let Ok(built) = sep.build() {
            window.paint_path(built, theme::line());
        }
    }

    for (ch, grid) in parade.iter().enumerate() {
        let base_x = x0 + third * ch as f32;
        let tint = colors[ch];
        for bin in 0..SCOPE_BINS {
            let y = y0 + h - (bin + 1) as f32 * cell_h;
            for col in 0..SCOPE_COLS {
                let density = grid[bin * SCOPE_COLS + col];
                if density > 0.01 {
                    let x = base_x + col as f32 * cell_w;
                    let alpha = (0.16 + 0.84 * density).min(1.0);
                    window.paint_quad(fill(
                        Bounds::new(point(px(x), px(y)), size(px(cell_w), px(cell_h))),
                        theme::with_alpha(tint, alpha),
                    ));
                }
            }
        }
    }
}

fn paint_vectorscope(area: Bounds<Pixels>, grid: &[f32], window: &mut Window) {
    let x0 = f32::from(area.origin.x);
    let y0 = f32::from(area.origin.y);
    let w = f32::from(area.size.width);
    let h = f32::from(area.size.height);
    if w <= 2.0 || h <= 2.0 {
        return;
    }
    let cx = x0 + w * 0.5;
    let cy = y0 + h * 0.5;
    let radius_px = w.min(h) * 0.45;
    let guide = theme::with_alpha(theme::line(), 0.85);

    // Crosshairs.
    let mut cross = PathBuilder::stroke(px(1.0));
    cross.move_to(point(px(cx - radius_px), px(cy)));
    cross.line_to(point(px(cx + radius_px), px(cy)));
    cross.move_to(point(px(cx), px(cy - radius_px)));
    cross.line_to(point(px(cx), px(cy + radius_px)));
    if let Ok(built) = cross.build() {
        window.paint_path(built, guide);
    }

    // Outer graticule ring.
    let mut ring = PathBuilder::stroke(px(1.0));
    let steps = 48;
    for i in 0..=steps {
        let ang = (i as f32 / steps as f32) * std::f32::consts::TAU;
        let pt = point(
            px(cx + radius_px * ang.cos()),
            px(cy + radius_px * ang.sin()),
        );
        if i == 0 {
            ring.move_to(pt);
        } else {
            ring.line_to(pt);
        }
    }
    if let Ok(built) = ring.build() {
        window.paint_path(built, guide);
    }

    // Chroma scatter cells (Cb horizontal, Cr vertical upward).
    let cell_w = (w / VECTORSCOPE_DIM as f32).max(1.0);
    let cell_h = (h / VECTORSCOPE_DIM as f32).max(1.0);
    let tint = Rgba {
        r: 0.46,
        g: 0.84,
        b: 0.98,
        a: 1.0,
    };
    for cr_bin in 0..VECTORSCOPE_DIM {
        let y = y0 + h - (cr_bin + 1) as f32 * cell_h;
        for cb_bin in 0..VECTORSCOPE_DIM {
            let density = grid[cr_bin * VECTORSCOPE_DIM + cb_bin];
            if density > 0.01 {
                let x = x0 + cb_bin as f32 * cell_w;
                let alpha = (0.18 + 0.82 * density).min(1.0);
                window.paint_quad(fill(
                    Bounds::new(point(px(x), px(y)), size(px(cell_w), px(cell_h))),
                    theme::with_alpha(tint, alpha),
                ));
            }
        }
    }
}
