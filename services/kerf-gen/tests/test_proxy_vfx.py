"""Tests for Stratified Parametric 3D VFX operators, 4-setting verification, epistemic trust
weighting in `wan_vace`, and `solar_renderer` payload wiring."""
import io
import json
import os
import tempfile
import unittest
from contextlib import redirect_stdout

from kerf_gen import cli, vfx_verify
from kerf_gen.models import proxy_vfx, solar_renderer, wan_vace


class ProxyVfxTest(unittest.TestCase):
    def test_all_builtin_vfx_operators_pass_four_setting_verification(self):
        for name in ("squash", "burst", "abduct"):
            report = vfx_verify.verify_operator(name, start=0.5, delta=0.5, duration=1.5, fps=24.0, total_duration=3.0)
            self.assertTrue(report["passed"], f"{name} failed: {report}")
            for check, ok in report["checks"].items():
                self.assertTrue(ok, f"{name} check {check} failed: {report}")

    def test_abduct_regime_synchronizes_geometry_and_prompt(self):
        mesh = proxy_vfx.make_box_mesh()
        q = proxy_vfx.SceneQuery(mesh, fps=24.0, total_duration=3.0)
        full = proxy_vfx.run_operator("abduct", q, proxy_vfx.VfxParams(start=0.5, duration=1.5, strength=1.0))
        half = proxy_vfx.run_operator("abduct", q, proxy_vfx.VfxParams(start=0.5, duration=1.5, strength=0.5))
        self.assertEqual(full.regime.name, "full_abduction")
        self.assertEqual(half.regime.name, "abort_and_release")
        self.assertNotEqual(full.prompt, half.prompt)
        # At end of shot (t=2.8s), half-strength subject returned to ground; full-strength left upward.
        v_base = proxy_vfx.sample_glb_vertices(half.glb_bytes, 0.0)[: len(mesh.positions)]
        v_half_end = proxy_vfx.sample_glb_vertices(half.glb_bytes, 2.8)[: len(mesh.positions)]
        v_full_end = proxy_vfx.sample_glb_vertices(full.glb_bytes, 2.8)[: len(mesh.positions)]
        half_return_err = max(abs(a[1] - b[1]) for a, b in zip(v_base, v_half_end))
        full_lift = sum(a[1] - b[1] for a, b in zip(v_full_end, v_base)) / len(v_base)
        self.assertLess(half_return_err, 1e-4, "abort_and_release must return subject to ground")
        self.assertGreater(full_lift, 1.5, "full_abduction must carry subject upward")

    def test_verifier_catches_hardcoded_frame_and_strength_ignored_bugs(self):
        def hardcoded_start_op(query, params, base_prompt=""):
            # Bug: ignores `params.start` and hardcodes onset at 0.5s!
            broken = params.with_overrides(start=0.5)
            return proxy_vfx.op_squash(query, broken, base_prompt=base_prompt)

        rep_shift = vfx_verify.verify_operator(hardcoded_start_op, start=0.5, delta=0.5)
        self.assertFalse(rep_shift["passed"])
        self.assertFalse(rep_shift["checks"]["shift_ok"])

        def strength_ignored_op(query, params, base_prompt=""):
            # Bug: ignores `params.strength` and hardcodes 1.0!
            broken = params.with_overrides(strength=1.0)
            return proxy_vfx.op_burst(query, broken, base_prompt=base_prompt)

        rep_strength = vfx_verify.verify_operator(strength_ignored_op, start=0.5, delta=0.5)
        self.assertFalse(rep_strength["passed"])
        self.assertFalse(rep_strength["checks"]["strength_ok"])

        def stale_prompt_op(query, params, base_prompt=""):
            # Bug: regime transitions cleanly, but prompt is stuck at full abduction!
            out = proxy_vfx.op_abduct(query, params, base_prompt=base_prompt)
            return proxy_vfx.VfxOutput(
                operator=out.operator,
                regime=out.regime,
                prompt="always full abduction",
                glb_bytes=out.glb_bytes,
                params=out.params,
                metadata=out.metadata,
            )

        rep_prompt = vfx_verify.verify_operator(stale_prompt_op, start=0.5, delta=0.5)
        self.assertFalse(rep_prompt["passed"])
        self.assertFalse(rep_prompt["checks"]["prompt_sync_ok"])

    def test_glb_roundtrip_and_cli_verify_vfx(self):
        with tempfile.TemporaryDirectory() as tmp:
            mesh = proxy_vfx.make_box_mesh(sx=0.6, sy=0.9, sz=0.5)
            q = proxy_vfx.SceneQuery(mesh, fps=24.0, total_duration=2.0)
            out_glb = os.path.join(tmp, "burst.glb")
            proxy_vfx.generate(
                {"more": {"op": "burst", "start": 0.4, "duration": 1.2, "strength": 0.9}, "seconds": 2.0, "seed": 3},
                out_glb,
                lambda *_: None,
                lambda: False,
            )
            self.assertTrue(os.path.isfile(out_glb))
            self.assertTrue(os.path.isfile(f"{out_glb}.prompt.json"))
            reloaded = proxy_vfx.read_glb_mesh(out_glb)
            self.assertGreater(len(reloaded.triangles), 0)

            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = cli.main(["verify-vfx", "--op", "abduct", "--json"])
            self.assertEqual(rc, 0)
            parsed = json.loads(buf.getvalue())
            self.assertTrue(parsed["passed"])
            self.assertEqual(parsed["operator"], "abduct")

    def test_epistemic_trust_spatial_weighting_in_wan_vace(self):
        try:
            import numpy as np
            from PIL import Image
        except ImportError:
            self.skipTest("PIL/numpy not installed in this Python environment")

        # Frame 0 (first frame anchor) + Frame 1 (guide: dark 27 left, bright 227 right).
        f0 = Image.new("RGB", (4, 2), (10, 200, 30))
        g1 = np.zeros((2, 4, 3), dtype=np.uint8)
        g1[:, :2, :] = 27   # delta = -100 from 127
        g1[:, 2:, :] = 227  # delta = +100 from 127
        f1 = Image.fromarray(g1, mode="RGB")

        # Trust map: left half trust=255 (confirmed core), right half trust=0 (background floor).
        t1 = np.zeros((2, 4), dtype=np.uint8)
        t1[:, :2] = 255
        t1[:, 2:] = 0
        trust = [Image.fromarray(t1, mode="L"), Image.fromarray(t1, mode="L")]

        out = wan_vace.apply_epistemic_trust([f0, f1], trust, keep_first=True, floor=0.35)
        # Frame 0 kept verbatim.
        self.assertTrue(np.array_equal(np.asarray(out[0]), np.asarray(f0)))
        arr = np.asarray(out[1])
        # Confirmed subject (trust=255 -> w=1.0) retains full contrast (27).
        self.assertTrue(np.all(arr[:, :2, :] == 27), arr)
        # Floor region (trust=0 -> w=0.35) blends toward neutral 127: 127 + 0.35 * 100 = 162.
        self.assertTrue(np.all(arr[:, 2:, :] == 162), arr)

    def test_solar_renderer_payload_and_unconfigured_error(self):
        payload = solar_renderer.build_payload(
            {
                "guide": "/tmp/clay.mp4",
                "guides": {"depth": "/tmp/depth.mp4", "trust": "/tmp/trust.mp4"},
                "first": "/tmp/f0.png",
                "references": ["/tmp/f14.png", "/tmp/f31.png"],
                "prompt": "photorealistic red sedan orbiting at sunset",
                "seconds": 4.0,
                "seed": 42,
                "more": {"steps": 28, "guidance": 6.0},
            },
            "/tmp/out.mp4",
        )
        self.assertEqual(payload["guide_clay"], "/tmp/clay.mp4")
        self.assertEqual(payload["guides"]["trust"], "/tmp/trust.mp4")
        self.assertEqual(len(payload["reference_frames"]), 2)
        self.assertEqual(payload["steps"], 28)

        old_cmd = os.environ.pop("KERF_GEN_SOLAR_CMD", None)
        old_ep = os.environ.pop("KERF_GEN_SOLAR_ENDPOINT", None)
        try:
            with self.assertRaises(RuntimeError):
                solar_renderer.generate({"prompt": "test"}, "/tmp/out.mp4", lambda *_: None, lambda: False)
        finally:
            if old_cmd is not None:
                os.environ["KERF_GEN_SOLAR_CMD"] = old_cmd
            if old_ep is not None:
                os.environ["KERF_GEN_SOLAR_ENDPOINT"] = old_ep


if __name__ == "__main__":
    unittest.main()
