"""Stratified parametric 3D VFX operators producing animated glTF 2.0 (.glb) assets + synchronized prompts.

Each VFX operator takes ONLY a read-only `SceneQuery` and typed `VfxParams(start, duration,
strength, pieces, seed)` so scripts structurally cannot hardcode absolute frame numbers. A
stratified regime classifier maps continuous parameters to qualitative regimes synchronizing both
3D geometry trajectories and natural-language prompt clauses (e.g. `abduct` at `strength=0.5`
lifts halfway and gently releases, whereas `strength=1.0` completes full abduction).

All `.glb` outputs are pure glTF 2.0 binaries with standard TRS / morph-target animations that
Kerf's `gen=mesh@1` compositor loads and renders directly (no Blender installation required).
"""
import dataclasses
import json
import math
import os
import random
import struct

from . import Stopped

NAME = "proxy-vfx"
SPEC = {
    "about": "Stratified parametric 3D VFX runtime: squash, burst, and abduct animated .glb assets",
    "size": [832, 480],
    "rate": 24,
    "seconds": 5.0,
    "reads": ["guide"],
    "more": {
        "op": "burst",
        "start": 0.5,
        "duration": 1.5,
        "strength": 1.0,
        "pieces": 8,
    },
}


@dataclasses.dataclass(frozen=True)
class SceneMesh:
    """Immutable triangle mesh in glTF Y-up meters."""

    positions: tuple  # tuple of (x, y, z)
    triangles: tuple  # tuple of (i0, i1, i2)
    color: tuple = (0.78, 0.28, 0.24, 1.0)


@dataclasses.dataclass(frozen=True)
class VfxParams:
    """Typed parameters passed to every parametric VFX operator."""

    start: float = 0.5
    duration: float = 1.5
    strength: float = 1.0
    pieces: int = 8
    seed: int = 7
    total_duration: float = 3.0
    fps: float = 24.0

    def with_overrides(self, **kwargs):
        return dataclasses.replace(self, **kwargs)


@dataclasses.dataclass(frozen=True)
class Regime:
    """Discrete qualitative VFX regime synchronizing 3D motion and prompt language."""

    name: str
    prompt_clause: str
    description: str


@dataclasses.dataclass(frozen=True)
class VfxOutput:
    """Result of executing a stratified parametric 3D VFX operator."""

    operator: str
    regime: Regime
    prompt: str
    glb_bytes: bytes
    params: dict
    metadata: dict


class SceneQuery:
    """Read-only view of the input 3D subject mesh & shot timing.

    VFX operators query geometry and timing strictly through this object; they cannot mutate
    the base scene or depend on hardcoded frame numbers.
    """

    def __init__(self, mesh, fps=24.0, total_duration=3.0):
        self._mesh = mesh
        self._fps = max(1.0, float(fps))
        self._total_duration = max(0.25, float(total_duration))
        xs = [p[0] for p in mesh.positions] or [0.0]
        ys = [p[1] for p in mesh.positions] or [0.0]
        zs = [p[2] for p in mesh.positions] or [0.0]
        self._min = (min(xs), min(ys), min(zs))
        self._max = (max(xs), max(ys), max(zs))

    def bounds(self):
        return self._min, self._max

    def center(self):
        return (
            0.5 * (self._min[0] + self._max[0]),
            0.5 * (self._min[1] + self._max[1]),
            0.5 * (self._min[2] + self._max[2]),
        )

    def size(self):
        return (
            max(1e-4, self._max[0] - self._min[0]),
            max(1e-4, self._max[1] - self._min[1]),
            max(1e-4, self._max[2] - self._min[2]),
        )

    def ground_y(self):
        return self._min[1]

    def fps(self):
        return self._fps

    def duration(self):
        return self._total_duration

    def frame_count(self):
        return max(2, int(round(self._total_duration * self._fps)) + 1)

    def time_at_frame(self, frame):
        return float(frame) / self._fps

    def frame_at_time(self, seconds):
        return int(round(float(seconds) * self._fps))

    def mesh(self):
        return self._mesh


# ------------------------------------------------------------------ Procedural Primitives


def make_box_mesh(sx=0.8, sy=0.8, sz=0.8, center=(0.0, 0.4, 0.0), subdiv=2, color=(0.78, 0.28, 0.24, 1.0)):
    """Build a subdivided 3D box mesh (glTF Y-up) with enough triangles for shattering & morphing."""
    cx, cy, cz = center
    hx, hy, hz = sx * 0.5, sy * 0.5, sz * 0.5
    n = max(1, int(subdiv))
    positions = []
    triangles = []
    # Six faces defined by (origin, u_axis, v_axis) oriented outward.
    faces = [
        ((cx - hx, cy - hy, cz + hz), (sx, 0, 0), (0, sy, 0)),   # +Z
        ((cx + hx, cy - hy, cz - hz), (-sx, 0, 0), (0, sy, 0)),  # -Z
        ((cx + hx, cy - hy, cz + hz), (0, 0, -sz), (0, sy, 0)),  # +X
        ((cx - hx, cy - hy, cz - hz), (0, 0, sz), (0, sy, 0)),   # -X
        ((cx - hx, cy + hy, cz + hz), (sx, 0, 0), (0, 0, -sz)),  # +Y
        ((cx - hx, cy - hy, cz - hz), (sx, 0, 0), (0, 0, sz)),   # -Y
    ]
    for orig, u, v in faces:
        base = len(positions)
        for j in range(n + 1):
            fj = j / n
            for i in range(n + 1):
                fi = i / n
                positions.append((
                    orig[0] + u[0] * fi + v[0] * fj,
                    orig[1] + u[1] * fi + v[1] * fj,
                    orig[2] + u[2] * fi + v[2] * fj,
                ))
        for j in range(n):
            for i in range(n):
                a = base + j * (n + 1) + i
                b = a + 1
                c = a + (n + 1)
                d = c + 1
                triangles.append((a, b, d))
                triangles.append((a, d, c))
    return SceneMesh(tuple(positions), tuple(triangles), color)


def make_saucer_mesh(radius=0.75, height=0.28, segments=16, color=(0.68, 0.72, 0.78, 1.0)):
    """Build a procedural metallic flying saucer (rim + upper dome + lower dish)."""
    positions = [(0.0, height * 0.65, 0.0), (0.0, -height * 0.35, 0.0)]  # top apex, bottom apex
    rings = [
        (radius * 0.42, height * 0.38),
        (radius, 0.0),
        (radius * 0.55, -height * 0.25),
    ]
    ring_starts = []
    for r, y in rings:
        ring_starts.append(len(positions))
        for k in range(segments):
            ang = 2.0 * math.pi * k / segments
            positions.append((r * math.cos(ang), y, r * math.sin(ang)))
    triangles = []
    # Top cap
    r0 = ring_starts[0]
    for k in range(segments):
        kn = (k + 1) % segments
        triangles.append((0, r0 + kn, r0 + k))
    # Side bands
    for ri in range(len(ring_starts) - 1):
        a0, b0 = ring_starts[ri], ring_starts[ri + 1]
        for k in range(segments):
            kn = (k + 1) % segments
            triangles.append((a0 + k, a0 + kn, b0 + kn))
            triangles.append((a0 + k, b0 + kn, b0 + k))
    # Bottom cap
    rl = ring_starts[-1]
    for k in range(segments):
        kn = (k + 1) % segments
        triangles.append((1, rl + k, rl + kn))
    return SceneMesh(tuple(positions), tuple(triangles), color)


def make_beam_cone_mesh(top_r=0.22, bot_r=0.58, height=1.8, segments=16, color=(0.45, 0.92, 0.85, 0.55)):
    """Build a downward tractor beam cone whose apex sits at local origin `(0, 0, 0)`."""
    positions = []
    for k in range(segments):
        ang = 2.0 * math.pi * k / segments
        positions.append((top_r * math.cos(ang), 0.0, top_r * math.sin(ang)))
    for k in range(segments):
        ang = 2.0 * math.pi * k / segments
        positions.append((bot_r * math.cos(ang), -height, bot_r * math.sin(ang)))
    triangles = []
    for k in range(segments):
        kn = (k + 1) % segments
        a, b = k, kn
        c, d = segments + k, segments + kn
        triangles.append((a, b, d))
        triangles.append((a, d, c))
    return SceneMesh(tuple(positions), tuple(triangles), color)


# ------------------------------------------------------------------ Pure-Python glTF 2.0 (.glb) I/O


def _compute_vertex_normals(positions, triangles):
    nx = [0.0] * len(positions)
    ny = [0.0] * len(positions)
    nz = [0.0] * len(positions)
    for i0, i1, i2 in triangles:
        p0, p1, p2 = positions[i0], positions[i1], positions[i2]
        ux, uy, uz = p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]
        vx, vy, vz = p2[0] - p0[0], p2[1] - p0[1], p2[2] - p0[2]
        cx = uy * vz - uz * vy
        cy = uz * vx - ux * vz
        cz = ux * vy - uy * vx
        for idx in (i0, i1, i2):
            nx[idx] += cx
            ny[idx] += cy
            nz[idx] += cz
    out = []
    for x, y, z in zip(nx, ny, nz):
        length = math.sqrt(x * x + y * y + z * z)
        if length > 1e-9:
            out.append((x / length, y / length, z / length))
        else:
            out.append((0.0, 1.0, 0.0))
    return out


def _quat_from_euler_xyz(rx, ry, rz):
    """Euler XYZ radians -> unit quaternion `(x, y, z, w)` matching `q = qz * qy * qx` (`kerf.glb`)."""
    cx, sx = math.cos(rx * 0.5), math.sin(rx * 0.5)
    cy, sy = math.cos(ry * 0.5), math.sin(ry * 0.5)
    cz, sz = math.cos(rz * 0.5), math.sin(rz * 0.5)
    qx = sx * cy * cz - cx * sy * sz
    qy = cx * sy * cz + sx * cy * sz
    qz = cx * cy * sz - sx * sy * cz
    qw = cx * cy * cz + sx * sy * sz
    norm = math.sqrt(qx * qx + qy * qy + qz * qz + qw * qw) or 1.0
    return (qx / norm, qy / norm, qz / norm, qw / norm)


def _quat_rotate_vec(q, v):
    qx, qy, qz, qw = q
    vx, vy, vz = v
    tx = 2.0 * (qy * vz - qz * vy)
    ty = 2.0 * (qz * vx - qx * vz)
    tz = 2.0 * (qx * vy - qy * vx)
    return (
        vx + qw * tx + (qy * tz - qz * ty),
        vy + qw * ty + (qz * tx - qx * tz),
        vz + qw * tz + (qx * ty - qy * tx),
    )


def _ease_smoothstep(u):
    u = max(0.0, min(1.0, u))
    return u * u * (3.0 - 2.0 * u)


def read_glb_mesh(source):
    """Read the merged static triangle mesh from a `.glb` file path or raw bytes."""
    if isinstance(source, (bytes, bytearray)):
        data = source
    else:
        with open(source, "rb") as file:
            data = file.read()
    if len(data) < 20 or data[:4] != b"glTF":
        raise ValueError("input is not a valid glTF 2.0 binary (.glb)")
    chunk0_len, chunk0_type = struct.unpack_from("<I4s", data, 12)
    if chunk0_type != b"JSON":
        raise ValueError("missing JSON chunk in .glb")
    gltf = json.loads(data[20 : 20 + chunk0_len].decode("utf-8"))
    bin_off = 20 + chunk0_len
    bin_data = b""
    if bin_off + 8 <= len(data):
        chunk1_len, chunk1_type = struct.unpack_from("<I4s", data, bin_off)
        if chunk1_type == b"BIN\x00":
            bin_data = data[bin_off + 8 : bin_off + 8 + chunk1_len]

    accessors = gltf.get("accessors") or []
    views = gltf.get("bufferViews") or []

    def read_accessor(idx):
        acc = accessors[idx]
        bv = views[acc["bufferView"]]
        offset = bv.get("byteOffset", 0) + acc.get("byteOffset", 0)
        count = acc["count"]
        ctype = acc["componentType"]
        atype = acc["type"]
        comps = {"SCALAR": 1, "VEC2": 2, "VEC3": 3, "VEC4": 4}[atype]
        fmt_ch = {5121: "B", 5123: "H", 5125: "I", 5126: "f"}[ctype]
        csize = struct.calcsize("<" + fmt_ch)
        stride = bv.get("byteStride") or (csize * comps)
        out = []
        for i in range(count):
            vals = struct.unpack_from("<" + fmt_ch * comps, bin_data, offset + i * stride)
            out.append(vals[0] if comps == 1 else vals)
        return out

    def _mat4_mul(a, b):
        # Column-major 4x4 matrix multiply: out[col*4 + row] = sum_k a[k*4 + row] * b[col*4 + k]
        out = [0.0] * 16
        for col in range(4):
            for row in range(4):
                out[col * 4 + row] = (
                    a[row] * b[col * 4]
                    + a[4 + row] * b[col * 4 + 1]
                    + a[8 + row] * b[col * 4 + 2]
                    + a[12 + row] * b[col * 4 + 3]
                )
        return out

    def _node_local_mat4(node):
        if "matrix" in node and len(node["matrix"]) == 16:
            return [float(v) for v in node["matrix"]]
        tx, ty, tz = [float(v) for v in node.get("translation", (0.0, 0.0, 0.0))]
        qx, qy, qz, qw = [float(v) for v in node.get("rotation", (0.0, 0.0, 0.0, 1.0))]
        sx, sy, sz = [float(v) for v in node.get("scale", (1.0, 1.0, 1.0))]
        n = math.sqrt(qx * qx + qy * qy + qz * qz + qw * qw) or 1.0
        qx, qy, qz, qw = qx / n, qy / n, qz / n, qw / n
        xx, yy, zz = qx * qx, qy * qy, qz * qz
        xy, xz, yz = qx * qy, qx * qz, qy * qz
        wx, wy, wz = qw * qx, qw * qy, qw * qz
        return [
            (1.0 - 2.0 * (yy + zz)) * sx, (2.0 * (xy + wz)) * sx, (2.0 * (xz - wy)) * sx, 0.0,
            (2.0 * (xy - wz)) * sy, (1.0 - 2.0 * (xx + zz)) * sy, (2.0 * (yz + wx)) * sy, 0.0,
            (2.0 * (xz + wy)) * sz, (2.0 * (yz - wx)) * sz, (1.0 - 2.0 * (xx + yy)) * sz, 0.0,
            tx, ty, tz, 1.0,
        ]

    def _apply_mat4(m, p):
        x, y, z = p
        return (
            m[0] * x + m[4] * y + m[8] * z + m[12],
            m[1] * x + m[5] * y + m[9] * z + m[13],
            m[2] * x + m[6] * y + m[10] * z + m[14],
        )

    def _mat3_det(m):
        return (
            m[0] * (m[5] * m[10] - m[9] * m[6])
            - m[4] * (m[1] * m[10] - m[9] * m[2])
            + m[8] * (m[1] * m[6] - m[5] * m[2])
        )

    all_pos = []
    all_tris = []
    color = (0.78, 0.28, 0.24, 1.0)
    materials = gltf.get("materials") or []
    meshes = gltf.get("meshes") or []
    nodes = gltf.get("nodes") or []

    def _append_mesh(mesh_idx, world_m):
        nonlocal color
        if mesh_idx < 0 or mesh_idx >= len(meshes):
            return
        flip = _mat3_det(world_m) < 0.0
        for prim in meshes[mesh_idx].get("primitives") or []:
            pos_idx = prim.get("attributes", {}).get("POSITION")
            if pos_idx is None:
                continue
            base = len(all_pos)
            pos = [_apply_mat4(world_m, p) for p in read_accessor(pos_idx)]
            all_pos.extend(pos)
            if "indices" in prim:
                indices = read_accessor(prim["indices"])
                for k in range(0, len(indices) - 2, 3):
                    a, b, c = base + indices[k], base + indices[k + 1], base + indices[k + 2]
                    all_tris.append((a, c, b) if flip else (a, b, c))
            else:
                for k in range(0, len(pos) - 2, 3):
                    a, b, c = base + k, base + k + 1, base + k + 2
                    all_tris.append((a, c, b) if flip else (a, b, c))
            mat_i = prim.get("material")
            if mat_i is not None and mat_i < len(materials):
                pbr = materials[mat_i].get("pbrMetallicRoughness") or {}
                bcf = pbr.get("baseColorFactor")
                if bcf and len(bcf) == 4:
                    color = tuple(float(c) for c in bcf)

    ident = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0]
    if nodes:
        scenes = gltf.get("scenes") or []
        scene_idx = int(gltf.get("scene", 0) or 0)
        if scenes and 0 <= scene_idx < len(scenes) and scenes[scene_idx].get("nodes"):
            roots = list(scenes[scene_idx]["nodes"])
        else:
            child_set = {c for nd in nodes for c in (nd.get("children") or [])}
            roots = [i for i in range(len(nodes)) if i not in child_set]
        stack = [(ri, ident) for ri in reversed(roots)]
        visited = set()
        while stack:
            ni, parent_m = stack.pop()
            if ni in visited or ni < 0 or ni >= len(nodes):
                continue
            visited.add(ni)
            nd = nodes[ni]
            world_m = _mat4_mul(parent_m, _node_local_mat4(nd))
            if "mesh" in nd:
                _append_mesh(nd["mesh"], world_m)
            for ci in reversed(nd.get("children") or []):
                stack.append((ci, world_m))
    if not all_pos:
        for mi in range(len(meshes)):
            _append_mesh(mi, ident)
    if not all_pos or not all_tris:
        raise ValueError(".glb contains no triangle geometry")
    return SceneMesh(tuple(all_pos), tuple(all_tris), color)


def write_animated_glb(parts, times, animation_name="Vfx"):
    """Encode a list of animated mesh parts into a self-contained glTF 2.0 `.glb` binary.

    Each entry in `parts` is a dict with:
      - `name`: str
      - `mesh`: SceneMesh
      - optional `morph_deltas`: list[list[(dx, dy, dz)]], `morph_names`: list[str],
        `weights`: list[list[float]] (len == len(times))
      - optional `translations`: list[(x, y, z)] (len == len(times))
      - optional `rotations`: list[(x, y, z, w)] (len == len(times))
      - optional `scales`: list[(x, y, z)] (len == len(times))
    """
    buf = bytearray()
    buffer_views = []
    accessors = []

    def append_bytes(raw, target=None):
        while len(buf) % 4 != 0:
            buf.append(0)
        offset = len(buf)
        buf.extend(raw)
        bv = {"buffer": 0, "byteOffset": offset, "byteLength": len(raw)}
        if target is not None:
            bv["target"] = target
        idx = len(buffer_views)
        buffer_views.append(bv)
        return idx

    def add_vec3(vecs, target=None, include_minmax=True):
        raw = b"".join(struct.pack("<fff", float(v[0]), float(v[1]), float(v[2])) for v in vecs)
        bv = append_bytes(raw, target=target)
        acc = {"bufferView": bv, "componentType": 5126, "count": len(vecs), "type": "VEC3"}
        if include_minmax and vecs:
            acc["min"] = [min(float(v[i]) for v in vecs) for i in range(3)]
            acc["max"] = [max(float(v[i]) for v in vecs) for i in range(3)]
        idx = len(accessors)
        accessors.append(acc)
        return idx

    def add_vec4(vecs):
        raw = b"".join(
            struct.pack("<ffff", float(v[0]), float(v[1]), float(v[2]), float(v[3])) for v in vecs
        )
        bv = append_bytes(raw)
        idx = len(accessors)
        accessors.append({"bufferView": bv, "componentType": 5126, "count": len(vecs), "type": "VEC4"})
        return idx

    def add_scalars(vals, include_minmax=False):
        raw = b"".join(struct.pack("<f", float(v)) for v in vals)
        bv = append_bytes(raw)
        acc = {"bufferView": bv, "componentType": 5126, "count": len(vals), "type": "SCALAR"}
        if include_minmax and vals:
            acc["min"] = [min(float(v) for v in vals)]
            acc["max"] = [max(float(v) for v in vals)]
        idx = len(accessors)
        accessors.append(acc)
        return idx

    def add_indices(tris):
        flat = [i for tri in tris for i in tri]
        raw = b"".join(struct.pack("<I", int(i)) for i in flat)
        bv = append_bytes(raw, target=34963)
        idx = len(accessors)
        accessors.append({"bufferView": bv, "componentType": 5125, "count": len(flat), "type": "SCALAR"})
        return idx

    time_acc = add_scalars(times, include_minmax=True)

    materials = []
    meshes = []
    nodes = []
    samplers = []
    channels = []

    for part in parts:
        mesh = part["mesh"]
        mat_idx = len(materials)
        c = mesh.color
        mat = {
            "name": f"{part['name']}_mat",
            "pbrMetallicRoughness": {
                "baseColorFactor": [float(c[0]), float(c[1]), float(c[2]), float(c[3])],
                "metallicFactor": 0.15,
                "roughnessFactor": 0.65,
            },
        }
        if c[3] < 0.99:
            mat["alphaMode"] = "BLEND"
        materials.append(mat)

        pos_acc = add_vec3(mesh.positions, target=34962, include_minmax=True)
        norms = _compute_vertex_normals(mesh.positions, mesh.triangles)
        norm_acc = add_vec3(norms, target=34962, include_minmax=False)
        idx_acc = add_indices(mesh.triangles)

        prim = {
            "attributes": {"POSITION": pos_acc, "NORMAL": norm_acc},
            "indices": idx_acc,
            "material": mat_idx,
        }
        gltf_mesh = {"name": part["name"], "primitives": [prim]}

        morph_deltas = part.get("morph_deltas") or []
        if morph_deltas:
            prim["targets"] = [{"POSITION": add_vec3(deltas, include_minmax=True)} for deltas in morph_deltas]
            gltf_mesh["weights"] = [0.0] * len(morph_deltas)
            if part.get("morph_names"):
                gltf_mesh["extras"] = {"targetNames": list(part["morph_names"])}

        mesh_idx = len(meshes)
        meshes.append(gltf_mesh)

        node_idx = len(nodes)
        node = {"name": part["name"], "mesh": mesh_idx}
        if part.get("translations"):
            node["translation"] = [float(x) for x in part["translations"][0]]
            out_acc = add_vec3(part["translations"], include_minmax=False)
            s_idx = len(samplers)
            samplers.append({"input": time_acc, "output": out_acc, "interpolation": "LINEAR"})
            channels.append({"sampler": s_idx, "target": {"node": node_idx, "path": "translation"}})
        if part.get("rotations"):
            node["rotation"] = [float(x) for x in part["rotations"][0]]
            out_acc = add_vec4(part["rotations"])
            s_idx = len(samplers)
            samplers.append({"input": time_acc, "output": out_acc, "interpolation": "LINEAR"})
            channels.append({"sampler": s_idx, "target": {"node": node_idx, "path": "rotation"}})
        if part.get("scales"):
            node["scale"] = [float(x) for x in part["scales"][0]]
            out_acc = add_vec3(part["scales"], include_minmax=False)
            s_idx = len(samplers)
            samplers.append({"input": time_acc, "output": out_acc, "interpolation": "LINEAR"})
            channels.append({"sampler": s_idx, "target": {"node": node_idx, "path": "scale"}})
        if part.get("weights") and morph_deltas:
            flat_w = [w for frame_w in part["weights"] for w in frame_w]
            out_acc = add_scalars(flat_w, include_minmax=False)
            s_idx = len(samplers)
            samplers.append({"input": time_acc, "output": out_acc, "interpolation": "LINEAR"})
            channels.append({"sampler": s_idx, "target": {"node": node_idx, "path": "weights"}})
        nodes.append(node)

    while len(buf) % 4 != 0:
        buf.append(0)

    gltf = {
        "asset": {"version": "2.0", "generator": "kerf-gen proxy-vfx"},
        "scene": 0,
        "scenes": [{"nodes": list(range(len(nodes)))}],
        "nodes": nodes,
        "meshes": meshes,
        "materials": materials,
        "buffers": [{"byteLength": len(buf)}],
        "bufferViews": buffer_views,
        "accessors": accessors,
    }
    if channels:
        gltf["animations"] = [{"name": animation_name, "samplers": samplers, "channels": channels}]

    json_bytes = json.dumps(gltf, separators=(",", ":")).encode("utf-8")
    while len(json_bytes) % 4 != 0:
        json_bytes += b" "

    total_len = 12 + 8 + len(json_bytes) + 8 + len(buf)
    header = struct.pack("<4sII", b"glTF", 2, total_len)
    chunk0 = struct.pack("<I4s", len(json_bytes), b"JSON") + json_bytes
    chunk1 = struct.pack("<I4s", len(buf), b"BIN\x00") + bytes(buf)
    return header + chunk0 + chunk1


def sample_glb_vertices(glb_bytes, time_s):
    """Evaluate animated world-space vertices of a `.glb` emitted by `write_animated_glb` at `time_s`."""
    chunk0_len, _ = struct.unpack_from("<I4s", glb_bytes, 12)
    gltf = json.loads(glb_bytes[20 : 20 + chunk0_len].decode("utf-8"))
    bin_off = 20 + chunk0_len
    chunk1_len, _ = struct.unpack_from("<I4s", glb_bytes, bin_off)
    bin_data = glb_bytes[bin_off + 8 : bin_off + 8 + chunk1_len]
    accessors = gltf.get("accessors") or []
    views = gltf.get("bufferViews") or []

    def read_acc(idx):
        acc = accessors[idx]
        bv = views[acc["bufferView"]]
        off = bv.get("byteOffset", 0) + acc.get("byteOffset", 0)
        count = acc["count"]
        comps = {"SCALAR": 1, "VEC2": 2, "VEC3": 3, "VEC4": 4}[acc["type"]]
        fmt_ch = {5121: "B", 5123: "H", 5125: "I", 5126: "f"}[acc["componentType"]]
        csize = struct.calcsize("<" + fmt_ch)
        stride = bv.get("byteStride") or (csize * comps)
        out = []
        for i in range(count):
            vals = struct.unpack_from("<" + fmt_ch * comps, bin_data, off + i * stride)
            out.append(vals[0] if comps == 1 else vals)
        return out

    def sample_curve(times, values, t, is_quat=False, stride=1):
        if not times:
            return values[0] if stride == 1 else values[:stride]
        if t <= times[0]:
            return values[0] if stride == 1 else values[:stride]
        if t >= times[-1]:
            return values[-1] if stride == 1 else values[-stride:]
        lo = 0
        for i in range(len(times) - 1):
            if times[i] <= t <= times[i + 1]:
                lo = i
                break
        hi = lo + 1
        dt = max(1e-9, times[hi] - times[lo])
        a = (t - times[lo]) / dt
        if stride > 1:
            v0 = values[lo * stride : (lo + 1) * stride]
            v1 = values[hi * stride : (hi + 1) * stride]
            return [x0 * (1.0 - a) + x1 * a for x0, x1 in zip(v0, v1)]
        v0, v1 = values[lo], values[hi]
        if isinstance(v0, tuple):
            if is_quat:
                dot = sum(x * y for x, y in zip(v0, v1))
                if dot < 0.0:
                    v1 = tuple(-y for y in v1)
                q = tuple(x * (1.0 - a) + y * a for x, y in zip(v0, v1))
                n = math.sqrt(sum(c * c for c in q)) or 1.0
                return tuple(c / n for c in q)
            return tuple(x * (1.0 - a) + y * a for x, y in zip(v0, v1))
        return v0 * (1.0 - a) + v1 * a

    nodes = gltf.get("nodes") or []
    meshes = gltf.get("meshes") or []
    node_t = [tuple(n.get("translation", (0.0, 0.0, 0.0))) for n in nodes]
    node_r = [tuple(n.get("rotation", (0.0, 0.0, 0.0, 1.0))) for n in nodes]
    node_s = [tuple(n.get("scale", (1.0, 1.0, 1.0))) for n in nodes]
    node_w = [
        list(meshes[n["mesh"]].get("weights") or []) if "mesh" in n else []
        for n in nodes
    ]

    anims = gltf.get("animations") or []
    if anims:
        anim = anims[0]
        samplers = anim.get("samplers") or []
        for ch in anim.get("channels") or []:
            tgt = ch["target"]
            ni = tgt["node"]
            path = tgt["path"]
            samp = samplers[ch["sampler"]]
            times = read_acc(samp["input"])
            vals = read_acc(samp["output"])
            if path == "translation":
                node_t[ni] = sample_curve(times, vals, time_s)
            elif path == "rotation":
                node_r[ni] = sample_curve(times, vals, time_s, is_quat=True)
            elif path == "scale":
                node_s[ni] = sample_curve(times, vals, time_s)
            elif path == "weights":
                n_targets = max(1, len(node_w[ni]))
                sampled = sample_curve(times, vals, time_s, stride=n_targets)
                node_w[ni] = list(sampled) if isinstance(sampled, list) else [sampled]

    world_verts = []
    for ni, node in enumerate(nodes):
        if "mesh" not in node:
            continue
        mesh = meshes[node["mesh"]]
        t, r, s = node_t[ni], node_r[ni], node_s[ni]
        weights = node_w[ni]
        for prim in mesh.get("primitives") or []:
            base_pos = list(read_acc(prim["attributes"]["POSITION"]))
            targets = prim.get("targets") or []
            if targets and weights:
                deltas_list = [read_acc(tg["POSITION"]) for tg in targets]
                for vi in range(len(base_pos)):
                    x, y, z = base_pos[vi]
                    for ti, w in enumerate(weights[: len(deltas_list)]):
                        dx, dy, dz = deltas_list[ti][vi]
                        x += w * dx
                        y += w * dy
                        z += w * dz
                    base_pos[vi] = (x, y, z)
            for vx, vy, vz in base_pos:
                sx, sy, sz = vx * s[0], vy * s[1], vz * s[2]
                rx, ry, rz = _quat_rotate_vec(r, (sx, sy, sz))
                world_verts.append((rx + t[0], ry + t[1], rz + t[2]))
    return world_verts


# ------------------------------------------------------------------ Stratified Regime Classifiers


def classify_squash_regime(params):
    s = float(params.strength)
    if s < 0.45:
        return Regime(
            name="subtle_compress",
            prompt_clause="softly compresses slightly toward the ground and springs back",
            description="Subtle elastic compression (strength < 0.45)",
        )
    if s < 0.85:
        return Regime(
            name="elastic_squash",
            prompt_clause="elastically squashes down while bulging sideways and rebounds cleanly",
            description="Moderate volume-preserving cartoon squash (0.45 <= strength < 0.85)",
        )
    return Regime(
        name="pancake_flatten",
        prompt_clause="flattens dramatically like a pancake onto the ground before springing upright",
        description="Extreme pancake flatten with rebound (strength >= 0.85)",
    )


def classify_burst_regime(params):
    s = float(params.strength)
    if s < 0.45:
        return Regime(
            name="crumble_in_place",
            prompt_clause="cracks apart into fragments that crumble gently in place onto the ground",
            description="Low-energy crumble in place (strength < 0.45)",
        )
    if s < 0.85:
        return Regime(
            name="controlled_shatter",
            prompt_clause="shatters into flying pieces that arc outward and bounce across the ground",
            description="Medium-energy shatter with ballistic bounce (0.45 <= strength < 0.85)",
        )
    return Regime(
        name="explosive_burst",
        prompt_clause="explodes violently into spinning fragments blasting outward across the scene",
        description="High-energy explosive burst (strength >= 0.85)",
    )


def classify_abduct_regime(params):
    s = float(params.strength)
    if s < 0.8:
        return Regime(
            name="abort_and_release",
            prompt_clause=(
                "a metallic flying saucer descends overhead, briefly lifts the subject halfway "
                "in a glowing tractor beam, then gently sets it back down and departs"
            ),
            description="Aborted abduction: lifts halfway then releases back to ground (strength < 0.8)",
        )
    return Regime(
        name="full_abduction",
        prompt_clause=(
            "a metallic flying saucer descends overhead, pulls the subject all the way up in a "
            "bright glowing tractor beam, and flies away into the sky with it"
        ),
        description="Full abduction: lifts subject into saucer and departs (strength >= 0.8)",
    )


# ------------------------------------------------------------------ Parametric 3D VFX Operators


def _times_for(query):
    n = query.frame_count()
    return [query.time_at_frame(f) for f in range(n)]


def op_squash(query, params, base_prompt=""):
    """Volume-preserving elastic squash morph animation anchored at `query.ground_y()`."""
    regime = classify_squash_regime(params)
    mesh = query.mesh()
    cx, _, cz = query.center()
    gy = query.ground_y()
    strength = max(0.05, min(1.5, float(params.strength)))
    # Target compressed scale along Y and volume-preserving radial expansion along X/Z.
    sy_min = max(0.16, 1.0 - 0.72 * min(strength, 1.15))
    s_lat = 1.0 / math.sqrt(sy_min)
    deltas = []
    for x, y, z in mesh.positions:
        nx = cx + (x - cx) * s_lat
        ny = gy + (y - gy) * sy_min
        nz = cz + (z - cz) * s_lat
        deltas.append((nx - x, ny - y, nz - z))

    times = _times_for(query)
    start = float(params.start)
    dur = max(0.1, float(params.duration))
    weights = []
    for t in times:
        if t < start - 1e-9:
            w = 0.0
        else:
            u = (t - start) / dur
            if u <= 0.45:
                w = _ease_smoothstep(u / 0.45)
            elif u <= 1.0:
                w = 1.0 - _ease_smoothstep((u - 0.45) / 0.55)
            else:
                w = 0.0
        weights.append([w])

    glb = write_animated_glb(
        [
            {
                "name": "subject_squash",
                "mesh": mesh,
                "morph_deltas": [deltas],
                "morph_names": ["squash"],
                "weights": weights,
            }
        ],
        times,
        animation_name="Vfx",
    )
    prompt = _combine_prompt(base_prompt, regime.prompt_clause)
    return VfxOutput(
        operator="squash",
        regime=regime,
        prompt=prompt,
        glb_bytes=glb,
        params=dataclasses.asdict(params),
        metadata={"ground_y": gy, "sy_min": round(sy_min, 4), "s_lat": round(s_lat, 4)},
    )


def _cluster_triangles(mesh, pieces, seed):
    """Deterministically partition mesh triangles into `pieces` spatial fragments."""
    rng = random.Random(int(seed))
    n_tris = len(mesh.triangles)
    k = max(2, min(int(pieces), n_tris))
    centroids = []
    for i0, i1, i2 in mesh.triangles:
        p0, p1, p2 = mesh.positions[i0], mesh.positions[i1], mesh.positions[i2]
        centroids.append((
            (p0[0] + p1[0] + p2[0]) / 3.0,
            (p0[1] + p1[1] + p2[1]) / 3.0,
            (p0[2] + p1[2] + p2[2]) / 3.0,
        ))
    # Deterministic farthest-point / seeded k-means initialization.
    seeds = [centroids[rng.randrange(n_tris)]]
    while len(seeds) < k:
        best_c = max(
            centroids,
            key=lambda c: min((c[0] - s[0]) ** 2 + (c[1] - s[1]) ** 2 + (c[2] - s[2]) ** 2 for s in seeds),
        )
        seeds.append(best_c)
    groups = [[] for _ in range(k)]
    for ti, c in enumerate(centroids):
        bi = min(
            range(k),
            key=lambda gi: (c[0] - seeds[gi][0]) ** 2 + (c[1] - seeds[gi][1]) ** 2 + (c[2] - seeds[gi][2]) ** 2,
        )
        groups[bi].append(ti)
    return [g for g in groups if g]


def op_burst(query, params, base_prompt=""):
    """Deterministic seeded shattering into ballistic spinning fragments with ground bounce."""
    regime = classify_burst_regime(params)
    mesh = query.mesh()
    cx, cy, cz = query.center()
    gy = query.ground_y()
    sx, sy, sz = query.size()
    char_scale = max(sx, sy, sz)
    strength = max(0.05, min(2.0, float(params.strength)))
    rng = random.Random(int(params.seed))

    groups = _cluster_triangles(mesh, params.pieces, params.seed)
    times = _times_for(query)
    start = float(params.start)
    gravity = 5.5 * char_scale

    parts = []
    for gi, tri_indices in enumerate(groups):
        # Extract local mesh centered at fragment centroid so rotation spins naturally around piece center.
        vert_map = {}
        local_raw = []
        local_tris = []
        for ti in tri_indices:
            tri = mesh.triangles[ti]
            remapped = []
            for vi in tri:
                if vi not in vert_map:
                    vert_map[vi] = len(local_raw)
                    local_raw.append(mesh.positions[vi])
                remapped.append(vert_map[vi])
            local_tris.append(tuple(remapped))
        px = sum(v[0] for v in local_raw) / len(local_raw)
        py = sum(v[1] for v in local_raw) / len(local_raw)
        pz = sum(v[2] for v in local_raw) / len(local_raw)
        centered = tuple((v[0] - px, v[1] - py, v[2] - pz) for v in local_raw)
        min_local_y = min(v[1] for v in centered)
        frag_mesh = SceneMesh(centered, tuple(local_tris), mesh.color)

        # Outward radial velocity proportional to `strength`.
        dx, dy, dz = px - cx, py - cy, pz - cz
        dn = math.sqrt(dx * dx + dy * dy + dz * dz)
        if dn < 1e-5:
            ang = 2.0 * math.pi * gi / max(1, len(groups))
            dx, dy, dz = math.cos(ang), 0.35, math.sin(ang)
            dn = math.sqrt(dx * dx + dy * dy + dz * dz)
        ux, uy, uz = dx / dn, dy / dn, dz / dn
        speed = char_scale * (0.45 + 2.1 * strength) * (0.8 + 0.4 * rng.random())
        vx = ux * speed
        vz = uz * speed
        vy = (0.35 + 0.9 * max(0.0, uy) + 0.45 * rng.random()) * char_scale * (0.4 + 1.6 * strength)
        wx = (rng.uniform(-4.0, 4.0)) * strength
        wy = (rng.uniform(-4.0, 4.0)) * strength
        wz = (rng.uniform(-4.0, 4.0)) * strength

        translations = []
        rotations = []
        floor_y = gy - min_local_y
        for t in times:
            if t < start - 1e-9:
                # Strict causality: exact unedited rest position and identity rotation before `start`.
                translations.append((px, py, pz))
                rotations.append((0.0, 0.0, 0.0, 1.0))
            else:
                tau = t - start
                # Simulate ballistic bounce with restitution = 0.35.
                y_cur = py + vy * tau - 0.5 * gravity * tau * tau
                drag = 1.0 / (1.0 + 0.35 * tau)
                x_cur = px + vx * tau * drag
                z_cur = pz + vz * tau * drag
                eff_tau = tau
                if y_cur < floor_y:
                    # First bounce approximation damped cleanly to ground rest.
                    t_hit = (vy + math.sqrt(max(0.0, vy * vy + 2.0 * gravity * max(0.0, py - floor_y)))) / gravity
                    post = max(0.0, tau - t_hit)
                    v_bounce = 0.32 * abs(vy - gravity * t_hit)
                    y_bounce = floor_y + v_bounce * post - 0.5 * gravity * post * post
                    y_cur = max(floor_y, y_bounce)
                    # Analytical integral of exponentially damped spin omega(t) = omega_0 * exp(-1.5*(t-t_hit))
                    # so fragment rotation monotonically decelerates to rest without spinning backwards.
                    eff_tau = t_hit + (1.0 - math.exp(-1.5 * post)) / 1.5
                translations.append((x_cur, y_cur, z_cur))
                rotations.append(_quat_from_euler_xyz(wx * eff_tau, wy * eff_tau, wz * eff_tau))
        parts.append({
            "name": f"piece_{gi}",
            "mesh": frag_mesh,
            "translations": translations,
            "rotations": rotations,
        })

    glb = write_animated_glb(parts, times, animation_name="Vfx")
    prompt = _combine_prompt(base_prompt, regime.prompt_clause)
    return VfxOutput(
        operator="burst",
        regime=regime,
        prompt=prompt,
        glb_bytes=glb,
        params=dataclasses.asdict(params),
        metadata={"pieces": len(parts), "ground_y": gy},
    )


def op_abduct(query, params, base_prompt=""):
    """Procedural flying saucer UFO abduction with stratified half-lift/release vs full-abduction regimes."""
    regime = classify_abduct_regime(params)
    mesh = query.mesh()
    cx, cy, cz = query.center()
    _, max_b = query.bounds()
    sx, sy, sz = query.size()
    char_scale = max(sx, sy, sz)
    strength = max(0.05, min(1.5, float(params.strength)))
    full_abduct = strength >= 0.8

    saucer = make_saucer_mesh(radius=char_scale * 0.95, height=char_scale * 0.32)
    hover_y = max_b[1] + char_scale * 1.45
    sky_y = max_b[1] + char_scale * 4.5
    beam_h = max(0.2, hover_y - query.ground_y())
    beam = make_beam_cone_mesh(top_r=char_scale * 0.25, bot_r=char_scale * 0.72, height=beam_h)

    times = _times_for(query)
    start = float(params.start)
    dur = max(0.2, float(params.duration))

    subj_t, subj_r = [], []
    ufo_t, ufo_s = [], []
    beam_t, beam_s = [], []

    for t in times:
        if t < start - 1e-9:
            # Strict causal invariance before `start`: subject untouched, UFO/beam collapsed to zero
            # scale INSIDE the subject center so glTF rest-pose bounding boxes match the subject.
            subj_t.append((0.0, 0.0, 0.0))
            subj_r.append((0.0, 0.0, 0.0, 1.0))
            ufo_t.append((cx, cy, cz))
            ufo_s.append((0.0, 0.0, 0.0))
            beam_t.append((cx, cy, cz))
            beam_s.append((0.0, 0.0, 0.0))
            continue

        u = (t - start) / dur
        if u <= 0.25:
            # Saucer descends into hover position; subject still on ground.
            e = _ease_smoothstep(u / 0.25)
            uy = sky_y + (hover_y - sky_y) * e
            subj_t.append((0.0, 0.0, 0.0))
            subj_r.append((0.0, 0.0, 0.0, 1.0))
            ufo_t.append((cx, uy, cz))
            ufo_s.append((1.0, 1.0, 1.0))
            beam_t.append((cx, uy, cz))
            beam_s.append((0.0, 0.0, 0.0))
        elif u <= 0.75:
            p = (u - 0.25) / 0.50
            if full_abduct:
                # Lift subject all the way up into the saucer hull.
                lift = _ease_smoothstep(p) * (hover_y - cy) * min(1.1, 0.85 + 0.15 * strength)
                yaw = 1.6 * math.pi * p
                subj_t.append((0.0, lift, 0.0))
                subj_r.append(_quat_from_euler_xyz(0.0, yaw, 0.0))
            else:
                # Abort-and-release regime: lift halfway (scaled by strength), then gently set back down.
                peak_lift = (hover_y - cy) * (0.25 + 0.55 * strength)
                arc = math.sin(math.pi * p)
                subj_t.append((0.0, peak_lift * arc, 0.0))
                subj_r.append(_quat_from_euler_xyz(0.0, 0.45 * math.pi * arc, 0.0))
            ufo_t.append((cx, hover_y, cz))
            ufo_s.append((1.0, 1.0, 1.0))
            beam_t.append((cx, hover_y, cz))
            beam_s.append((1.0, 1.0, 1.0))
        else:
            # Departure phase.
            e = _ease_smoothstep(min(1.0, (u - 0.75) / 0.25))
            depart_x = cx + char_scale * 3.0 * e
            depart_y = hover_y + (sky_y - hover_y) * e
            ufo_t.append((depart_x, depart_y, cz))
            ufo_s.append((1.0, 1.0, 1.0))
            beam_t.append((depart_x, depart_y, cz))
            beam_s.append((0.0, 0.0, 0.0))
            if full_abduct:
                peak_lift = (hover_y - cy) * min(1.1, 0.85 + 0.15 * strength)
                subj_y_depart = peak_lift + ((sky_y - cy) - peak_lift) * e
                subj_t.append((depart_x - cx, subj_y_depart, 0.0))
                subj_r.append(_quat_from_euler_xyz(0.0, 1.6 * math.pi, 0.0))
            else:
                subj_t.append((0.0, 0.0, 0.0))
                subj_r.append((0.0, 0.0, 0.0, 1.0))

    glb = write_animated_glb(
        [
            {"name": "subject_abduct", "mesh": mesh, "translations": subj_t, "rotations": subj_r},
            {"name": "flying_saucer", "mesh": saucer, "translations": ufo_t, "scales": ufo_s},
            {"name": "tractor_beam", "mesh": beam, "translations": beam_t, "scales": beam_s},
        ],
        times,
        animation_name="Vfx",
    )
    prompt = _combine_prompt(base_prompt, regime.prompt_clause)
    return VfxOutput(
        operator="abduct",
        regime=regime,
        prompt=prompt,
        glb_bytes=glb,
        params=dataclasses.asdict(params),
        metadata={"full_abduction": full_abduct, "hover_y": round(hover_y, 4)},
    )


def _combine_prompt(base_prompt, clause):
    base = (base_prompt or "").strip().rstrip(".")
    if not base:
        return clause
    return f"{base}; {clause}"


OPERATORS = {
    "squash": op_squash,
    "burst": op_burst,
    "abduct": op_abduct,
}


def run_operator(name, query, params, base_prompt=""):
    if name not in OPERATORS:
        raise ValueError(f"unknown VFX operator `{name}`: expected {', '.join(sorted(OPERATORS))}")
    return OPERATORS[name](query, params, base_prompt=base_prompt)


def _is_glb_file(path):
    """Detect a glTF 2.0 binary (`.glb`) by extension or `glTF` magic bytes
    (required for extensionless SHA-256 blobs stored by `kerf_gen.server`)."""
    if not path or not os.path.isfile(path):
        return False
    if str(path).lower().endswith(".glb"):
        return True
    try:
        with open(path, "rb") as f:
            return f.read(4) == b"glTF"
    except OSError:
        return False


def generate(request, out, report, stopped):
    """Kerf generation API entrypoint: reads input `.glb` (or default box), runs VFX op, writes `.glb`."""
    more = request.get("more") or {}
    op_name = str(more.get("op") or "burst").strip()
    if op_name not in OPERATORS:
        raise RuntimeError(f"unknown proxy-vfx op `{op_name}`: expected {', '.join(sorted(OPERATORS))}")
    report(0.1, f"loading scene for {op_name}")
    guide = request.get("guide")
    if _is_glb_file(guide):
        mesh = read_glb_mesh(guide)
    else:
        mesh = make_box_mesh()
    if stopped():
        raise Stopped()
    seconds = float(request.get("seconds") or 3.0)
    params = VfxParams(
        start=float(more.get("start", 0.5)),
        duration=float(more.get("duration", 1.5)),
        strength=float(more.get("strength", 1.0)),
        pieces=int(float(more.get("pieces", 8))),
        seed=int(request.get("seed") if request.get("seed") is not None else 7),
        total_duration=seconds,
        fps=float(SPEC["rate"]),
    )
    query = SceneQuery(mesh, fps=params.fps, total_duration=params.total_duration)
    report(0.4, f"building {op_name} animation")
    result = run_operator(op_name, query, params, base_prompt=request.get("prompt") or "")
    if stopped():
        raise Stopped()
    os.makedirs(os.path.dirname(os.path.abspath(out)), exist_ok=True)
    with open(out, "wb") as f:
        f.write(result.glb_bytes)
    sidecar = f"{out}.prompt.json"
    with open(sidecar, "w", encoding="utf-8") as f:
        json.dump(
            {
                "operator": result.operator,
                "regime": dataclasses.asdict(result.regime),
                "prompt": result.prompt,
                "params": result.params,
                "metadata": result.metadata,
            },
            f,
            indent=2,
        )
    report(1.0, f"{op_name} ({result.regime.name}) written")
