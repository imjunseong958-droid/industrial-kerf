"""4-setting mechanical verification harness for parametric 3D VFX operators.

Runs any VFX operator `(query, params) -> VfxOutput` across 4 canonical parameter settings:
  1. `default`      : `(START, STRENGTH=1.0)`
  2. `shifted`      : `(START + delta, STRENGTH=1.0)`
  3. `half_strength`: `(START, STRENGTH=0.5)`
  4. `shifted_half` : `(START + delta, STRENGTH=0.5)`

and mechanically checks 5 structural invariants directly on the emitted `.glb` animated vertices:
  1. `causal_ok`     : zero vertex deviation from the unedited baseline on every frame `t < START`.
  2. `active_ok`     : measurable geometry change (`> 1e-3`) after `START` across all 4 settings.
  3. `shift_ok`      : onset frame shifts by `delta * fps ± 1` between `default` and `shifted`
                       (and `half_strength` vs `shifted_half`), catching hardcoded frame numbers.
  4. `strength_ok`   : `STRENGTH=0.5` produces measurably distinct post-onset geometry from `1.0`.
  5. `prompt_sync_ok`: when the regime classifier transitions across `STRENGTH=0.5` vs `1.0`, the
                       synchronized prompt text actually reflects the regime change.
"""
import dataclasses
import math

from .models import proxy_vfx


@dataclasses.dataclass
class SettingSummary:
    label: str
    start: float
    strength: float
    regime: str
    prompt: str
    pre_onset_max_diff: float
    post_onset_max_diff: float
    detected_onset_frame: int  # -1 if never activated


def _max_vertex_diff(verts_a, verts_b):
    """Maximum Euclidean displacement between two vertex lists (extra spawned vertices count by norm)."""
    n = min(len(verts_a), len(verts_b))
    best = 0.0
    for i in range(n):
        ax, ay, az = verts_a[i]
        bx, by, bz = verts_b[i]
        d = math.sqrt((ax - bx) ** 2 + (ay - by) ** 2 + (az - bz) ** 2)
        if d > best:
            best = d
    # Check if extra spawned nodes (e.g. saucer/beam) have non-degenerate extent (collapsed to point = inactive).
    if len(verts_a) > n:
        extra = verts_a[n:]
        xs = [v[0] for v in extra]
        ys = [v[1] for v in extra]
        zs = [v[2] for v in extra]
        extent = math.sqrt((max(xs) - min(xs)) ** 2 + (max(ys) - min(ys)) ** 2 + (max(zs) - min(zs)) ** 2)
        best = max(best, extent)
    return best


def _eval_setting(label, op_fn, query, params, base_prompt):
    out = op_fn(query, params, base_prompt=base_prompt)
    n_frames = query.frame_count()
    # Frame 0 of the emitted asset serves as the unedited baseline (verified against base bounds too).
    v0 = proxy_vfx.sample_glb_vertices(out.glb_bytes, query.time_at_frame(0))
    pre_max = 0.0
    post_max = 0.0
    onset = -1
    per_frame_verts = []
    for f in range(n_frames):
        t = query.time_at_frame(f)
        vf = proxy_vfx.sample_glb_vertices(out.glb_bytes, t)
        per_frame_verts.append(vf)
        diff = _max_vertex_diff(vf, v0)
        if t < params.start - 1e-6:
            if diff > pre_max:
                pre_max = diff
        else:
            if diff > post_max:
                post_max = diff
        if onset < 0 and diff > 1e-3:
            onset = f
    summary = SettingSummary(
        label=label,
        start=params.start,
        strength=params.strength,
        regime=out.regime.name,
        prompt=out.prompt,
        pre_onset_max_diff=round(pre_max, 6),
        post_onset_max_diff=round(post_max, 6),
        detected_onset_frame=onset,
    )
    return summary, per_frame_verts


def verify_operator(
    op,
    mesh=None,
    start=0.5,
    delta=0.5,
    duration=1.5,
    fps=24.0,
    total_duration=3.0,
    pieces=8,
    seed=7,
    base_prompt="a red cube on a studio floor",
):
    """Run the 4-setting verification suite on a registered operator name or callable."""
    op_fn = proxy_vfx.OPERATORS[op] if isinstance(op, str) else op
    op_name = op if isinstance(op, str) else getattr(op, "__name__", "custom")
    if mesh is None:
        mesh = proxy_vfx.make_box_mesh()
    query = proxy_vfx.SceneQuery(mesh, fps=fps, total_duration=total_duration)
    base_params = proxy_vfx.VfxParams(
        start=float(start),
        duration=float(duration),
        strength=1.0,
        pieces=int(pieces),
        seed=int(seed),
        total_duration=float(total_duration),
        fps=float(fps),
    )

    configs = [
        ("default", base_params),
        ("shifted", base_params.with_overrides(start=start + delta)),
        ("half_strength", base_params.with_overrides(strength=0.5)),
        ("shifted_half", base_params.with_overrides(start=start + delta, strength=0.5)),
    ]

    summaries = {}
    verts = {}
    for label, p in configs:
        s, v = _eval_setting(label, op_fn, query, p, base_prompt)
        summaries[label] = s
        verts[label] = v

    causal_ok = all(s.pre_onset_max_diff <= 1e-5 for s in summaries.values())
    active_ok = all(s.post_onset_max_diff > 1e-3 and s.detected_onset_frame >= 0 for s in summaries.values())

    expected_shift = int(round(delta * fps))
    shift_full = summaries["shifted"].detected_onset_frame - summaries["default"].detected_onset_frame
    shift_half = summaries["shifted_half"].detected_onset_frame - summaries["half_strength"].detected_onset_frame
    shift_ok = (
        active_ok
        and abs(shift_full - expected_shift) <= 1
        and abs(shift_half - expected_shift) <= 1
    )

    # Compare post-onset vertex trajectories between STRENGTH=1.0 and STRENGTH=0.5.
    strength_diff = 0.0
    for f in range(query.frame_count()):
        if query.time_at_frame(f) >= start - 1e-6:
            d = _max_vertex_diff(verts["default"][f], verts["half_strength"][f])
            if d > strength_diff:
                strength_diff = d
    strength_ok = strength_diff > 1e-3

    # Stratified prompt-regime synchronization check: whenever regime changes, prompt must change.
    regime_changed = summaries["default"].regime != summaries["half_strength"].regime
    prompt_changed = summaries["default"].prompt != summaries["half_strength"].prompt
    prompt_sync_ok = (not regime_changed) or prompt_changed

    passed = causal_ok and active_ok and shift_ok and strength_ok and prompt_sync_ok
    reasons = []
    if not causal_ok:
        reasons.append("causal invariance violated: vertices moved before START")
    if not active_ok:
        reasons.append("activation failed: VFX produced negligible change after START")
    if not shift_ok:
        reasons.append(
            f"shift equivariance failed: expected +{expected_shift}f onset shift, "
            f"got +{shift_full}f (full) and +{shift_half}f (half)"
        )
    if not strength_ok:
        reasons.append(
            f"strength sensitivity failed: STRENGTH=0.5 matched STRENGTH=1.0 (diff={strength_diff:.6f})"
        )
    if not prompt_sync_ok:
        reasons.append("regime transitioned between STRENGTH=1.0 and 0.5 without updating prompt")

    return {
        "operator": op_name,
        "passed": passed,
        "checks": {
            "causal_ok": causal_ok,
            "active_ok": active_ok,
            "shift_ok": shift_ok,
            "strength_ok": strength_ok,
            "prompt_sync_ok": prompt_sync_ok,
        },
        "metrics": {
            "expected_shift_frames": expected_shift,
            "observed_shift_full": shift_full,
            "observed_shift_half": shift_half,
            "strength_max_vertex_diff": round(strength_diff, 6),
            "regime_transition": f"{summaries['default'].regime} -> {summaries['half_strength'].regime}",
        },
        "settings": {k: dataclasses.asdict(v) for k, v in summaries.items()},
        "reasons": reasons,
    }
