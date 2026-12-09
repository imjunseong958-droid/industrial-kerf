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

    def test_latent_dit_precision_controller_locks_frame0_and_applies_spectral_gate(self):
        try:
            import numpy as np
            import torch
            from PIL import Image
        except ImportError:
            self.skipTest("torch/PIL/numpy not installed in this Python environment")

        # Spectral gate monotonicity & boundary invariants.
        self.assertAlmostEqual(wan_vace.spectral_gate(0.9, cutoff=0.45, tail=0.25), 1.0)
        self.assertAlmostEqual(wan_vace.spectral_gate(0.45, cutoff=0.45, tail=0.25), 1.0)
        self.assertAlmostEqual(wan_vace.spectral_gate(0.0, cutoff=0.45, tail=0.25), 0.25)
        mid = wan_vace.spectral_gate(0.225, cutoff=0.45, tail=0.25)
        self.assertAlmostEqual(mid, 0.625, places=5)

        # Build 9 trust frames: left half = 255 (confirmed subject), right half = 0 (background).
        arr = np.zeros((16, 32), dtype=np.uint8)
        arr[:, :16] = 255
        trust_frames = [Image.fromarray(arr, mode="L") for _ in range(9)]

        # num_refs=2, num_frames=9 -> causal 3D VAE yields 1 + (9-1)//4 = 3 video slices,
        # so total T_lat = 2 (refs) + 3 (video) = 5; patch_size=(1,2,2), H_lat=8, W_lat=16 -> (5, 4, 8).
        ctrl = wan_vace.LatentPrecisionController(
            num_layers=15,
            patch_size=(1, 2, 2),
            num_frames=9,
            num_refs=2,
            trust_frames=trust_frames,
            keep_first=True,
            base_strength=1.0,
            trust_floor=0.4,
            coarse_cutoff=0.5,
            coarse_tail=0.2,
        )
        hidden = torch.zeros((1, 16, 5, 8, 16), dtype=torch.float32)

        # Late detail step (sigma = 0.0 -> spectral gate = 0.2).
        _, kw_late = ctrl.pre_hook(
            None,
            (),
            {"hidden_states": hidden, "timestep": torch.tensor([0.0]), "control_hidden_states_scale": None},
        )
        scale = kw_late["control_hidden_states_scale"]
        self.assertEqual(tuple(scale.shape), (15, 1, 5 * 4 * 8, 1))
        grid = scale[0, 0, :, 0].reshape(5, 4, 8).numpy()
        # Slices 0, 1 (refs) and 2 (Frame 0) MUST stay strictly locked at 1.0!
        self.assertTrue(np.allclose(grid[:3], 1.0, atol=1e-6), f"boundary leaked: {grid[:3]}")
        # Generated slices 3, 4: left confirmed subject = 1.0 * 0.2 = 0.2; right bg = 0.4 * 0.2 = 0.08.
        self.assertTrue(np.allclose(grid[3:, :, :4], 0.2, atol=1e-5), grid[3:, :, :4])
        self.assertTrue(np.allclose(grid[3:, :, 4:], 0.08, atol=1e-5), grid[3:, :, 4:])

        # Early layout step (sigma = 0.8 >= 0.5 -> spectral gate = 1.0).
        _, kw_early = ctrl.pre_hook(
            None,
            (),
            {"hidden_states": hidden, "timestep": torch.tensor([800.0]), "control_hidden_states_scale": None},
        )
        grid_early = kw_early["control_hidden_states_scale"][0, 0, :, 0].reshape(5, 4, 8).numpy()
        self.assertTrue(np.allclose(grid_early[3:, :, :4], 1.0, atol=1e-5))
        self.assertTrue(np.allclose(grid_early[3:, :, 4:], 0.4, atol=1e-5))

    def test_synchronous_preview_endpoint_returns_asset_and_timing(self):
        import threading
        import urllib.request

        from kerf_gen import keys as keys_mod, models as models_mod, server

        with tempfile.TemporaryDirectory() as tmp:
            token = keys_mod.add(tmp, "preview-test")
            httpd = server.make_server(tmp, "127.0.0.1:0", {"proxy-vfx": models_mod.load("proxy-vfx")})
            port = httpd.server_address[1]
            thread = threading.Thread(target=httpd.serve_forever, daemon=True)
            thread.start()
            try:
                body = json.dumps({
                    "kerf-request": 1,
                    "model": "proxy-vfx",
                    "prompt": "preview cube",
                    "seconds": 1.5,
                    "seed": 5,
                    "out": "preview.glb",
                    "more": {"op": "squash", "start": 0.3, "duration": 0.8, "strength": 0.8},
                }).encode("utf-8")
                req = urllib.request.Request(
                    f"http://127.0.0.1:{port}/v1/preview",
                    data=body,
                    headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
                    method="POST",
                )
                with urllib.request.urlopen(req, timeout=15) as resp:
                    self.assertEqual(resp.status, 200)
                    answered = json.loads(resp.read().decode("utf-8"))
                self.assertIn("out", answered)
                self.assertGreaterEqual(answered["elapsed_ms"], 0.0)
                get_req = urllib.request.Request(
                    f"http://127.0.0.1:{port}/v1/files/{answered['out']}",
                    headers={"Authorization": f"Bearer {token}"},
                )
                with urllib.request.urlopen(get_req, timeout=15) as resp:
                    glb = resp.read()
                self.assertEqual(glb[:4], b"glTF")
            finally:
                httpd.shutdown()
                httpd.worker.stopping.set()
                httpd.server_close()

    def test_spectral_split_vace_preserves_boundary_and_suppresses_hf_only(self):
        import numpy as np
        from PIL import Image
        import torch

        from kerf_gen.models.wan_vace import SpectralSplitVACEController

        # Uniform low-trust background everywhere on generated slices.
        trust_frames = [Image.fromarray(np.zeros((16, 32), dtype=np.uint8), mode="L") for _ in range(9)]
        ctrl_raw = SpectralSplitVACEController(
            patch_size=(1, 2, 2),
            num_frames=9,
            num_refs=1,
            trust_frames=trust_frames,
            keep_first=True,
            trust_floor=0.2,
            coarse_cutoff=0.5,
            coarse_tail=0.2,
            lf_floor=0.85,
            energy_match=False,
        )
        ctrl_rms = SpectralSplitVACEController(
            patch_size=(1, 2, 2),
            num_frames=9,
            num_refs=1,
            trust_frames=trust_frames,
            keep_first=True,
            trust_floor=0.2,
            coarse_cutoff=0.5,
            coarse_tail=0.2,
            lf_floor=0.85,
            energy_match=True,
        )
        t_p, h_p, w_p, d = 4, 6, 8, 12
        # Build token field with low-freq constant DC=2.0 + high-freq +/-1.0 spatial checkerboard.
        yy, xx = np.meshgrid(np.arange(h_p), np.arange(w_p), indexing="ij")
        checker = ((yy + xx) % 2 * 2 - 1).astype(np.float32)  # +/- 1
        arr = np.broadcast_to((2.0 + checker)[None, :, :, None], (t_p, h_p, w_p, d)).copy()
        tokens = torch.from_numpy(arr.reshape(1, t_p * h_p * w_p, d))

        out_raw = ctrl_raw.filter_conditioning(tokens, t_p, h_p, w_p, sigma=0.0)
        out_rms = ctrl_rms.filter_conditioning(tokens, t_p, h_p, w_p, sigma=0.0)

        # Invariant 1: Reference slice (0) and Frame-0 slice (1) MUST remain bit-identical!
        orig_g = tokens.reshape(t_p, h_p, w_p, d).numpy()
        raw_g = out_raw.reshape(t_p, h_p, w_p, d).numpy()
        rms_g = out_rms.reshape(t_p, h_p, w_p, d).numpy()
        self.assertTrue(np.allclose(raw_g[:2], orig_g[:2], atol=1e-6))
        self.assertTrue(np.allclose(rms_g[:2], orig_g[:2], atol=1e-6))

        # Invariant 2: On generated slices (2, 3), HF checkerboard variance is strongly damped
        # while LF mean stays near 0.85 * 2.0 = 1.70 (NOT crushed to 0.04 * 2.0!).
        self.assertLess(raw_g[2:, 1:-1, 1:-1, :].std(), orig_g[2:, 1:-1, 1:-1, :].std() * 0.25)
        self.assertGreater(raw_g[2:].mean(), 1.55)
        # Invariant 3: RMS energy matching preserves higher residual energy than raw filtering.
        rms_norm = float(np.sqrt(np.mean(rms_g[2:] ** 2)))
        raw_norm = float(np.sqrt(np.mean(raw_g[2:] ** 2)))
        self.assertGreater(rms_norm, raw_norm * 1.05)

    def test_homotopy_schedule_phase_shift_and_ridge_surrogate_invariants(self):
        import numpy as np
        import torch

        from kerf_gen.models.wan_vace import (
            adaptive_homotopy_sigma,
            apply_ridge_surrogate_decoder,
            fit_ridge_surrogate_decoder,
            latent_phase_shift_2d,
            unshift_sigma,
            _write_output,
        )

        # 1. Exact inverse of Wan's flow_shift transform.
        for shift in (1.0, 3.0, 5.0):
            for target in (0.2, 0.65, 0.88, 0.95):
                raw = unshift_sigma(target, flow_shift=shift)
                forward = shift * raw / (1.0 + (shift - 1.0) * raw)
                self.assertAlmostEqual(forward, target, places=6)

        # 2. Adaptive homotopy sigma is monotonic and falls back cleanly to None on large edits.
        s_lo = adaptive_homotopy_sigma(0.05)
        s_hi = adaptive_homotopy_sigma(0.30)
        self.assertIsNotNone(s_lo)
        self.assertIsNotNone(s_hi)
        self.assertLess(s_lo, s_hi)
        self.assertIsNone(adaptive_homotopy_sigma(0.45))

        # 3. 2D FFT phase correlation recovers exact integer latent shift and locks ref+Frame 0.
        rng = np.random.default_rng(11)
        prev_c = torch.from_numpy(rng.standard_normal((1, 16, 3, 24, 40)).astype(np.float32))
        new_c = prev_c.clone()
        # Shift slices 1 and 2 by (dy=+2, dx=+3)
        new_c[:, :, 1:, :, :] = torch.roll(prev_c[:, :, 1:, :, :], shifts=(2, 3), dims=(-2, -1))
        prev_x0 = torch.from_numpy(rng.standard_normal((1, 16, 4, 24, 40)).astype(np.float32))
        warped, shifts = latent_phase_shift_2d(prev_c, new_c, prev_x0, num_refs=1)
        self.assertEqual(shifts, [(2, 3), (2, 3)])
        self.assertTrue(torch.allclose(warped[:, :, :2], prev_x0[:, :, :2]))

        # 4. Scene-adaptive Ridge surrogate recovers a linear latent->RGB map with >40 dB PSNR.
        z = torch.from_numpy(rng.standard_normal((1, 16, 3, 12, 20)).astype(np.float32))
        true_w = rng.uniform(-0.08, 0.08, size=(16, 3)).astype(np.float32)
        rgb_low = np.clip(np.einsum("cthw,ck->thwk", z[0].numpy(), true_w) + 0.5, 0.0, 1.0)
        # Upsample 3 latent keyframes to 9 full-res (96x160) frames.
        from PIL import Image
        full_9 = []
        for fi in range(9):
            k = 0 if fi == 0 else (1 if fi < 6 else 2)
            im = Image.fromarray((rgb_low[k] * 255).round().astype(np.uint8)).resize((160, 96), Image.BILINEAR)
            full_9.append(np.asarray(im, dtype=np.float32) / 255.0)
        full_9 = np.stack(full_9)
        w_mat, f_idxs = fit_ridge_surrogate_decoder(z, full_9, lam=1e-2)
        pred_9 = apply_ridge_surrogate_decoder(z, w_mat, 96, 160, 9)
        self.assertEqual(pred_9.shape, (9, 96, 160, 3))
        mse = float(np.mean((pred_9[f_idxs] - full_9[f_idxs]) ** 2))
        psnr = 10.0 * np.log10(1.0 / max(mse, 1e-10))
        self.assertGreater(psnr, 35.0, f"Ridge surrogate PSNR too low: {psnr:.2f} dB")

        # 5. Zero-muxing PIL contact strip writer for preview `.jpg` (4 frames wide, no FFmpeg).
        with tempfile.TemporaryDirectory() as tmp:
            strip_path = os.path.join(tmp, "strip.jpg")
            frames_u8 = (full_9 * 255).round().astype(np.uint8)
            _write_output(frames_u8, strip_path, 160, 96, still=False, preview=True)
            with Image.open(strip_path) as im:
                self.assertEqual(im.size, (160 * 4, 96))

        # 6. 1-frame still lookdev: `latent_phase_shift_2d` shifts slice 0 while locking refs,
        #    and `read_frames` loads a still PNG guide directly without invoking ffmpeg.
        still_prev_c = torch.from_numpy(rng.standard_normal((1, 16, 1, 24, 40)).astype(np.float32))
        still_new_c = torch.roll(still_prev_c, shifts=(-1, 2), dims=(-2, -1))
        still_x0 = torch.from_numpy(rng.standard_normal((1, 16, 2, 24, 40)).astype(np.float32))
        still_warped, still_shifts = latent_phase_shift_2d(
            still_prev_c, still_new_c, still_x0, num_refs=1, keep_first=False
        )
        self.assertEqual(still_shifts, [(-1, 2)])
        # Reference slice 0 stays bit-identical; generated slice 1 is transported.
        self.assertTrue(torch.allclose(still_warped[:, :, :1], still_x0[:, :, :1]))
        self.assertFalse(torch.allclose(still_warped[:, :, 1:], still_x0[:, :, 1:]))

        with tempfile.TemporaryDirectory() as tmp:
            # Verify extensionless content-addressed PNG blobs (as stored by server.py) skip ffmpeg too.
            guide_blob = os.path.join(tmp, "a1b2c3d4deadbeef")
            Image.new("RGB", (64, 48), (180, 90, 40)).save(guide_blob, format="PNG")
            old_ff = os.environ.get("KERF_GEN_FFMPEG")
            os.environ["KERF_GEN_FFMPEG"] = "/nonexistent/ffmpeg"
            try:
                loaded = wan_vace.read_frames(guide_blob, 32, 24, 1)
            finally:
                if old_ff is None:
                    os.environ.pop("KERF_GEN_FFMPEG", None)
                else:
                    os.environ["KERF_GEN_FFMPEG"] = old_ff
            self.assertEqual(len(loaded), 1)
            self.assertEqual(loaded[0].size, (32, 24))

    def test_solar_renderer_forwards_guide_projected(self):
        from kerf_gen.models import solar_renderer

        self.assertIn("guide_projected", solar_renderer.SPEC["reads"])
        payload = solar_renderer.build_payload(
            {
                "guide": "c.mp4",
                "guides": {
                    "depth": "d.mp4",
                    "normals": "n.mp4",
                    "motion": "m.mp4",
                    "ids": "i.mp4",
                    "trust": "t.mp4",
                    "projected": "p.mp4",
                },
                "prompt": "test",
            },
            "out.mp4",
        )
        self.assertEqual(payload["guide_projected"], "p.mp4")

        payload_none = solar_renderer.build_payload(
            {"guide": "c.mp4", "guides": {}, "prompt": "test"},
            "out.mp4",
        )
        self.assertIsNone(payload_none["guide_projected"])

    def test_lagrangian_3d_advection_disocclusion_bridge_and_mdl_multipass_bandwidth(self):
        try:
            import numpy as np
            import torch
            from PIL import Image
        except ImportError:
            self.skipTest("numpy/torch/PIL not installed in this Python")

        from kerf_gen.models import solar_renderer, wan_vace

        # 1. SolarRenderer & Wan-VACE declare full dense G-buffer reads (`depth`, `normals`, `motion`, `ids`).
        for mod in (wan_vace, solar_renderer):
            for key in ("guide", "guide_depth", "guide_normals", "guide_motion", "guide_ids", "guide_trust"):
                self.assertIn(key, mod.SPEC["reads"])
        self.assertIn("guide_projected", solar_renderer.SPEC["reads"])

        payload = solar_renderer.build_payload(
            {
                "guide": "c.mp4",
                "guides": {
                    "depth": "d.mp4",
                    "normals": "n.mp4",
                    "motion": "m.mp4",
                    "ids": "i.mp4",
                    "trust": "t.mp4",
                    "projected": "p.mp4",
                },
                "prompt": "test",
            },
            "out.mp4",
        )
        self.assertEqual(payload["guide_motion"], "m.mp4")
        self.assertEqual(payload["guide_ids"], "i.mp4")
        self.assertEqual(payload["guide_projected"], "p.mp4")

        # 2. 3D-guided Lagrangian advection enforces strict zero-edit identity when `prev_c == new_c`
        #    (never drifting moving objects along inter-frame optical flow), and uses Kerf's
        #    Pass::Motion field for spatially varying warp on edited regions while locking refs + Frame 0.
        rng = np.random.default_rng(7)
        prev_c = torch.from_numpy(rng.standard_normal((1, 16, 3, 16, 24)).astype(np.float32))
        prev_x0 = torch.from_numpy(rng.standard_normal((1, 16, 4, 16, 24)).astype(np.float32))
        # Build synthetic Pass::Motion frames: left half moving right (R=230), right half still (R=128), valid B=255.
        m_arr = np.zeros((16, 24, 3), dtype=np.uint8)
        m_arr[:, :, 0] = 128
        m_arr[:, :, 1] = 128
        m_arr[:, :, 2] = 255
        m_arr[:, :12, 0] = 230
        motion_frames = [Image.fromarray(m_arr, mode="RGB") for _ in range(9)]

        warped_id, _, mode_id, _ = wan_vace.latent_lagrangian_advect(
            prev_c, prev_c.clone(), prev_x0, num_refs=1, keep_first=True, motion_frames=motion_frames
        )
        self.assertEqual(mode_id, "identity")
        self.assertEqual(float((warped_id - prev_x0).abs().max().item()), 0.0)

        new_c = prev_c.clone()
        new_c[:, :, 1:, :, :12] += 0.35  # edit left half only
        warped, _, adv_mode, _ = wan_vace.latent_lagrangian_advect(
            prev_c, new_c, prev_x0, num_refs=1, keep_first=True, motion_frames=motion_frames
        )
        self.assertEqual(adv_mode, "lagrangian_3d")
        # Ref slice (0) and Frame 0 slice (1) stay bit-identical.
        self.assertTrue(torch.allclose(warped[:, :, :2], prev_x0[:, :, :2]))
        # Edited left half moved under 3D flow; unedited right half stayed unchanged.
        left_delta = float((warped[:, :, 2:, :, :10] - prev_x0[:, :, 2:, :, :10]).abs().mean().item())
        right_delta = float((warped[:, :, 2:, :, 14:] - prev_x0[:, :, 2:, :, 14:]).abs().mean().item())
        self.assertGreater(left_delta, 0.1)
        self.assertLess(right_delta, 1e-5)

        # 3. Disocclusion field + spatially inhomogeneous homotopy bridge re-noises disoccluded
        #    pixels toward `eps` while preserving intact advected pixels and locking Frame 0.
        prev_d = torch.full((1, 1, 3, 16, 24), 0.25, dtype=torch.float32)
        new_d = prev_d.clone()
        new_d[:, :, 1:, 4:12, 4:12] = 0.90  # sharp depth disocclusion jump in center patch
        disocc = wan_vace.compute_disocclusion_field(
            prev_c, prev_c, prev_depth_lat=prev_d, new_depth_lat=new_d
        )
        self.assertGreater(float(disocc[:, :, 1:, 5:11, 5:11].mean().item()), 0.9)
        self.assertLess(float(disocc[:, :, 1:, 0:3, 0:3].mean().item()), 0.05)

        eps = torch.ones_like(prev_x0) * 5.0
        zero_x0 = torch.zeros_like(prev_x0)
        bridged = wan_vace.inhomogeneous_homotopy_bridge(
            zero_x0, eps, s0=0.5, num_refs=1, disocc_field=disocc, keep_first=True
        )
        # Locked ref + Frame 0 use exact s0 = 0.5 -> 2.5.
        self.assertAlmostEqual(float(bridged[:, :, :2].mean().item()), 2.5, places=4)
        # Disoccluded center approaches eps=5.0 (>4.5); intact corner stays at 2.5.
        self.assertGreater(float(bridged[:, :, 1 + 1, 6:10, 6:10].mean().item()), 4.5)
        self.assertAlmostEqual(float(bridged[:, :, 1 + 1, 0:2, 0:2].mean().item()), 2.5, places=4)

        # 4. MDL continuous-bandwidth map + multi-pass guide fusion preserve Frame 0 and boost
        #    deterministic 3D geometry silhouette bandwidth over empty background voids.
        d_img_arr = np.zeros((32, 48), dtype=np.uint8)
        d_img_arr[8:24, 14:34] = 200
        n_img_arr = np.zeros((32, 48, 3), dtype=np.uint8)
        n_img_arr[8:24, 14:34] = [128, 128, 255]
        clay_arr = np.full((32, 48, 3), 120, dtype=np.uint8)
        clay_f0 = np.full((32, 48, 3), 77, dtype=np.uint8)
        depth_frames = [Image.fromarray(d_img_arr, mode="L") for _ in range(5)]
        normal_frames = [Image.fromarray(n_img_arr, mode="RGB") for _ in range(5)]
        clay_frames = [Image.fromarray(clay_f0, mode="RGB")] + [
            Image.fromarray(clay_arr, mode="RGB") for _ in range(4)
        ]

        bw_frames = wan_vace.build_mdl_bandwidth_frames(depth_frames, normal_frames, None, 5)
        bw_arr = np.asarray(bw_frames[1], dtype=np.float32)
        self.assertGreater(float(bw_arr[8:24, 14:34].mean()), float(bw_arr[0:6, 0:10].mean()) + 50.0)

        fused = wan_vace.fuse_multipass_guide(
            clay_frames, depth_frames, normal_frames, weight=0.2, keep_first=True
        )
        # Frame 0 must remain bit-identical when keep_first=True.
        self.assertTrue(np.array_equal(np.asarray(fused[0]), clay_f0))
        # Later frames incorporate normal/depth shading cues inside the 3D object silhouette.
        self.assertFalse(np.array_equal(np.asarray(fused[1]), clay_arr))

    def test_kpb1_lossless_bundle_16bit_depth_stretch_and_limited_interval_cfg(self):
        """Verify Python KPB1 lossless bundle reader preserves 16-bit far-depth contrast via
        [p2..p98] auto-stretching, preserves exact nearest-neighbor IDs, and unshifts sigma for
        Limited-Interval CFG."""
        import struct
        import tempfile
        import numpy as np
        from kerf_gen.models import solar_renderer, wan_vace

        self.assertIn("guide_bundle", wan_vace.SPEC["reads"])
        self.assertIn("guide_bundle", solar_renderer.SPEC["reads"])

        # Construct a valid KPB1 binary with subtle distant 16-bit depth (raw 1800..3000 / 65535,
        # which would collapse to 7..11 in 8-bit) + crisp RGB8 clay & IDs.
        w, h, t, fps = 32, 24, 3, 16
        clay = np.full((t, h, w, 3), 90, dtype=np.uint8)
        ids = np.zeros((t, h, w, 3), dtype=np.uint8)
        ids[:, 6:18, 8:24] = [220, 40, 60]
        depth16 = np.zeros((t, h, w), dtype="<u2")
        ramp = np.linspace(1800, 3000, 16, dtype=np.uint16)[None, None, :]
        depth16[:, 6:18, 8:24] = ramp

        entries = [
            ("clay", 3, 1, clay.tobytes()),
            ("depth", 1, 2, depth16.tobytes()),
            ("ids", 3, 1, ids.tobytes()),
        ]
        buf = bytearray(b"KPB1")
        buf += struct.pack("<IIIII", w, h, t, fps, len(entries))
        for name, ch, bpc, data in entries:
            nb = name.encode("utf-8")
            buf += struct.pack("<B", len(nb)) + nb + struct.pack("<BBQ", ch, bpc, len(data))
        for _, _, _, data in entries:
            buf += data

        with tempfile.NamedTemporaryFile(suffix=".kpb", delete=False) as tf:
            tf.write(buf)
            kpb_path = tf.name
        try:
            decoded = wan_vace.read_kpb_bundle(kpb_path, w, h, t)
        finally:
            os.remove(kpb_path)

        self.assertEqual(set(decoded.keys()), {"clay", "depth", "ids"})
        d_arr = np.asarray(decoded["depth"][0], dtype=np.float32)
        # Background remains 0 while subtle distant 16-bit ramp stretches across [64..255]!
        self.assertEqual(float(d_arr[0, 0]), 0.0)
        fg_depth = d_arr[6:18, 8:24]
        self.assertGreater(float(fg_depth.max() - fg_depth.min()), 140.0)

        # Nearest-neighbor IDs remain bit-exact.
        id_arr = np.asarray(decoded["ids"][0], dtype=np.uint8)
        self.assertTrue(np.array_equal(id_arr[10, 12], np.array([220, 40, 60], dtype=np.uint8)))
        self.assertTrue(np.array_equal(id_arr[0, 0], np.array([0, 0, 0], dtype=np.uint8)))

        # Unshifted sigma for Limited-Interval CFG: raw 0.25 with shift=3.0 shifts to 0.50;
        # `unshift_sigma(0.50, 3.0)` must recover 0.25 (< preview cfg_min_sigma 0.38).
        self.assertAlmostEqual(wan_vace.unshift_sigma(0.50, 3.0), 0.25, places=4)

    def test_background_preserving_3d_masks_and_neutral_reactive_guide(self):
        """Verify Track 1 Background-Preserving 3D-Masked VACE primitives:
        1) `guide_bg` & `guide_mask` advertised in wan_vace/solar_renderer specs,
        2) `build_3d_edit_masks` produces an anisotropic downward ground-contact shadow apron
           extending further below the silhouette than above, plus unions `orig_mask_frames`,
        3) `build_neutral_reactive_guide` fills strictly neutral gray (127) outside 3D pixels so
           dilation/shadow halos never inject dark `-0.47` background blobs into VACE."""
        import numpy as np
        from PIL import Image
        from kerf_gen.models import solar_renderer, wan_vace

        for mod in (wan_vace, solar_renderer):
            self.assertIn("guide_bg", mod.SPEC["reads"])
            self.assertIn("guide_mask", mod.SPEC["reads"])
        self.assertIn("bg_preserve", wan_vace.SPEC["more"])
        self.assertIn("rg_handoff", wan_vace.SPEC["more"])

        w, h = 160, 120
        ids_arr = np.zeros((h, w, 3), dtype=np.uint8)
        ids_arr[40:70, 60:100] = [210, 60, 40]
        ids_frames = [Image.fromarray(ids_arr, mode="RGB")]

        orig_arr = np.zeros((h, w), dtype=np.uint8)
        orig_arr[45:65, 110:125] = 255
        orig_frames = [Image.fromarray(orig_arr, mode="L")]

        hard_m, soft_m, occ_list = wan_vace.build_3d_edit_masks(
            ids_frames,
            1,
            orig_mask_frames=orig_frames,
            halo_px=6,
            shadow_down_px=14,
            feather_px=2.0,
        )
        h_arr = np.asarray(hard_m[0], dtype=np.uint8)
        ys_mask, _ = np.where(h_arr > 127)
        top_margin = 40 - int(ys_mask.min())
        bot_margin = int(ys_mask.max()) - 69
        self.assertGreater(
            bot_margin,
            top_margin + 4,
            f"shadow apron must extend further below silhouette ({bot_margin}px) than above ({top_margin}px)",
        )
        # Original-subject mask union covers ghost region at x=115, y=55.
        self.assertGreater(int(h_arr[55, 115]), 200)
        # Far untouched background remains strictly 0 in both hard and soft masks.
        self.assertEqual(int(h_arr[4, 4]), 0)
        self.assertLess(float(soft_m[0][4, 4]), 1e-4)

        # Neutral-gray reactive guide: dark clay background (68,68,68) outside 3D occupancy must
        # become neutral gray (127,127,127), while 3D pixels retain fused clay+depth shading.
        clay_arr = np.full((h, w, 3), 68, dtype=np.uint8)
        clay_arr[40:70, 60:100] = [180, 170, 160]
        depth_arr = np.zeros((h, w), dtype=np.uint8)
        depth_arr[40:70, 60:100] = 200
        reactive = wan_vace.build_neutral_reactive_guide(
            [Image.fromarray(clay_arr, mode="RGB")],
            [Image.fromarray(depth_arr, mode="L")],
            occ_list,
        )
        r_arr = np.asarray(reactive[0], dtype=np.uint8)
        self.assertTrue(
            np.all(np.abs(r_arr[10, 10].astype(np.float32) - 127.5) <= 1.0),
            f"outside 3D occupancy must be neutral mid-gray (~127.5), got {r_arr[10, 10]}",
        )
        self.assertGreater(int(r_arr[55, 80, 0]), 165)

    def test_track6_zero_model_sh_lighting_shadow_apron_and_relit_guide(self):
        """Verify Track 6 zero-model L=2 SH / hemisphere Lambertian probe, empty-plate sky gating,
        directional cast-shadow Minkowski sweep, and scene-matched reactive guide relighting."""
        try:
            import math
            import numpy as np
            from PIL import Image
        except ImportError:
            self.skipTest("numpy/PIL not installed in this Python")

        for key in ("auto_lighting", "window_frames", "window_overlap"):
            self.assertIn(key, wan_vace.SPEC["more"])

        w, h = 160, 120
        yy, xx = np.mgrid[0:h, 0:w].astype(np.float32)
        cx, cy, rad = 80.0, 62.0, 28.0
        nx = (xx - cx) / rad
        ny = (cy - yy) / rad  # +Y UP (Kerf Pass::Normals convention)
        r2 = nx * nx + ny * ny
        occ = r2 < 0.96
        nz = np.sqrt(np.clip(1.0 - r2, 0.0, 1.0))
        n_rgb = np.zeros((h, w, 3), dtype=np.uint8)
        n_rgb[occ, 0] = np.clip((nx[occ] * 0.5 + 0.5) * 255.0, 0, 255).astype(np.uint8)
        n_rgb[occ, 1] = np.clip((ny[occ] * 0.5 + 0.5) * 255.0, 0, 255).astype(np.uint8)
        n_rgb[occ, 2] = np.clip((nz[occ] * 0.5 + 0.5) * 255.0, 0, 255).astype(np.uint8)
        norm_im = Image.fromarray(n_rgb, mode="RGB")

        rng = np.random.default_rng(13)
        albedo = np.clip(0.55 + 0.07 * rng.standard_normal((h, w, 3)), 0.25, 0.9).astype(np.float32)

        def _render_sphere_bg(l_true, include_subject=True):
            lv = np.asarray(l_true, dtype=np.float32)
            lv /= np.linalg.norm(lv)
            sky_x = np.linspace(-1.0, 1.0, w, dtype=np.float32)[None, :]
            sky_y = np.linspace(1.0, -1.0, h, dtype=np.float32)[:, None]
            bg = np.clip(0.28 + 0.30 * np.clip(sky_y, 0.0, 1.0) + 0.16 * lv[0] * sky_x, 0.06, 0.92)
            bg_lin = np.repeat(bg[..., None], 3, axis=-1).astype(np.float32)
            if include_subject:
                ndotl = np.clip(nx * lv[0] + ny * lv[1] + nz * lv[2], 0.0, 1.0)
                shade = (0.12 + 0.78 * ndotl)[..., None] * albedo
                bg_lin[occ] = np.clip(shade[occ], 0.0, 1.0)
            srgb = np.power(np.clip(bg_lin, 0.0, 1.0), 1.0 / 2.2)
            return Image.fromarray((srgb * 255.0).round().astype(np.uint8), mode="RGB"), lv

        # 1) Front-left, overhead, and backlit key lights recovered accurately without ML models.
        for l_vec, max_deg in (([-0.72, 0.52, 0.46], 2.5), ([0.0, 0.94, 0.34], 2.5), ([-0.45, 0.30, -0.84], 8.0)):
            bg_im, lv = _render_sphere_bg(l_vec, include_subject=True)
            est = wan_vace.estimate_scene_lighting_sh([bg_im], [norm_im], [occ], shadow_px=14.0)
            solved = np.asarray(est["light_dir"], dtype=np.float32)
            ang = math.degrees(math.acos(float(np.clip(np.dot(solved, lv), -1.0, 1.0))))
            self.assertLess(ang, max_deg, f"lighting error {ang:.2f} deg for {l_vec}: {est}")

        # 2) Empty-plate insertion (no original subject inside `occ`) falls cleanly to `env_sky`.
        empty_bg, _ = _render_sphere_bg([-0.70, 0.60, 0.39], include_subject=False)
        est_empty = wan_vace.estimate_scene_lighting_sh([empty_bg], [norm_im], [occ], shadow_px=14.0)
        self.assertEqual(est_empty["source"], "env_sky")
        self.assertLess(est_empty["light_dir"][0], -0.25)

        # 3) Directional cast-shadow Minkowski apron sweeps opposite `light_dir[0]`.
        ids_arr = np.zeros((h, w, 3), dtype=np.uint8)
        ids_arr[occ] = [200, 80, 60]
        ids_im = Image.fromarray(ids_arr, mode="RGB")
        h_left, _, occ_list = wan_vace.build_3d_edit_masks(
            [ids_im], 1, halo_px=4, shadow_down_px=14, light_dir=[-0.75, 0.50, 0.43]
        )
        h_right, _, _ = wan_vace.build_3d_edit_masks(
            [ids_im], 1, halo_px=4, shadow_down_px=14, light_dir=[+0.75, 0.50, 0.43]
        )
        foot_l = np.asarray(h_left[0])[int(cy + 14) :, :] > 127
        foot_r = np.asarray(h_right[0])[int(cy + 14) :, :] > 127
        cx_l = float(np.where(foot_l)[1].mean())
        cx_r = float(np.where(foot_r)[1].mean())
        self.assertGreater(cx_l, cx + 2.5, f"left light should cast shadow right (+x), got cx={cx_l:.2f}")
        self.assertLess(cx_r, cx - 2.5, f"right light should cast shadow left (-x), got cx={cx_r:.2f}")

        # 4) Relit reactive guide brightens light-facing side and stays strictly neutral outside `occ`.
        flat_clay = Image.fromarray(np.full((h, w, 3), 120, dtype=np.uint8), mode="RGB")
        relit = wan_vace.build_neutral_reactive_guide(
            [flat_clay],
            None,
            occ_list,
            normal_frames=[norm_im],
            lighting={"light_dir": [-0.85, 0.35, 0.39], "key_tint": [1.05, 1.0, 0.95], "amb_tint": [0.95, 0.98, 1.04]},
        )
        r_arr = np.asarray(relit[0], dtype=np.float32)
        self.assertTrue(np.all(np.abs(r_arr[4, 4] - 127.5) <= 1.0))
        left_hemi = occ & (nx < -0.35)
        right_hemi = occ & (nx > 0.35)
        self.assertGreater(float(r_arr[left_hemi].mean()), float(r_arr[right_hemi].mean()) + 20.0)

    def test_track8_temporal_window_planner_hann_blend_and_noise_advection_invariants(self):
        """Verify Track 8 long-video causal-VAE window partitioning, C1 Hann partition-of-unity
        blending, and variance-preserving 3D-motion CRN noise advection."""
        try:
            import numpy as np
            import torch
            from PIL import Image
        except ImportError:
            self.skipTest("numpy/torch/PIL not installed in this Python")

        # 1) Causal-VAE (`4m + 1`) temporal window planner invariants across short & long clips.
        self.assertEqual(wan_vace.plan_temporal_windows(17, window_frames=21, overlap_frames=5), [(0, 17, 0)])
        self.assertEqual(
            wan_vace.plan_temporal_windows(33, window_frames=17, overlap_frames=5),
            [(0, 17, 0), (12, 25, 5), (20, 33, 5)],
        )
        for w_len in (17, 21):
            for total in (25, 29, 33, 41, 49, 81):
                wins = wan_vace.plan_temporal_windows(total, window_frames=w_len, overlap_frames=5)
                self.assertGreater(len(wins), 1)
                self.assertEqual(wins[0][0], 0)
                self.assertEqual(wins[-1][1], total)
                prev_e = 0
                for idx, (s, e, ov) in enumerate(wins):
                    self.assertGreater(e, s)
                    self.assertEqual((e - s - 1) % 4, 0, f"window {(s, e, ov)} not 4m+1 for total={total}")
                    if idx == 0:
                        self.assertEqual(ov, 0)
                    else:
                        self.assertEqual(ov, prev_e - s)
                        self.assertGreaterEqual(ov, 5)
                        self.assertEqual((ov - 1) % 4, 0, f"overlap {ov} not 4k+1")
                        self.assertGreaterEqual(e - prev_e, 8, f"window {(s, e, ov)} left degenerate 1-slice stub")
                    prev_e = e

        # 2) C1 raised-cosine partition-of-unity blend: exact endpoints + constant-field invariance.
        prev_tail = np.full((5, 8, 8, 3), 0.2, dtype=np.float32)
        cur_head = np.full((5, 8, 8, 3), 0.8, dtype=np.float32)
        blended = wan_vace.partition_of_unity_blend(prev_tail, cur_head)
        self.assertAlmostEqual(float(blended[0].mean()), 0.2, places=5)
        self.assertAlmostEqual(float(blended[-1].mean()), 0.8, places=5)
        self.assertAlmostEqual(float(blended[2].mean()), 0.5, places=5)
        const_out = wan_vace.partition_of_unity_blend(prev_tail, prev_tail)
        self.assertTrue(np.allclose(const_out, prev_tail, atol=1e-6))

        # 3) Unit-variance-preserving 3D-motion CRN noise advection.
        rng = np.random.default_rng(99)
        prev_eps_tail = torch.from_numpy(rng.standard_normal((1, 16, 2, 16, 24)).astype(np.float32))
        m_arr = np.zeros((16, 24, 3), dtype=np.uint8)
        m_arr[:, :, 0] = 210  # strong +X motion
        m_arr[:, :, 1] = 128
        m_arr[:, :, 2] = 255
        motion_frames = [Image.fromarray(m_arr, mode="RGB") for _ in range(17)]
        res = wan_vace.advect_latent_noise_tail(prev_eps_tail, motion_frames, t_vid_win=5, h_lat=16, w_lat=24)
        self.assertIsInstance(res, tuple)
        ov_out, adv_next, valid_mask = res
        self.assertTrue(torch.allclose(ov_out, prev_eps_tail))
        self.assertAlmostEqual(float(adv_next.float().std().item()), 1.0, delta=0.05)
        self.assertAlmostEqual(float(adv_next.float().mean().item()), 0.0, delta=0.05)
        self.assertGreater(float(valid_mask.mean().item()), 0.95)
        # Spectral whiteness invariant: bijective torus transport preserves high-frequency spatial
        # power (`E[(x[i+1]-x[i])^2] ~= 2.0`), whereas bilinear warping kills high frequencies.
        hf_in = float((prev_eps_tail[:, :, -1, :, 1:] - prev_eps_tail[:, :, -1, :, :-1]).pow(2).mean().item())
        hf_out = float((adv_next[:, :, :, 1:] - adv_next[:, :, :, :-1]).pow(2).mean().item())
        self.assertGreater(hf_out, hf_in * 0.90, f"noise spectrum blurred: hf_out={hf_out:.3f} vs hf_in={hf_in:.3f}")

    def test_track12_optimal_transport_color_lock_and_kpb_mask_invariants(self):
        """Verify Track 12A Monge-Kantorovich Gaussian W2 Optimal-Transport color lock in Oklab
        space (invertibility, identity invariance, drift reduction, bit-exact exterior, seam ramp,
        ambient luminance gating) and crisp nearest-neighbor `.kpb` `mask` pass loading."""
        try:
            import struct
            import numpy as np
            from PIL import Image
        except ImportError:
            self.skipTest("numpy/PIL not installed in this Python")

        # 1) Oklab exact invertibility across the sRGB cube.
        rng = np.random.default_rng(42)
        rgb_test = rng.uniform(0.0, 1.0, size=(128, 3)).astype(np.float32)
        roundtrip = wan_vace._oklab_to_srgb(wan_vace._srgb_to_oklab(rgb_test))
        self.assertLess(float(np.max(np.abs(roundtrip - rgb_test))), 2e-5)

        # 2) Build synthetic foreground (inside center disc) & untouched exterior background.
        t_n, h, w = 9, 48, 64
        yy, xx = np.mgrid[0:h, 0:w]
        occ2d = ((xx - 32.0) ** 2 + (yy - 24.0) ** 2) <= (12.0 ** 2)
        occ = np.repeat(occ2d[None, :, :], t_n, axis=0)
        bg = np.stack(
            [
                np.full((h, w), 0.25, dtype=np.float32),
                np.full((h, w), 0.45, dtype=np.float32),
                np.full((h, w), 0.72, dtype=np.float32),
            ],
            axis=-1,
        )
        fg_pat = np.clip(
            np.stack(
                [
                    0.55 + 0.18 * np.sin(xx * 0.35),
                    0.42 + 0.14 * np.cos(yy * 0.30),
                    0.35 + 0.12 * np.sin((xx + yy) * 0.25),
                ],
                axis=-1,
            ),
            0.05,
            0.95,
        ).astype(np.float32)
        ref = np.repeat(np.where(occ2d[..., None], fg_pat, bg)[None, ...], 5, axis=0)

        # Identity invariance: src == ref produces zero shift.
        same_out, same_m = wan_vace.optimal_transport_color_match(
            ref, ref, src_occ=occ[:5], ref_occ=occ[:5], strength=1.0
        )
        self.assertTrue(same_m["applied"])
        self.assertLess(same_m["w2_before"], 1e-4)
        self.assertLess(float(np.max(np.abs(same_out - ref))), 2e-5)

        # Drifted foreground: warm red shift + contrast compression inside occ, exterior identical.
        drifted_fg = np.clip(
            np.stack(
                [
                    fg_pat[..., 0] * 0.78 + 0.22,
                    fg_pat[..., 1] * 0.75 + 0.08,
                    fg_pat[..., 2] * 0.72 - 0.05,
                ],
                axis=-1,
            ),
            0.02,
            0.98,
        ).astype(np.float32)
        src = np.repeat(np.where(occ2d[..., None], drifted_fg, bg)[None, ...], t_n, axis=0)
        out, m = wan_vace.optimal_transport_color_match(
            src, ref, src_occ=occ, ref_occ=occ[:5], strength=0.80, ramp_frames=5
        )
        self.assertTrue(m["applied"])
        self.assertGreater(m["w2_before"], 0.05)
        self.assertLess(m["w2_after"], m["w2_before"] * 0.30)
        # Exterior pixels strictly bit-exact; frame 0 of ramp_frames=5 strictly untouched.
        self.assertEqual(float(np.max(np.abs(out[:, ~occ2d] - src[:, ~occ2d]))), 0.0)
        self.assertEqual(float(np.max(np.abs(out[0] - src[0]))), 0.0)

        # Ambient luminance gating: positive `bg_luma_delta` lifts target foreground luminance.
        out_bright, _ = wan_vace.optimal_transport_color_match(
            src, ref, src_occ=occ, ref_occ=occ[:5], strength=0.80, ramp_frames=0, bg_luma_delta=0.10
        )
        out_flat, _ = wan_vace.optimal_transport_color_match(
            src, ref, src_occ=occ, ref_occ=occ[:5], strength=0.80, ramp_frames=0, bg_luma_delta=0.0
        )
        l_bright = float(wan_vace._srgb_to_oklab(out_bright)[..., 0][occ].mean())
        l_flat = float(wan_vace._srgb_to_oklab(out_flat)[..., 0][occ].mean())
        self.assertGreater(l_bright, l_flat + 0.05)

        # 3) KPB1 `mask` pass loads cleanly with NEAREST resampling and integrates into edit masks.
        with tempfile.TemporaryDirectory() as tmp:
            kpb_path = os.path.join(tmp, "cp.kpb")
            bw, bh, bf = 32, 24, 3
            ids_buf = np.zeros((bf, bh, bw, 3), dtype=np.uint8)
            ids_buf[:, :, :] = [10, 20, 30]
            ids_buf[:, 8:16, 12:20] = [220, 80, 40]
            mask_buf = np.zeros((bf, bh, bw, 1), dtype=np.uint8)
            mask_buf[:, 6:18, 4:10, 0] = 255  # stray erased tail left of new 3D proxy
            entries = [
                (b"ids", 3, 1, ids_buf.tobytes()),
                (b"mask", 1, 1, mask_buf.tobytes()),
            ]
            with open(kpb_path, "wb") as f:
                f.write(b"KPB1")
                f.write(struct.pack("<IIIII", bw, bh, bf, 16, len(entries)))
                for name_b, ch, bpc, data_b in entries:
                    f.write(bytes([len(name_b)]) + name_b + bytes([ch, bpc]))
                    f.write(struct.pack("<Q", len(data_b)))
                for _, _, _, data_b in entries:
                    f.write(data_b)
            loaded = wan_vace.read_kpb_bundle(kpb_path, 64, 48, bf)
            self.assertIn("mask", loaded)
            m0 = np.asarray(loaded["mask"][0], dtype=np.uint8)
            self.assertEqual(set(np.unique(m0).tolist()), {0, 255})
            hard_masks, _, _ = wan_vace.build_3d_edit_masks(
                loaded["ids"], bf, orig_mask_frames=loaded["mask"], halo_px=2, shadow_down_px=0
            )
            hm0 = np.asarray(hard_masks[0], dtype=np.uint8)
            # Stray tail region (scaled 2x -> y=12..36, x=8..20) must be opened in hard edit mask!
            self.assertGreater(float(hm0[16:32, 10:18].mean()), 240.0)

    def test_extensionless_sha256_kpb_and_bundle_only_activation(self):
        """HTTP uploads arrive at `kerf-gen` under extensionless SHA-256 paths; `wan_vace` must
        detect `KPB1` magic bytes in `guide` and activate `still` first->ref promotion, multipass
        fusion, and controllers even when only `guides["bundle"]` is passed."""
        try:
            import struct
            import numpy as np
            from PIL import Image
        except ImportError:
            self.skipTest("numpy/PIL not installed in this Python")

        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            # Build a real 1-frame KPB1 bundle saved under an extensionless SHA-256 filename.
            sha_kpb = os.path.join(tmp, "a" * 64)
            bw, bh, bf = 32, 16, 1
            clay_buf = np.full((bf, bh, bw, 3), 180, dtype=np.uint8)
            depth_buf = np.full((bf, bh, bw), 42000, dtype=np.uint16)
            normals_buf = np.full((bf, bh, bw, 3), [128, 128, 255], dtype=np.uint8)
            ids_buf = np.zeros((bf, bh, bw, 3), dtype=np.uint8)
            ids_buf[:, :, :] = [15, 25, 35]
            ids_buf[:, 4:12, 10:22] = [220, 80, 40]
            bg_buf = np.full((bf, bh, bw, 3), [30, 90, 150], dtype=np.uint8)
            entries = [
                (b"clay", 3, 1, clay_buf.tobytes()),
                (b"depth", 1, 2, depth_buf.tobytes()),
                (b"normals", 3, 1, normals_buf.tobytes()),
                (b"ids", 3, 1, ids_buf.tobytes()),
                (b"bg", 3, 1, bg_buf.tobytes()),
            ]
            with open(sha_kpb, "wb") as f:
                f.write(b"KPB1")
                f.write(struct.pack("<IIIII", bw, bh, bf, 16, len(entries)))
                for name_b, ch, bpc, data_b in entries:
                    f.write(bytes([len(name_b)]) + name_b + bytes([ch, bpc]))
                    f.write(struct.pack("<Q", len(data_b)))
                for _, _, _, data_b in entries:
                    f.write(data_b)

            first_png = os.path.join(tmp, "b" * 64)
            Image.new("RGB", (bw, bh), (200, 120, 40)).save(first_png, format="PNG")

            self.assertTrue(wan_vace._is_kpb_bundle(sha_kpb))
            self.assertFalse(wan_vace._is_kpb_bundle(first_png))

            class DummyHandle:
                def __init__(self, log):
                    self.log = log

                def remove(self):
                    self.log.append("removed")

            class DummyTransformer:
                def __init__(self):
                    self.config = type(
                        "Cfg", (), {"patch_size": (1, 2, 2), "vace_layers": [0, 1]}
                    )()
                    self.vace_blocks = []
                    self.pre_hooks = []

                def register_forward_pre_hook(self, fn, with_kwargs=True):
                    self.pre_hooks.append(fn)
                    return DummyHandle(self.pre_hooks)

            class DummyPipe:
                def __init__(self):
                    self.transformer = DummyTransformer()

            captured = []

            def fake_run_vace_cached(pipe, **kwargs):
                captured.append(kwargs)
                return np.full((kwargs["count"], kwargs["height"], kwargs["width"], 3), 0.5, dtype=np.float32), {
                    "warm_started": False,
                    "decode_mode": kwargs["decode_mode"],
                }

            spectral_installed = []

            def fake_spectral_install(self_ctrl, transformer):
                spectral_installed.append((self_ctrl.num_frames, self_ctrl.num_refs, self_ctrl.energy_match))

            def fake_spectral_remove(self_ctrl):
                pass

            pipe = DummyPipe()
            with (
                mock.patch.object(wan_vace, "prepare", return_value=pipe),
                mock.patch.object(wan_vace, "_encode_prompt_cached", return_value=("pe", "npe")),
                mock.patch.object(wan_vace, "_run_vace_cached", side_effect=fake_run_vace_cached),
                mock.patch.object(wan_vace.SpectralSplitVACEController, "install", fake_spectral_install),
                mock.patch.object(wan_vace.SpectralSplitVACEController, "remove", fake_spectral_remove),
            ):
                # Case A: extensionless SHA-256 KPB1 passed in `guide` (no `.kpb` extension).
                out_a = os.path.join(tmp, "out_a.png")
                wan_vace.generate(
                    {
                        "prompt": "test",
                        "guide": sha_kpb,
                        "first": first_png,
                        "size": [32, 16],
                        "seed": 7,
                        "more": {"preview": "true", "bg_preserve": "true"},
                    },
                    out_a,
                    lambda *_: None,
                    lambda: False,
                )
                self.assertTrue(os.path.isfile(out_a))
                call_a = captured[-1]
                self.assertIsNotNone(call_a["bg_frames"])
                self.assertIsNotNone(call_a["soft_masks"])
                self.assertEqual(len(call_a["references"]), 1)
                self.assertIsNone(call_a["first_fp"])
                self.assertTrue(len(pipe.transformer.pre_hooks) >= 1)

                # Case B: `guides["bundle"]` ONLY (no `guide` field) must still promote `first`,
                # fuse depth/normals, and activate `SpectralSplitVACEController`.
                out_b = os.path.join(tmp, "out_b.png")
                wan_vace.generate(
                    {
                        "prompt": "test",
                        "guides": {"bundle": sha_kpb},
                        "first": first_png,
                        "size": [32, 16],
                        "seed": 7,
                        "more": {
                            "preview": "true",
                            "bg_preserve": "false",
                            "trust_mode": "spectral_rms",
                        },
                    },
                    out_b,
                    lambda *_: None,
                    lambda: False,
                )
                self.assertTrue(os.path.isfile(out_b))
                call_b = captured[-1]
                self.assertEqual(len(call_b["references"]), 1)
                self.assertIsNone(call_b["first_fp"])
                self.assertEqual(len(spectral_installed), 1)
                self.assertTrue(spectral_installed[0][2])  # energy_match=True for spectral_rms

    def test_proxy_vfx_detects_extensionless_sha256_glb_by_magic(self):
        """HTTP uploads strip `.glb` extensions to content-addressed SHA-256 paths; `proxy_vfx`
        must detect `glTF` magic bytes instead of silently falling back to a unit cube."""
        with tempfile.TemporaryDirectory() as tmp:
            # Build a wide flat slab (sx=4.0 vs default unit box sx=1.0).
            slab = proxy_vfx.make_box_mesh(sx=4.0, sy=0.25, sz=0.5)
            q = proxy_vfx.SceneQuery(slab, fps=24.0, total_duration=1.0)
            base_out = proxy_vfx.op_squash(q, proxy_vfx.VfxParams(start=0.5, duration=0.4, strength=0.0, total_duration=1.0))
            sha_glb = os.path.join(tmp, "c" * 64)
            with open(sha_glb, "wb") as f:
                f.write(base_out.glb_bytes)

            self.assertTrue(proxy_vfx._is_glb_file(sha_glb))
            not_glb = os.path.join(tmp, "d" * 64)
            with open(not_glb, "wb") as f:
                f.write(b"NOT_A_GLB")
            self.assertFalse(proxy_vfx._is_glb_file(not_glb))

            out_glb = os.path.join(tmp, "vfx_out.glb")
            proxy_vfx.generate(
                {
                    "guide": sha_glb,
                    "seconds": 1.0,
                    "seed": 7,
                    "more": {"op": "squash", "start": 0.5, "duration": 0.4, "strength": 0.0},
                },
                out_glb,
                lambda *_: None,
                lambda: False,
            )
            reloaded = proxy_vfx.read_glb_mesh(out_glb)
            xs = [p[0] for p in reloaded.positions]
            x_span = max(xs) - min(xs)
            self.assertGreater(x_span, 3.5, f"expected wide slab x_span ~4.0 from extensionless glTF, got {x_span}")

    def test_4d_scene_graph_as_pixels_lambda_bypass_and_checkpoint_tree(self):
        """Verify 4D Code-as-Pixels primitives:
        1) Unified λ velocity matches exact SDEdit at λ=0 and zero-drift FlowEdit at λ=1.
        2) Kerf `ids` pass synthesizes per-object spatiotemporal λ(t, h, w) fields.
        3) 0-NFE `code_only` bypass preserves crisp graphic pixels bit-identically.
        4) TrajectoryCheckpointTree records x0_hat and forks from reentry_step saving NFE.
        """
        try:
            import numpy as np
            from PIL import Image
        except ImportError:
            self.skipTest("numpy/PIL not installed in this Python")

        # 1) Exact SDEdit ↔ FlowEdit boundary invariants.
        rng = np.random.default_rng(123)
        z_src = rng.standard_normal((1, 4, 2, 8, 8)).astype(np.float32)
        eps = rng.standard_normal((1, 4, 2, 8, 8)).astype(np.float32)
        v_src = rng.standard_normal((1, 4, 2, 8, 8)).astype(np.float32)
        v_tar = rng.standard_normal((1, 4, 2, 8, 8)).astype(np.float32)

        v0 = wan_vace.compute_unified_lambda_velocity(v_tar, v_src, z_src, eps, 0.0)
        self.assertLess(float(np.max(np.abs(v0 - v_tar))), 1e-6)

        # At λ=1 with v_tar == v_src (identical source/target), velocity collapses identically to eps - z_src.
        v1_id = wan_vace.compute_unified_lambda_velocity(v_src, v_src, z_src, eps, 1.0)
        self.assertLess(float(np.max(np.abs(v1_id - (eps - z_src)))), 1e-6)

        # 2) Per-ID spatiotemporal λ(t, h, w) field from Kerf `guide_ids`.
        id_arr = np.zeros((16, 16, 3), dtype=np.uint8)
        id_arr[:, :8] = [224, 64, 64]   # #e04040 character (preserve=0.92)
        id_arr[:, 8:] = [64, 160, 224]  # #40a0e0 edited prop (redraw=0.10)
        ids_frames = [Image.fromarray(id_arr, mode="RGB") for _ in range(4)]
        lam_field = wan_vace.build_id_lambda_field(
            ids_frames,
            "#e04040=0.92,#40a0e0=0.10",
            default_lambda=0.5,
            t_lat=2,
            h_lat=8,
            w_lat=8,
        )
        self.assertEqual(lam_field.shape, (1, 1, 2, 8, 8))
        self.assertAlmostEqual(float(lam_field[0, 0, 0, 4, 1]), 0.92, places=4)
        self.assertAlmostEqual(float(lam_field[0, 0, 0, 4, 6]), 0.10, places=4)

        v_spatial = wan_vace.compute_unified_lambda_velocity(v_tar, v_src, z_src, eps, lam_field)
        # Left half stays near FlowEdit; right half stays near SDEdit.
        v_fe = v_tar - v_src + (eps - z_src)
        err_left_fe = float(np.mean(np.abs(v_spatial[:, :, :, :, :4] - v_fe[:, :, :, :, :4])))
        err_left_sd = float(np.mean(np.abs(v_spatial[:, :, :, :, :4] - v_tar[:, :, :, :, :4])))
        self.assertLess(err_left_fe, err_left_sd * 0.25)
        err_right_sd = float(np.mean(np.abs(v_spatial[:, :, :, :, 4:] - v_tar[:, :, :, :, 4:])))
        err_right_fe = float(np.mean(np.abs(v_spatial[:, :, :, :, 4:] - v_fe[:, :, :, :, 4:])))
        self.assertLess(err_right_sd, err_right_fe * 0.25)

        # 3) 0-NFE exact pixel bypass.
        neural = np.full((2, 16, 16, 3), 0.2, dtype=np.float32)
        draft = np.full((2, 16, 16, 3), 0.9, dtype=np.float32)
        mask = np.zeros((2, 16, 16), dtype=np.float32)
        mask[:, 4:12, 4:12] = 1.0
        comp = wan_vace.apply_code_only_bypass(neural, draft, mask)
        self.assertAlmostEqual(float(comp[0, 8, 8, 0]), 0.9, places=5)
        self.assertAlmostEqual(float(comp[0, 0, 0, 0]), 0.2, places=5)
        pure = wan_vace.apply_code_only_bypass(neural, draft, None)
        self.assertLess(float(np.max(np.abs(pure - draft))), 1e-6)

        # 4) TrajectoryCheckpointTree recording and masked latent fork.
        tree = wan_vace.TrajectoryCheckpointTree(max_branches=4, max_steps_per_branch=4)
        x_t = (1.0 - 0.5) * z_src + 0.5 * eps
        v_true = eps - z_src
        tree.record("shot_a", step_idx=12, sigma=0.5, x_t=x_t, v_t=v_true)
        self.assertEqual(tree.list_steps("shot_a"), [12])
        ckpt = tree.get("shot_a", 15)  # falls back to nearest <= 15 (step 12)
        self.assertIsNotNone(ckpt)
        self.assertLess(float(np.max(np.abs(ckpt["x0_hat"] - z_src))), 1e-5)

        edited = z_src + 2.0
        edit_mask = np.zeros((1, 1, 2, 8, 8), dtype=np.float32)
        edit_mask[:, :, :, :, 4:] = 1.0
        forked_lat, sigma_re, saved = tree.fork_latent("shot_a", 12, edited, eps, mask_lat=edit_mask)
        self.assertEqual(saved, 12)
        self.assertAlmostEqual(sigma_re, 0.5, places=5)
        # Untouched left half equals exact original x_t; edited right half shifted by (1 - sigma) * 2.0 = +1.0.
        self.assertLess(float(np.max(np.abs(forked_lat[:, :, :, :, :4] - x_t[:, :, :, :, :4]))), 1e-5)
        self.assertAlmostEqual(float(np.mean(forked_lat[:, :, :, :, 4:] - x_t[:, :, :, :, 4:])), 1.0, places=5)

        # 5) SPEC & solar_renderer payload wiring.
        for key in ("edit_lambda", "region_lambdas", "checkpoint_steps", "fork_branch", "reentry_step", "code_only"):
            self.assertIn(key, wan_vace.SPEC["more"])
            self.assertIn(key, solar_renderer.SPEC["more"])
        payload = solar_renderer.build_payload(
            {"prompt": "test", "more": {"edit_lambda": 0.75, "region_lambdas": "#e04040=0.9", "code_only": "true"}},
            "/tmp/out.mp4",
        )
        self.assertAlmostEqual(payload["edit_lambda"], 0.75)
        self.assertEqual(payload["region_lambdas"], "#e04040=0.9")
        self.assertTrue(payload["code_only"])

        # 6) HTTP `GET /v1/checkpoints` & `GET /v1/checkpoints/<branch>` endpoint wiring.
        import threading
        import urllib.request
        from kerf_gen import keys as keys_mod, server

        wan_vace._trajectory_tree.record("branch_http", step_idx=8, sigma=0.6, x_t=z_src, v_t=v_true)
        with tempfile.TemporaryDirectory() as tmp:
            token = keys_mod.add(tmp, "ckpt-test")
            httpd = server.make_server(tmp, "127.0.0.1:0", {"wan-vace": wan_vace})
            port = httpd.server_address[1]
            thread = threading.Thread(target=httpd.serve_forever, daemon=True)
            thread.start()
            try:
                req = urllib.request.Request(
                    f"http://127.0.0.1:{port}/v1/checkpoints/branch_http",
                    headers={"Authorization": f"Bearer {token}"},
                )
                with urllib.request.urlopen(req, timeout=10) as resp:
                    self.assertEqual(resp.status, 200)
                    body = json.loads(resp.read().decode("utf-8"))
                self.assertEqual(body["branch"], "branch_http")
                self.assertIn(8, body["models"]["wan-vace"]["steps"])
            finally:
                httpd.shutdown()
                httpd.worker.stopping.set()
                httpd.server_close()

    def test_driveblox_instance_memory_causal_id_routing_and_http_crud(self):
        try:
            import numpy as np
            from PIL import Image
        except ImportError:
            self.skipTest("numpy/PIL not installed in this Python")

        import base64
        import io
        import threading
        import urllib.error
        import urllib.request
        from kerf_gen import keys as keys_mod, server
        from kerf_gen.models import wan_vace

        # 1) Nearest-neighbor ID purity + Wan2.1 causal-VAE alignment + reference-slice lock.
        #    Frame 0 has red on left half; frames 1..4 have blue on left half (hard cut at frame 1).
        f0 = np.zeros((32, 64, 3), dtype=np.uint8)
        f0[:, :32] = (224, 64, 64)   # #e04040
        f0[:, 32:] = (64, 224, 64)   # #40e040
        f1 = np.zeros((32, 64, 3), dtype=np.uint8)
        f1[:, :32] = (64, 64, 224)   # #4040e0
        f1[:, 32:] = (64, 224, 64)
        ids_9 = [Image.fromarray(f0, mode="RGB")] + [Image.fromarray(f1, mode="RGB")] * 8
        lam_field = wan_vace.build_id_lambda_field(
            ids_9,
            "#e04040=0.90,#4040e0=0.25,#904090=0.55",
            default_lambda=0.0,
            t_lat=4,       # 1 ref + 3 video slices (frames 0, 1..4, 5..8)
            h_lat=8,
            w_lat=16,
            num_refs=1,
        )
        # Ref slice 0 is strictly locked at 1.0.
        self.assertTrue(np.allclose(lam_field[0, 0, 0], 1.0))
        # Video slice 0 (index 1) maps to frame 0 (#e04040 -> 0.90 on left half, 0.0 on right half).
        self.assertTrue(np.allclose(lam_field[0, 0, 1, :, :8], 0.90))
        self.assertTrue(np.allclose(lam_field[0, 0, 1, :, 8:], 0.0))
        # Video slice 1 (index 2) maps to frames 1..4 (#4040e0 -> 0.25 on left half) with ZERO edge bleed to #904090!
        self.assertTrue(np.allclose(lam_field[0, 0, 2, :, :8], 0.25))
        self.assertFalse(np.any(np.isclose(lam_field, 0.55)))

        # 2) DriveBlox InstanceMemoryBank: best-view retention + white-flash immunity.
        bank = wan_vace.InstanceMemoryBank(max_banks=4, max_instances_per_bank=8, grid_k=4)
        hero_im = Image.new("RGB", (64, 64), (180, 60, 90))
        small_im = Image.new("RGB", (32, 32), (30, 180, 60))
        flash_im = Image.new("RGB", (96, 96), (252, 252, 252))
        r1 = bank.register("jjk", "yuji", id_rgb=(220, 60, 80), image=hero_im, area_px=1200)
        self.assertTrue(r1["updated"])
        r_small = bank.register("jjk", "yuji", id_rgb=(220, 60, 80), image=small_im, area_px=400)
        self.assertFalse(r_small["updated"])
        r_flash = bank.register("jjk", "yuji", id_rgb=(220, 60, 80), image=flash_im, area_px=9000)
        self.assertFalse(r_flash["updated"])
        self.assertEqual(r_flash.get("rejected"), "flash")
        r_better = bank.register("jjk", "yuji", id_rgb=(220, 60, 80), image=small_im, area_px=2400)
        self.assertTrue(r_better["updated"])

        # 3) Harvest across shot with white flash + route spatially across a hard cut with high compression.
        bank.clear()
        rng = np.random.default_rng(42)
        c_dim, t_vid, h_lat, w_lat = 16, 3, 24, 40
        lat_shot1 = np.zeros((1, c_dim, 1 + t_vid, h_lat, w_lat), dtype=np.float32)
        proto_a = rng.normal(1.5, 0.2, size=(c_dim, 1, 1, 1)).astype(np.float32)
        proto_b = rng.normal(-1.5, 0.2, size=(c_dim, 1, 1, 1)).astype(np.float32)
        lat_shot1[:, :, 1:, 4:20, 4:18] = proto_a
        lat_shot1[:, :, 1:, 4:20, 22:36] = proto_b

        ids_shot1 = []
        rgb_shot1 = []
        for fi in range(9):
            id_a = np.zeros((96, 160, 3), dtype=np.uint8)
            id_a[16:80, 16:72] = (220, 60, 80)   # Instance A on left
            id_a[16:80, 88:144] = (50, 180, 230) # Instance B on right
            ids_shot1.append(Image.fromarray(id_a, mode="RGB"))
            if fi == 4:
                # White flash frame in the middle of the shot (must be skipped!)
                rgb_shot1.append(np.full((96, 160, 3), 252, dtype=np.uint8))
            else:
                rgb = np.zeros((96, 160, 3), dtype=np.uint8)
                rgb[16:80, 16:72] = (200, 90, 110)
                rgb[16:80, 88:144] = (60, 150, 210)
                rgb_shot1.append(rgb)

        hv = bank.harvest_from_frames("cut_bank", ids_shot1, rgb_shot1, latents=lat_shot1, num_refs=1)
        self.assertEqual(hv["harvested"], 2)
        self.assertEqual(hv["skipped_flashes"], 1)

        # Shot 2 after a hard cut: Instance A jumps to right side, Instance B disappears!
        ids_shot2 = []
        for _ in range(17):
            id_b = np.zeros((96, 160, 3), dtype=np.uint8)
            id_b[24:72, 100:148] = (220, 60, 80)  # Instance A moved to right!
            ids_shot2.append(Image.fromarray(id_b, mode="RGB"))
        mem_lat, mem_mask, mstats = bank.route_memory_field(
            "cut_bank", ids_shot2, target_shape=(1, c_dim, 6, h_lat, w_lat), num_refs=1
        )
        self.assertEqual(len(mstats["matched_instances"]), 1)
        # Ref slice untouched; routed right-side region matches stored Instance A prototype!
        self.assertEqual(float(mem_mask[:, :, 0].sum()), 0.0)
        self.assertGreater(float(mem_mask[:, :, 1:, 6:18, 25:37].mean()), 0.95)
        self.assertEqual(float(mem_mask[:, :, 1:, :, :20].sum()), 0.0)
        routed_mean = mem_lat[0, :, 1, 10, 30]
        self.assertLess(float(np.max(np.abs(routed_mean - proto_a[:, 0, 0, 0]))), 1e-4)
        # Compact instance bank (32 tokens) vs 5 * 24 * 40 = 4800 frame KV tokens => 150x compression!
        self.assertGreater(mstats["compression_ratio"], 100.0)

        # 4) Authenticated HTTP CRUD: POST /v1/memory/<bank>, GET, 401 guard, DELETE.
        wan_vace._instance_memory.clear()
        buf = io.BytesIO()
        hero_im.save(buf, format="PNG")
        b64_png = base64.b64encode(buf.getvalue()).decode("ascii")
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with tempfile.TemporaryDirectory() as tmp:
            token = keys_mod.add(tmp, "mem-test")
            httpd = server.make_server(tmp, "127.0.0.1:0", {"wan-vace": wan_vace})
            port = httpd.server_address[1]
            thread = threading.Thread(target=httpd.serve_forever, daemon=True)
            thread.start()
            try:
                base_url = f"http://127.0.0.1:{port}"
                # Unauthenticated DELETE must be refused (401).
                with self.assertRaises(urllib.error.HTTPError) as ctx:
                    opener.open(urllib.request.Request(f"{base_url}/v1/memory/jjk", method="DELETE"), timeout=10)
                self.assertEqual(ctx.exception.code, 401)

                # POST registers instance.
                post_req = urllib.request.Request(
                    f"{base_url}/v1/memory/jjk",
                    data=json.dumps(
                        {"clip_id": "sukuna", "id_rgb": [210, 50, 70], "image_b64": b64_png, "area_px": 1800}
                    ).encode("utf-8"),
                    headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
                    method="POST",
                )
                with opener.open(post_req, timeout=10) as resp:
                    self.assertEqual(resp.status, 201)
                    created = json.loads(resp.read().decode("utf-8"))
                self.assertEqual(created["instance"]["clip_id"], "sukuna")

                # GET lists bank.
                get_req = urllib.request.Request(
                    f"{base_url}/v1/memory/jjk", headers={"Authorization": f"Bearer {token}"}
                )
                with opener.open(get_req, timeout=10) as resp:
                    self.assertEqual(resp.status, 200)
                    listed = json.loads(resp.read().decode("utf-8"))
                self.assertEqual(listed["count"], 1)

                # POST with malformed latent_proto (scalar / NaN) must be refused (400).
                for bad_proto in (1.0, [1.0, 2.0], [[[float("nan")]]]):
                    bad_req = urllib.request.Request(
                        f"{base_url}/v1/memory/jjk",
                        data=json.dumps(
                            {"clip_id": "bad", "id_rgb": [50, 90, 200], "latent_proto": bad_proto}
                        ).encode("utf-8"),
                        headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"},
                        method="POST",
                    )
                    with self.assertRaises(urllib.error.HTTPError) as bad_ctx:
                        opener.open(bad_req, timeout=10)
                    self.assertEqual(bad_ctx.exception.code, 400)

                # Fail-closed white-flash rejection even on brand-new instance, and H.264 RGB jitter clustering.
                bank_local = wan_vace.InstanceMemoryBank()
                white_crop = Image.new("RGB", (32, 32), (254, 254, 254))
                rej = bank_local.register("flash_bank", "new_hero", id_rgb=(200, 60, 80), image=white_crop)
                self.assertEqual(rej.get("rejected"), "flash")
                self.assertIsNone(bank_local.get_bank("flash_bank"))

                clean_rgb = np.full((32, 32, 3), 120, dtype=np.uint8)
                jitter_ids = np.zeros((32, 32, 3), dtype=np.uint8)
                jitter_ids[4:20, 4:16] = [200, 60, 80]
                jitter_ids[4:20, 16:28] = [203, 58, 82]  # H.264 YUV jitter (L_inf = 3 <= 6)
                bank_local.register("jitter_bank", "yuji", id_rgb=(200, 60, 80), image=Image.fromarray(clean_rgb), area_px=100)
                bank_local.harvest_from_frames(
                    "jitter_bank",
                    ids_frames=[Image.fromarray(jitter_ids, mode="RGB")],
                    rgb_frames=[clean_rgb],
                )
                jinfo = bank_local.get_bank("jitter_bank")
                self.assertEqual(jinfo["count"], 1, "H.264 RGB jitter must cluster into existing instance")
                self.assertEqual(jinfo["instances"][0]["clip_id"], "yuji", "harvest must preserve custom clip_id")

                # DELETE removes bank; subsequent GET returns 404.
                del_req = urllib.request.Request(
                    f"{base_url}/v1/memory/jjk",
                    headers={"Authorization": f"Bearer {token}"},
                    method="DELETE",
                )
                with opener.open(del_req, timeout=10) as resp:
                    self.assertEqual(resp.status, 200)
                with self.assertRaises(urllib.error.HTTPError) as ctx2:
                    opener.open(get_req, timeout=10)
                self.assertEqual(ctx2.exception.code, 404)
            finally:
                httpd.shutdown()
                httpd.worker.stopping.set()
                httpd.server_close()
                wan_vace._instance_memory.clear()

    def test_burst_spin_monotonic_and_checkpoint_cpu_offload(self):
        """Burst fragments decelerate monotonically without reversing spin; 4D checkpoints stay on CPU."""
        import struct
        import numpy as np
        import torch

        # 1. Run real `op_burst` over 3.0s and verify fragment rotation never reverses after bounce.
        mesh = proxy_vfx.make_box_mesh()
        q = proxy_vfx.SceneQuery(mesh, fps=24.0, total_duration=3.0)
        out = proxy_vfx.op_burst(q, proxy_vfx.VfxParams(start=0.1, duration=1.5, strength=1.0))
        glb = out.glb_bytes
        json_len = struct.unpack_from("<I", glb, 12)[0]
        gltf = json.loads(glb[20 : 20 + json_len].decode("utf-8"))
        bin_chunk = glb[20 + json_len + 8 :]
        anim = gltf["animations"][0]
        checked_rot_channels = 0
        for ch in anim["channels"]:
            if ch["target"]["path"] != "rotation":
                continue
            acc = gltf["accessors"][anim["samplers"][ch["sampler"]]["output"]]
            bv = gltf["bufferViews"][acc["bufferView"]]
            off = bv.get("byteOffset", 0) + acc.get("byteOffset", 0)
            quats = np.frombuffer(bin_chunk, dtype=np.float32, count=acc["count"] * 4, offset=off).reshape(-1, 4)
            # Compute incremental angular axis-angle step between consecutive frames after burst start.
            steps = []
            for k in range(3, len(quats) - 1):
                q0, q1 = quats[k], quats[k + 1]
                if float(np.dot(q0, q1)) < 0.0:
                    q1 = -q1
                # q_rel = q1 * conj(q0), vector part is sin(theta/2) * axis
                x0, y0, z0, w0 = -q0[0], -q0[1], -q0[2], q0[3]
                x1, y1, z1, w1 = q1[0], q1[1], q1[2], q1[3]
                vx = w1 * x0 + x1 * w0 + y1 * z0 - z1 * y0
                vy = w1 * y0 - x1 * z0 + y1 * w0 + z1 * x0
                vz = w1 * z0 + x1 * y0 - y1 * x0 + z1 * w0
                steps.append(np.array([vx, vy, vz], dtype=np.float64))
            prev_u = None
            for step in steps:
                n = float(np.linalg.norm(step))
                if n > 1e-4:
                    u = step / n
                    if prev_u is not None:
                        self.assertGreater(
                            float(np.dot(prev_u, u)),
                            0.5,
                            "burst fragment angular velocity reversed direction after ground impact",
                        )
                    prev_u = u
            if prev_u is not None:
                checked_rot_channels += 1
        self.assertGreater(checked_rot_channels, 0, "expected animated burst rotation channels")

        # 2. TrajectoryCheckpointTree offloads tensors to CPU and preserves unedited base_x0 on masked fork.
        tree = wan_vace.TrajectoryCheckpointTree()
        base = torch.full((1, 2, 2, 4), 2.0)
        v_zero = torch.zeros_like(base)
        tree.record("branch_0", step_idx=2, sigma=0.5, x_t=base, v_t=v_zero)
        cp = tree.get("branch_0", 2)
        self.assertIsNotNone(cp)
        self.assertEqual(cp["x_t"].device.type, "cpu")
        self.assertEqual(cp["x0_hat"].device.type, "cpu")

        edited = torch.full_like(base, 8.0)
        eps = torch.zeros_like(base)
        mask = torch.zeros_like(base)
        mask[..., :2] = 1.0
        forked = tree.fork_latent("branch_0", 2, edited, eps, mask_lat=mask)
        self.assertIsNotNone(forked)
        latents, sigma_r, steps_saved = forked
        self.assertAlmostEqual(sigma_r, 0.5)
        self.assertEqual(steps_saved, 2)
        # Left half blended with edited (1-0.5)*8 = 4.0, right half preserves base (1-0.5)*2 = 1.0.
        self.assertAlmostEqual(float(latents[..., 0].mean()), 4.0, places=5)
        self.assertAlmostEqual(float(latents[..., 3].mean()), 1.0, places=5)

    def test_long_video_frames_for_kpb_validation_abduct_continuity_and_server_hardening(self):
        """Regression tests for long-video windowing (>5s), KPB validation + aspect cover-crop,
        abduct C0 departure continuity, read_glb_mesh node transforms, solar_renderer forwarding,
        URL-unquoted checkpoint branches, and malformed PUT Content-Length rejection."""
        import http.client
        import struct
        import threading
        import urllib.parse
        import urllib.request
        import numpy as np
        from PIL import Image
        from kerf_gen import keys as keys_mod, server

        # 1. Long videos (>5s) are NOT truncated to 81 frames so multi-window stitching activates.
        self.assertEqual(wan_vace.frames_for(12.0), 193)
        self.assertEqual(wan_vace.frames_for(12.0, max_frames=wan_vace.FRAMES), 81)
        self.assertGreater(len(wan_vace.plan_temporal_windows(wan_vace.frames_for(12.0), 21, 5)), 1)

        # 2. read_kpb_bundle rejects truncated/corrupt byte_len cleanly and cover-crops without stretch.
        with tempfile.TemporaryDirectory() as tmp:
            bad_kpb = os.path.join(tmp, "bad.kpb")
            with open(bad_kpb, "wb") as f:
                f.write(b"KPB1" + struct.pack("<IIIII", 16, 16, 2, 16, 1))
                f.write(bytes([4]) + b"clay" + bytes([3, 1]) + struct.pack("<Q", 10))
                f.write(b"\x00" * 10)
            with self.assertRaises(ValueError):
                wan_vace.read_kpb_bundle(bad_kpb, 16, 16, 2)

            # Square 32x32 bundle with centered 16x16 white box read into 64x32 target must stay square (32x32 or 16px aspect)!
            sq_kpb = os.path.join(tmp, "sq.kpb")
            arr = np.zeros((1, 32, 32, 3), dtype=np.uint8)
            arr[0, 12:20, 12:20] = 255
            raw = arr.tobytes()
            with open(sq_kpb, "wb") as f:
                f.write(b"KPB1" + struct.pack("<IIIII", 32, 32, 1, 16, 1))
                f.write(bytes([4]) + b"clay" + bytes([3, 1]) + struct.pack("<Q", len(raw)))
                f.write(raw)
            cropped = wan_vace.read_kpb_bundle(sq_kpb, 64, 32, 1)["clay"][0]
            self.assertEqual(cropped.size, (64, 32))
            c_arr = np.asarray(cropped, dtype=np.uint8)[..., 0] > 127
            ys, xs = np.nonzero(c_arr)
            # Aspect-preserving cover-crop scales 32x32 -> 64x64 then crops center 64x32, so 8x8 -> 16x16!
            self.assertAlmostEqual((xs.max() - xs.min() + 1) / max(1, (ys.max() - ys.min() + 1)), 1.0, delta=0.15)

        # 3. op_abduct has no discontinuous jump at u = 0.75 even when strength != 1.0.
        mesh = proxy_vfx.make_box_mesh()
        q = proxy_vfx.SceneQuery(mesh, fps=24.0, total_duration=3.0)
        ab = proxy_vfx.op_abduct(q, proxy_vfx.VfxParams(start=0.5, duration=1.5, strength=1.4))
        v_before = proxy_vfx.sample_glb_vertices(ab.glb_bytes, 0.5 + 1.5 * 0.749)[: len(mesh.positions)]
        v_after = proxy_vfx.sample_glb_vertices(ab.glb_bytes, 0.5 + 1.5 * 0.751)[: len(mesh.positions)]
        max_jump = max(abs(a[1] - b[1]) for a, b in zip(v_before, v_after))
        self.assertLess(max_jump, 0.08, f"abduct jumped discontinuously at u=0.75: {max_jump}")

        # 4. read_glb_mesh applies node translation/scale transforms (not raw local vertices).
        import sys
        py_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", "..", "sdk", "python"))
        if py_root not in sys.path:
            sys.path.insert(0, py_root)
        from kerf.glb import Scene3D
        sc = Scene3D()
        sc.box((1.0, 1.0, 1.0), pos=(5.0, 2.0, -3.0), scale=(2.0, 1.0, 1.0))
        loaded_m = proxy_vfx.read_glb_mesh(sc.to_glb_bytes())
        xs = [p[0] for p in loaded_m.positions]
        self.assertAlmostEqual(min(xs), 4.0, places=4)
        self.assertAlmostEqual(max(xs), 6.0, places=4)

        # 5. solar_renderer forwards Wave 4/6/8/12 controls cleanly.
        sp = solar_renderer.build_payload(
            {
                "prompt": "p",
                "more": {
                    "memory_bank": "hero_bank",
                    "memory_strength": 0.45,
                    "bg_preserve": "true",
                    "auto_lighting": "false",
                    "color_lock": "true",
                    "window_frames": 25,
                },
            },
            "/tmp/out.mp4",
        )
        self.assertEqual(sp["memory_bank"], "hero_bank")
        self.assertAlmostEqual(sp["memory_strength"], 0.45)
        self.assertTrue(sp["bg_preserve"])
        self.assertFalse(sp["auto_lighting"])
        self.assertTrue(sp["color_lock"])
        self.assertEqual(sp["window_frames"], 25)

        # 6. Server URL-unquotes checkpoint branches and rejects malformed PUT Content-Length with 400.
        branch_name = "shot 1/v2"
        wan_vace._trajectory_tree.record(branch_name, step_idx=6, sigma=0.4, x_t=np.zeros((1, 2, 2, 2), dtype=np.float32))
        with tempfile.TemporaryDirectory() as tmp:
            token = keys_mod.add(tmp, "hardening-test")
            httpd = server.make_server(tmp, "127.0.0.1:0", {"wan-vace": wan_vace})
            port = httpd.server_address[1]
            thread = threading.Thread(target=httpd.serve_forever, daemon=True)
            thread.start()
            try:
                opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
                enc_branch = urllib.parse.quote(branch_name, safe="")
                req = urllib.request.Request(
                    f"http://127.0.0.1:{port}/v1/checkpoints/{enc_branch}",
                    headers={"Authorization": f"Bearer {token}"},
                )
                with opener.open(req, timeout=10) as resp:
                    self.assertEqual(resp.status, 200)
                    body = json.loads(resp.read().decode("utf-8"))
                self.assertEqual(body["branch"], branch_name)
                self.assertIn(6, body["models"]["wan-vace"]["steps"])

                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
                conn.request(
                    "PUT",
                    f"/v1/files/{'a' * 64}",
                    headers={"Authorization": f"Bearer {token}", "Content-Length": "not-an-int"},
                )
                r_bad = conn.getresponse()
                r_bad.read()
                self.assertEqual(r_bad.status, 400)
                conn.close()
            finally:
                httpd.shutdown()
                httpd.worker.stopping.set()
                httpd.server_close()

    def test_python_sdk_world_project_glb_and_vision_regressions(self):
        """Regression tests for kerf.world, kerf.project, kerf.glb, and kerf.vision fixes."""
        import sys
        import numpy as np
        from PIL import Image

        py_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", "..", "sdk", "python"))
        if py_root not in sys.path:
            sys.path.insert(0, py_root)
        from kerf import Material, Project, Scene3D, World, extract_instance_crop

        # 1. project.py quotes literal parenthesized titles & generates unique IDs across sequences.
        p = Project("multi_seq_test")
        s1 = p.sequence("s1")
        s1.camera()
        s1.mesh()
        s1.title("(hello)", id="t_paren")
        s1.title("(a+b)", id="t_math")
        s2 = p.sequence("s2")
        c2 = s2.camera()
        m2 = s2.mesh()
        self.assertNotEqual(c2.id, "cam")
        self.assertNotEqual(m2.id, "mesh_1")
        ir = p.to_kerf()
        self.assertIn('text="(hello)"', ir)
        self.assertIn('text="(a+b)"', ir)
        # Retired IDs in existing document raise cleanly instead of producing failing scripts.
        with self.assertRaises(ValueError):
            p.to_edit_script(existing_doc="kerf 1\nproject name=\"x\" retired=t_paren\n")

        # 2. glb.py descending-Y lathe emits outward normals & Material supports alphaMode BLEND.
        sc = Scene3D()
        sc.lathe([(0.4, 1.0), (0.4, 0.0)], segments=12, mat=Material(color="#4080ff", alpha=0.5, alpha_mode="BLEND"))
        glb_bytes = sc.to_glb_bytes()
        import struct as _st
        jlen = _st.unpack_from("<I", glb_bytes, 12)[0]
        gltf = json.loads(glb_bytes[20 : 20 + jlen].decode("utf-8"))
        self.assertEqual(gltf["materials"][0]["alphaMode"], "BLEND")
        self.assertAlmostEqual(gltf["materials"][0]["pbrMetallicRoughness"]["baseColorFactor"][3], 0.5, places=4)
        # Verify radial outward normals (dot(pos_xz, normal_xz) > 0) for descending-Y lathe profile.
        bin_chunk = glb_bytes[20 + jlen + 8 :]
        prim = gltf["meshes"][0]["primitives"][0]
        p_acc = gltf["accessors"][prim["attributes"]["POSITION"]]
        n_acc = gltf["accessors"][prim["attributes"]["NORMAL"]]
        p_bv = gltf["bufferViews"][p_acc["bufferView"]]
        n_bv = gltf["bufferViews"][n_acc["bufferView"]]
        pts = np.frombuffer(bin_chunk, dtype=np.float32, count=p_acc["count"] * 3, offset=p_bv["byteOffset"]).reshape(-1, 3)
        nrm = np.frombuffer(bin_chunk, dtype=np.float32, count=n_acc["count"] * 3, offset=n_bv["byteOffset"]).reshape(-1, 3)
        radial_dot = (pts[:, 0] * nrm[:, 0] + pts[:, 2] * nrm[:, 2]).mean()
        self.assertGreater(float(radial_dot), 0.35, f"descending-Y lathe normals flipped inward: {radial_dot}")

        from kerf.project import _find_kerf_bin
        try:
            _find_kerf_bin()
        except FileNotFoundError:
            self.skipTest("no `kerf` binary found: set KERF_BIN or build one with `cargo build -p kerf-cli`")
        # 3. vision.py: extract_instance_crop upscales small crops.
        rgb = np.full((64, 96, 3), (40, 80, 140), dtype=np.uint8)
        fg_m = np.zeros((64, 96), dtype=bool)
        fg_m[20:44, 36:60] = True
        rgb[fg_m] = (210, 60, 40)
        crop = extract_instance_crop(rgb, fg_m, size=128)
        self.assertEqual(crop.size, (128, 128))
        # Center must be red subject (upscaled, not tiny 24px surrounded by black!), border neutral non-black.
        c_arr = np.asarray(crop)
        self.assertGreater(int(c_arr[64, 64, 0]), 150)
        self.assertGreater(int(c_arr[0, 0].sum()), 20)

        # 4. world.py: parent-child relative transform, dry_run no disk mutation, Toric framing.
        with tempfile.TemporaryDirectory() as tmp:
            w = World(size=(320, 180), fps=24.0, duration_s=1.0, out_dir=tmp)
            s_box = Scene3D()
            s_box.box((0.5, 0.5, 0.5))
            parent_o = w.add_scene3d("p_box", s_box, pos=(0.5, 0.0, 2.0))
            child_o = w.add_scene3d("c_box", s_box, pos=(0.8, 0.0, 2.0), parent=parent_o)
            w.frame_object(child_o, framing="medium", headroom=0.12)
            proj_w = w.to_project()
            kerf_w = proj_w.to_kerf()
            self.assertIn("look_at=c_box", kerf_w)
            self.assertIn("framing=medium", kerf_w)
            self.assertIn("frame_x=0", kerf_w)
            self.assertNotIn("screen_x=", kerf_w)
            # Child relative X offset = (0.8 - 0.5) / (320/180) = 0.16875, Z offset = 0 (NOT z=2!).
            c_line = [ln for ln in kerf_w.splitlines() if "c_box" in ln or "z=" in ln]
            c_block = kerf_w.split("clip c_box")[1].split("clip ")[0]
            self.assertIn("parent=p_box", c_block)
            self.assertIn("z=0", c_block)
            # dry_run=True must NOT write, change or remove anything under the world directory.
            def tree(root):
                seen = {}
                for base, dirs, names in os.walk(root):
                    for d in dirs:
                        seen[os.path.relpath(os.path.join(base, d), root)] = None
                    for name in names:
                        path = os.path.join(base, name)
                        with open(path, "rb") as fh:
                            seen[os.path.relpath(path, root)] = (fh.read(), os.stat(path).st_mtime_ns)
                return seen

            before = tree(tmp)
            self.assertEqual(sorted(k for k, v in before.items() if v is not None and not k.endswith(".glb")), [])
            try:
                w.stage_proposal(dry_run=True)
            except Exception:
                pass
            self.assertEqual(tree(tmp), before, "stage_proposal(dry_run=True) must not write any file")

    def test_wan_vace_bg_preserve_default_consistency_and_explicit_false(self):
        """Verify `bg_preserve` tri-state semantics (`"auto"` | `True` | `False`) across
        `SPEC["more"]["bg_preserve"]`, KPB `"picture"` fallback, and `use_bg_preserve`:
        1) Omitting `bg_preserve` and passing `SPEC["more"]["bg_preserve"]` (`"auto"`) behave
           identically on both clean-plate `bg`+`ids` bundles and `picture`+`ids`-only bundles.
        2) Explicit `bg_preserve=False` / `"false"` disables BOTH the `"picture"` fallback and
           `use_bg_preserve` even when clean-plate `"bg"` + `"ids"` are present.
        3) Explicit `bg_preserve=True` / `"true"` enables KPB `"picture"` fallback when no
           clean-plate `"bg"` pass was packed."""
        try:
            import struct
            import numpy as np
            from PIL import Image
        except ImportError:
            self.skipTest("numpy/PIL not installed in this Python")

        from unittest import mock

        self.assertEqual(wan_vace.SPEC["more"]["bg_preserve"], "auto")
        self.assertEqual(wan_vace._parse_bg_preserve_mode({}), "auto")
        self.assertEqual(wan_vace._parse_bg_preserve_mode({"bg_preserve": "auto"}), "auto")
        self.assertEqual(wan_vace._parse_bg_preserve_mode({"bg_preserve": None}), "auto")
        self.assertIs(wan_vace._parse_bg_preserve_mode({"bg_preserve": True}), True)
        self.assertIs(wan_vace._parse_bg_preserve_mode({"bg_preserve": "true"}), True)
        self.assertIs(wan_vace._parse_bg_preserve_mode({"bg_preserve": False}), False)
        self.assertIs(wan_vace._parse_bg_preserve_mode({"bg_preserve": "false"}), False)

        bw, bh, bf = 32, 16, 1
        clay_buf = np.full((bf, bh, bw, 3), 180, dtype=np.uint8)
        depth_buf = np.full((bf, bh, bw), 42000, dtype=np.uint16)
        normals_buf = np.full((bf, bh, bw, 3), [128, 128, 255], dtype=np.uint8)
        ids_buf = np.zeros((bf, bh, bw, 3), dtype=np.uint8)
        ids_buf[:, :, :] = [15, 25, 35]
        ids_buf[:, 4:12, 10:22] = [220, 80, 40]
        bg_buf = np.full((bf, bh, bw, 3), [25, 95, 165], dtype=np.uint8)
        pic_buf = np.full((bf, bh, bw, 3), [200, 60, 40], dtype=np.uint8)

        def write_kpb(path, extra_passes):
            entries = [
                (b"clay", 3, 1, clay_buf.tobytes()),
                (b"depth", 1, 2, depth_buf.tobytes()),
                (b"normals", 3, 1, normals_buf.tobytes()),
                (b"ids", 3, 1, ids_buf.tobytes()),
                *extra_passes,
            ]
            with open(path, "wb") as f:
                f.write(b"KPB1")
                f.write(struct.pack("<IIIII", bw, bh, bf, 16, len(entries)))
                for name_b, ch, bpc, data_b in entries:
                    f.write(bytes([len(name_b)]) + name_b + bytes([ch, bpc]))
                    f.write(struct.pack("<Q", len(data_b)))
                for _, _, _, data_b in entries:
                    f.write(data_b)

        class DummyHandle:
            def remove(self):
                pass

        class DummyTransformer:
            def __init__(self):
                self.config = type("Cfg", (), {"patch_size": (1, 2, 2), "vace_layers": [0, 1]})()
                self.vace_blocks = []

            def register_forward_pre_hook(self, fn, with_kwargs=True):
                return DummyHandle()

        class DummyPipe:
            def __init__(self):
                self.transformer = DummyTransformer()

        with tempfile.TemporaryDirectory() as tmp:
            kpb_bg = os.path.join(tmp, "bundle_bg.kpb")
            kpb_pic = os.path.join(tmp, "bundle_pic.kpb")
            kpb_both = os.path.join(tmp, "bundle_both.kpb")
            write_kpb(kpb_bg, [(b"bg", 3, 1, bg_buf.tobytes())])
            write_kpb(kpb_pic, [(b"picture", 3, 1, pic_buf.tobytes())])
            write_kpb(kpb_both, [(b"bg", 3, 1, bg_buf.tobytes()), (b"picture", 3, 1, pic_buf.tobytes())])

            guide_bg_png = os.path.join(tmp, "guide_bg.png")
            Image.fromarray(bg_buf[0], mode="RGB").save(guide_bg_png, format="PNG")

            captured = []
            lighting_calls = []

            def fake_run_vace_cached(pipe, **kwargs):
                captured.append(kwargs)
                return np.full((kwargs["count"], kwargs["height"], kwargs["width"], 3), 0.5, dtype=np.float32), {
                    "warm_started": False,
                    "decode_mode": kwargs["decode_mode"],
                }

            orig_est_lighting = wan_vace.estimate_scene_lighting_sh

            def spy_est_lighting(bg_frames, *args, **kwargs):
                lighting_calls.append(bg_frames)
                return orig_est_lighting(bg_frames, *args, **kwargs)

            def run_case(bundle_path, more, guides_extra=None):
                captured.clear()
                lighting_calls.clear()
                out_png = os.path.join(tmp, f"out_{len(more)}_{id(more)}.png")
                guides = {"bundle": bundle_path}
                if guides_extra:
                    guides.update(guides_extra)
                wan_vace.generate(
                    {
                        "prompt": "test",
                        "guides": guides,
                        "size": [bw, bh],
                        "seed": 7,
                        "more": {"preview": "true", **more},
                    },
                    out_png,
                    lambda *_: None,
                    lambda: False,
                )
                return captured[-1], wan_vace.last_stats(), list(lighting_calls)

            pipe = DummyPipe()
            with (
                mock.patch.object(wan_vace, "prepare", return_value=pipe),
                mock.patch.object(wan_vace, "_encode_prompt_cached", return_value=("pe", "npe")),
                mock.patch.object(wan_vace, "_run_vace_cached", side_effect=fake_run_vace_cached),
                mock.patch.object(wan_vace, "estimate_scene_lighting_sh", side_effect=spy_est_lighting),
            ):
                # 1. Clean-plate KPB (`bg` + `ids`): omitted == SPEC default `"auto"` == enabled;
                #    explicit `False` / `"false"` disables background preservation cleanly.
                call_omit_bg, stats_omit_bg, _ = run_case(kpb_bg, {})
                call_auto_bg, stats_auto_bg, _ = run_case(kpb_bg, {"bg_preserve": wan_vace.SPEC["more"]["bg_preserve"]})
                self.assertIsNotNone(call_omit_bg["bg_frames"])
                self.assertIsNotNone(call_omit_bg["soft_masks"])
                self.assertTrue(stats_omit_bg["bg_preserve"])
                # `stats["lighting"]` is in the normals pass's camera space, and is read beside
                # Kerf's own `kind=sh` lights, whose `sh_coeffs` are ordered and oriented
                # otherwise: it carries a direction and no `sh_coeffs`.
                self.assertEqual(len(stats_omit_bg["lighting"]["light_dir"]), 3)
                self.assertNotIn("sh_coeffs", stats_omit_bg["lighting"])
                self.assertIsNotNone(call_auto_bg["bg_frames"])
                self.assertIsNotNone(call_auto_bg["soft_masks"])
                self.assertTrue(stats_auto_bg["bg_preserve"])

                for explicit_false in (False, "false", "0"):
                    call_f, stats_f, _ = run_case(kpb_bg, {"bg_preserve": explicit_false})
                    self.assertIsNone(call_f["bg_frames"])
                    self.assertIsNone(call_f["soft_masks"])
                    self.assertFalse(stats_f["bg_preserve"])

                # 2. Composited-only KPB (`picture` + `ids`, no clean-plate `bg`):
                #    omitted and `"auto"` do NOT silently lock `picture`; explicit `False` also
                #    blocks `picture` fallback; explicit `True` / `"true"` opts into `picture`.
                for mode_off in ({}, {"bg_preserve": "auto"}, {"bg_preserve": False}, {"bg_preserve": "false"}):
                    call_p, stats_p, light_p = run_case(kpb_pic, mode_off)
                    self.assertIsNone(call_p["bg_frames"], f"mode {mode_off} must not promote KPB picture")
                    self.assertIsNone(call_p["soft_masks"])
                    self.assertFalse(stats_p["bg_preserve"])
                    self.assertEqual(light_p, [], f"mode {mode_off} must not feed KPB picture into bg_frames")

                for explicit_true in (True, "true"):
                    call_t, stats_t, _ = run_case(kpb_pic, {"bg_preserve": explicit_true})
                    self.assertIsNotNone(call_t["bg_frames"])
                    self.assertIsNotNone(call_t["soft_masks"])
                    self.assertTrue(stats_t["bg_preserve"])
                    px = np.asarray(call_t["bg_frames"][0], dtype=np.uint8)
                    self.assertEqual(tuple(px[0, 0].tolist()), (200, 60, 40))

                # 3. Both `bg` and `picture` present: explicit `bg` wins when enabled, and explicit
                #    `bg_preserve=False` disables both paths cleanly.
                call_both_t, stats_both_t, _ = run_case(kpb_both, {"bg_preserve": True})
                self.assertTrue(stats_both_t["bg_preserve"])
                self.assertEqual(tuple(np.asarray(call_both_t["bg_frames"][0])[0, 0].tolist()), (25, 95, 165))

                call_both_f, stats_both_f, _ = run_case(kpb_both, {"bg_preserve": False})
                self.assertFalse(stats_both_f["bg_preserve"])
                self.assertIsNone(call_both_f["bg_frames"])
                self.assertIsNone(call_both_f["soft_masks"])

                # 4. Separate `guides["bg"]` + `bg_preserve=False` + `auto_lighting=False` skips
                #    reading `guides["bg"]` completely and disables preservation.
                with mock.patch.object(wan_vace, "read_frames", wraps=wan_vace.read_frames) as spy_read:
                    call_g_f, stats_g_f, _ = run_case(
                        kpb_pic,
                        {"bg_preserve": "false", "auto_lighting": "false"},
                        guides_extra={"bg": guide_bg_png},
                    )
                    self.assertFalse(stats_g_f["bg_preserve"])
                    self.assertIsNone(call_g_f["bg_frames"])
                    self.assertEqual(spy_read.call_count, 0)

    def test_projected_epistemic_gating_and_kpb_unpacking_in_wan_vace(self):
        """`wan_vace` unpacks `"projected"` + `"trust"` from KPB1 (or standalone guides) and
        applies $C^1$ Hermite epistemic gating so high-trust projected appearance overrides the
        structural clay guide while unobserved pixels fall back to clay for diffusion inpainting."""
        self.assertIn("guide_projected", wan_vace.SPEC["reads"])
        self.assertIn("projected_weight", wan_vace.SPEC["more"])
        self.assertIn("projected_trust_threshold", wan_vace.SPEC["more"])
        self.assertIn("projected_weight", solar_renderer.SPEC["more"])
        self.assertIn("projected_trust_threshold", solar_renderer.SPEC["more"])
        solar_payload = solar_renderer.build_payload(
            {
                "guide": "clay.mp4",
                "guides": {"projected": "vdtm.png", "trust": "trust.png"},
                "more": {"projected_weight": 0.75, "projected_trust_threshold": 0.2},
            },
            "out.mp4",
        )
        self.assertAlmostEqual(solar_payload["projected_weight"], 0.75)
        self.assertAlmostEqual(solar_payload["projected_trust_threshold"], 0.2)

        try:
            import struct
            import numpy as np
            from PIL import Image
            from unittest import mock
        except ImportError:
            self.skipTest("PIL/numpy not installed in this Python environment")

        # 1. Pure mathematical invariants of `apply_projected_epistemic_gating`.
        f0 = Image.new("RGB", (6, 2), (10, 20, 30))
        clay = Image.new("RGB", (6, 2), (100, 100, 100))
        proj_arr = np.zeros((2, 6, 3), dtype=np.uint8)
        proj_arr[:, 0:2, :] = (240, 40, 20)   # unobserved (trust=0)
        proj_arr[:, 2:4, :] = (200, 200, 200) # midpoint trust
        proj_arr[:, 4:6, :] = (0, 0, 0)       # genuinely black observed surface (trust=255)
        proj = Image.fromarray(proj_arr, mode="RGB")

        trust_arr = np.zeros((2, 6), dtype=np.uint8)
        trust_arr[:, 0:2] = 25   # t ≈ 0.098 <= tau=0.20 -> gate = 0
        trust_arr[:, 2:4] = 153  # t = 0.60 = (0.20 + 1.0)/2 -> u = 0.5 -> Hermite = 0.5
        trust_arr[:, 4:6] = 255  # t = 1.0 -> gate = 1.0
        trust = Image.fromarray(trust_arr, mode="L")

        gated = wan_vace.apply_projected_epistemic_gating(
            [f0, clay],
            [proj, proj],
            trust_frames=[trust, trust],
            keep_first=True,
            trust_threshold=0.20,
            weight=1.0,
        )
        self.assertTrue(np.array_equal(np.asarray(gated[0]), np.asarray(f0)))
        arr = np.asarray(gated[1])
        # Low-trust pixels stay verbatim clay (100, 100, 100).
        self.assertTrue(np.all(arr[:, 0:2, :] == 100), arr[:, 0:2])
        # Midpoint trust blends 50% between clay=100 and proj=200 -> 150.
        self.assertTrue(np.all(np.abs(arr[:, 2:4, :].astype(int) - 150) <= 1), arr[:, 2:4])
        # High-trust genuinely black projected pixel overrides clay -> (0, 0, 0).
        self.assertTrue(np.all(arr[:, 4:6, :] == 0), arr[:, 4:6])

        # Without trust_frames: non-black support fallback keeps black pixels as clay.
        gated_no_trust = wan_vace.apply_projected_epistemic_gating(
            [clay],
            [proj],
            trust_frames=None,
            keep_first=False,
            weight=1.0,
        )
        arr_nt = np.asarray(gated_no_trust[0])
        self.assertTrue(np.all(arr_nt[:, 0:2, :] == (240, 40, 20)), arr_nt[:, 0:2])
        self.assertTrue(np.all(arr_nt[:, 4:6, :] == 100), arr_nt[:, 4:6])

        # 2. Full `wan_vace.generate` integration reading `projected` + `trust` directly from KPB1.
        with tempfile.TemporaryDirectory() as tmp:
            bw, bh, bf = 32, 16, 1
            clay_bytes = np.full((bf, bh, bw, 3), 120, dtype=np.uint8).tobytes()
            proj_kpb = np.zeros((bf, bh, bw, 3), dtype=np.uint8)
            proj_kpb[:, :, :16, :] = (230, 50, 40)   # left: observed red
            proj_kpb[:, :, 16:, :] = (40, 50, 230)   # right: unobserved blue
            trust_kpb = np.zeros((bf, bh, bw, 1), dtype=np.uint8)
            trust_kpb[:, :, :16, :] = 255            # left: trusted
            trust_kpb[:, :, 16:, :] = 0              # right: untrusted

            def pack_kpb(path, entries):
                hdr = bytearray(b"KPB1" + struct.pack("<IIIII", bw, bh, bf, 16, len(entries)))
                body = bytearray()
                for name, ch, bpc, raw in entries:
                    nb = name.encode("utf-8")
                    hdr.append(len(nb))
                    hdr.extend(nb)
                    hdr.extend(bytes([ch, bpc]))
                    hdr.extend(struct.pack("<Q", len(raw)))
                    body.extend(raw)
                with open(path, "wb") as f:
                    f.write(hdr)
                    f.write(body)

            kpb_path = os.path.join(tmp, "proj.kpb")
            pack_kpb(
                kpb_path,
                [
                    ("clay", 3, 1, clay_bytes),
                    ("projected", 3, 1, proj_kpb.tobytes()),
                    ("trust", 1, 1, trust_kpb.tobytes()),
                ],
            )
            decoded = wan_vace.read_kpb_bundle(kpb_path, bw, bh, bf)
            self.assertIn("projected", decoded)
            self.assertIn("trust", decoded)
            self.assertEqual(decoded["projected"][0].mode, "RGB")
            self.assertEqual(decoded["trust"][0].mode, "L")

            class _Cfg:
                patch_size = (1, 2, 2)
                vace_layers = (0,)

            class _Tr:
                config = _Cfg()

                def register_forward_pre_hook(self, fn, with_kwargs=True):
                    class _H:
                        def remove(self):
                            pass

                    return _H()

            class _Pipe:
                transformer = _Tr()

            captured = []

            def fake_run_vace_cached(pipe, **kw):
                captured.append(kw)
                return (
                    np.full((kw["count"], kw["height"], kw["width"], 3), 0.5, dtype=np.float32),
                    {"warm_started": False, "decode_mode": kw["decode_mode"]},
                )

            out_png = os.path.join(tmp, "out.png")
            with (
                mock.patch.object(wan_vace, "prepare", return_value=_Pipe()),
                mock.patch.object(wan_vace, "_encode_prompt_cached", return_value=("pe", "npe")),
                mock.patch.object(wan_vace, "_run_vace_cached", side_effect=fake_run_vace_cached),
            ):
                wan_vace.generate(
                    {
                        "guide": kpb_path,
                        "guides": {"bundle": kpb_path},
                        "prompt": "camera projection test",
                        "size": [bw, bh],
                        "seed": 7,
                        "more": {
                            "preview": "true",
                            "trust_mode": "pixel",
                            "trust_floor": 0.5,
                            "projected_weight": 1.0,
                            "projected_trust_threshold": 0.15,
                        },
                    },
                    out_png,
                    lambda *_: None,
                    lambda: False,
                )
            self.assertEqual(len(captured), 1)
            vid_arr = np.asarray(captured[0]["video"][0], dtype=np.uint8)
            # Left half (trust=255) carries calibrated projected red (230, 50, 40) verbatim.
            self.assertEqual(tuple(vid_arr[4, 4].tolist()), (230, 50, 40))
            # Right half (trust=0) rejected projected blue, stayed clay=120, then pixel trust_floor=0.5
            # blended 127 + 0.5 * (120 - 127) = 123.5 -> 124 (not blue!).
            self.assertLess(int(vid_arr[4, 24, 2]), 135)
            self.assertGreater(int(vid_arr[4, 24, 0]), 115)

            # 3. Clay-less KPB1 (`projected` + `trust` only, string-valued `more`) must fall back
            #    to neutral gray (127) rather than aliasing `projected` or mutating `bundle_passes`.
            kpb_clayless = os.path.join(tmp, "clayless.kpb")
            pack_kpb(
                kpb_clayless,
                [
                    ("projected", 3, 1, proj_kpb.tobytes()),
                    ("trust", 1, 1, trust_kpb.tobytes()),
                ],
            )
            captured.clear()
            with (
                mock.patch.object(wan_vace, "prepare", return_value=_Pipe()),
                mock.patch.object(wan_vace, "_encode_prompt_cached", return_value=("pe", "npe")),
                mock.patch.object(wan_vace, "_run_vace_cached", side_effect=fake_run_vace_cached),
            ):
                wan_vace.generate(
                    {
                        "guide": kpb_clayless,
                        "guides": {"bundle": kpb_clayless},
                        "prompt": "clayless projection test",
                        "size": [bw, bh],
                        "seed": 7,
                        "more": {
                            "preview": "true",
                            "projected_weight": "1.0",
                            "projected_trust_threshold": "0.15",
                        },
                    },
                    out_png,
                    lambda *_: None,
                    lambda: False,
                )
            cl_arr = np.asarray(captured[0]["video"][0], dtype=np.uint8)
            self.assertEqual(tuple(cl_arr[4, 4].tolist()), (230, 50, 40))
            self.assertEqual(tuple(cl_arr[4, 24].tolist()), (127, 127, 127))

            # 4. Edge-case guards: threshold >= 1.0 disables projection, NaN raises ValueError,
            #    occ_list preserves neutral-gray halo outside foreground, and lock_slices locks all
            #    overlap causal VAE slices.
            gated_t1 = wan_vace.apply_projected_epistemic_gating(
                [clay], [proj], trust_frames=[trust], trust_threshold=1.0, weight=1.0
            )
            self.assertTrue(np.array_equal(np.asarray(gated_t1[0]), np.asarray(clay)))
            with self.assertRaises(ValueError):
                wan_vace.apply_projected_epistemic_gating([clay], [proj], weight=float("nan"))
            with self.assertRaises(ValueError):
                wan_vace.apply_projected_epistemic_gating([clay], [proj], trust_threshold=float("nan"))
            occ = np.zeros((2, 6), dtype=bool)
            occ[:, 4:6] = True
            gated_occ = wan_vace.apply_projected_epistemic_gating(
                [clay], [proj], trust_frames=[Image.new("L", (6, 2), 255)], occ_list=[occ]
            )
            occ_arr = np.asarray(gated_occ[0])
            self.assertTrue(np.all(occ_arr[:, 0:4, :] == 100), "outside occ_list must remain untouched")
            self.assertTrue(np.all(occ_arr[:, 4:6, :] == 0), "inside occ_list receives projection")

            _, boundary = wan_vace.build_latent_spatial_grid(
                [Image.new("L", (16, 16), 0)] * 9, 9, 1, 4, 4, 4, keep_first=True, lock_slices=2
            )
            # 1 ref + 2 locked overlap slices = 3 boundary slices pinned True; slice 3 is generated.
            self.assertTrue(bool(boundary[:3].all()))
            self.assertFalse(bool(boundary[3].any()))

            # 5. `solar_renderer.build_payload` rejects NaN/non-numeric options and detects KPB1 in guide.
            with self.assertRaises(RuntimeError):
                solar_renderer.build_payload({"more": {"projected_weight": "nan"}}, "out.mp4")
            with self.assertRaises(RuntimeError):
                solar_renderer.build_payload({"more": {"projected_trust_threshold": "abc"}}, "out.mp4")
            kpb_payload = solar_renderer.build_payload({"guide": kpb_path}, "out.mp4")
            self.assertEqual(kpb_payload["guide_bundle"], kpb_path)
            self.assertIsNone(kpb_payload["guide_clay"])


if __name__ == "__main__":
    unittest.main()
