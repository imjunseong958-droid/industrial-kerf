"""`kerf.world`: a saved 4D World is `project.kerf` plus content-addressed `.glb` files.

Run with `python -m unittest discover -s python/tests -t python`. Tests that build baked objects
need NumPy, and tests that render, check or stage need the `kerf` binary (`KERF_BIN`, or the one
the SDK finds) and for proposals `kerfd` (`KERFD_BIN`, or the one beside `kerf`); each is skipped
with a message saying what is missing.
"""

from __future__ import annotations

import dataclasses
import functools
import hashlib
import json
import math
import os
import random
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import unittest
import warnings
import zlib
from pathlib import Path
from unittest import mock

import kerf
import kerf.world as kw
from kerf import SE3, CageHandleInfo, CameraKey, Scene3D, World, WorldCamera, WorldObject, read_glb
from kerf.project import _find_kerf_bin

try:
    import numpy as np
except ImportError:  # the stdlib-only interpreter
    np = None

NEEDS_NUMPY = unittest.skipIf(np is None, "NumPy is not installed: a baked object's mesh arrays cannot be built")
LEGACY_SUFFIXES = (".json", ".npz", ".png")


# -- builders --------------------------------------------------------------------------------------


def _png(seed: int, width: int = 4, height: int = 4) -> bytes:
    """A real RGB PNG written with the standard library, different for every seed."""
    rnd = random.Random(seed)
    rows = b"".join(b"\x00" + bytes(rnd.randrange(256) for _ in range(width * 3)) for _ in range(height))

    def chunk(tag: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

    head = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", head) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b"")


SPECULAR = {"specular_gain": 0.123456789012, "specular_exponent": 31.4159265, "specular_dir_world": [0.6, -0.64, 0.48]}


def baked(
    oid: str,
    seed: int,
    *,
    kind: str = "video_layer",
    n: int = 6,
    handles: int = 2,
    spec: bool = True,
    center: tuple[float, float, float] = (0.3, -0.1, 0.2),
    base: list | None = None,
    skin: bool = True,
) -> WorldObject:
    """A baked object as `World.from_frames` leaves one: world-space mesh arrays, an atlas, an
    optional specular image with its bake record, and a harmonic cage."""
    rng = np.random.default_rng(seed)
    xs, ys = np.meshgrid(np.linspace(-0.4, 0.4, n), np.linspace(-0.25, 0.25, n))
    pos = np.stack([xs.ravel() + center[0], ys.ravel() + center[1], center[2] + 0.03 * rng.standard_normal(n * n)], axis=-1)
    uv = np.stack([(xs.ravel() + 0.4) / 0.8, (ys.ravel() + 0.25) / 0.5], axis=-1).astype(np.float32)
    idx = np.arange(n * n).reshape(n, n)
    a, b, c, d = idx[:-1, :-1].ravel(), idx[:-1, 1:].ravel(), idx[1:, :-1].ravel(), idx[1:, 1:].ravel()
    tris = np.concatenate([np.stack([a, b, c], -1), np.stack([b, d, c], -1)]).astype(np.uint32)
    mid = tuple(float(v) for v in pos.mean(axis=0))
    infos = []
    for i in range(handles):
        vi = int(rng.integers(0, n * n))
        infos.append(CageHandleInfo(i, f"handle_{i}_x", vi, tuple(float(v) for v in pos[vi])))
    joints = weights = None
    if handles and skin:
        joints = rng.integers(0, handles, (n * n, 4)).astype(np.uint16)
        weights = rng.random((n * n, 4)).astype(np.float32)
        weights /= weights.sum(axis=1, keepdims=True)
    stats: dict = {"observed_ratio": 0.9, "observed_texels": 10, "filled_texels": 2}
    if spec:
        stats.update(SPECULAR)
    return WorldObject(
        id=oid,
        kind=kind,
        mid_world=mid,
        tall_world=float(pos[:, 1].max() - pos[:, 1].min()),
        bbox_min=tuple(float(v) for v in pos.min(0)),
        bbox_max=tuple(float(v) for v in pos.max(0)),
        handles=infos,
        base_track=base if base is not None else [(0.0, SE3.from_translation(*mid))],
        _mesh_positions_world=pos,
        _mesh_uvs=uv,
        _mesh_triangles=tris,
        _atlas_png=_png(seed),
        _specular_png=_png(seed + 1, 2, 2) if spec else None,
        _cage_joints=joints,
        _cage_weights=weights,
        _atlas_stats=stats,
    )


def triangle() -> Scene3D:
    scene = Scene3D("tri")
    scene.mesh([(0, 0, 0), (1, 0, 0), (0, 1, 0)], [0, 1, 2])
    return scene


def moving_base(mid: tuple[float, float, float]) -> list:
    return [
        (0.0, SE3.from_translation(*mid)),
        (0.5, SE3.from_kerf_euler_deg(3, 4, 5, (mid[0] + 0.1, mid[1], mid[2]))),
        (1.0, SE3.from_kerf_euler_deg(-2, 8, 1, (mid[0] + 0.15, mid[1] + 0.02, mid[2]))),
    ]


def full_world(out_dir: str | Path) -> World:
    """One world with everything a world can hold: a camera delta, an SH probe, lights, a baked
    shell with an edited handle, a baked layer with a rigid edit on a moving base, a hidden
    object, a child of a visible parent and one of a hidden parent, a 3D title and `Scene3D`s."""
    w = World(size=(640, 360), fps=30.0, duration_s=2.0, out_dir=out_dir)
    w.camera = WorldCamera(
        [
            CameraKey(t=0.0, x=0.0, y=0.0, z=-2.4, fov=40.0),
            CameraKey(t=1.0, x=0.1, y=-0.05, z=-2.3, pan=4.0, tilt=-2.0, fov=42.0),
            CameraKey(t=2.0, x=0.2, y=-0.05, z=-2.2, pan=9.0, tilt=-3.0, roll=1.0, fov=44.0),
        ],
        aspect=w.aspect,
    )
    w.camera.compose_delta(dx=0.05, orbit_yaw=6.0, dolly=0.1, fov_delta=2.0)
    w.sh_probe = {
        "ambient_rgb": [0.31, 0.33, 0.4],
        "key_shine_dir": [0.3, 0.65, 0.7],
        "key_intensity": 1.3,
        "key_color_rgb": [1.0, 0.95, 0.9],
    }
    shell = w._register_obj(baked("shell", 1, kind="video_shell", n=12, handles=3, spec=False, center=(0.0, 0.0, 0.6)))
    shell.handle(1).translate(0.02, -0.01, 0.0)
    actor = baked("actor", 2, n=10, handles=0, spec=True)
    actor.base_track = moving_base(actor.mid_world)
    w._register_obj(actor).offset_se3(dx=0.07, dy=-0.02, ry=12.0)
    ghost = baked("ghost", 3, handles=2, spec=False, center=(-0.5, 0.2, 0.1))
    ghost.base_track = moving_base(ghost.mid_world)
    w._register_obj(ghost).hide()
    w.add_scene3d("prop", triangle(), pos=(0.2, -0.1, -0.3), rot=(0, 30, 0), height=0.2, parent=actor)
    w.add_scene3d("lost", triangle(), pos=(-0.4, 0.1, -0.2), rot=(10, 0, 5), height=0.15, parent=ghost)
    w.add_title("ttl", "Hello", pos=(0.0, -0.3, -0.1), size=0.08, color="#ffcc00")
    w.add_light("key", kind="point", pos=(-0.6, -0.5, -0.5), intensity=1.4, shadow=0.3)
    w.add_light("fill", kind="ambient", pos=(0, 0, 0), color="#8899ff", intensity=0.3)
    return w


def random_world(seed: int, out_dir: str | Path) -> World:
    """A seeded random world and random edits to it. Every key sits on a whole frame, which is
    where a `.kerf` document holds keys."""
    rnd = random.Random(seed)
    fps = rnd.choice([24.0, 25.0, 30.0, 30.0, 60.0, 29.97, 23.976])
    frames = rnd.randint(6, 40)
    duration = frames / fps if rnd.random() < 0.7 else rnd.uniform(0.3, 1.6)
    w = World(size=rnd.choice([(640, 360), (320, 320), (360, 640)]), fps=fps, duration_s=duration, out_dir=out_dir)
    end = kw._frame_of(w.duration_s, fps)

    def at() -> float:
        return rnd.randint(0, end) / fps

    cam_frames = sorted(rnd.sample(range(0, end + 1), min(rnd.choice([1, 1, 2, 3, 4]), end + 1)))
    keys = [
        CameraKey(
            t=f / fps,
            x=rnd.uniform(-0.3, 0.3),
            y=rnd.uniform(-0.2, 0.2),
            z=rnd.uniform(-3, -2),
            pan=rnd.uniform(-200, 200),
            tilt=rnd.choice([rnd.uniform(-60, 60), 90.0, -90.0]),
            roll=rnd.uniform(-30, 30),
            fov=rnd.uniform(25, 70),
        )
        for f in cam_frames
    ]
    w.camera = WorldCamera(keys, aspect=w.aspect, geodesic=rnd.random() < 0.8)
    roll = rnd.random()
    if roll < 0.3:
        w.camera.compose_delta(
            dx=rnd.uniform(-0.1, 0.1), orbit_yaw=rnd.uniform(-20, 20), dolly=rnd.uniform(-0.2, 0.2), fov_delta=rnd.uniform(-3, 3)
        )
    elif roll < 0.4:
        # `steps` keys spread over the duration: one more than a divisor of its frames puts each on a frame.
        w.camera.set_orbit(duration=end / fps, steps=1 + next(s for s in (4, 3, 2, 1) if end % s == 0))
    if rnd.random() < 0.3:
        w.sh_probe = {
            "ambient_rgb": [rnd.random() for _ in range(3)],
            "key_shine_dir": [0.3, 0.65, 0.7],
            "key_intensity": rnd.uniform(0.5, 2),
            "key_color_rgb": [1.0, 0.9, 0.8],
        }
        if rnd.random() < 0.5:
            w.sh_probe["sh9_rgb"] = [[rnd.uniform(-1, 1) for _ in range(9)] for _ in range(3)]
    ids: list[str] = []
    for i in range(rnd.randint(0, 5)):
        kind = rnd.choice(["shell", "layer", "layer", "scene", "title"])
        oid = f"o{i}"
        c = (rnd.uniform(-0.5, 0.5), rnd.uniform(-0.3, 0.3), rnd.uniform(-0.3, 0.6))
        if kind in ("shell", "layer"):
            base = None
            if kind == "layer" and rnd.random() < 0.7:
                key_frames = sorted(rnd.sample(range(0, end + 1), min(rnd.randint(2, 4), end + 1)))
                # One sign per track: +90 then -90 is a half turn, which has no shortest way round.
                gimbal = rnd.choice([90.0, -90.0])
                base = [
                    (
                        f / fps,
                        SE3.from_kerf_euler_deg(
                            rnd.choice([rnd.uniform(-40, 40), gimbal, 0.0]),
                            rnd.uniform(-170, 170),
                            rnd.uniform(-40, 40),
                            (c[0] + rnd.uniform(-0.1, 0.1), c[1] + rnd.uniform(-0.1, 0.1), c[2]),
                        ),
                    )
                    for f in key_frames
                ]
            o = w._register_obj(
                baked(
                    oid,
                    seed * 31 + i,
                    kind="video_shell" if kind == "shell" else "video_layer",
                    n=rnd.randint(3, 6),
                    handles=0 if kind == "shell" else rnd.choice([0, 2, 3]),
                    spec=rnd.random() < 0.5,
                    center=c,
                    base=base,
                )
            )
        elif kind == "scene":
            o = w.add_scene3d(
                oid,
                triangle(),
                pos=c,
                rot=(rnd.choice([0.0, 90.0, -90.0, rnd.uniform(-80, 80)]), rnd.uniform(-170, 170), rnd.uniform(-60, 60)),
                height=rnd.uniform(0.1, 0.4),
                roughness=rnd.choice([None, 0.3]),
                metallic=rnd.choice([None, 0.8]),
                emissive=rnd.choice([0.0, 0.5]),
            )
        else:
            o = w.add_title(
                oid, f'T{i} "q" #x', pos=c, rot=(0, rnd.uniform(-30, 30), 0), size=rnd.uniform(0.04, 0.12), color=rnd.choice(["#ffffff", "#12ab9f"])
            )
        ids.append(oid)
        for _ in range(rnd.randint(0, 3)):
            op = rnd.choice(
                ["offset", "offset_at", "set_pose", "mat", "collider", "scale", "opacity", "hide", "parent", "retime", "handle", "handle_anim", "height"]
            )
            if op == "offset":
                o.offset_se3(rnd.choice([0.07, rnd.uniform(-0.1, 0.1)]), rnd.uniform(-0.1, 0.1), 0.0, ry=rnd.choice([0.0, 12.0, rnd.uniform(-90, 90)]))
            elif op == "offset_at":
                o.offset_se3(rnd.uniform(-0.1, 0.1), 0.0, rnd.uniform(-0.1, 0.1), rx=rnd.uniform(-20, 20), at=at())
            elif op == "set_pose":
                o.set_pose(
                    rnd.uniform(-0.4, 0.4),
                    rnd.uniform(-0.3, 0.3),
                    rnd.uniform(-0.2, 0.5),
                    rx=rnd.choice([0.0, 90.0, -90.0, rnd.uniform(-50, 50)]),
                    ry=rnd.uniform(-170, 170),
                    at=rnd.choice([None, at()]),
                )
            elif op == "mat" and o.kind != "title_3d":
                o.set_material_mode(
                    rnd.choice(["unlit_footage", "relightable_pbr"]),
                    roughness=rnd.choice([None, 0.2, 0.61234567]),
                    metallic=rnd.choice([None, 0.9]),
                    emissive=rnd.choice([None, 0.0, 1.5]),
                )
            elif op == "collider" and o.kind != "title_3d":
                o.set_collider(
                    rnd.choice(["none", "static", "dynamic"]),
                    mass=rnd.choice([1.0, 2.5]),
                    restitution=rnd.choice([0.4, 0.9]),
                    friction=rnd.choice([0.35, 1.2]),
                )
            elif op == "scale" and o.kind != "title_3d":
                o.set_scale(rnd.choice([1.0, 2.0, 0.123456789]))
            elif op == "opacity":
                o.opacity = rnd.choice([1.0, 0.5, 0.333333333])
            elif op == "hide":
                o.hide()
            elif op == "parent" and len(ids) > 1:
                o.parent_to(rnd.choice(ids[:-1]))
            elif op == "retime":
                o.retime(rnd.choice([1.0, 2.0, 0.5]), rnd.choice([0.0, 2 / fps, 0.1]))
            elif op == "handle" and o.handles:
                o.handle(rnd.randrange(len(o.handles))).translate(rnd.uniform(-0.05, 0.05), rnd.uniform(-0.05, 0.05), 0.0)
            elif op == "handle_anim" and o.handles and o._cage_joints is not None:
                ref = o.handle(rnd.randrange(len(o.handles)))
                ref.rotate_deg(rnd.uniform(-20, 20), 0, 0, at=0.0)
                ref.translate(0.05, 0, 0, at=rnd.randint(1, max(1, end)) / fps)
            elif op == "height" and o.kind != "title_3d":
                o.tall_world = rnd.uniform(0.2, 0.8)
    for i in range(rnd.choice([0, 0, 1, 2, 3])):
        kind = rnd.choice(["point", "ambient", "directional", "sh"])
        w.add_light(
            f"l{i}",
            kind=kind,
            pos=(rnd.uniform(-1, 1), rnd.uniform(-1, 1), rnd.uniform(-1, 1)),
            color=rnd.choice(["#ffffff", "#ffcc88"]),
            intensity=rnd.uniform(0.2, 2),
            shadow=rnd.choice([0.0, 0.4]),
            size=rnd.choice([None, 3.0]),
            sh_coeffs=[rnd.uniform(-1, 1) for _ in range(27)] if kind == "sh" else None,
        )
    if rnd.random() < 0.2:
        w.camera.toric_target = ids[0] if ids else None
        w.camera.toric_framing = "medium"
        w.camera.toric_headroom = 0.12
        w.camera.toric_screen_x = -0.1
    return w


# -- comparing -------------------------------------------------------------------------------------

# A `.kerf` number is printed with five decimals, and a pose is several of them composed.
TOL = 5e-5


def _close(a, b, tol: float = TOL) -> bool:
    if a is None or b is None:
        return a is b
    return abs(float(a) - float(b)) <= tol


def _pose_close(a: SE3, b: SE3, tol: float = TOL) -> bool:
    return all(_close(x, y, tol) for x, y in zip(a.t, b.t)) and all(
        _close(a.R[r][c], b.R[r][c], tol) for r in range(3) for c in range(3)
    )


def _differ(path: str, a, b) -> None:
    raise AssertionError(f"worlds differ at {path}: {a!r} != {b!r}")


def _moving_handle_tracks(obj: WorldObject) -> dict:
    return {k: tr for k, tr in obj._handle_deltas.items() if any(not d.is_identity() for _, d in tr)}


def _reset_copy(obj: WorldObject) -> WorldObject:
    """What `reset_edits()` leaves of `obj`, without touching `obj`."""
    return dataclasses.replace(obj, delta_track=list(obj.delta_track), _handle_deltas=dict(obj._handle_deltas)).reset_edits()


def assert_worlds_equal(a: World, b: World) -> None:
    """`a` and `b` are one world: what the document carries to its printed precision, what a
    `.glb` carries exactly."""
    for name in ("size", "fps", "duration_s", "sh_probe"):
        if getattr(a, name) != getattr(b, name):
            _differ(name, getattr(a, name), getattr(b, name))
    ca, cb = a.camera, b.camera
    for name in ("geodesic", "delta_applied", "toric_target", "toric_framing", "toric_avoid"):
        if getattr(ca, name) != getattr(cb, name):
            _differ(f"camera.{name}", getattr(ca, name), getattr(cb, name))
    for name in ("toric_headroom", "toric_screen_x"):
        if not _close(getattr(ca, name), getattr(cb, name)):
            _differ(f"camera.{name}", getattr(ca, name), getattr(cb, name))
    for label, ka, kb in (("keys", ca.keys, cb.keys), ("base_keys", ca._base_keys, cb._base_keys)):
        if len(ka) != len(kb):
            _differ(f"camera.{label} count", len(ka), len(kb))
        for i, (x, y) in enumerate(zip(ka, kb)):
            # Base keys are stored with their times rounded to five decimals.
            t_tol = 1e-9 if label == "keys" else 5.1e-6
            if not (_close(x.t, y.t, t_tol) and _close(x.fov, y.fov) and _pose_close(x.to_se3(a.aspect), y.to_se3(b.aspect))):
                _differ(f"camera.{label}[{i}]", x, y)
    if [lt.id for lt in a.lights] != [lt.id for lt in b.lights]:
        _differ("light ids", [lt.id for lt in a.lights], [lt.id for lt in b.lights])
    for la, lb in zip(a.lights, b.lights):
        same = (
            (la.kind, la.color, la.image) == (lb.kind, lb.color, lb.image)
            and _close(la.intensity, lb.intensity)
            and _close(la.shadow, lb.shadow)
            and _close(la.size, lb.size)
            and all(_close(x, y) for x, y in zip(la.pos, lb.pos))
            and (la.sh_coeffs is None) == (lb.sh_coeffs is None)
            and all(_close(x, y, 2e-6) for x, y in zip(la.sh_coeffs or [], lb.sh_coeffs or []))
        )
        if not same:
            _differ(f"light {la.id}", la, lb)
    if [o.id for o in a.objects] != [o.id for o in b.objects]:
        _differ("object ids", [o.id for o in a.objects], [o.id for o in b.objects])
    grid = [i * 0.5 / a.fps for i in range(int(a.duration_s * a.fps * 2) + 3)]
    for oa, ob in zip(a.objects, b.objects):
        where = f"object {oa.id}"
        for name in ("kind", "visible", "material_mode", "physics", "parent_id", "title_text", "title_color", "time_scale", "time_offset"):
            if getattr(oa, name) != getattr(ob, name):
                _differ(f"{where}.{name}", getattr(oa, name), getattr(ob, name))
        for name in ("tall_world", "scale", "opacity", "roughness", "metallic", "emissive", "mass", "restitution", "friction", "title_size"):
            if not _close(getattr(oa, name), getattr(ob, name)):
                _differ(f"{where}.{name}", getattr(oa, name), getattr(ob, name))
        for name in ("mid_world", "bbox_min", "bbox_max"):
            if not all(_close(x, y) for x, y in zip(getattr(oa, name), getattr(ob, name))):
                _differ(f"{where}.{name}", getattr(oa, name), getattr(ob, name))
        ra, rb = _reset_copy(oa), _reset_copy(ob)
        for t in grid:
            if not _pose_close(oa.effective_pose_at(t), ob.effective_pose_at(t)):
                _differ(f"{where}.effective_pose_at({t})", oa.effective_pose_at(t), ob.effective_pose_at(t))
            if not _pose_close(ra.effective_pose_at(t), rb.effective_pose_at(t)):
                _differ(f"{where}.reset_edits().effective_pose_at({t})", ra.effective_pose_at(t), rb.effective_pose_at(t))
        ha = [(h.index, h.name, h.vertex_index) for h in oa.handles]
        hb = [(h.index, h.name, h.vertex_index) for h in ob.handles]
        anchors = zip((x for h in oa.handles for x in h.anchor_world), (y for h in ob.handles for y in h.anchor_world))
        if ha != hb or not all(_close(x, y, 5.1e-6) for x, y in anchors):
            _differ(f"{where}.handles", oa.handles, ob.handles)
        ta, tb = _moving_handle_tracks(oa), _moving_handle_tracks(ob)
        if sorted(ta) != sorted(tb):
            _differ(f"{where} edited handles", sorted(ta), sorted(tb))
        for k in ta:
            if len(ta[k]) != len(tb[k]) or not all(
                _close(t1, t2, 1e-6) and _pose_close(p1, p2, 2e-5) for (t1, p1), (t2, p2) in zip(ta[k], tb[k])
            ):
                _differ(f"{where} handle {k} track", ta[k], tb[k])
        if oa._owns_mesh() != ob._owns_mesh():
            _differ(f"{where} owns mesh", oa._owns_mesh(), ob._owns_mesh())
        if oa._owns_mesh():
            for label, x, y, dtype in (
                ("positions", oa._positions_gltf(), ob._positions_gltf(), "float32"),
                ("uvs", oa._mesh_uvs, ob._mesh_uvs, "float32"),
                ("triangles", oa._mesh_triangles, ob._mesh_triangles, "int64"),
                ("cage_joints", oa._cage_joints, ob._cage_joints, "int64"),
                ("cage_weights", oa._cage_weights, ob._cage_weights, "float32"),
            ):
                if (x is None) != (y is None) or (
                    x is not None and not np.array_equal(np.asarray(x, dtype=dtype), np.asarray(y, dtype=dtype))
                ):
                    _differ(f"{where}.{label}", "array", "array")
        if oa._atlas_png != ob._atlas_png or oa._specular_png != ob._specular_png:
            _differ(f"{where} images", "bytes", "bytes")
        if oa._atlas_stats != ob._atlas_stats:
            _differ(f"{where} atlas_stats", oa._atlas_stats, ob._atlas_stats)


def stamp(root: str | Path, *, runtime: bool = False) -> dict[str, tuple[str, int]]:
    """Every file under `root` with its SHA-256 and its modification time: equal stamps mean no
    file was added, removed, changed or written again. `kerfd`'s own journal files are left out."""
    out = {}
    for p in sorted(Path(root).rglob("*")):
        if p.is_file() and (runtime or not p.name.startswith(".kerf-runtime")):
            out[str(p.relative_to(root))] = (hashlib.sha256(p.read_bytes()).hexdigest(), p.stat().st_mtime_ns)
    return out


def asset_names(root: str | Path) -> set[str]:
    assets = Path(root) / "assets"
    return {p.name for p in assets.iterdir()} if assets.is_dir() else set()


def clip_line(doc: str, clip_id: str) -> str:
    found = re.search(rf"^\s*clip {re.escape(clip_id)} .*$", doc, re.M)
    if found is None:
        raise AssertionError(f"no clip `{clip_id}` in:\n{doc}")
    return found.group(0)


def set_line(doc: str, clip_id: str) -> str:
    """The `set` line right under a clip, where the SDK and the engine both write its parameters."""
    found = re.search(rf"^\s*clip {re.escape(clip_id)} .*\n\s*(set .*)$", doc, re.M)
    if found is None:
        raise AssertionError(f"no `set` line under clip `{clip_id}` in:\n{doc}")
    return found.group(1)


def keyed_handles(seed: int) -> str:
    """Keyframed cage handles the engine takes, in one of the spellings a document may hold:
    times in frames or seconds, handles by index or by name (one named as an easing is), three or
    six numbers written every way a number can be, and each kind of easing or none."""
    rnd = random.Random(seed)
    seconds = {12: "0.5s", 24: "1s"}
    numbers = ["0", "0.1", "-0.25", ".5", "-0", "1e-3", "10.", "+2"]
    keys = []
    for frame in sorted(rnd.sample(range(25), rnd.randint(1, 4))):
        at = seconds[frame] if frame in seconds and rnd.random() < 0.5 else f"{frame}f"
        handles = ";".join(
            f"{target}:" + ",".join(rnd.choice(numbers) for _ in range(rnd.choice([3, 6])))
            for target in rnd.sample(["0", "1", "2", "handle_1_x", "ease", "hold"], rnd.randint(1, 3))
        )
        keys.append(f"{at}:{handles}" + rnd.choice(["", ":linear", ":hold", ":ease", ":ease-in", ":ease-out", ":0.3,0,0.7,1"]))
    return "{" + " ".join(keys) + "}"


class WorldCase(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory(prefix="kerf_world_test_")
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()

    def need_kerf(self) -> str:
        try:
            return _find_kerf_bin()
        except FileNotFoundError:
            self.skipTest("no `kerf` binary found: set KERF_BIN or build one with `cargo build -p kerf-cli`")

    def ask_kerfd(self, kerfd_bin: str, operation: str, **fields) -> dict:
        """What the `kerfd` of this test's folder answers to `operation`, which it must take."""
        endpoint = subprocess.run(
            [kerfd_bin, "--dir", str(self.tmp), "--endpoint"], capture_output=True, text=True, check=True
        ).stdout.strip()
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as link:
            link.settimeout(60)
            link.connect(endpoint)
            request = {"protocolVersion": 1, "id": operation, "operation": operation, **fields}
            link.sendall((json.dumps(request) + "\n").encode("utf-8"))
            reply = b""
            while not reply.endswith(b"\n"):
                chunk = link.recv(65536)
                if not chunk:
                    break
                reply += chunk
        answer = json.loads(reply)
        self.assertTrue(answer.get("ok"), f"kerfd refused `{operation}`: {answer}")
        return answer

    def need_kerfd(self) -> tuple[str, str]:
        kerf_bin = self.need_kerf()
        if not hasattr(socket, "AF_UNIX"):
            self.skipTest("this test talks to `kerfd` over a Unix socket, which this platform lacks")
        named = os.environ.get("KERFD_BIN")
        beside = Path(kerf_bin).with_name("kerfd" + Path(kerf_bin).suffix)
        kerfd_bin = named if named and Path(named).is_file() else str(beside) if beside.is_file() else None
        if kerfd_bin is None:
            self.skipTest("no `kerfd` binary found: set KERFD_BIN or build one with `cargo build -p kerfd`")
        # A daemon started for a test leaves when its folder is removed; this bounds it anyway.
        patch = mock.patch.dict(os.environ, {"KERFD_IDLE_TIMEOUT": "120"})
        patch.start()
        self.addCleanup(patch.stop)
        return kerf_bin, kerfd_bin

    def kerf(self, *args: str, input_text: str | None = None) -> str:
        proc = subprocess.run([self.need_kerf(), *args], input=input_text, capture_output=True, text=True)
        if proc.returncode != 0:
            self.fail(f"`kerf {' '.join(args)}` failed ({proc.returncode}):\n{proc.stderr}\n{proc.stdout}")
        return proc.stdout


# -- the saved form --------------------------------------------------------------------------------


class SavedForm(WorldCase):
    @NEEDS_NUMPY
    def test_save_writes_project_kerf_and_glbs_named_by_the_sha256_of_their_bytes_and_nothing_else(self):
        w = full_world(self.tmp)
        self.assertEqual(w.save(), self.tmp / "project.kerf")
        files = sorted(stamp(self.tmp))
        self.assertEqual(files[-1], "project.kerf")
        self.assertFalse([f for f in files if f.endswith(LEGACY_SUFFIXES)], "a legacy sidecar was written")
        owners = []
        for rel in files[:-1]:
            named = re.fullmatch(r"assets/(\w+)_([0-9a-f]{12})\.glb", rel)
            self.assertIsNotNone(named, f"unexpected file `{rel}`")
            self.assertEqual(named.group(2), hashlib.sha256((self.tmp / rel).read_bytes()).hexdigest()[:12], rel)
            owners.append(named.group(1))
        # One file per mesh object (the title has none) and the world anchor.
        self.assertEqual(sorted(owners), ["actor", "ghost", "lost", "prop", "shell", "world"])
        doc = (self.tmp / "project.kerf").read_text(encoding="utf-8")
        for obj in w.objects:
            if obj.kind != "title_3d":
                self.assertEqual(obj.glb_path.name, f"{obj.id}_{obj.content_hash(w.duration_s)}.glb")
                self.assertIn(f'file="assets/{obj.glb_path.name}"', doc)
        self.assertIn("enabled=false", clip_line(doc, "ghost"))
        self.assertIn("enabled=false", clip_line(doc, "world_meta"))
        self.assertNotIn("enabled=false", clip_line(doc, "actor"))

    @NEEDS_NUMPY
    def test_what_a_clip_declares_never_writes_a_glb_and_canonical_content_gets_a_new_name(self):
        """An object `.glb` is immutable: a clip-level edit leaves every one alone, and changed
        canonical content is written under a new name beside the old file."""
        w = full_world(self.tmp)
        w.save()
        before = {k: v for k, v in stamp(self.tmp).items() if not k.startswith("assets/world_") and k != "project.kerf"}
        actor, shell = w.obj("actor"), w.obj("shell")
        actor.offset_se3(dx=0.2, ry=30.0).set_material_mode("relightable_pbr", roughness=0.3).set_scale(1.5)
        actor.set_collider("dynamic", mass=2.0)
        actor.opacity = 0.5
        actor.parent_to("shell").hide()
        shell.handle(1).translate(0.03, 0.0, 0.0)
        w.camera.compose_delta(orbit_yaw=5.0)
        w.save()
        after = {k: v for k, v in stamp(self.tmp).items() if not k.startswith("assets/world_") and k != "project.kerf"}
        self.assertEqual(after, before)

        old_name = shell.glb_path.name
        shell.handle(0).translate(0.05, 0.0, 0.0, at=0.5)  # a handle that moves over time is cage animation
        w.save()
        self.assertNotEqual(shell.glb_path.name, old_name)
        now = stamp(self.tmp)
        self.assertEqual(now[f"assets/{old_name}"], before[f"assets/{old_name}"])
        self.assertIn(f"assets/{shell.glb_path.name}", now)
        self.assertEqual({k: v for k, v in now.items() if k in before}, before)

    def test_the_anchor_id_is_reserved(self):
        w = World(out_dir=self.tmp)
        with self.assertRaisesRegex(ValueError, "world_meta"):
            w.add_title("world_meta", "no")
        with self.assertRaisesRegex(ValueError, "world_meta"):
            w.add_scene3d("world_meta", triangle())
        self.assertEqual(w.objects, [])

    @NEEDS_NUMPY
    def test_the_specular_record_is_exact_in_the_glb_and_agrees_with_atlas_stats(self):
        """The specular image and its three coefficients live in the object's `.glb`, at full
        float precision, and say what `atlas_stats` says."""
        w = World(size=(640, 360), fps=30.0, duration_s=1.0, out_dir=self.tmp)
        obj = w._register_obj(baked("lit", 5, spec=True))
        w.save()
        doc = read_glb(obj.glb_path)
        record = doc.material_extras(0)["specularImage"]
        self.assertEqual(
            json.dumps(doc.material_extras(0), separators=(",", ":")),
            '{"specularImage":{"direction_world":[0.6,-0.64,0.48],"exponent":31.4159265,"gain":0.123456789012,"index":1}}',
        )
        self.assertEqual(doc.texture_image_bytes(record["index"]), obj._specular_png)
        self.assertEqual(doc.texture_image_bytes(0), obj._atlas_png)
        stats = doc.asset_extras["kerf"]["atlas_stats"]
        self.assertEqual(
            (record["gain"], record["exponent"], record["direction_world"]),
            (stats["specular_gain"], stats["specular_exponent"], stats["specular_dir_world"]),
        )

        loaded = World.load(self.tmp).obj("lit")
        self.assertEqual(loaded._specular_png, obj._specular_png)
        self.assertEqual(loaded._atlas_stats, obj._atlas_stats)
        rebuilt = read_glb(loaded.rebuild_glb(self.tmp / "again.glb", 1.0))
        self.assertEqual(
            json.dumps(rebuilt.material_extras(0), separators=(",", ":")),
            json.dumps(doc.material_extras(0), separators=(",", ":")),
        )
        self.assertEqual((self.tmp / "again.glb").read_bytes(), doc.to_glb_bytes())

        for broken in ({"specular_gain": None}, {"specular_exponent": float("nan")}, {"specular_dir_world": [0.6, -0.64]}):
            bad = baked("bad", 5, spec=True)
            bad._atlas_stats = {k: v for k, v in {**bad._atlas_stats, **broken}.items() if v is not None}
            with self.assertRaises(ValueError, msg=f"{broken} was written"):
                bad.rebuild_glb(self.tmp / "bad.glb", 1.0)


# -- the seven invariants --------------------------------------------------------------------------


class Invariants(WorldCase):
    @NEEDS_NUMPY
    def test_i1_save_load_save_changes_no_hash_no_name_no_byte_and_writes_nothing(self):
        """I1: save -> load -> save leaves every object's `content_hash()`, every `.glb` name and
        every `.glb` byte unchanged, and the second save writes no file."""
        for case, build in enumerate([full_world, *(lambda d, s=s: random_world(s, d) for s in (3, 17, 58, 101))]):
            with self.subTest(case=case):
                root = self.tmp / f"w{case}"
                a = build(root)
                a.save()
                first = stamp(root)
                b = World.load(root)
                for obj in a.objects:
                    if obj.kind != "title_3d":
                        self.assertEqual(b.obj(obj.id).content_hash(b.duration_s), obj.content_hash(a.duration_s), obj.id)
                b.save()
                self.assertEqual(stamp(root), first)
                World.load(root).save()
                self.assertEqual(stamp(root), first)
                # Built again from what was loaded, an object's `.glb` is the same file.
                for obj in World.load(root).objects:
                    if obj._owns_mesh():
                        saved = obj.glb_path.read_bytes()
                        again = obj.rebuild_glb(self.tmp / f"again{case}" / f"{obj.id}.glb", b.duration_s)
                        self.assertEqual(again.read_bytes(), saved, obj.id)

    def test_i2_worlds_without_any_object_glb_round_trip(self):
        """I2: an empty world and a titles-only world, with a camera delta and an SH probe, come
        back whole, and no object `.glb` is written for them."""

        def empty(root: Path) -> World:
            return World(size=(320, 180), fps=24.0, duration_s=1.5, out_dir=root)

        def empty_with_camera(root: Path) -> World:
            w = empty(root)
            w.camera = WorldCamera([CameraKey(t=0.0, z=-2.0, pan=10.0), CameraKey(t=1.0, x=0.2, z=-1.8, fov=50.0)], aspect=w.aspect)
            w.camera.compose_delta(dx=0.1, orbit_yaw=15.0, fov_delta=-3.0)
            w.sh_probe = {"ambient_rgb": [0.1, 0.2, 0.3], "key_intensity": 1.1, "sh9_rgb": [[0.25] * 9] * 3}
            return w

        def titles_only(root: Path) -> World:
            w = empty_with_camera(root)
            w.add_title("t_shown", 'Say "hi" #1', pos=(0.1, -0.2, 0.3), rot=(0, 20, 0), size=0.09, color="#12ab9f")
            w.add_title("t_hidden", "Hidden", pos=(-0.2, 0.1, 0.0)).hide()
            w.obj("t_shown").offset_se3(dx=0.05, ry=10.0)
            return w

        for build, anchored in ((empty, False), (empty_with_camera, True), (titles_only, True)):
            with self.subTest(world=build.__name__):
                root = self.tmp / build.__name__
                a = build(root)
                a.save()
                names = asset_names(root)
                self.assertEqual(len(names), 1 if anchored else 0, names)
                self.assertTrue(all(re.fullmatch(r"world_[0-9a-f]{12}\.glb", n) for n in names), names)
                b = World.load(root)
                assert_worlds_equal(a, b)
                first = stamp(root)
                b.save()
                self.assertEqual(stamp(root), first)
        hidden = World.load(self.tmp / "titles_only").obj("t_hidden")
        self.assertFalse(hidden.visible)
        self.assertEqual(hidden.title_text, "Hidden")
        self.assertIn("enabled=false", clip_line((self.tmp / "titles_only" / "project.kerf").read_text(), "t_hidden"))

    @NEEDS_NUMPY
    def test_i2_a_hidden_object_keeps_its_clip_switched_off_and_all_of_its_content(self):
        """I2: `visible=False` is the clip's `enabled=false`: the object, its `.glb` and its edits
        are all still there, and showing it again is one clip parameter."""
        a = World(size=(640, 360), fps=30.0, duration_s=1.0, out_dir=self.tmp)
        ghost = baked("ghost", 4, handles=3, spec=True)
        ghost.base_track = moving_base(ghost.mid_world)
        a._register_obj(ghost).offset_se3(dx=0.1, ry=25.0).hide()
        ghost.handle(2).translate(0.02, 0.01, 0.0)
        a.add_scene3d("prop", triangle(), pos=(0.1, 0.0, 0.2), parent=ghost).hide()
        a.save()
        doc = (self.tmp / "project.kerf").read_text(encoding="utf-8")
        self.assertIn("enabled=false", clip_line(doc, "ghost"))
        self.assertIn("enabled=false", clip_line(doc, "prop"))
        self.assertTrue(ghost.glb_path.is_file())

        b = World.load(self.tmp)
        self.assertEqual([(o.id, o.visible) for o in b.objects], [("ghost", False), ("prop", False)])
        assert_worlds_equal(a, b)
        object_files = {k: v for k, v in stamp(self.tmp).items() if re.match(r"assets/(ghost|prop)_", k)}
        self.assertEqual(len(object_files), 2)
        b.obj("ghost").show()
        b.save()
        self.assertEqual({k: v for k, v in stamp(self.tmp).items() if re.match(r"assets/(ghost|prop)_", k)}, object_files)
        self.assertNotIn("enabled=false", clip_line((self.tmp / "project.kerf").read_text(encoding="utf-8"), "ghost"))
        a.obj("ghost").show()
        assert_worlds_equal(a, World.load(self.tmp))

    def test_i3_pbr_scalars_survive_unlit_toggles_across_save_and_load(self):
        """I3: `roughness`, `metallic` and `emissive`, set in either material mode, come back
        after save -> load and a switch to `relightable_pbr`, and no switch writes a `.glb`."""
        a = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=self.tmp)
        a.add_scene3d("was_pbr", triangle(), pos=(0.1, 0.0, 0.3)).set_material_mode(
            "relightable_pbr", roughness=0.37, metallic=0.81, emissive=1.25
        )
        a.obj("was_pbr").set_material_mode("unlit_footage")
        a.add_scene3d("set_unlit", triangle(), pos=(-0.1, 0.0, 0.3)).set_material_mode(
            "unlit_footage", roughness=0.2, metallic=0.3, emissive=0.4
        )
        a.add_scene3d("plain", triangle(), pos=(0.0, 0.1, 0.3)).set_material_mode("unlit_footage")
        a.save()
        names = asset_names(self.tmp)
        doc = (self.tmp / "project.kerf").read_text(encoding="utf-8")
        self.assertNotIn("roughness", doc)  # an unlit clip does not say them: only the anchor can

        b = World.load(self.tmp)
        assert_worlds_equal(a, b)
        want = {"was_pbr": (0.37, 0.81, 1.25), "set_unlit": (0.2, 0.3, 0.4), "plain": (None, None, 0.0)}
        for oid, scalars in want.items():
            obj = b.obj(oid)
            self.assertEqual(obj.material_mode, "unlit_footage")
            self.assertEqual((obj.roughness, obj.metallic, obj.emissive), scalars, oid)
            obj.set_material_mode("relightable_pbr")
        b.save()
        self.assertEqual({n for n in asset_names(self.tmp) if not n.startswith("world_")}, {n for n in names if not n.startswith("world_")})
        doc = (self.tmp / "project.kerf").read_text(encoding="utf-8")
        self.assertRegex(doc, r"clip was_pbr [^\n]*\n\s*set [^\n]*unlit=false[^\n]*roughness=0\.37 metallic=0\.81 emissive=1\.25")
        c = World.load(self.tmp)
        for oid, scalars in want.items():
            self.assertEqual((c.obj(oid).material_mode, c.obj(oid).roughness, c.obj(oid).metallic, c.obj(oid).emissive), ("relightable_pbr", *scalars))
            c.obj(oid).set_material_mode("unlit_footage")
        c.save()
        d = World.load(self.tmp)
        for oid, scalars in want.items():
            self.assertEqual((d.obj(oid).material_mode, d.obj(oid).roughness, d.obj(oid).metallic, d.obj(oid).emissive), ("unlit_footage", *scalars))

    def test_i4_duration_and_clip_dur_do_not_drift_over_five_round_trips(self):
        """I4: `duration_s` is the same float and every clip's `dur` the same text after five
        consecutive save -> load round trips, at any frame rate and any length."""
        cases = [(30.0, 2.0), (29.97, 1.234567), (23.976, 0.5), (24.0, 1 / 3), (60.0, 2.0000001), (25.0, 0.04), (30.0, 10 / 3), (59.94, 7.77), (30.0, 0.049)]
        for fps, duration in cases:
            with self.subTest(fps=fps, duration=duration):
                root = self.tmp / f"{fps}_{duration}"
                w = World(size=(320, 180), fps=fps, duration_s=duration, out_dir=root)
                w.add_title("t", "T")
                w.add_scene3d("p", triangle(), pos=(0.1, 0.0, 0.3))
                w.add_light("l", kind="point", pos=(0.0, -0.5, -0.5))
                first_duration = w.duration_s
                w.save()
                doc = (root / "project.kerf").read_text(encoding="utf-8")
                first_durs = re.findall(r" dur=(\S+)", doc)
                self.assertEqual(len(first_durs), len(re.findall(r"^\s*clip ", doc, re.M)))
                self.assertGreaterEqual(len(first_durs), 4)
                # One whole frame more than the world is long, so its last moment renders.
                self.assertEqual(set(first_durs), {f"{int(first_duration * fps + 0.5) + 1}f"})
                for trip in range(5):
                    w = World.load(root)
                    self.assertEqual((w.duration_s, w.fps), (first_duration, fps), f"round trip {trip}")
                    w.save()
                    durs = re.findall(r" dur=(\S+)", (root / "project.kerf").read_text(encoding="utf-8"))
                    self.assertEqual(durs, first_durs, f"round trip {trip}")

    @NEEDS_NUMPY
    def test_i5_resets_after_a_load_restore_what_they_restored_before_the_save(self):
        """I5: on a loaded world, `reset_edits()` and `camera.reset_delta()` give the base track,
        the base camera keys and the handle state they gave before the world was saved."""

        def edited(root: Path) -> World:
            w = full_world(root)
            w.obj("shell").handle(0).rotate_deg(0.0, 0.0, 20.0, at=0.0).translate(0.04, 0.0, 0.0, at=1.0)
            w.obj("actor").offset_se3(dz=0.1, rx=8.0, at=1.0)
            w.obj("ghost").retime(2.0, 0.1).set_pose(0.2, 0.1, 0.4, ry=40.0)
            w.obj("prop").set_pose(0.5, 0.2, -0.1, rx=15.0, at=0.5)
            w.obj("lost").offset_se3(dy=0.2)
            w.obj("ttl").offset_se3(dx=-0.1, ry=30.0)
            return w

        edited(self.tmp / "saved").save()
        before, after = edited(self.tmp / "never_saved"), World.load(self.tmp / "saved")
        assert_worlds_equal(before, after)
        untouched = full_world(self.tmp / "untouched")
        for w in (before, after):
            for obj in w.objects:
                obj.reset_edits()
            w.camera.reset_delta()
        assert_worlds_equal(before, after)
        for obj in after.objects:
            source = untouched.obj(obj.id)
            self.assertTrue(all(d.is_identity() for _, d in obj.delta_track), obj.id)
            self.assertEqual(obj.format_static_handles(), "", obj.id)
            self.assertFalse(obj.has_animated_handle_edits(), obj.id)
            self.assertEqual(len(obj.base_track), len(source.base_track), obj.id)
            for (t1, p1), (t2, p2) in zip(obj.base_track, source.base_track):
                self.assertEqual(t1, t2, obj.id)
                self.assertTrue(_pose_close(p1, p2, 1e-5), f"{obj.id} base at {t1}")
        self.assertFalse(after.camera.delta_applied)
        self.assertEqual(len(after.camera.keys), 3)
        for got, base in zip(after.camera.keys, [CameraKey(t=0.0, z=-2.4, fov=40.0), CameraKey(t=1.0, x=0.1, y=-0.05, z=-2.3, pan=4.0, tilt=-2.0, fov=42.0), CameraKey(t=2.0, x=0.2, y=-0.05, z=-2.2, pan=9.0, tilt=-3.0, roll=1.0, fov=44.0)]):
            self.assertEqual(got.t, base.t)
            for name in ("x", "y", "z", "pan", "tilt", "roll", "fov"):
                self.assertAlmostEqual(getattr(got, name), getattr(base, name), places=5, msg=name)
        # With its cage animation gone, the shell is the file it was before that edit.
        after.save(self.tmp / "reset")
        untouched.obj("shell").reset_edits()
        self.assertEqual(after.obj("shell").content_hash(after.duration_s), untouched.obj("shell").content_hash(untouched.duration_s))

    @NEEDS_NUMPY
    def test_i6_a_dry_run_writes_no_file(self):
        """I6: `stage_proposal(dry_run=True)` writes nothing anywhere under the world directory,
        whether or not the world was saved before, and names the files a real run would write."""
        self.need_kerf()
        fresh = full_world(self.tmp / "fresh")
        # `add_scene3d` has put its two `.glb`s there already; nothing else is, and nothing else comes.
        before = stamp(self.tmp / "fresh", runtime=True)
        self.assertEqual(sorted(n.split("_")[0] for n in before), ["assets/lost", "assets/prop"])
        out = fresh.stage_proposal(dry_run=True)
        self.assertEqual(stamp(self.tmp / "fresh", runtime=True), before)
        self.assertEqual((out["ok"], out["mode"], out["dry_run"]), (True, "proposal_dry_run", True))
        self.assertEqual(
            sorted(n.split("_")[0] for n in out["new_assets"]), ["assets/actor", "assets/ghost", "assets/shell", "assets/world"]
        )
        self.assertIn("clip actor", out["diff"])
        empty = World(out_dir=self.tmp / "empty")
        empty.add_title("t", "T")
        self.assertEqual(empty.stage_proposal(dry_run=True)["new_assets"], [])
        self.assertEqual(list((self.tmp / "empty").iterdir()), [])

        saved = full_world(self.tmp / "saved")
        saved.save()
        before = stamp(self.tmp / "saved", runtime=True)
        saved.obj("shell").handle(0).translate(0.05, 0.0, 0.0, at=0.5)  # new canonical content: a new `.glb`
        saved.obj("ttl").offset_se3(dx=0.1)  # an edit to an object without a `.glb`: a new anchor
        out = saved.stage_proposal(dry_run=True)
        self.assertEqual(stamp(self.tmp / "saved", runtime=True), before)
        self.assertEqual(sorted(n.split("_")[0] for n in out["new_assets"]), ["assets/shell", "assets/world"])
        self.assertFalse([n for n in out["new_assets"] if (self.tmp / "saved" / n).exists()])
        self.assertIn("shell", out["diff"])
        # The dry run did not settle anything in the world either: a real save still writes them.
        saved.save()
        self.assertTrue(all((self.tmp / "saved" / n).is_file() for n in out["new_assets"]))

    @NEEDS_NUMPY
    def test_i6_stage_then_reject_leaves_the_directory_as_it_was(self):
        """I6: after `stage_proposal` -> `discard_proposal`, the directory holds exactly the
        files it held before, `project.kerf` byte for byte, and loads as the pre-proposal world."""
        kerf_bin, kerfd_bin = self.need_kerfd()
        w = full_world(self.tmp)
        w.save()
        # `kerfd` writes the document in its own spelling when it first takes the folder.
        self.kerf("--dir", str(self.tmp), "--kerfd", kerfd_bin, "proposals")
        before_world = World.load(self.tmp)
        before = stamp(self.tmp)

        edited = World.load(self.tmp)
        edited.obj("shell").handle(0).translate(0.05, 0.0, 0.0, at=0.5)  # a new object `.glb`
        edited.obj("ttl").offset_se3(dx=0.1)  # a new anchor
        edited.obj("actor").offset_se3(dx=0.2)
        edited.camera.compose_delta(orbit_yaw=4.0)
        staged = edited.stage_proposal(kerfd=kerfd_bin)
        self.assertEqual((staged["ok"], staged["mode"], staged["status"]), (True, "proposal", "awaiting_review"))
        self.assertEqual(sorted(n.split("_")[0] for n in staged["new_assets"]), ["assets/shell", "assets/world"])
        during = stamp(self.tmp)
        self.assertEqual(during["project.kerf"], before["project.kerf"])
        self.assertEqual(sorted(set(during) - set(before)), sorted(staged["new_assets"]))
        assert_worlds_equal(before_world, World.load(self.tmp))

        gone = edited.discard_proposal(staged["proposalId"], kerfd=kerfd_bin)
        self.assertEqual(gone, {"rejected": staged["proposalId"], "removed": staged["new_assets"], "kept": []})
        self.assertEqual(stamp(self.tmp), before)
        assert_worlds_equal(before_world, World.load(self.tmp))
        self.assertNotIn("proposal-", self.kerf("--dir", str(self.tmp), "--kerfd", kerfd_bin, "proposals"))

    @NEEDS_NUMPY
    def test_i6_a_file_another_waiting_proposal_names_is_never_removed(self):
        """I6: rejecting a proposal removes only files nothing else names: one that a proposal
        still waiting also names stays."""
        kerf_bin, kerfd_bin = self.need_kerfd()
        w = full_world(self.tmp)
        w.save()
        first = World.load(self.tmp)
        first.obj("shell").handle(0).translate(0.05, 0.0, 0.0, at=0.5)
        one = first.stage_proposal(kerfd=kerfd_bin, author="one")
        second = World.load(self.tmp)
        second.obj("shell").handle(0).translate(0.05, 0.0, 0.0, at=0.5)
        second.obj("actor").offset_se3(dx=0.1)
        two = second.stage_proposal(kerfd=kerfd_bin, author="two")
        shared = [n for n in one["new_assets"] if n.startswith("assets/shell_")]
        self.assertEqual(len(shared), 1)
        self.assertEqual(two["new_assets"], [])  # the first proposal already wrote the file both name

        gone = first.discard_proposal(one["proposalId"], kerfd=kerfd_bin)
        self.assertEqual((gone["removed"], gone["kept"]), ([], shared))
        self.assertTrue((self.tmp / shared[0]).is_file())
        self.kerf("--dir", str(self.tmp), "--kerfd", kerfd_bin, "accept", two["proposalId"], "--yes")
        assert_worlds_equal(second, World.load(self.tmp))

    @NEEDS_NUMPY
    def test_i6_accept_then_undo_and_redo_find_every_glb_they_need(self):
        """I6: an accepted proposal's files are never removed, so after an undo the world loads
        as the pre-proposal world from the old `.glb`s, and after a redo as the edited one."""
        kerf_bin, kerfd_bin = self.need_kerfd()
        ask = functools.partial(self.ask_kerfd, kerfd_bin)

        w = full_world(self.tmp)
        w.save()
        self.kerf("--dir", str(self.tmp), "--kerfd", kerfd_bin, "proposals")
        before_world = World.load(self.tmp)
        before = stamp(self.tmp)
        edited = World.load(self.tmp)
        edited.obj("shell").handle(0).translate(0.05, 0.0, 0.0, at=0.5)
        edited.obj("actor").offset_se3(dx=0.2)
        staged = edited.stage_proposal(kerfd=kerfd_bin)
        self.kerf("--dir", str(self.tmp), "--kerfd", kerfd_bin, "accept", staged["proposalId"], "--yes")
        assert_worlds_equal(edited, World.load(self.tmp))

        with self.assertRaises(RuntimeError):
            edited.discard_proposal(staged["proposalId"], kerfd=kerfd_bin)
        self.assertTrue(all((self.tmp / n).is_file() for n in staged["new_assets"]))

        revision = ask("get_state")["state"]["revision"]
        undone = ask("undo", actor="ui", idempotencyKey="undo-1", baseRevision=revision)
        assert_worlds_equal(before_world, World.load(self.tmp))
        now = stamp(self.tmp)
        self.assertEqual({k: v for k, v in now.items() if k in before and k != "project.kerf"}, {k: v for k, v in before.items() if k != "project.kerf"})
        self.assertTrue(all(n in now for n in staged["new_assets"]))

        ask("redo", actor="ui", idempotencyKey="redo-1", baseRevision=undone["state"]["revision"])
        assert_worlds_equal(edited, World.load(self.tmp))

    @NEEDS_NUMPY
    def test_a_world_built_again_writes_the_lights_it_brings_over_the_ones_it_brought(self):
        """A script that builds its world afresh on every run and saves it into a document that
        holds more than the world: the lights the SDK brings for a relightable object are the
        same clips each time, not more of them."""
        self.need_kerf()

        def build() -> World:
            w = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=self.tmp)
            w._register_obj(baked("m", 9, handles=0, spec=False)).set_material_mode("relightable_pbr", roughness=0.4)
            return w

        doc_path = build().save()
        first = doc_path.read_text(encoding="utf-8")
        note = '  track T9 video\n    clip note gen=title@1 at=0f dur=24f\n      set text="hi"\n'
        doc_path.write_text(first.rstrip("\n") + "\n" + note, encoding="utf-8")
        for _ in range(3):
            build().save()
        doc = doc_path.read_text(encoding="utf-8")
        self.assertIn("clip note ", doc)
        self.assertEqual(doc.count("gen=light"), first.count("gen=light"))
        self.assertEqual(World.load(self.tmp).lights, [])

    @NEEDS_NUMPY
    def test_an_edit_that_brings_its_own_light_stages_again_after_it_was_undone(self):
        """Making an object relightable in a world with no light has the SDK write a light under
        an id of its choosing. Undoing the accepted proposal deletes that clip, and a document
        never gives a deleted id out again: staging the same edit once more still works, the
        accepted world loads as the edited one with no light of its own, and the engine's sheet
        is the SDK's."""
        kerf_bin, kerfd_bin = self.need_kerfd()
        ask = functools.partial(self.ask_kerfd, kerfd_bin)

        w = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=self.tmp)
        w._register_obj(baked("m", 9, handles=0, spec=False))
        w.save()
        self.kerf("--dir", str(self.tmp), "--kerfd", kerfd_bin, "proposals")
        unlit = World.load(self.tmp)

        def stage_and_accept() -> World:
            edited = World.load(self.tmp)
            edited.obj("m").set_material_mode("relightable_pbr", roughness=0.4, metallic=0.2)
            staged = edited.stage_proposal(kerfd=kerfd_bin)
            self.kerf("--dir", str(self.tmp), "--kerfd", kerfd_bin, "accept", staged["proposalId"], "--yes")
            return edited

        edited = stage_and_accept()
        self.assertGreater((self.tmp / "project.kerf").read_text(encoding="utf-8").count("gen=light"), 0)
        ask("undo", actor="ui", idempotencyKey="undo-1", baseRevision=ask("get_state")["state"]["revision"])
        assert_worlds_equal(unlit, World.load(self.tmp))

        again = stage_and_accept()
        assert_worlds_equal(edited, again)
        loaded = World.load(self.tmp)
        assert_worlds_equal(edited, loaded)
        self.assertEqual(loaded.lights, [])
        sheet = _normal_zeros(json.loads(self.kerf("world", "sheet", str(self.tmp))))
        self.assertEqual(sheet, _normal_zeros(loaded.matrix_sheet()))
        self.assertEqual(sheet["lights"], [])
        first = stamp(self.tmp)
        loaded.save()
        self.assertEqual(stamp(self.tmp), first)
        # A light the SDK wrote is the world's own once the document changes it, however
        # little: both sheets then list it.
        changed = self.tmp.with_name(self.tmp.name + "_changed")
        shutil.copytree(self.tmp, changed, ignore=shutil.ignore_patterns(".kerf*"))
        self.addCleanup(shutil.rmtree, changed, True)
        doc = (changed / "project.kerf").read_text(encoding="utf-8")
        self.assertEqual(doc.count("intensity=1.1 "), 1)
        (changed / "project.kerf").write_text(doc.replace("intensity=1.1 ", "intensity=1.1004 "), encoding="utf-8")
        lit = World.load(changed)
        self.assertEqual(len(lit.lights), 2)
        self.assertEqual(
            _normal_zeros(json.loads(self.kerf("world", "sheet", str(changed)))), _normal_zeros(lit.matrix_sheet())
        )
        # Drawn unlit again the world needs no light: the SDK switches its own off, and a light
        # that is switched off is on neither sheet.
        loaded.obj("m").set_material_mode("unlit_footage")
        loaded.save()
        self.assertIn("gen=light", (self.tmp / "project.kerf").read_text(encoding="utf-8"))
        sheet = _normal_zeros(json.loads(self.kerf("world", "sheet", str(self.tmp))))
        self.assertEqual(sheet, _normal_zeros(World.load(self.tmp).matrix_sheet()))
        self.assertEqual(sheet["lights"], [])


# -- a world saved before its document held it ------------------------------------------------------


class WorldJsonOfBefore(WorldCase):
    def test_a_folder_with_no_world_says_what_it_looked_for(self):
        """With no `project.kerf`, `load` raises `FileNotFoundError` naming it."""
        for missing in (self.tmp, self.tmp / "nowhere"):
            with self.assertRaises(FileNotFoundError) as caught:
                World.load(missing)
            self.assertIn("project.kerf", str(caught.exception))
            self.assertNotIn("world.json", str(caught.exception))

    def test_a_world_json_is_not_read_and_the_refusal_says_what_to_do_with_it(self):
        """A `world.json` manifest is what a world was saved as before its document held it.
        It is not read, by its folder or by its own name, and nothing of it is touched; a
        document beside it is the world, whatever the manifest says."""
        manifest = self.tmp / "world.json"
        manifest.write_text('{"schema":"kerf.world.v1","size":[320,180],"camera":{},"objects":[]}', encoding="utf-8")
        for asked in (self.tmp, manifest):
            with self.assertRaisesRegex(FileNotFoundError, r"world\.json.*no longer read"):
                World.load(asked)
        # A path that is not there says nothing of the manifest beside it.
        with self.assertRaises(FileNotFoundError) as caught:
            World.load(self.tmp / "typo")
        self.assertNotIn("world.json", str(caught.exception))
        self.assertEqual(sorted(f.name for f in self.tmp.iterdir()), ["world.json"])

        self.need_kerf()
        saved = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=self.tmp)
        saved.add_title("ttl", "Hi")
        saved.save()
        self.assertTrue(manifest.is_file())
        self.assertEqual([o.id for o in World.load(self.tmp).objects], ["ttl"])
        # Nor is a manifest taken as the place of a world read from a document: a folder is,
        # there yet or not.
        with self.assertRaisesRegex(FileNotFoundError, r"world\.json.*no longer read"):
            World.from_project(self.tmp, world_dir=manifest)
        self.assertEqual(World.from_project(self.tmp, world_dir=self.tmp / "new").out_dir, self.tmp / "new")


# -- round trips -----------------------------------------------------------------------------------


class RoundTrips(WorldCase):
    @NEEDS_NUMPY
    def test_random_worlds_come_back_equal_and_saving_them_again_changes_nothing(self):
        """For any world, `load(save(w))` equals `w`, and saving the loaded world changes no file."""
        for seed in range(150):
            with self.subTest(seed=seed):
                root = self.tmp / f"s{seed}"
                a = random_world(seed, root)
                a.save()
                # The clips say every parameter they have a word for: the anchor repeats none.
                for name in asset_names(root):
                    if name.startswith("world_"):
                        said = read_glb(root / "assets" / name).asset_extras["kerf"].get("objects") or {}
                        self.assertEqual([oid for oid, rec in said.items() if "fields" in rec], [])
                b = World.load(root)
                assert_worlds_equal(a, b)
                first = stamp(root)
                b.save()
                self.assertEqual(stamp(root), first)
                assert_worlds_equal(a, World.load(root))

    @NEEDS_NUMPY
    def test_a_tilt_of_plus_or_minus_90_degrees_round_trips(self):
        """At a tilt of +-90 degrees pan and roll turn about one axis, so many Euler triples say
        one pose: the pose that comes back is the same one, for the camera and for an object,
        and it is written the same way again. That holds too when the camera goes from +90 to
        -90: a half turn, which unwraps either way, as exact or as float arithmetic leaves it."""
        cases = ((90.0, 90.0, True), (-90.0, -90.0, True), (90.0, -90.0, False), (90.0, -90.0 - 1e-9, False), (-90.0, 90.0 + 1e-9, False))
        for case, (sign, last_tilt, camera_edit) in enumerate(cases):
            with self.subTest(tilt=sign, last_tilt=last_tilt):
                root = self.tmp / f"tilt{case}"
                a = World(size=(640, 360), fps=30.0, duration_s=1.0, out_dir=root)
                a.camera = WorldCamera(
                    [CameraKey(t=0.0, z=-2.0, pan=35.0, tilt=sign, roll=-20.0), CameraKey(t=1.0, x=0.1, z=-2.0, pan=80.0, tilt=last_tilt, roll=10.0)],
                    aspect=a.aspect,
                )
                if camera_edit:
                    a.camera.compose_delta(dx=0.05)
                straight = baked("straight", 1, handles=0, spec=False)
                straight.base_track = [
                    (0.0, SE3.from_kerf_euler_deg(sign, 30.0, 45.0, straight.mid_world)),
                    (0.5, SE3.from_kerf_euler_deg(sign, 70.0, 10.0, straight.mid_world)),
                    (1.0, SE3.from_kerf_euler_deg(sign, -40.0, -80.0, straight.mid_world)),
                ]
                a._register_obj(straight).offset_se3(dx=0.1, rz=15.0)
                a.add_scene3d("posed", triangle(), pos=(0.1, 0.2, 0.3), rot=(sign, 60.0, -30.0)).set_pose(0.0, 0.1, 0.4, rx=sign, ry=-120.0, rz=75.0, at=1.0)
                a.add_title("ttl", "Up", rot=(sign, 10.0, 20.0))
                a.save()
                b = World.load(root)
                assert_worlds_equal(a, b)
                first = stamp(root)
                b.save()
                self.assertEqual(stamp(root), first)
                self.assertAlmostEqual(abs(b.camera.keys[0].tilt), 90.0, places=4)

    @NEEDS_NUMPY
    def test_edits_made_in_the_document_are_what_loads(self):
        """The document is the truth: what an editor changes in `project.kerf` is what loads. For
        an object whose base its `.glb` holds, the change is an edit `reset_edits()` takes off."""
        a = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=self.tmp)
        a._register_obj(baked("b", 9, handles=0, spec=False, center=(0.16, 0.0, 0.5)))
        a.add_scene3d("q", triangle(), pos=(-0.16, 0.1, 0.5), height=0.3)
        a.add_light("key", kind="point", pos=(0.0, -0.5, -0.5), intensity=1.0)
        doc_path = a.save()
        doc = doc_path.read_text(encoding="utf-8")
        base_z = a.obj("b").effective_pose_at(0.0).t[2]
        edited = doc.replace(clip_line(doc, "q"), clip_line(doc, "q") + " enabled=false")
        edited, moved_count = re.subn(r"(clip b [^\n]*\n\s*set [^\n]*? )z=\S+ ", r"\1z=0.75 ", edited)
        edited = edited.replace("intensity=1", "intensity=2.5")
        self.assertEqual((moved_count, edited.count("enabled=false"), edited.count("intensity=2.5")), (1, 1, 1))
        doc_path.write_text(edited, encoding="utf-8")

        b = World.load(self.tmp)
        self.assertFalse(b.obj("q").visible)
        self.assertEqual(b.light("key").intensity, 2.5)
        moved = b.obj("b")
        # To the five decimals the document prints.
        self.assertAlmostEqual(moved.effective_pose_at(0.0).t[2], 0.75, delta=5e-6)
        self.assertAlmostEqual(moved.delta_track[0][1].t[2], 0.75 - base_z, delta=1e-5)
        self.assertEqual(moved.content_hash(1.0), a.obj("b").content_hash(1.0))
        moved.reset_edits()
        self.assertTrue(_pose_close(moved.effective_pose_at(0.0), a.obj("b").effective_pose_at(0.0), 1e-6))
        first = stamp(self.tmp)
        World.load(self.tmp).save()
        self.assertEqual(stamp(self.tmp), first)

    @NEEDS_NUMPY
    def test_what_the_anchor_keeps_for_a_clip_yields_to_an_edit_of_that_clip(self):
        """A clip drawn unlit, or with no collider, does not say its PBR or physics numbers: the
        anchor keeps them. Once the document says them, the document is what loads, and a save
        writes the document's numbers back, not the anchor's. A parameter nobody touched keeps
        what the anchor holds for it."""
        rnd = random.Random(5)
        for case in range(20):
            with self.subTest(case=case):
                root = self.tmp / f"e{case}"
                a = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=root)
                obj = a._register_obj(baked("m", 9, handles=0, spec=False))
                kept = [round(rnd.uniform(0.3, 0.9), 5) for _ in range(6)]
                obj.set_material_mode("unlit_footage", roughness=kept[0], metallic=kept[1], emissive=kept[2])
                kept[3] = round(kept[3] + 1.0, 5)
                obj.set_collider("none", mass=kept[3], restitution=kept[4], friction=kept[5])
                doc_path = a.save()
                doc = doc_path.read_text(encoding="utf-8")
                line = set_line(doc, "m")
                said = [round(rnd.uniform(0.05, 0.25), 3) for _ in range(6)]
                said[3] = round(said[3] + 5.0, 3)
                material, physics = rnd.random() < 0.7, rnd.random() < 0.7
                edited = line
                if material:
                    edited = edited.replace("unlit=true", "unlit=false") + f" roughness={said[0]} metallic={said[1]} emissive={said[2]}"
                if physics:
                    edited += f" physics=dynamic mass={said[3]} restitution={said[4]} friction={said[5]}"
                doc_path.write_text(doc.replace(line, edited), encoding="utf-8")

                def numbers(world: World) -> tuple[list, list]:
                    o = world.obj("m")
                    return [o.material_mode, o.roughness, o.metallic, o.emissive], [o.physics, o.mass, o.restitution, o.friction]

                want = (
                    ["relightable_pbr", *said[:3]] if material else ["unlit_footage", *kept[:3]],
                    ["dynamic", *said[3:]] if physics else ["none", *kept[3:]],
                )
                b = World.load(root)
                self.assertEqual(numbers(b), want)
                b.save()
                self.assertEqual(numbers(World.load(root)), want)
                if material and physics:
                    self.assertEqual(set_line(doc_path.read_text(encoding="utf-8"), "m"), edited)

    @NEEDS_NUMPY
    def test_keyed_handles_made_in_the_document_are_written_back_as_they_are(self):
        """A mesh clip's keyed `handles={...}` holds handles text at each key, which the SDK does
        not read into handle edits of its own. It loads in place of the static handles the clip
        held, and a save writes it back character for character: no file is written while
        nothing else changed, and a document written anew holds it as it was. Handles an edit
        script keys are kept the same way. A handle edit made here afterwards says the handles
        anew, and `reset_edits()` takes them off."""
        static = 'handles="1:0.02,-0.01,0,0,0,0"'
        for seed in range(25):
            with self.subTest(seed=seed):
                root = self.tmp / f"k{seed}"
                keyed = "handles=" + keyed_handles(seed)
                a = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=root)
                a._register_obj(baked("b", 9, handles=3, spec=False)).handle(1).translate(0.02, -0.01, 0.0)
                a._register_obj(baked("other", 10, handles=2, spec=False, center=(-0.3, 0.1, 0.4)))
                doc_path = a.save()
                doc = doc_path.read_text(encoding="utf-8")
                self.assertEqual(doc.count(static), 1)
                doc_path.write_text(doc.replace(static, keyed), encoding="utf-8")
                posed = set_line(doc_path.read_text(encoding="utf-8"), "b")

                b = World.load(root)
                self.assertEqual(b.obj("b").format_static_handles(), "")
                first = stamp(root)
                b.save()
                self.assertEqual(stamp(root), first)

                b.obj("other").opacity = 0.5
                b.save()
                written = doc_path.read_text(encoding="utf-8")
                self.assertIn("opacity=0.5", set_line(written, "other"))
                self.assertEqual(set_line(written, "b"), posed)

                script = self.tmp / f"k{seed}.kerf"
                script.write_text(f"use main\nset other {keyed}\n", encoding="utf-8")
                b.sync_from_project(script)
                b.save()
                written = doc_path.read_text(encoding="utf-8")
                self.assertIn(keyed, set_line(written, "other"))
                self.assertEqual(set_line(written, "b"), posed)
                first = stamp(root)
                World.load(root).save()
                self.assertEqual(stamp(root), first)

                b.obj("b").handle(0).translate(0.0, 0.03, 0.0)
                b.obj("other").reset_edits()
                b.save()
                written = doc_path.read_text(encoding="utf-8")
                self.assertIn('handles="0:0,0.03,0,0,0,0"', set_line(written, "b"))
                self.assertNotIn("handles=", set_line(written, "other"))

    def test_a_title_keeps_every_character_of_its_text(self):
        """A title's text loads as it was said, whatever characters it holds: those a document
        escapes, and those Python calls line breaks but a `.kerf` document does not."""
        w, said = world_of_titles(self.tmp, carriage_return=True)
        w.save()
        self.assertEqual({o.id: o.title_text for o in World.load(self.tmp).objects}, said)


def world_of_titles(out_dir: Path, *, carriage_return: bool) -> tuple[World, dict[str, str]]:
    """A world of titles, one for each character a document's text could trip on, and what each
    says by its id."""
    marks = ['"', "\\", "\n", "\t", "#", "\x0b", "\x0c", "\x1c", "\x1d", "\x1e", "\x85", "\u2028", "\u2029"]
    if carriage_return:
        marks.append("\r")
    said = {f"t{i}": f"a{mark}b {mark}" for i, mark in enumerate(marks)}
    w = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=out_dir)
    for name, text in said.items():
        w.add_title(name, text)
    return w, said


# -- filling depth behind what was cut out ---------------------------------------------------------


def _view(height: int, width: int):
    """Each pixel's ray across and down at depth one, for a lens of focal length 1.2."""
    ys, xs = np.mgrid[0:height, 0:width]
    return ((xs + 0.5) / width - 0.5) * (width / height) / 1.2, ((ys + 0.5) / height - 0.5) / 1.2, xs, ys


def _holes(xs, ys) -> dict:
    """Holes in a 192 by 108 picture: one inside it, one over its left edge, one in a corner."""
    return {
        "inside": ((xs - 100) / 22.0) ** 2 + ((ys - 50) / 16.0) ** 2 <= 1.0,
        "edge": (xs / 26.0) ** 2 + ((ys - 60) / 20.0) ** 2 <= 1.0,
        "corner": (xs >= 192 - 34) & (ys >= 108 - 25),
    }


def _rmse(filled, truth, hole) -> float:
    return float(np.sqrt(np.mean((filled.astype(np.float64)[hole] - truth[hole]) ** 2)))


@NEEDS_NUMPY
class DepthFill(WorldCase):
    def fill(self, depth, valid, iters: int = 40):
        """`depth` with what `valid` leaves out filled, by `kerf world fill-depth`."""
        (self.tmp / "depth.f32").write_bytes(np.ascontiguousarray(depth, dtype="<f4").tobytes())
        (self.tmp / "valid.u8").write_bytes(np.ascontiguousarray(valid, dtype=np.uint8).tobytes())
        height, width = depth.shape
        subprocess.run(
            [
                self.need_kerf(), "world", "fill-depth", "--depth", str(self.tmp / "depth.f32"),
                "--valid", str(self.tmp / "valid.u8"), "--size", f"{width}x{height}",
                "--sweeps", str(iters), "--out", str(self.tmp / "filled.f32"),
            ],
            check=True,
        )
        return np.frombuffer((self.tmp / "filled.f32").read_bytes(), dtype="<f4").reshape(depth.shape)

    def test_a_tilted_plane_is_carried_across_a_hole_wherever_the_hole_lies(self):
        """Inverse depth is affine on a plane, and the fill gives the plane back to the last digits
        of a float32, also where the hole runs off the picture. A fill that repeats the edge pixel
        there is out by 7e-3 over the edge and 3e-3 in the corner."""
        x, y, xs, ys = _view(108, 192)
        plane = 1.0 / (0.62 + 0.21 * x - 0.13 * y)
        for name, hole in _holes(xs, ys).items():
            filled = self.fill(plane.astype(np.float32), ~hole)
            self.assertLess(float(np.abs(filled[hole] - plane[hole]).max()), 1e-6, name)

    def test_a_curved_wall_is_carried_on_curved(self):
        """A sphere that fills the picture, 0.60 to 0.66 deep. Carrying a plane into the hole is
        out by 6e-4 over the edge and 2.4e-3 in the corner, and the fill this replaced by 1.2e-3
        and 1.3e-3."""
        x, y, xs, ys = _view(108, 192)
        q = 1.0 + x * x + y * y
        sphere = (3.2 - np.sqrt(3.2 * 3.2 - q * (3.2 * 3.2 - 2.6 * 2.6))) / q
        holes = _holes(xs, ys)
        for name, most in (("inside", 5e-5), ("edge", 1e-4), ("corner", 4e-4)):
            filled = self.fill(sphere.astype(np.float32), ~holes[name])
            self.assertLess(_rmse(filled, sphere, holes[name]), most, name)

    def test_a_noisy_flat_wall_is_not_bent(self):
        """A plane under 2% noise, known only in an oval at the middle and filled outwards to the
        picture's edge. A curved fit follows the noise's curvature out there and is out by 5e-2."""
        x, y, xs, ys = _view(108, 192)
        plane = 1.0 / (0.62 + 0.21 * x - 0.13 * y)
        noisy = plane * (1.0 + 0.02 * np.random.default_rng(11).standard_normal(plane.shape))
        hole = ~(((xs - 96) / 48.0) ** 2 + ((ys - 54) / 36.0) ** 2 < 1.0)
        filled = self.fill(noisy.astype(np.float32), ~hole)
        self.assertLess(_rmse(filled, plane, hole), 8e-3)

    def test_valid_pixels_come_back_as_they_went_in_and_the_fill_stays_in_range(self):
        """Over random pictures and masks: every valid pixel is returned as it was, and every
        filled one is a finite depth within four times the valid range either way."""
        rng = np.random.default_rng(1505)
        for case in range(60):
            height, width = int(rng.integers(1, 70)), int(rng.integers(1, 70))
            depth = (0.5 + 3.0 * rng.random((height, width))).astype(np.float32)
            kind = case % 4
            if kind == 0:
                valid = rng.random((height, width)) < rng.choice([0.02, 0.3, 0.7, 0.98])
            elif kind == 1:  # a box of hole
                valid = np.ones((height, width), dtype=bool)
                top, left = int(rng.integers(0, height)), int(rng.integers(0, width))
                valid[top : top + int(rng.integers(1, 40)), left : left + int(rng.integers(1, 40))] = False
            elif kind == 2:  # one row or one column known
                valid = np.zeros((height, width), dtype=bool)
                if rng.random() < 0.5:
                    valid[int(rng.integers(0, height))] = True
                else:
                    valid[:, int(rng.integers(0, width))] = True
            else:  # a few pixels known
                valid = np.zeros((height, width), dtype=bool)
                for _ in range(int(rng.integers(1, 4))):
                    valid[int(rng.integers(0, height)), int(rng.integers(0, width))] = True
            filled = self.fill(depth, valid, iters=int(rng.choice([0, 12, 40])))
            said = f"case {case}: {height}x{width}, {int(valid.sum())} valid"
            self.assertEqual(filled.shape, depth.shape, said)
            self.assertTrue(np.array_equal(filled[valid], depth[valid]), said)
            if valid.any() and not valid.all():
                nearest, farthest = float(depth[valid].min()), float(depth[valid].max())
                self.assertTrue(np.all(np.isfinite(filled)), said)
                self.assertGreaterEqual(float(filled[~valid].min()), nearest / 4.0 * (1.0 - 1e-5), said)
                self.assertLessEqual(float(filled[~valid].max()), farthest * 4.0 * (1.0 + 1e-5), said)

    def test_masks_with_nothing_to_fill_or_nothing_to_fill_from(self):
        """All valid or none valid, the depth comes back as it is; from a single valid pixel the
        whole picture takes its depth."""
        depth = np.linspace(1.0, 2.0, 35, dtype=np.float32).reshape(5, 7)
        for valid in (np.ones((5, 7), dtype=bool), np.zeros((5, 7), dtype=bool)):
            filled = self.fill(depth, valid)
            self.assertTrue(np.array_equal(filled, depth))
        one = np.zeros((5, 7), dtype=bool)
        one[3, 2] = True
        filled = self.fill(depth, one)
        self.assertTrue(np.allclose(filled, depth[3, 2], rtol=1e-6, atol=0.0))


# -- what moves in a video -------------------------------------------------------------------------

BOX_RED = (250, 20, 20)


def _crossing_video(folder: Path, pan: float) -> tuple[Path, list]:
    """A second of video, 12 frames of 192 by 108: a wall with detail all over that slides `pan`
    pixels a frame, as under a camera that pans, and a red box that crosses it 14 pixels a frame:
    an even number, and the box of even size, so that its edges fall where the video keeps its
    colors and are as sharp read back as drawn. With it, which pixels of each frame are the box's."""
    ys, xs = np.mgrid[0:108, 0:192].astype(np.float64)

    def wall(shift: float):
        def channel(seed: float):
            def wave(fx: float, fy: float, phase: float):
                return np.sin(((xs + shift) * fx + ys * fy) * 0.13 + phase + seed)

            value = wave(1.0, 0.31, 0.0) + wave(-0.42, 1.13, 1.1) + 0.7 * wave(2.7, 1.9, 2.3)
            value += 0.7 * wave(-1.7, 3.1, 0.7) + 0.5 * wave(5.3, -3.7, 4.1) + 0.5 * wave(3.3, 6.1, 5.3)
            return np.clip(value / 8.8 + 0.5, 0.0, 1.0) * 255.0

        return np.stack([channel(0.0), channel(1.3), channel(2.9)], axis=-1).astype(np.uint8)

    frames, boxes = [], []
    for n in range(12):
        box = (xs >= 8 + 14 * n) & (xs < 36 + 14 * n) & (ys >= 40 + 2 * n) & (ys < 64 + 2 * n)
        frame = wall(pan * n)
        frame[box] = BOX_RED
        frames.append(frame)
        boxes.append(box)
    video = folder / "crossing.mp4"
    subprocess.run(
        ["ffmpeg", "-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", "192x108", "-framerate", "12"]
        + ["-i", "-", "-c:v", "mpeg4", "-q:v", "2", "-pix_fmt", "yuv420p", str(video)],
        input=b"".join(frame.tobytes() for frame in frames),
        check=True,
    )
    return video, boxes


def _red(frame):
    """The pixels of a frame read back from `_crossing_video` that are the box's."""
    r, g, b = (frame[..., c].astype(np.int32) for c in range(3))
    return (r > 200) & (g < 80) & (b < 80)


def _overlap(a, b) -> float:
    return float((a & b).sum()) / max(float((a | b).sum()), 1.0)


@NEEDS_NUMPY
class MotionLayers(WorldCase):
    def need_ffmpeg(self) -> None:
        if shutil.which("ffmpeg") is None or shutil.which("ffprobe") is None:
            self.skipTest("no `ffmpeg` and `ffprobe` on the path: a video can be neither written nor read")

    def masks_from_video(self, video: Path, **options) -> tuple[list, list | None]:
        """The frames `World.from_video` reads and the masks it finds for them, as it hands them
        to `World.from_frames`."""
        if kw.Image is None:
            self.skipTest("Pillow is not installed: the frames of a video cannot be read")
        with mock.patch.object(World, "from_frames", return_value=None) as built:
            World.from_video(video, **options)
        (frames,), given = built.call_args
        return frames, given["masks"]

    def test_segment_video_finds_a_box_that_crosses_a_wall_the_camera_pans_over(self):
        """The label maps `kerf world segment` writes come back as one array, a frame each, with
        the layers they index: the wall is the background though it moves, and the box, which has
        no detail to follow, is what no layer accounts for."""
        self.need_ffmpeg()
        self.need_kerf()
        video, boxes = _crossing_video(self.tmp, pan=3.0)
        found = kw.segment_video(video, out_dir=self.tmp / "layers")
        self.assertEqual(found.labels.shape, (12, 108, 192))
        self.assertEqual(found.labels.dtype, np.uint8)
        self.assertEqual((found.mode, found.ref_frame, found.fps), ("homography_compensated", 6, 12.0))
        self.assertEqual(found.frame_times_secs, [n / 12.0 for n in range(12)])
        kinds = [(layer["index"], layer["kind"]) for layer in found.layers]
        self.assertEqual(kinds, [(0, "background"), (255, "residual")])
        self.assertEqual(len(found.layers[0]["homographies_to_ref"]), 12)
        kept = [self.tmp / "layers" / f"labels_{n:04d}.u8" for n in range(12)]
        self.assertEqual([Path(p) for p in found.label_paths], kept)
        self.assertTrue(all(Path(p).stat().st_size == 108 * 192 for p in found.label_paths))
        for layer in found.layers:
            share = float(np.mean([found.mask(layer["index"], n).mean() for n in range(12)]))
            self.assertAlmostEqual(share, layer["area_mean"], places=9)
        # All of the box in every frame, and with it, in a frame or two, a strip of the wall at
        # the side the pan leaves behind, which only a frame with the box in front also shows.
        overlaps = [_overlap(found.mask(255, n), boxes[n]) for n in range(12)]
        self.assertGreater(min(overlaps), 0.8, overlaps)
        self.assertGreater(sum(overlaps) / 12, 0.95, overlaps)

        # With no folder to keep them in, the same label maps are read and gone.
        again = kw.segment_video(video)
        self.assertTrue(np.array_equal(again.labels, found.labels))
        self.assertEqual(again.label_paths, [])

        # A part of the video, fewer frames of it, smaller, and no layer but the background's.
        part = kw.segment_video(video, max_frames=5, max_layers=1, work_width=96, start_s=0.25, end_s=0.75)
        self.assertEqual(part.labels.shape, (5, 54, 96))
        self.assertEqual(part.frame_times_secs, [n / 12.0 for n in (3, 5, 6, 8, 9)])

        with self.assertRaises(FileNotFoundError):
            kw.segment_video(self.tmp / "none.mp4")
        with self.assertRaisesRegex(RuntimeError, "3 frames or more"):
            kw.segment_video(video, start_s=0.9, end_s=0.95)

    def test_from_video_cuts_out_what_the_motion_layers_say_moves(self):
        """Under a camera that pans, every pixel is far from the median of the frames; the motion
        layers still tell the box from the wall, on the very frames `ffmpeg` sampled."""
        self.need_ffmpeg()
        self.need_kerf()
        video, _ = _crossing_video(self.tmp, pan=3.0)
        with mock.patch.object(kw, "segment_video", wraps=kw.segment_video) as asked:
            frames, masks = self.masks_from_video(video, max_frames=6)
        asked.assert_called_once()
        self.assertEqual((len(frames), len(masks)), (6, 6))
        overlaps = [_overlap(mask, _red(frame)) for frame, mask in zip(frames, masks)]
        self.assertGreater(min(overlaps), 0.8, overlaps)

    def test_a_camera_the_tracker_cannot_give_is_said_and_the_world_has_none(self):
        """Asked to track a camera the engine's tracker fails on, `from_video` warns of it and
        hands on no camera: the world is built as from one that stands still."""
        self.need_ffmpeg()
        self.need_kerf()
        if kw.Image is None:
            self.skipTest("Pillow is not installed: the frames of a video cannot be read")
        video, _ = _crossing_video(self.tmp, pan=0.0)
        ran = kw._kerf_ran

        def no_tracker(kerf_bin, args, *more, **named):
            if list(args[:2]) == ["world", "track"]:
                raise kerf.KerfError("kerf: the tracker is out", message="the tracker is out")
            return ran(kerf_bin, args, *more, **named)

        with mock.patch.object(kw, "_kerf_ran", side_effect=no_tracker), mock.patch.object(
            World, "from_frames", return_value=None
        ) as built, self.assertWarnsRegex(UserWarning, "gave no camera.*tracker is out.*stands still"):
            World.from_video(video, max_frames=6, track_camera=True)
        self.assertIsNone(built.call_args.kwargs["camera_keys"])
        self.assertEqual(len(built.call_args.kwargs["masks"]), 6)

    def test_from_video_falls_back_on_the_median_of_the_frames(self):
        """Where the engine gives no motion layers, what moves is what is far from the median of
        the frames, which under a camera that stands still is the box."""
        self.need_ffmpeg()
        self.need_kerf()
        video, _ = _crossing_video(self.tmp, pan=0.0)
        with mock.patch.object(kw, "segment_video", side_effect=RuntimeError("no layers")) as asked:
            frames, masks = self.masks_from_video(video, max_frames=6)
        asked.assert_called_once()
        self.assertEqual((len(frames), len(masks)), (6, 6))
        overlaps = [_overlap(mask, _red(frame)) for frame, mask in zip(frames, masks)]
        self.assertGreater(min(overlaps), 0.95, overlaps)

    def test_the_frames_read_are_the_videos_own_at_the_times_it_shows_them(self):
        """However many frames are asked for, those read are frames of the video from its first
        to its last, each at its own time: a bar that is one pixel further right in each frame
        is, in every frame read, where that frame's time puts it. A video whose frames are not
        evenly timed is as long as it plays, not as its frame count would have it."""
        self.need_ffmpeg()
        if kw.Image is None:
            self.skipTest("Pillow is not installed: the frames of a video cannot be read")
        frames = np.zeros((130, 90, 160, 3), dtype=np.uint8)
        for n in range(130):
            frames[n, :, 10 + n : 14 + n] = 255
        video = self.tmp / "bar.mp4"
        subprocess.run(
            ["ffmpeg", "-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", "160x90", "-framerate", "10"]
            + ["-i", "-", "-c:v", "mpeg4", "-q:v", "2", "-pix_fmt", "yuv420p", str(video)],
            input=frames.tobytes(),
            check=True,
        )

        def read(path: Path, asked: int) -> tuple[list[int], float]:
            with mock.patch.object(World, "from_frames", return_value=None) as built:
                World.from_video(path, max_frames=asked, auto_segment_motion=False)
            (got,), given = built.call_args
            bars = [int(np.argmax(frame[45, :, 0].astype(int) > 128)) - 10 for frame in got]
            return bars, given["duration_s"]

        for asked in (1, 2, 8, 120, 500):
            bars, lasts = read(video, asked)
            self.assertEqual(len(bars), min(asked, 130))
            self.assertEqual(bars, sorted(set(bars)))
            self.assertEqual((bars[0], bars[-1]), (0, 129) if asked > 1 else (0, 0))
            self.assertAlmostEqual(lasts, 12.9, places=6)

        # Only every third frame kept after the first twenty: 56 frames, the last at 12.7 s.
        uneven = self.tmp / "uneven.mp4"
        subprocess.run(
            ["ffmpeg", "-v", "error", "-y", "-i", str(video), "-vf", "select='lt(n,20)+not(mod(n-1,3))'"]
            + ["-fps_mode", "vfr", "-c:v", "mpeg4", "-q:v", "2", str(uneven)],
            check=True,
        )
        bars, lasts = read(uneven, 8)
        self.assertEqual(bars, sorted(set(bars)))
        self.assertEqual((len(bars), bars[0], bars[-1]), (8, 0, 127))
        self.assertAlmostEqual(lasts, 12.7, places=2)

    def test_a_world_from_a_video_plays_it_back_frame_for_frame(self):
        """A world made from a video and changed in nothing shows what the video shows: it has
        the video's frames and no more, and the box that crosses the wall is in each where the
        video has it, whole and in front of the wall it covers."""
        self.need_ffmpeg()
        self.need_kerf()
        if kw.Image is None:
            self.skipTest("Pillow is not installed: the frames of a video cannot be read")
        video, boxes = _crossing_video(self.tmp, pan=0.0)
        world = World.from_video(video, max_frames=6, out_dir=self.tmp / "world")
        document = world.save()
        self.assertEqual(world.matrix_sheet()["duration_s"], round(11 / 12.0, 3))
        self.assertEqual(json.loads(self.kerf("check", str(document)))["sequences"][0]["duration_s"], 1.0)
        overlaps = []
        for n in range(12):
            drawn = self.tmp / f"drawn_{n}.png"
            self.kerf("frame", str(document), "--at", f"{n}f", "--out", str(drawn))
            overlaps.append(_overlap(_red(np.asarray(kw.Image.open(drawn).convert("RGB"))), boxes[n]))
        self.assertGreater(min(overlaps), 0.7, overlaps)

    def test_a_still_set_the_camera_travels_past_is_not_cut_into_movers(self):
        """A box and a ball standing on a floor slide across the picture at their own speeds when
        the camera travels past them, and move in nothing: the world has no layer for them. Asked
        for depth, it measures it from the frames, and drawn again unchanged is nearer the video
        than the flat world is."""
        self.need_ffmpeg()
        self.need_kerf()
        if kw.Image is None:
            self.skipTest("Pillow is not installed: the frames of a video cannot be read")
        shot = self.tmp / "shot"
        scene = Scene3D("set")
        scene.plane(6, 6, mat=kerf.Material(color="#ffffff", texture=kerf.tex_checker()), pos=(0, -1, 0))
        scene.box((1, 1, 1), mat=kerf.Material(color="#d04030"), pos=(-1.5, -0.5, 0))
        scene.sphere(0.6, mat=kerf.Material(color="#3060d0"), pos=(1.5, -0.4, 0))
        scene.save(shot / "set.glb")
        project = kerf.Project("shot", dir=shot)
        sequence = project.sequence("s1", rate=24, size=(320, 180))
        sequence.mesh("set1", file="set.glb", track="V1", dur="24f", height=1.2, z=3.0)
        sequence.light("key", x=-1.0, y=-1.5, z=1.0, intensity=1.5, dur="24f")
        sequence.camera("cam", dur="24f", x={0: -0.4, 23: 0.4}, fov=40)
        project.save()
        video = self.tmp / "shot.mp4"
        self.kerf("render", str(shot / "project.kerf"), "--out", str(video))

        def frames_of(path: Path) -> list:
            folder = Path(tempfile.mkdtemp(dir=self.tmp))
            subprocess.run(["ffmpeg", "-v", "error", "-i", str(path), str(folder / "%03d.png")], check=True)
            return [np.asarray(kw.Image.open(p).convert("RGB"), dtype=np.float64) for p in sorted(folder.glob("*.png"))]

        def unlike_the_video(name: str, **how) -> float:
            world = World.from_video(video, out_dir=self.tmp / name, track_camera=True, fov=40, **how)
            self.assertEqual([o["kind"] for o in world.matrix_sheet()["objects"]], ["video_shell"])
            again = self.tmp / f"{name}.mp4"
            self.kerf("render", str(world.save()), "--out", str(again))
            ours, theirs = frames_of(again), frames_of(video)
            self.assertEqual(len(ours), len(theirs))
            return float(np.mean([np.mean((a - b) ** 2) for a, b in zip(ours, theirs)]))

        flat = unlike_the_video("flat")
        measured = unlike_the_video("measured", estimate_depth=True)
        self.assertLess(measured, 0.6 * flat, (measured, flat))


# -- with the real binaries ------------------------------------------------------------------------


def _normal_zeros(value):
    """`-0.0` as `0.0` all through a sheet: Rust's rounding never gives a negative zero."""
    if isinstance(value, float):
        return value + 0.0
    if isinstance(value, list):
        return [_normal_zeros(v) for v in value]
    if isinstance(value, dict):
        return {k: _normal_zeros(v) for k, v in value.items()}
    return value


class WithKerf(WorldCase):
    def test_a_videos_cuts_flashes_and_beats_are_the_engines_reading(self):
        """`analyze_video_beats_and_cuts` computes nothing itself: it gives what `kerf index`
        reads of the file. A clip that cuts to white for three frames at two seconds, under a
        click every half second, has its cuts on either side of the white, the three white
        frames as its flashes, and an onset at each click."""
        self.need_kerf()
        if shutil.which("ffmpeg") is None:
            self.skipTest("no `ffmpeg` on the path: a video cannot be written")
        clip = self.tmp / "clip.mp4"
        subprocess.run(
            ["ffmpeg", "-v", "error", "-y"]
            + ["-f", "lavfi", "-i", "color=c=0x203040:s=320x180:r=30:d=2"]
            + ["-f", "lavfi", "-i", "color=c=white:s=320x180:r=30:d=0.1"]
            + ["-f", "lavfi", "-i", "testsrc2=s=320x180:r=30:d=1.9"]
            + ["-f", "lavfi", "-i", "sine=f=1000:d=4:sample_rate=48000,volume='if(lt(mod(t,0.5),0.05),1,0)':eval=frame"]
            + ["-filter_complex", "[0:v][1:v][2:v]concat=n=3:v=1:a=0[v]", "-map", "[v]", "-map", "3:a"]
            + ["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest", str(clip)],
            check=True,
        )
        # What the engine keeps of the clip, it keeps in this test's folder.
        with mock.patch.dict(os.environ, {"KERF_PROJECT_DIR": str(self.tmp)}):
            read = kerf.analyze_video_beats_and_cuts(clip, flash_luma=228.0)
            said = json.loads(self.kerf("index", str(clip), "--flash-luma", "228"))
        for ours, theirs in (("cuts_s", "cuts"), ("flashes_s", "flashes"), ("onsets_s", "onsets"), ("beats_s", "beats")):
            self.assertEqual(read[ours], [round(t, 3) for t in said[theirs]], ours)
        self.assertEqual(read["cuts_s"], [2.0, 2.1])
        self.assertEqual(read["flashes_s"], [2.0, 2.033, 2.067])
        self.assertEqual(len(read["onsets_s"]), 8)
        for click, onset in zip([0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5], read["onsets_s"]):
            self.assertAlmostEqual(onset, click, delta=0.03)
        self.assertEqual((read["duration_s"], read["fps"], read["frames"]), (4.0, 30.0, 120))
        self.assertGreater(read["bpm"], 0.0)

    def test_the_engine_reads_a_title_of_any_characters(self):
        """The document of such titles is one the engine takes, which ends a line at a newline
        alone, a carriage return among them: the SDK writes that as `\\r`, an escape the engine
        reads."""
        self.need_kerf()
        w, said = world_of_titles(self.tmp, carriage_return=True)
        w.save()
        self.assertTrue(json.loads(self.kerf("check", str(self.tmp)))["ok"])
        sheet = json.loads(self.kerf("world", "sheet", str(self.tmp)))
        self.assertEqual([o["id"] for o in sheet["objects"]], list(said))

    def test_a_document_in_the_engines_writing_syncs_as_the_same_one_in_plain_frames(self):
        """A document is read as the engine reads it. One that writes its times as the engine
        may (a rate as a fraction, a timecode from the sequence's origin, flicks) moves a
        world's camera as the same document in plain frames does."""
        self.need_kerf()
        head = 'kerf 1\nproject name="p"\n\n'
        plain = head + (
            "sequence main rate=29.97 size=320x180\n"
            "  track CAM video\n"
            "    clip cam gen=camera@1 at=30f dur=60f\n"
            "      set x={0f:0 30f:1:ease} y=0 z=-3 pan=0 tilt=0 roll=0 fov={0f:40 45f:30}\n"
        )
        engine = head + (
            "sequence main rate=30000/1001 size=320x180 start=01:00:00:00\n"
            "  track CAM video\n"
            "    clip cam gen=camera@1 at=01:00:01:00 dur=1412611200fl\n"
            "      set x={0f:0 706305600fl:1:ease} y=0 z=-3 pan=0 tilt=0 roll=0 fov={0f:40 45f:30}\n"
        )
        moves = []
        for name, text in (("plain", plain), ("engine", engine)):
            root = self.tmp / name
            root.mkdir()
            (root / "project.kerf").write_text(text, encoding="utf-8")
            w = World(size=(320, 180), fps=29.97, duration_s=4.0, out_dir=root)
            w.sync_from_project(root)
            moves.append([k.to_dict() for k in w.camera.keys])
        self.assertEqual([k["x"] for k in moves[0]], [0.0, 1.0, 1.0])
        # To a ten-thousandth: 29.97 and 30000/1001 put a frame a millionth of a second apart.
        self.assertEqual(len(moves[1]), len(moves[0]))
        for mine, theirs in zip(moves[1], moves[0]):
            for name, value in theirs.items():
                self.assertAlmostEqual(mine[name], value, places=4, msg=name)

    def test_a_document_the_engine_does_not_take_still_syncs_and_says_what_the_engine_said(self):
        """A document the engine refuses can still be read from, as it could before the engine
        read documents, and the engine's own words for the line are passed on."""
        self.need_kerf()
        (self.tmp / "project.kerf").write_text(
            'kerf 1\nproject name="p"\n\nsequence main rate=24 size=320x180\n  track CAM video\n'
            "    clip cam gen=camera@1 at=0f dur=24f\n      set x={0f:0 12f:2} color=#FFF\n",
            encoding="utf-8",
        )
        w = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=self.tmp)
        with self.assertWarnsRegex(UserWarning, "line 7"):
            w.sync_from_project(self.tmp)
        self.assertEqual([(k.t, k.x) for k in w.camera.keys], [(0.0, 0.0), (0.5, 2.0)])

    def test_an_edit_script_is_run_by_the_engine_and_sets_only_what_it_sets(self):
        """An edit script is the engine's to read: what its macros and times come to is what the
        engine makes of them, on this world as it is now, saved or not. Only what the script
        sets is taken, and a script the engine refuses changes nothing and says why."""
        self.need_kerf()
        w = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=self.tmp / "w")
        w.camera = WorldCamera([CameraKey(t=0.0, x=0.0, y=0.25, z=-2.0)], aspect=w.aspect)
        script = self.tmp / "edit.kerf"
        script.write_text("use main\nlet far = 3\nset cam x={0f:0 0.5s:${far}:ease}\n", encoding="utf-8")
        w.sync_from_project(script)
        self.assertEqual([(k.t, k.x, k.y, k.z) for k in w.camera.keys], [(0.0, 0.0, 0.25, -2.0), (0.5, 3.0, 0.25, -2.0)])
        self.assertFalse((self.tmp / "w" / "project.kerf").exists())

        script.write_text("use main\nset cam x=9\nset nobody x=1\n", encoding="utf-8")
        with self.assertRaisesRegex(kerf.KerfError, "nobody"):
            w.sync_from_project(script)
        self.assertEqual([k.x for k in w.camera.keys], [0.0, 3.0])

    def test_a_key_between_two_of_another_number_is_what_the_engines_curve_comes_to(self):
        """A camera keyed on x at frames 0 and 24 and on y at 0, 12 and 24 has a key at frame
        12, and its x there is what the curve from the first key comes to: eased in, a
        quarter of the way, where a straight line would be half way."""
        self.need_kerf()
        w = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=self.tmp / "w")
        w.camera = WorldCamera([CameraKey(t=0.0, x=0.0, y=0.0, z=-2.0)], aspect=w.aspect)
        script = self.tmp / "edit.kerf"
        script.write_text("use main\nset cam x={0f:0:ease-in 24f:4} y={0f:0 12f:0.5 24f:0}\n", encoding="utf-8")
        w.sync_from_project(script)
        self.assertEqual([(k.t, k.x, k.y) for k in w.camera.keys], [(0.0, 0.0, 0.0), (0.5, 1.0, 0.5), (1.0, 4.0, 0.0)])

    def test_a_world_at_another_rate_than_its_document_has_the_engines_curve_between_keys(self):
        """A world that counts 30 frames to the second reads a document written at 24: the
        camera's key half a second in is on the world's frame 15, and its x there is what the
        document's eased curve comes to, a quarter of the way, as it is for a world at 24."""
        self.need_kerf()
        (self.tmp / "project.kerf").write_text(
            'kerf 1\nproject name="p"\n\nsequence main rate=24 size=320x180\n  track CAM video\n'
            "    clip cam gen=camera@1 at=0f dur=48f\n"
            "      set x={0f:0:ease-in 24f:4} y={0f:0 12f:0.5 24f:0} z=-3\n",
            encoding="utf-8",
        )
        for fps in (24.0, 30.0):
            w = World(size=(320, 180), fps=fps, duration_s=2.0, out_dir=self.tmp / f"w{fps}")
            w.sync_from_project(self.tmp)
            self.assertEqual(
                [(k.t, k.x, k.y) for k in w.camera.keys], [(0.0, 0.0, 0.0), (0.5, 1.0, 0.5), (1.0, 4.0, 0.0)], fps
            )

    def test_a_world_saves_each_key_with_the_easing_its_document_gave_it(self):
        """A camera and a title whose keys ease and hold are saved as they were read: each key
        with its easing, the camera on no one path it was not on, a key the title's clip ends
        before told on its last frame as the curve has it there, and the text the same when
        what was saved is loaded and saved again."""
        self.need_kerf()
        src = self.tmp / "src"
        src.mkdir()
        (src / "project.kerf").write_text(
            'kerf 1\nproject name="p"\n\nsequence main rate=24 size=320x180\n  track CAM video\n'
            "    clip cam gen=camera@1 at=0f dur=48f\n"
            "      set x={0f:0:ease-in 24f:4:hold 47f:0} y=0 z=-3 pan=0 tilt=0 roll=0 fov=40\n"
            "  track T video\n    clip t1 gen=title@1 at=0f dur=48f\n"
            '      set text="hi" three_d=true x={0f:0:ease 24f:0.2:hold 48f:0} y={0f:0:ease-in 48f:1} z=0\n',
            encoding="utf-8",
        )
        out = self.tmp / "out"
        World.load(src).save(out)
        saved = (out / "project.kerf").read_text(encoding="utf-8")
        self.assertIn("x={0f:0:ease-in 24f:4:hold 47f:0} ", saved)
        self.assertNotIn("geodesic=true", saved)
        self.assertNotIn("cubic=true", saved)
        # Held, the title's x is still 0.2 on its clip's last frame; its y is its own curve's
        # value there, (47/48) squared.
        self.assertIn("x={0f:0:ease 24f:0.2:hold 47f:0.2:hold} ", saved)
        self.assertRegex(saved, r" y=\{0f:0:[0-9.,]+ 24f:0\.25:[0-9.,]+ 47f:0\.95877[:}]")
        World.load(out).save(out)
        self.assertEqual((out / "project.kerf").read_text(encoding="utf-8"), saved)
        # A key on a frame the camera had none on cuts the curves it does not say: those are
        # then straight, as the world draws them, and not eased over a part of what they were.
        w = World.load(out)
        script = self.tmp / "edit.kerf"
        script.write_text("use main\nset cam y={0f:0 10f:1}\n", encoding="utf-8")
        w.sync_from_project(script)
        w.save(out)
        self.assertRegex((out / "project.kerf").read_text(encoding="utf-8"), r" x=\{0f:0 10f:[0-9.]+ 24f:4 47f:0\} ")

    @NEEDS_NUMPY
    def test_an_edit_script_unsays_what_it_resets_and_is_run_in_the_worlds_own_sequence(self):
        """What a script puts back to unsaid (`reset=`, an empty `parent=`) is unsaid in the
        world, what it says twice is as it was last said, and a world whose document names its
        sequence otherwise is synced from a script that uses that name."""
        self.need_kerf()
        root = self.tmp / "w"
        w = full_world(root)
        w.save()
        self.assertEqual(w.obj("prop").parent_id, "actor")
        self.assertNotEqual(w.obj("shell").format_static_handles(), "")
        script = self.tmp / "edit.kerf"
        script.write_text('use main\nset shell reset=handles\nset prop parent=""\n', encoding="utf-8")
        w.sync_from_project(script)
        self.assertEqual(w.obj("shell").format_static_handles(), "")
        self.assertIsNone(w.obj("prop").parent_id)

        script.write_text(
            'use main\nset shell handles={0f:0:0.1,0,0 12f:0:0.2,0,0}\nset shell handles="0:0.05,0,0"\n', encoding="utf-8"
        )
        w.sync_from_project(script)
        self.assertEqual(w.obj("shell").format_static_handles(), "0:0.05,0,0,0,0,0")

        elsewhere = self.tmp / "shot"
        shutil.copytree(root, elsewhere)
        doc = elsewhere / "project.kerf"
        doc.write_text(doc.read_text(encoding="utf-8").replace("sequence main", "sequence shot"), encoding="utf-8")
        there = World.load(elsewhere)
        script.write_text("use shot\nset cam pan=33\n", encoding="utf-8")
        there.sync_from_project(script)
        self.assertEqual({k.pan for k in there.camera.keys}, {33.0})

    def test_a_world_at_a_rate_near_an_ntsc_one_keeps_its_frames_through_a_save(self):
        """A world's rate is the one its document writes: at 23.98, which the engine counts as
        24000/1001, a key thousands of frames in loads on the frame it was saved on."""
        self.need_kerf()
        w = World(size=(320, 180), fps=23.98, duration_s=200.0, out_dir=self.tmp)
        w.camera = WorldCamera(
            [CameraKey(t=frame / 23.98, x=x, z=-2.0) for frame, x in ((0, 0.0), (4000, 1.0), (4700, 2.0))],
            aspect=w.aspect,
        )
        w.save()
        loaded = World.load(self.tmp)
        self.assertEqual(loaded.fps, 23.98)
        self.assertEqual([round(k.t * 23.98) for k in loaded.camera.keys], [0, 4000, 4700])

    @NEEDS_NUMPY
    def test_kerf_world_sheet_of_a_saved_world_is_its_matrix_sheet(self):
        """`kerf world sheet <dir>`, computed by the engine from `project.kerf` and the `.glb`
        extras, is `World.matrix_sheet()`, before the save and after a load."""
        self.need_kerf()
        w = full_world(self.tmp)
        w.save()
        rust = _normal_zeros(json.loads(self.kerf("world", "sheet", str(self.tmp))))
        self.assertEqual(rust["schema"], "kerf.world.sheet.v1")
        self.assertEqual([o["id"] for o in rust["objects"]], ["shell", "actor", "ghost", "prop", "lost", "ttl"])
        self.assertEqual(rust, _normal_zeros(w.matrix_sheet()))
        self.assertEqual(rust, _normal_zeros(World.load(self.tmp).matrix_sheet()))

    def test_an_edit_script_leaves_each_live_clip_where_the_project_asks_whatever_the_clock(self):
        """A project's edit script over a live document moves and trims a clip to the frames
        the project's own document gives it, counted as the engine counts them: at a rate
        near an NTSC one past the first minute, on a sequence that starts at an hour, for a
        second that ends on half a frame and for a drop-frame timecode. A clip already there
        is not moved."""
        self.need_kerf()

        def placed(text):
            said = json.loads(self.kerf("check", "-", "--view", input_text=text).split("\n", 1)[0])
            return {
                clip["id"]: (track["id"], clip["startFrame"], clip["durationFrames"])
                for seq in said["view"]["sequences"]
                for track in seq["tracks"]
                for clip in track["clips"]
            }

        def project(rate, times):
            made = kerf.Project("p", rate=rate, size=(320, 180))
            seq = made.sequence("main")
            seq.track("V1")
            for n, (at, dur) in enumerate(times):
                seq.title(text=f"c{n}", track="V1", at=at, dur=dur, id=f"c{n}")
            return made

        cases = [
            (23.98, [(0, 24), (1500, 30), (4000, 48)], [(0, 24), (1502, 31), (4000, 48)]),
            (29.97, [(0, 30), ("00:02:00;04", "1s")], [(0, 30), ("00:03:00;06", "2s")]),
            (25, [(0.1, 10.5), (20.0, 0.5)], [(0.1, 10.5), (20.0, 0.5)]),
            (30, [(0.15, 0.75), (2.0, 0.35)], [(0.15, 0.35), (2.0, 0.75)]),
        ]
        for rate, before, after in cases:
            live = project(rate, before).to_kerf()
            asked = project(rate, after)
            folder = self.tmp / f"at{rate}"
            folder.mkdir()
            for spelled in ("the package's", "the engine's"):
                with self.subTest(rate=rate, document=spelled):
                    doc = folder / "project.kerf"
                    doc.write_text(live, encoding="utf-8")
                    if spelled == "the engine's":
                        # Written back by the engine, in timecodes; one starting at an hour too.
                        self.kerf("edit", str(doc), "--script", "-", input_text='set c0 text="c0"\n')
                    script = asked.to_edit_script(existing_doc=doc)
                    if before == after:
                        self.assertNotRegex(script, r"(?m)^(move|trim) ")
                    self.kerf("edit", str(doc), "--script", "-", input_text=script)
                    self.assertEqual(placed(doc.read_text(encoding="utf-8")), placed(asked.to_kerf()))

    @NEEDS_NUMPY
    def test_saving_into_a_document_that_holds_more_edits_it_in_place(self):
        """A `project.kerf` with other content is never rewritten whole: the world's clips are
        added or changed through `kerf edit` and everything else stays as it is."""
        self.need_kerf()
        user = (
            'kerf 1\nproject name="UserEdit"\nsequence main rate=30 size=640x360\n  track V1 video\n'
            "    clip user_bg gen=solid@1 at=0f dur=48f\n      set color=#112233\n      fx kernel.fx@1 p0=0.25\n"
            '  track V_title video\n    clip user_title gen=title@1 at=0f dur=24f\n      set text="Keep Me"\n'
        )
        (self.tmp / "project.kerf").write_text(user, encoding="utf-8")
        w = full_world(self.tmp)
        script = w.to_edit_script(self.tmp / "project.kerf")
        self.assertEqual((self.tmp / "project.kerf").read_text(encoding="utf-8"), user)
        self.assertIn("as=actor", script)

        w.save()
        doc = (self.tmp / "project.kerf").read_text(encoding="utf-8")
        for kept in ('project name="UserEdit"', "clip user_bg", "p0=0.25", "clip user_title", 'text="Keep Me"'):
            self.assertIn(kept, doc)
        self.assertTrue(json.loads(self.kerf("check", str(self.tmp)))["ok"])
        loaded = World.load(self.tmp)
        assert_worlds_equal(w, loaded)
        first = stamp(self.tmp)
        loaded.save()
        self.assertEqual(stamp(self.tmp), first)

        # A light the world drops is switched off, and comes back under its id, in the world's order.
        loaded.clear_lights()
        loaded.add_light("rim", kind="directional", pos=(0.4, 0.5, -0.6), intensity=0.8)
        loaded.save()
        doc = (self.tmp / "project.kerf").read_text(encoding="utf-8")
        self.assertIn("enabled=false", clip_line(doc, "key"))
        self.assertIn("clip user_bg", doc)
        again = World.load(self.tmp)
        assert_worlds_equal(loaded, again)
        again.add_light("key", kind="point", pos=(-0.6, -0.5, -0.5), intensity=1.1)
        again.save()
        self.assertEqual([lt.id for lt in World.load(self.tmp).lights], ["rim", "key"])
        assert_worlds_equal(again, World.load(self.tmp))
        self.assertTrue(json.loads(self.kerf("check", str(self.tmp)))["ok"])

    @NEEDS_NUMPY
    def test_the_engine_takes_the_keyed_handles_a_save_writes_back(self):
        """Handles keyed through `kerf edit` bend the mesh from key to key, and a save keeps them:
        one that writes the document anew and one that edits it in place through `kerf edit`
        both leave a document the engine checks, with the same handles and the same frames."""
        self.need_kerf()
        root = self.tmp / "w"
        doc_path = root / "project.kerf"
        w = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=root)
        w._register_obj(baked("b", 9, handles=3, spec=False))
        w.add_title("ttl", "one").hide()
        w.save()
        keyed = "handles={0f:0:0,0,0 12f:0:0.1,0,0,0,0,10;handle_1_x:0,0.2,0:ease 24f:handle_1_x:0,0.1,0,45,0,0:0.3,0,0.7,1}"
        self.kerf("edit", str(doc_path), "--script", "-", input_text=f"use main\nset b {keyed}\n")
        self.assertIn(keyed, set_line(doc_path.read_text(encoding="utf-8"), "b"))

        def frames() -> list[bytes]:
            self.assertTrue(json.loads(self.kerf("check", str(root)))["ok"])
            shown = []
            for at in ("0f", "12f", "24f"):
                self.kerf("frame", str(doc_path), "--at", at, "--out", str(self.tmp / f"{at}.png"))
                shown.append((self.tmp / f"{at}.png").read_bytes())
            return shown

        bent = frames()
        self.assertEqual(len(set(bent)), 3, "the keyed handles do not bend the mesh from key to key")

        # A hidden title's text shows in no frame: only the document changes.
        loaded = World.load(root)
        loaded.obj("ttl").title_text = "two"
        loaded.save()
        doc = doc_path.read_text(encoding="utf-8")
        self.assertIn('text="two"', doc)
        self.assertIn(keyed, set_line(doc, "b"))
        self.assertEqual(frames(), bent)

        # With a clip of someone else's in it, the document is edited in place.
        doc_path.write_text(
            doc + '  track U1 video\n    clip user_note gen=title@1 at=0f dur=24f enabled=false\n      set text="Keep Me"\n',
            encoding="utf-8",
        )
        loaded = World.load(root)
        loaded.obj("ttl").title_text = "three"
        loaded.save()
        doc = doc_path.read_text(encoding="utf-8")
        for kept in ('text="three"', "clip user_note", 'text="Keep Me"'):
            self.assertIn(kept, doc)
        self.assertIn(keyed, set_line(doc, "b"))
        self.assertEqual(frames(), bent)

    @NEEDS_NUMPY
    def test_end_to_end_from_frames_to_an_accepted_proposal(self):
        """`from_frames` -> `save()` -> `kerf check` -> `kerf frame` -> `load()` -> edit ->
        `stage_proposal`, with the real binaries and no legacy file anywhere."""
        try:
            from PIL import Image
        except ImportError:
            self.skipTest("Pillow is not installed: `World.from_frames` needs it")
        self.need_kerf()
        width, height = 320, 180
        gx, gy = np.meshgrid((np.arange(width) + 0.5) / width, (np.arange(height) + 0.5) / height)
        background = np.zeros((height, width, 3), dtype=np.uint8)
        background[..., 0] = np.clip(50 + 140 * gx, 0, 255)
        background[..., 1] = np.clip(60 + 130 * gy, 0, 255)
        background[..., 2] = np.clip(120 + 80 * (1.0 - gx), 0, 255)
        frames, depths, masks, cams = [], [], [], []
        for i, centre in enumerate([0.35, 0.50, 0.65]):
            mask = (np.abs((gx - centre) / 0.11) <= 1.0) & (np.abs((gy - 0.52) / 0.22) <= 1.0)
            frames.append(np.where(mask[..., None], np.array([225, 140, 45], dtype=np.uint8), background))
            depths.append(np.where(mask, 1.25, 1.85).astype(np.float32))
            masks.append(mask)
            cams.append(CameraKey(t=i * 0.5))
        root = self.tmp / "w"
        world = World.from_frames(
            frames, depths=depths, camera_keys=cams, masks=masks, fps=30.0, duration_s=1.0, out_dir=root,
            bg_grid=(24, 16), fg_grid=(18, 18), atlas_size=(256, 256), k_handles=6,
        )
        self.assertEqual([o.id for o in world.objects], ["bg_shell", "fg_0"])
        self.assertEqual(world.save(), root / "project.kerf")
        files = sorted(stamp(root))
        self.assertEqual(len(files), 4, files)  # two objects, the anchor (SH probe), the document
        self.assertFalse([f for f in files if f.endswith(LEGACY_SUFFIXES)], files)
        self.assertTrue(json.loads(self.kerf("check", str(root)))["ok"])

        def render(name: str, at: str = "0f") -> "np.ndarray":
            self.kerf("frame", str(root / "project.kerf"), "--at", at, "--out", str(self.tmp / name))
            return np.asarray(Image.open(self.tmp / name).convert("RGB")).astype(np.float64)

        def psnr(a, b) -> float:
            return 10.0 * np.log10(255.0**2 / max(1e-9, float(np.mean((a - b) ** 2))))

        zero_edit = render("zero.png")
        self.assertGreater(psnr(zero_edit, frames[0].astype(np.float64)), 36.0)  # the scene itself, not a black frame
        self.assertGreater(psnr(render("last.png", "30f"), frames[2].astype(np.float64)), 36.0)

        loaded = World.load(root)
        assert_worlds_equal(world, loaded)
        loaded.obj("fg_0").offset_se3(dx=0.45, ry=20.0)
        loaded.obj("fg_0").handle(0).rotate_deg(0.0, 0.0, 25.0, at=0.0).translate(0.0, -0.1, 0.0, at=1.0)
        before = stamp(root)
        dry = loaded.stage_proposal(dry_run=True)
        self.assertEqual(stamp(root), before)
        self.assertEqual((dry["mode"], [n.split("_")[0] for n in dry["new_assets"]]), ("proposal_dry_run", ["assets/fg"]))

        named = os.environ.get("KERFD_BIN")
        beside = Path(_find_kerf_bin()).with_name("kerfd")
        if not ((named and Path(named).is_file()) or beside.is_file()):
            self.skipTest("no `kerfd` binary found (set KERFD_BIN): the proposal itself was not staged")
        kerf_bin, kerfd_bin = self.need_kerfd()
        rejected = loaded.stage_proposal(kerfd=kerfd_bin)
        after_attach = World.load(root)
        loaded.discard_proposal(rejected["proposalId"], kerfd=kerfd_bin)
        self.assertEqual(sorted(stamp(root)), files)
        assert_worlds_equal(world, after_attach)
        staged = loaded.stage_proposal(kerfd=kerfd_bin)
        self.kerf("--dir", str(root), "--kerfd", kerfd_bin, "accept", staged["proposalId"], "--yes")
        assert_worlds_equal(loaded, World.load(root))
        self.assertTrue(json.loads(self.kerf("check", str(root)))["ok"])
        moved = render("moved.png")
        changed = int((np.abs(moved - zero_edit).max(axis=-1) > 20).sum())
        self.assertGreater(changed, 1500, "the accepted edit does not show in the frame")
        vacated = (np.abs((gx - 0.35) / 0.07) <= 1.0) & (np.abs((gy - 0.52) / 0.14) <= 1.0)
        self.assertGreater(psnr(moved[vacated], background[vacated].astype(np.float64)), 36.0)  # the clean plate behind it

    def test_export_bundle_respects_include_bg_false_and_float_fps(self) -> None:
        kerf_bin = self.need_kerf()
        root = self.tmp / "bundle-flags"
        root.mkdir(parents=True, exist_ok=True)
        proj = kerf.Project("BundleFlags", dir=root, rate=24, size=(160, 90))
        seq = proj.sequence("main", rate=24, size=(160, 90))
        seq.shape("bg1", track="V1", at=0.0, dur="12f", width=1.0, height=1.0, fill="#223344")
        seq.mesh("b1", kind="box", track="V2", at=0.0, dur="12f", z=2.0)
        rep_with = proj.export_bundle(
            root / "with_bg.kpb",
            size=(160, 90),
            fps=23.976,
            frames=1,
            passes=["clay", "depth"],
            include_bg=True,
            kerf_bin=kerf_bin,
        )
        self.assertEqual(rep_with["fps"], 24)
        self.assertIn("bg", rep_with["passes"])
        rep_without = proj.export_bundle(
            root / "without_bg.kpb",
            size=(160, 90),
            fps=23.976,
            frames=1,
            passes=["clay", "depth"],
            include_bg=False,
            kerf_bin=kerf_bin,
        )
        self.assertEqual(rep_without["fps"], 24)
        self.assertNotIn("bg", rep_without["passes"])
        for bad_fps in (0, -1, 0.4, float("inf"), float("nan"), True):
            with self.subTest(bad_fps=bad_fps), self.assertRaises(ValueError):
                proj.export_bundle(root / "bad.kpb", fps=bad_fps, kerf_bin=kerf_bin)


class EngineContract(WorldCase):
    def test_the_kerf_found_speaks_what_this_package_was_written_against(self) -> None:
        said = kerf.engine_contract(self.need_kerf())
        self.assertEqual(said["kerf"], kerf.__version__)
        self.assertEqual(said["cli"], kerf.CLI_CONTRACT)
        for schema in kerf.contract.SCHEMAS:
            self.assertIn(schema, said["schemas"])
        for feature in kerf.contract.REQUIRES:
            self.assertIn(feature, said["features"])

    @unittest.skipIf(os.name == "nt", "the stand-in `kerf` is a script with a `#!` line")
    def test_a_kerf_of_another_contract_is_refused_before_it_is_run(self) -> None:
        """A `kerf` that speaks another version of the commands, one that lacks a schema this
        package writes and one too early to have what it relies on are refused by name; one from before `kerf contract` is no engine
        to ask, as one that is missing. No command of any is run."""
        ran = self.tmp / "ran"
        (self.tmp / "project.kerf").write_text('kerf 1\nproject name="p"\n')
        theirs = {
            "kerf": "9.9.9",
            "cli": kerf.CLI_CONTRACT,
            "ipc": 1,
            "mcp": "x",
            "schemas": list(kerf.contract.SCHEMAS),
            "features": list(kerf.contract.REQUIRES),
        }
        for name, said, expected, refusal in (
            ("newer", {**theirs, "cli": kerf.CLI_CONTRACT + 1}, "command contract", kerf.ContractMismatch),
            ("lacking", {**theirs, "schemas": ["kerf.world.v2"]}, "kerf.world.sheet.v1", kerf.ContractMismatch),
            ("early", {**theirs, "features": ["errors-json"]}, "proposals-json", kerf.ContractMismatch),
            ("older", None, "older than this SDK", kerf.EngineUnavailable),
        ):
            stand_in = self.tmp / f"kerf_{name}"
            answer = "sys.exit(2)" if said is None else f"print({json.dumps(json.dumps(said))})"
            stand_in.write_text(
                f"#!{sys.executable}\nimport sys\n"
                f"if sys.argv[1:] == ['contract']:\n    {answer}\n"
                f"else:\n    open({str(ran)!r}, 'w').close()\n"
            )
            stand_in.chmod(0o755)
            with mock.patch.dict(os.environ, {"KERF_BIN": str(stand_in)}):
                with self.assertRaises(refusal) as refused:
                    kerf.read_project(self.tmp)
            self.assertIn(expected, str(refused.exception), name)
            self.assertIn(str(stand_in), str(refused.exception), name)
        self.assertFalse(ran.exists())

    def test_a_document_is_not_read_with_no_engine_to_read_it(self):
        """The engine is the one reader of a document: with a `kerf` that gives no answer a
        world is not synced from one by some other reading of its lines, and says so."""
        (self.tmp / "project.kerf").write_text(
            'kerf 1\nproject name="p"\n\nsequence main rate=24 size=320x180\n  track CAM video\n'
            "    clip cam gen=camera@1 at=0f dur=24f\n      set x={0f:0 12f:2}\n",
            encoding="utf-8",
        )
        stand_in = self.tmp / "kerf_silent"
        stand_in.write_text(f"#!{sys.executable}\nimport sys\nsys.exit(2)\n")
        stand_in.chmod(0o755)
        w = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=self.tmp)
        before = [(k.t, k.x) for k in w.camera.keys]
        with mock.patch.dict(os.environ, {"KERF_BIN": str(stand_in)}):
            with self.assertRaises(kerf.EngineUnavailable):
                w.sync_from_project(self.tmp)
        self.assertEqual([(k.t, k.x) for k in w.camera.keys], before)


class CodedFailures(WorldCase):
    def test_a_failed_command_says_which_failure_it_is_and_only_an_unreachable_kerfd_is_gone_around(self) -> None:
        """A `kerf` command that fails raises with the engine's own code. `fallback_direct`
        goes by it: with no kerfd to start, the edit is applied to the document itself, and
        without the fallback that same failure is raised, said to be the engine out of reach."""
        self.need_kerf()
        project = kerf.Project("coded", dir=self.tmp)
        sequence = project.sequence("s1", rate=24, size=(320, 180))
        sequence.shape("mark", dur="12f", width=0.2, height=0.2, fill="#30d060")
        no_kerfd = str(self.tmp / "no-kerfd")

        with self.assertRaises(kerf.KerfError) as refused:
            project.stage_proposal(kerfd=no_kerfd)
        self.assertEqual(refused.exception.code, "RUNTIME_UNAVAILABLE")
        self.assertTrue(refused.exception.engine_unreachable)
        self.assertIn("no-kerfd", refused.exception.message)

        applied = project.stage_proposal(kerfd=no_kerfd, fallback_direct=True)
        self.assertTrue(applied["ok"], applied)
        self.assertIn("clip mark", (self.tmp / "project.kerf").read_text(encoding="utf-8"))

        # A failure that is the document's own, not the engine being away: its code says so.
        with self.assertRaises(kerf.KerfError) as failed:
            project._run_kerf(["inspect", str(self.tmp / "none.kerf"), "--at", "0"])
        self.assertEqual(failed.exception.code, "FAILED")
        self.assertFalse(failed.exception.engine_unreachable)
        self.assertIn("none.kerf", failed.exception.message)


class ReadProject(WorldCase):
    def test_a_script_reads_back_the_clips_it_wrote_as_the_engine_counts_them(self):
        """A script computes on the project it is run in: what a `Project` writes,
        `read_project` gives back as data, in the engine's whole frames."""
        self.need_kerf()
        rnd = random.Random(7)
        project = kerf.Project("read", dir=self.tmp)
        seq = project.sequence("main", rate=24, size=(320, 180))
        wrote = {}
        at = 0
        for index in range(12):
            dur = rnd.randrange(1, 90)
            wrote[f"t{index}"] = (at, dur)
            seq.title(f"line {index}", f"t{index}", track="V1", at=f"{at}f", dur=f"{dur}f")
            at += dur
        project.save()
        for source in (self.tmp, self.tmp / "project.kerf"):
            (main,) = kerf.read_project(source)["sequences"]
            self.assertEqual((main["width"], main["height"], main["fps"]), (320, 180, 24.0))
            read = {clip["id"]: (clip["startFrame"], clip["durationFrames"]) for track in main["tracks"] for clip in track["clips"]}
            self.assertEqual(read, wrote)
        (self.tmp / "project.kerf").write_text("kerf 1\nnot a document\n", encoding="utf-8")
        with self.assertRaises(kerf.DocumentError):
            kerf.read_project(self.tmp)
        with self.assertRaises(FileNotFoundError):
            kerf.read_project(self.tmp / "nowhere")

class SavedAsWritten(WorldCase):
    def test_saving_says_what_the_engine_would_refuse(self):
        """`Project.save` writes whatever it was given, and a property a clip does not have is
        only found when the document is drawn. Saving says so then and there, and says nothing
        of a document the engine takes."""
        self.need_kerf()
        project = kerf.Project("said", dir=self.tmp)
        sequence = project.sequence("s1", rate=24, size=(320, 180))
        sequence.shape("mark", dur="12f", width=0.2, height=0.2, fill="#30d060")
        with warnings.catch_warnings():
            warnings.simplefilter("error")
            project.save()
        sequence.shape("wrong", dur="12f", colour="#30d060")
        with self.assertWarnsRegex(UserWarning, "colour"):
            written = project.save()
        self.assertIn("colour", written.read_text(encoding="utf-8"))


@NEEDS_NUMPY
class KnownLens(WorldCase):
    def test_a_slide_past_a_wall_is_a_move_once_the_lens_is_known(self):
        """A wall sliding across the picture is a camera turning or a camera moving: with the
        lens given, `from_video` hands it to the engine's tracker, which tells them apart."""
        self.need_kerf()
        if shutil.which("ffmpeg") is None or shutil.which("ffprobe") is None:
            self.skipTest("no `ffmpeg` and `ffprobe` on the path: a video can be neither written nor read")
        if kw.Image is None:
            self.skipTest("Pillow is not installed: the frames of a video cannot be read")
        rng = np.random.default_rng(3)
        wall = np.kron(rng.integers(0, 256, (30, 70, 3), dtype=np.uint8), np.ones((6, 6, 1), np.uint8))
        frames = [wall[:, 4 * n : 4 * n + 320] for n in range(16)]
        video = self.tmp / "slide.mp4"
        subprocess.run(
            ["ffmpeg", "-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", "320x180", "-framerate", "12"]
            + ["-i", "-", "-c:v", "mpeg4", "-q:v", "2", "-pix_fmt", "yuv420p", str(video)],
            input=b"".join(np.ascontiguousarray(frame).tobytes() for frame in frames),
            check=True,
        )
        ends = {}
        for name, fov in (("known", 40.0), ("unknown", None)):
            world = World.from_video(
                video, max_frames=8, out_dir=self.tmp / name, track_camera=True, fov=fov, auto_segment_motion=False
            )
            ends[name] = world.camera.keys[-1]
        for no_lens in (0, -10, 200, float("nan")):
            with self.assertRaises(ValueError, msg=no_lens):
                World.from_video(video, out_dir=self.tmp / "refused", track_camera=True, fov=no_lens)
        self.assertGreater(abs(ends["known"].x), 0.05)
        self.assertLess(abs(ends["known"].pan), 0.5)
        self.assertEqual(ends["unknown"].x, 0.0)
        self.assertGreater(abs(ends["unknown"].pan), 2.0)

class PoseNumbers(unittest.TestCase):
    """A pose's numbers are right to the last digits a float has, at every angle: the small
    ones, the ones close to half a turn, and a tilt close to straight up or down."""

    TIGHT = 1e-12

    def _unit(self, rng: random.Random) -> tuple[float, float, float]:
        while True:
            v = (rng.uniform(-1, 1), rng.uniform(-1, 1), rng.uniform(-1, 1))
            n = sum(x * x for x in v) ** 0.5
            if 0.1 < n <= 1.0:
                return (v[0] / n, v[1] / n, v[2] / n)

    def test_a_motion_made_in_two_steps_is_the_motion_made_in_one(self):
        rng = random.Random(7)
        for case in range(400):
            axis = self._unit(rng)
            angle = 10.0 ** rng.uniform(-7.0, 0.4)
            omega = tuple(a * angle for a in axis)
            v = (rng.uniform(-5, 5), rng.uniform(-5, 5), rng.uniform(-5, 5))
            s = 10.0 ** rng.uniform(-6.0, 0.0)
            part = lambda k: SE3.exp([k * w for w in omega], [k * x for x in v])  # noqa: E731
            with self.subTest(case=case, angle=angle, s=s):
                self.assertTrue(_pose_close(part(s) @ part(1.0 - s), part(1.0), self.TIGHT))

    def test_a_turn_is_read_back_from_its_pose_at_every_angle(self):
        rng = random.Random(11)
        angles = [10.0 ** rng.uniform(-9.0, 0.0) for _ in range(150)]
        angles += [math.pi - 10.0 ** rng.uniform(-7.0, -1.0) for _ in range(150)]
        for case, angle in enumerate(angles):
            axis = self._unit(rng)
            omega = tuple(a * angle for a in axis)
            v = (rng.uniform(-5, 5), rng.uniform(-5, 5), rng.uniform(-5, 5))
            got_omega, got_v = SE3.exp(omega, v).log()
            with self.subTest(case=case, angle=angle):
                for want, got in zip((*omega, *v), (*got_omega, *got_v)):
                    self.assertLessEqual(abs(want - got), self.TIGHT * (1.0 + abs(want)))

    def test_tilt_pan_and_roll_are_read_back_as_the_same_turn_close_to_the_pole(self):
        rng = random.Random(13)
        for case in range(400):
            tilt = rng.choice((-1.0, 1.0)) * (90.0 - 10.0 ** rng.uniform(-5.0, 0.0))
            pose = SE3.from_kerf_euler_deg(tilt, rng.uniform(-180, 180), rng.uniform(-180, 180), (0, 0, 0))
            back = SE3.from_kerf_euler_deg(*pose.to_kerf_euler_deg(), (0, 0, 0))
            with self.subTest(case=case, tilt=tilt):
                self.assertTrue(_pose_close(pose, back, self.TIGHT))

    def test_kernel_code_prop_is_always_quoted(self):
        from kerf.project import _fmt_value

        self.assertEqual(_fmt_value("(color * 2.0)", key="code"), '"(color * 2.0)"')
        self.assertEqual(_fmt_value("optics.depth_fog", key="stdlib"), "optics.depth_fog")


class KernelAuthoringTests(unittest.TestCase):
    def test_stdlib_catalog_constants_cover_all_32_unique_ids(self):
        from kerf import STDLIB_ALL, STDLIB_EFFECTS, STDLIB_FX, STDLIB_OPTICS, STDLIB_TRANSITIONS

        self.assertEqual(len(STDLIB_ALL), 32)
        self.assertEqual(len(set(STDLIB_ALL)), 32)
        self.assertEqual(STDLIB_FX, STDLIB_OPTICS + STDLIB_EFFECTS)
        self.assertEqual(STDLIB_ALL, STDLIB_FX + STDLIB_TRANSITIONS)

    def test_kernel_and_transition_builders_validate_inputs_and_emit_project(self):
        from kerf import Kernel, Project, Transition

        with self.assertRaises(ValueError):
            Kernel.stdlib("transition.dissolve")
        with self.assertRaises(ValueError):
            Transition.stdlib("optics.depth_fog")
        with self.assertRaises(ValueError):
            Kernel.op("not_an_op")
        with self.assertRaises(ValueError):
            Kernel.conv1d([0.5, 0.5])  # even tap count rejected
        with self.assertRaises(ValueError):
            Kernel.conv1d([1.0], axis=(0.0, 0.0))
        with self.assertRaises(ValueError):
            Kernel.tone_curve([0.0, 0.0, 1.0], [0.0, 0.5, 1.0], degree=2)
        with self.assertRaises(ValueError):
            Kernel.cdl(power=(1e-13, 1.0, 1.0))

        sharpen = Kernel.conv1d([-0.25, 1.5, -0.25], normalize=False)
        self.assertIn("vec4(acc.xyz, color.w)", sharpen.params["code"])

        proj = Project("ktest")
        seq = proj.sequence("s1", rate=24, size=(128, 72))
        c1 = seq.solid("c1", track="V1", at="0f", dur="24f", color="#cc4422")
        c2 = seq.solid("c2", track="V1", at="24f", dur="24f", color="#2266cc")
        with self.assertRaises(TypeError):
            c1.fx(Transition.dissolve())
        with self.assertRaises(TypeError):
            seq.transition(c1, c2, fx=Kernel.stdlib("grade.filmic"))
        c1.fx(Kernel.color_matrix([[1.1, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 0.9]]))
        c1.fx(Kernel.cdl(slope=(1.05, 1.0, 0.95), offset=(0.01, 0.0, -0.01), power=(1.0, 1.0, 1.0), saturation=1.1))
        c1.fx(Kernel.tone_curve([0.0, 0.25, 0.5, 0.75, 1.0], [0.0, 0.2, 0.55, 0.85, 1.0]))
        c1.fx(Kernel.gaussian_1d(1.5, axis="x"))
        seq.transition(
            c1,
            c2,
            fx=Transition.dsl("mix(a, b, smoothstep(0.0, 1.0, u))"),
            dur="12f",
        )
        doc = proj.to_kerf()
        self.assertIn("fx kernel.fx@1 code=", doc)
        self.assertIn("transition tr_1 from=c1 to=c2 fx=kernel.transition@1", doc)

        # Updating a kernel.fx from dsl -> stdlib emits reset=... containing code and op.
        proj2 = Project("ktest")
        seq2 = proj2.sequence("s1", rate=24, size=(128, 72))
        u1 = seq2.solid("c1", track="V1", at="0f", dur="24f", color="#cc4422")
        u2 = seq2.solid("c2", track="V1", at="24f", dur="24f", color="#2266cc")
        u1.fx(Kernel.stdlib("grade.filmic", p0=0.8))
        seq2.transition(u1, u2, id="tr_1", fx=Transition.dissolve(), dur="12f")
        script = proj2.to_edit_script(existing_doc=doc)
        self.assertIn("fx c1 set 1 reset=op,code,", script)
        self.assertIn("transition set tr_1 dur=12f align=center reset=code,", script)

    def test_compile_check_verifies_python_generated_kernels_against_real_rust_compiler(self):
        from kerf import DocumentError, Kernel, Transition, compile_check
        from kerf.project import _locate_kerf_bin

        try:
            kerf_bin = _locate_kerf_bin()
        except FileNotFoundError:
            self.skipTest("kerf binary not built")

        for spec in (
            Kernel.color_matrix([[1.05, 0.02, 0.0], [0.0, 1.0, 0.0], [0.0, -0.02, 0.95]]),
            Kernel.cdl(slope=(1.1, 1.0, 0.9), offset=(0.01, 0.0, 0.0), power=(1.05, 1.0, 0.95), saturation=1.15),
            Kernel.tone_curve([0.0, 0.25, 0.5, 0.75, 1.0], [0.0, 0.18, 0.52, 0.84, 1.0]),
            Kernel.gaussian_1d(1.2, axis="x"),
            Kernel.conv1d([-0.25, 1.5, -0.25], axis="y", normalize=False),
            Transition.dsl("let d = length(uv - vec2(0.5, 0.5)); mix(a, b, smoothstep(u - 0.1, u + 0.1, d))"),
            Transition.wipe(angle_deg=35.0, softness=0.08),
            Transition.dip(color="#111111"),
            Transition.whip_blur(strength=1.2),
        ):
            res = compile_check(spec, kerf_bin=kerf_bin)
            self.assertTrue(res["ok"], f"expected valid kernel, got {res}")

        with self.assertRaises(DocumentError) as fx_err:
            compile_check("vec4(does_not_exist, 1.0)", kind="fx", kerf_bin=kerf_bin)
        self.assertIn("does_not_exist", str(fx_err.exception))

        with self.assertRaises(DocumentError) as tr_err:
            compile_check("mix(a, b, unknown_var)", kind="transition", kerf_bin=kerf_bin)
        self.assertIn("unknown_var", str(tr_err.exception))

    def test_look_bridge_feeds_rust_solver_results_into_python_kernel(self):
        import socket
        from kerf import Kernel, Project, look
        from kerf.project import _locate_kerf_bin

        with self.assertRaises(TypeError):
            look(["not-a-dict"])  # type: ignore[arg-type]
        with self.assertRaises(ValueError):
            look({"from": "0f"}, from_="12f")
        with self.assertRaises(ValueError):
            look({"pass": "depth"}, pass_="normals")

        if not hasattr(socket, "AF_UNIX"):
            self.skipTest("kerfd IPC requires Unix domain sockets")
        try:
            kerf_bin = _locate_kerf_bin()
        except FileNotFoundError:
            self.skipTest("kerf binary not built")
        kerfd_env = os.environ.get("KERFD_BIN")
        kerfd_cand = (
            Path(kerfd_env)
            if kerfd_env and Path(kerfd_env).is_file()
            else Path(kerf_bin).with_name("kerfd" + Path(kerf_bin).suffix)
        )
        if not kerfd_cand.is_file():
            self.skipTest(f"kerfd not built beside {kerf_bin}")

        prev_idle = os.environ.get("KERFD_IDLE_TIMEOUT")
        os.environ["KERFD_IDLE_TIMEOUT"] = "2"
        try:
            with tempfile.TemporaryDirectory() as td:
                proj = Project("look_bridge", dir=td)
                seq = proj.sequence("s1", rate=24, size=(128, 72))
                c1 = seq.solid("c1", track="V1", at="0f", dur="24f", color="#cc4422")
                seq.solid("c2", track="V1", at="24f", dur="24f", color="#4488cc")
                proj.save()

                scopes = proj.look(at=["4f"], scopes=True, kerfd=kerfd_cand, kerf_bin=kerf_bin)
                self.assertEqual(len(scopes["readings"]), 1)

                # Dict form + `from_` keyword form both work cleanly.
                by_dict = look({"effect": "optics.depth_fog"}, dir=td, kerfd=kerfd_cand, kerf_bin=kerf_bin)
                self.assertEqual(by_dict["stdlib"], "optics.depth_fog")

                grade = look(
                    matchGrade={"clip": "c1", "targetAt": "28f"},
                    dir=td,
                    kerfd=kerfd_cand,
                    kerf_bin=kerf_bin,
                )
                cdl = grade["cdl"]
                blended_slope = [0.5 * float(s) + 0.5 for s in cdl["slope"]]
                c1.fx(
                    Kernel.cdl(
                        slope=blended_slope,
                        offset=cdl["offset"],
                        power=cdl["power"],
                        saturation=float(cdl["saturation"]),
                    )
                )
                self.assertTrue(proj.check()["ok"])
        finally:
            if prev_idle is None:
                os.environ.pop("KERFD_IDLE_TIMEOUT", None)
            else:
                os.environ["KERFD_IDLE_TIMEOUT"] = prev_idle


if __name__ == "__main__":
    unittest.main()

