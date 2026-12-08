"""The server as a client speaks to it: what it refuses, and a request stopped while it runs."""
import hashlib
import http.client
import json
import os
import subprocess
import tempfile
import threading
import time
import unittest

from kerf_gen import keys, models, server

with open(os.path.join(os.path.dirname(__file__), "contract.json"), encoding="utf-8") as file:
    CONTRACT = json.load(file)


class ServerTest(unittest.TestCase):
    def setUp(self):
        self.data = tempfile.mkdtemp()
        self.key = keys.add(self.data, "test")
        self.httpd = server.make_server(self.data, "127.0.0.1:0", {"fake": models.load("fake")})
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()
        self.port = self.httpd.server_address[1]

    def tearDown(self):
        self.httpd.shutdown()
        self.httpd.worker.stopping.set()
        self.httpd.server_close()

    def ask(self, method, path, body=None, key=None):
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        headers = {"Authorization": f"Bearer {self.key if key is None else key}"}
        if isinstance(body, (dict, list)):
            body = json.dumps(body).encode()
        connection.request(method, path, body=body, headers=headers)
        response = connection.getresponse()
        data = response.read()
        connection.close()
        return response.status, (json.loads(data) if data else None)

    def request(self, **more):
        return {
            "kerf-request": 1,
            "model": "fake",
            "prompt": "a test",
            "guide": None,
            "guides": {},
            "first": None,
            "last": None,
            "references": [],
            "seconds": None,
            "size": None,
            "seed": None,
            "signals": [],
            "moves": [],
            "more": {},
            "out": "out.mp4",
            **more,
        }

    def test_nothing_is_answered_without_a_key_it_took(self):
        for key in ["", "kg_not-a-key-of-its"]:
            status, said = self.ask("GET", "/v1/models", key=key)
            self.assertEqual(status, 401)
            self.assertIn("API key", said["error"])
        self.assertEqual(self.ask("GET", "/v1/models")[0], 200)
        # Which version of the API it speaks is asked first, with the key.
        self.assertEqual(self.ask("GET", "/v1"), (200, server.api_info()))
        # One made while it runs is taken at once.
        later = keys.add(self.data, "later")
        self.assertEqual(self.ask("GET", "/v1/models", key=later)[0], 200)

    def test_every_path_kerf_asks_is_one_it_answers(self):
        # A path it does not have answers 404, which at `/v1` Kerf reads as an older server.
        status, said = self.ask("GET", "/v1/nothing")
        self.assertEqual(status, 404)
        no_such_path = said["error"]
        for asked in CONTRACT["paths"]:
            status, said = self.ask(asked["method"], asked["path"], body={} if asked["method"] == "POST" else None)
            self.assertNotEqual(status, 404, asked)
        # One that names what is not here may answer 404, of that and not of the path.
        for asked in CONTRACT["paths_named"]:
            status, said = self.ask(asked["method"], asked["path"], body={} if asked["method"] == "POST" else None)
            self.assertNotEqual((said or {}).get("error"), no_such_path, asked)

    def test_a_file_is_kept_only_as_the_sha256_it_was_sent_to(self):
        data = b"a guide"
        sha256 = hashlib.sha256(data).hexdigest()
        self.assertEqual(self.ask("HEAD", f"/v1/files/{sha256}")[0], 404)
        wrong = hashlib.sha256(b"another").hexdigest()
        self.assertEqual(self.ask("PUT", f"/v1/files/{wrong}", data)[0], 400)
        self.assertEqual(self.ask("HEAD", f"/v1/files/{wrong}")[0], 404)
        self.assertEqual(self.ask("PUT", f"/v1/files/{sha256}", data)[0], 201)
        self.assertEqual(self.ask("HEAD", f"/v1/files/{sha256}")[0], 200)
        # A request may name only a file it has been sent.
        unsent = hashlib.sha256(b"never sent").hexdigest()
        status, said = self.ask("POST", "/v1/generations", self.request(guide=unsent))
        self.assertEqual(status, 400)
        self.assertIn("has been sent", said["error"])
        status, _ = self.ask("POST", "/v1/generations", self.request(guide=sha256))
        self.assertEqual(status, 201)
        for bad_out in (".", "..", ".\n", "..\n", "out.mp4\n", "a" * 201 + ".mp4"):
            status, said = self.ask("POST", "/v1/generations", self.request(out=bad_out))
            self.assertEqual(status, 400, f"expected 400 for out={bad_out!r}")
            self.assertIn("`out`", said["error"])

    def test_a_still_preview_of_a_still_guide_answers_a_picture(self):
        folder = tempfile.mkdtemp()
        guide = os.path.join(folder, "guide.png")
        subprocess.run(
            ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi",
             "-i", "testsrc2=size=320x192:rate=1", "-frames:v", "1", guide],
            check=True,
        )
        with open(guide, "rb") as file:
            data = file.read()
        sha256 = hashlib.sha256(data).hexdigest()
        self.assertEqual(self.ask("PUT", f"/v1/files/{sha256}", data)[0], 201)
        status, said = self.ask(
            "POST", "/v1/preview", self.request(guide=sha256, out="still.png", more={"preview": "true"})
        )
        self.assertEqual(status, 200, said)
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        connection.request("GET", f"/v1/files/{said['out']}", headers={"Authorization": f"Bearer {self.key}"})
        made = connection.getresponse().read()
        connection.close()
        self.assertEqual(made[1:4], b"PNG")

    def test_a_request_stopped_while_it_runs_ends_cancelled_and_stays_so(self):
        status, created = self.ask("POST", "/v1/generations", self.request(more={"hold": "30"}))
        self.assertEqual(status, 201)
        path = f"/v1/generations/{created['id']}"
        ends = time.monotonic() + 10
        while self.ask("GET", path)[1]["state"] != "running":
            self.assertLess(time.monotonic(), ends)
            time.sleep(0.02)
        self.ask("POST", f"{path}/cancel")
        while self.ask("GET", path)[1]["state"] == "running":
            self.assertLess(time.monotonic(), ends)
            time.sleep(0.02)
        self.assertEqual(self.ask("GET", path)[1], {"state": "cancelled"})
        # Asked again, it is as it was.
        self.assertEqual(self.ask("POST", f"{path}/cancel")[1], {"state": "cancelled"})

    def test_prompt_json_sidecar_is_preserved_in_store_and_returned_on_job_and_preview(self):
        class PlainModel:
            SPEC = {
                "about": "writes only out, no sidecar",
                "size": [64, 64],
                "rate": 16.0,
                "seconds": 1.0,
                "reads": [],
                "more": {},
            }

            @staticmethod
            def generate(request, out, report, stopped):
                with open(out, "wb") as f:
                    f.write(b"plain-output-bytes")

        with tempfile.TemporaryDirectory() as tmp:
            token = keys.add(tmp, "sidecar-test")
            httpd = server.make_server(
                tmp,
                "127.0.0.1:0",
                {"proxy-vfx": models.load("proxy-vfx"), "plain": PlainModel},
            )
            port = httpd.server_address[1]
            thread = threading.Thread(target=httpd.serve_forever, daemon=True)
            thread.start()

            def call(method, path, body=None, parse_json=True):
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
                headers = {"Authorization": f"Bearer {token}"}
                if isinstance(body, (dict, list)):
                    body = json.dumps(body).encode("utf-8")
                conn.request(method, path, body=body, headers=headers)
                resp = conn.getresponse()
                raw = resp.read()
                conn.close()
                if not parse_json:
                    return resp.status, raw
                return resp.status, (json.loads(raw) if raw else None)

            try:
                # 1. Batch job (`POST /v1/generations`) with `proxy-vfx` emits `{out}.prompt.json`.
                status, created = call(
                    "POST",
                    "/v1/generations",
                    self.request(
                        model="proxy-vfx",
                        prompt="abduct the crate",
                        seconds=2.0,
                        seed=11,
                        out="abduct.glb",
                        more={"op": "abduct", "start": 0.4, "duration": 1.2, "strength": 1.0},
                    ),
                )
                self.assertEqual(status, 201)
                job_id = created["id"]
                job_path = f"/v1/generations/{job_id}"

                deadline = time.monotonic() + 15
                state = None
                while time.monotonic() < deadline:
                    status, state = call("GET", job_path)
                    self.assertEqual(status, 200)
                    if state["state"] in ("done", "failed", "cancelled"):
                        break
                    time.sleep(0.02)

                self.assertEqual(state["state"], "done")
                self.assertIn("out", state)
                self.assertIn("prompt_id", state)
                self.assertIn("prompt_meta", state)

                # Work directory was cleaned up, yet both primary output and sidecar persist in Store.
                work_dir = os.path.join(tmp, "work", job_id)
                deadline_rm = time.monotonic() + 5
                while os.path.exists(work_dir) and time.monotonic() < deadline_rm:
                    time.sleep(0.01)
                self.assertFalse(os.path.exists(work_dir))

                status, glb_bytes = call("GET", f"/v1/files/{state['out']}", parse_json=False)
                self.assertEqual(status, 200)
                self.assertEqual(glb_bytes[:4], b"glTF")

                self.assertEqual(call("HEAD", f"/v1/files/{state['prompt_id']}", parse_json=False)[0], 200)
                status, sidecar_bytes = call("GET", f"/v1/files/{state['prompt_id']}", parse_json=False)
                self.assertEqual(status, 200)
                self.assertEqual(hashlib.sha256(sidecar_bytes).hexdigest(), state["prompt_id"])
                sidecar_json = json.loads(sidecar_bytes.decode("utf-8"))
                self.assertEqual(sidecar_json, state["prompt_meta"])
                self.assertEqual(sidecar_json["operator"], "abduct")
                self.assertEqual(sidecar_json["regime"]["name"], "full_abduction")
                self.assertIn("abduct", sidecar_json["prompt"].lower())

                # Terminal immutability: cancel after completion returns the identical DONE payload.
                status, after_cancel = call("POST", f"{job_path}/cancel")
                self.assertEqual(status, 200)
                self.assertEqual(after_cancel, state)

                # 2. Synchronous preview (`POST /v1/preview`) also preserves the `.prompt.json` sidecar.
                status, preview = call(
                    "POST",
                    "/v1/preview",
                    self.request(
                        model="proxy-vfx",
                        prompt="abduct preview",
                        seconds=2.0,
                        seed=12,
                        out="preview.glb",
                        more={"op": "abduct", "start": 0.4, "duration": 1.2, "strength": 0.5},
                    ),
                )
                self.assertEqual(status, 200)
                self.assertIn("prompt_id", preview)
                self.assertIn("prompt_meta", preview)
                self.assertEqual(preview["prompt_meta"]["regime"]["name"], "abort_and_release")
                status, prev_sidecar = call("GET", f"/v1/files/{preview['prompt_id']}", parse_json=False)
                self.assertEqual(status, 200)
                self.assertEqual(json.loads(prev_sidecar.decode("utf-8")), preview["prompt_meta"])

                # 3. Models without a `.prompt.json` sidecar keep exact backwards-compatible DONE shape.
                status, plain_created = call(
                    "POST",
                    "/v1/generations",
                    self.request(model="plain", out="plain.bin"),
                )
                self.assertEqual(status, 201)
                plain_path = f"/v1/generations/{plain_created['id']}"
                deadline = time.monotonic() + 10
                plain_state = None
                while time.monotonic() < deadline:
                    _, plain_state = call("GET", plain_path)
                    if plain_state["state"] in ("done", "failed", "cancelled"):
                        break
                    time.sleep(0.02)
                self.assertEqual(set(plain_state.keys()), {"state", "out"})
                self.assertEqual(plain_state["state"], "done")
            finally:
                httpd.shutdown()
                httpd.worker.stopping.set()
                httpd.server_close()


if __name__ == "__main__":
    unittest.main()
