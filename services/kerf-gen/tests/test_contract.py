"""The Kerf generation API as Kerf writes it (`contract.json`, which kerf-generate-api's
`contract` test writes from its types): this server reads what Kerf sends and answers as Kerf
reads it. A change to either side alone fails one test or the other."""
import json
import os
import re
import tempfile
import unittest

from kerf_gen import jobs as J
from kerf_gen import kpb2, models, posterior_v2, server

with open(os.path.join(os.path.dirname(__file__), "contract.json"), encoding="utf-8") as file:
    CONTRACT = json.load(file)


class ContractTest(unittest.TestCase):
    def test_a_request_kerf_sends_is_one_the_server_takes(self):
        request = CONTRACT["request"]
        store = server.Store(tempfile.mkdtemp())
        named = server.files_of(request)
        self.assertEqual(len(named), 5)
        self.assertIn("no file", server.refuse_request(request, {"fake": models.load("fake")}, store))
        for sha256 in named:
            with open(store.path(sha256), "wb") as file:
                file.write(b"sent")
        self.assertIsNone(server.refuse_request(request, {"fake": models.load("fake")}, store))
        here = server.with_paths(request, store)
        self.assertEqual(sorted(server.files_of(here)), sorted(store.path(sha) for sha in named))

    def test_what_the_server_answers_is_what_kerf_reads(self):
        self.assertEqual(server.api_info(), CONTRACT["info"])
        self.assertEqual(server.created(CONTRACT["created"]["id"]), CONTRACT["created"])
        self.assertEqual(server.refusal(CONTRACT["error"]["error"]), CONTRACT["error"])
        queued, running, done, failed, cancelled = CONTRACT["states"]
        jobs = J.Jobs()
        first = jobs.submit({})
        self.assertEqual(jobs.state(first), queued)
        jobs.take(timeout=0)
        jobs.progress(first, running["progress"], running["line"])
        self.assertEqual(jobs.state(first), running)
        jobs.done(first, done["out"])
        self.assertEqual(jobs.state(first), done)
        second = jobs.submit({})
        jobs.take(timeout=0)
        jobs.failed(second, failed["message"])
        self.assertEqual(jobs.state(second), failed)
        third = jobs.submit({})
        jobs.cancel(third)
        self.assertEqual(jobs.state(third), cancelled)
        preview = CONTRACT["preview"]
        self.assertIsInstance(preview["out"], str)
        self.assertEqual(len(preview["out"]), 64)
        self.assertIsInstance(preview["elapsed_ms"], (int, float))
        self.assertIn("stats", preview)

    def test_each_model_says_what_it_takes_in_the_words_kerf_reads(self):
        said = CONTRACT["models"]["models"][0]
        vocabulary = CONTRACT["reads"]
        reads = set(vocabulary["files"]) | set(vocabulary["others"])
        guide = re.compile(vocabulary["guide"])
        # A guide beside the first is a pass Kerf draws or one of the guides that are none, by
        # the names the models here read them under.
        self.assertEqual(models.GUIDES, vocabulary["guides"])
        reads |= {f"guide_{of}" for of in vocabulary["passes"] + vocabulary["guides"]}
        for name in models.KNOWN:
            listed = server.listing({name: models.load(name)})["models"][0]
            self.assertLessEqual(set(listed), set(said), name)
            for key, value in listed.items():
                kind = (int, float) if isinstance(said[key], (int, float)) else type(said[key])
                self.assertIsInstance(value, kind, f"{name}: {key}")
            for read in listed["reads"]:
                self.assertIn(read, reads, name)
                self.assertTrue(read in vocabulary["files"] + vocabulary["others"] or guide.match(read), read)


with open(os.path.join(os.path.dirname(__file__), "contract_v2.json"), encoding="utf-8") as file:
    CONTRACT_V2 = json.load(file)


class PosteriorV2ContractTest(unittest.TestCase):
    """Posterior v2 as Kerf writes it (`contract_v2.json`): the tensors, the container and the
    messages this server reads and writes are Kerf's, byte for byte."""

    def test_the_catalog_and_the_container_are_kerfs(self):
        said = [
            {key: row[key] for key in ("name", "stream", "dtype", "channels", "required")}
            for row in CONTRACT_V2["catalog"]
        ]
        self.assertEqual(kpb2.CATALOG, said)
        self.assertEqual([list(pair) for pair in kpb2.DTYPES.items()], CONTRACT_V2["dtypes"])
        self.assertEqual([[name, code] for code, name in enumerate(kpb2.CONTINUITY)], CONTRACT_V2["continuity"])
        self.assertEqual(posterior_v2.MODES, CONTRACT_V2["modes"])
        container = CONTRACT_V2["container"]
        self.assertEqual(
            (kpb2.FORMAT_VERSION, kpb2.HEADER_LEN, kpb2.ALIGN),
            (container["format_version"], container["header_len"], container["align"]),
        )
        self.assertEqual({kind: magic.decode() for kind, magic in kpb2.MAGIC.items()}, container["magic"])
        self.assertEqual(posterior_v2.POSTERIOR_VERSION, CONTRACT_V2["posterior"])
        self.assertEqual(posterior_v2.VERSION_HEADER, CONTRACT_V2["version_header"])
        self.assertEqual(posterior_v2.FRAMES_CONTENT_TYPE, CONTRACT_V2["content_types"]["frames"])
        self.assertEqual(posterior_v2.KPB2_CONTENT_TYPE, CONTRACT_V2["content_types"]["kpb2"])
        for value, bits in CONTRACT_V2["f16"]:
            self.assertEqual(kpb2.f16_bits(value), bits, value)

    def test_a_file_kerf_writes_reads_here_and_is_written_again_byte_for_byte(self):
        written = bytes.fromhex(CONTRACT_V2["kpb2_file"])
        container = kpb2.parse(written, "file")
        container.verify_hashes()
        values = CONTRACT_V2["kpb2_file_values"]
        for name in ("depth", "entity_id", "obs_source_frame", "exposure_mask"):
            self.assertEqual(container.values(name), values[name], name)
        for name in ("direct_radiance", "target_rgb"):
            self.assertEqual(container.values(name), [float(v) for v in values[name]], name)
        for entry in container.entries:
            self.assertEqual((container.data_offset + entry["offset"]) % 64, 0, entry["name"])
        self.assertEqual(kpb2.verify_cross_time_holdout(container), values["holdout_report"])
        again = kpb2.encode(
            "file",
            container.manifest,
            [
                {"name": e["name"], "dtype": e["dtype"], "shape": e["shape"], "data": bytes(container.data(e["name"]))}
                for e in container.entries
            ],
        )
        self.assertEqual(again, written)
        # Cut anywhere, or of a later version, it is refused, never misread.
        for length in range(0, len(written), 7):
            with self.assertRaises(kpb2.Kpb2Error):
                kpb2.parse(written[:length], "file")
        later = bytearray(written)
        later[4:8] = (3).to_bytes(4, "little")
        with self.assertRaisesRegex(kpb2.Kpb2Error, "version 3"):
            kpb2.parse(bytes(later), "file")
        changed = bytearray(written)
        changed[container.data_offset + 1] ^= 0x5A
        with self.assertRaisesRegex(kpb2.Kpb2Error, "SHA-256"):
            kpb2.parse(bytes(changed), "file").verify_hashes()

    def test_a_holdout_is_judged_here_as_kerf_judges_it(self):
        for case in CONTRACT_V2["holdout_cases"]:
            with self.subTest(case["name"]):
                container = kpb2.parse(bytes.fromhex(case["file"]), "file")
                if case["verdict"] == "refused":
                    with self.assertRaises(kpb2.Kpb2Error):
                        kpb2.verify_cross_time_holdout(container)
                else:
                    self.assertEqual(kpb2.verify_cross_time_holdout(container), case["verdict"])

    def test_a_number_is_written_here_as_kerf_writes_it(self):
        self.assertEqual(kpb2.canonical(CONTRACT_V2["numbers"]).decode(), CONTRACT_V2["numbers_written"])
        for unsaid in (float("nan"), float("inf"), -float("inf")):
            with self.assertRaises(ValueError):
                kpb2.canonical({"rms": unsaid})
        with self.assertRaises(kpb2.Kpb2Error):
            written = bytearray(kpb2.encode("response", {"elapsed_ms": 1.0}, []))
            at = bytes(written).index(b"1.0")
            written[at:at + 3] = b"NaN"
            kpb2.parse(bytes(written), "response")

    def test_frames_kerf_sends_read_here_with_their_stream_c_deltas(self):
        body = bytes.fromhex(CONTRACT_V2["request_frames"])
        frames = kpb2.split(body, "request")
        self.assertEqual([frame.seq_id for frame in frames], [0, 1, 2])
        self.assertEqual([frame.continuity for frame in frames], ["continuous", "cut", "continuous"])
        whole = None
        for frame, expected in zip(frames, CONTRACT_V2["request_stream_c"]):
            whole = posterior_v2.merge_patch(whole, frame.manifest["stream_c"])
            self.assertEqual(whole, expected)
            self.assertEqual(frame.entry("footage_rgb")["slab"], "3" * 64)
            self.assertIsNone(frame.data("footage_rgb"))
        # Written again here, the frames are the bytes Kerf wrote.
        again = b"".join(
            kpb2.encode(
                "request",
                frame.manifest,
                [
                    {"name": e["name"], "dtype": e["dtype"], "shape": e["shape"],
                     "data": None if "slab" in e else bytes(frame.data(e["name"])), "slab": e.get("slab")}
                    for e in frame.entries
                ],
                seq_id=frame.seq_id,
                continuity=frame.continuity,
            )
            for frame in frames
        )
        self.assertEqual(again, body)
        response = kpb2.parse(bytes.fromhex(CONTRACT_V2["response_frame"]), "response")
        response.verify_hashes()
        self.assertEqual(response.seq_id, 1)
        self.assertEqual(response.values("confidence"), [i / 8 for i in range(8)])

    def test_what_the_server_answers_is_what_kerf_reads(self):
        said = posterior_v2.capabilities(posterior_v2.MODELS)
        kerf = CONTRACT_V2["capabilities"]
        self.assertLessEqual(set(said), set(kerf))
        self.assertEqual(said["tensors"], kerf["tensors"])
        self.assertEqual(said["dtypes"], kerf["dtypes"])
        for model in said["models"]:
            self.assertLessEqual(set(model), set(kerf["models"][0]))
            for key, value in model.items():
                self.assertIsInstance(value, type(kerf["models"][0][key]), key)
            self.assertLessEqual(set(model["modes"]), set(posterior_v2.MODES))
            for name in model["required"] + model["optional"] + model["outputs"]:
                self.assertIn(name, kpb2.SPEC)
        service = posterior_v2.Service(tempfile.mkdtemp())
        asked = CONTRACT_V2["session_open"]
        with self.assertRaisesRegex(posterior_v2.Refused, "PUT /v2/slabs"):
            service.open(asked)
        width, height = asked["paired_refs"][0]["size"]
        for key, dtype, channels in (("ref_rgb", "f16", 3), ("ref_canonical_xyz", "f32", 3)):
            with open(service.slab(asked["paired_refs"][0][key]), "wb") as file:
                file.write(b"\0" * kpb2.byte_length(dtype, [1, height, width, channels]))
        opened = service.open(asked)
        self.assertEqual(set(opened), set(CONTRACT_V2["session_opened"]))
        self.assertEqual(set(service.close(opened["session_id"])), set(CONTRACT_V2["session_closed"]))


if __name__ == "__main__":
    unittest.main()
