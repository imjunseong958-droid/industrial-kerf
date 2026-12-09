"""`kerf-gen key add` makes an API key; `kerf-gen serve` serves the Kerf generation API, and
Posterior v2 under `/v2` with its reference render model;
`kerf-gen verify-vfx` runs the 4-setting mechanical verification harness on a 3D VFX operator."""
import argparse
import json
import os
import sys

from . import keys, models, server, vfx_verify
from .models import proxy_vfx


def main(argv):
    parser = argparse.ArgumentParser(
        prog="kerf-gen",
        description="Kerf's generation server: the Kerf generation API, version 1, in front of models on this machine, and Posterior v2 with its reference render model.",
    )
    commands = parser.add_subparsers(dest="command", required=True)

    key = commands.add_parser("key", help="the API keys the server takes")
    key_commands = key.add_subparsers(dest="key_command", required=True)
    add = key_commands.add_parser("add", help="make a key and print it, once")
    add.add_argument("--data", required=True, help="the server's data folder")
    add.add_argument("--name", default="key", help="what the key is for, to tell it from others")

    serve = commands.add_parser("serve", help="serve the API")
    serve.add_argument("--data", required=True, help="the server's data folder: its keys and files")
    serve.add_argument(
        "--listen", default="127.0.0.1:8190", help="host:port to listen at; port 0 is any free one"
    )
    serve.add_argument(
        "--model",
        action="append",
        required=True,
        help=f"a model to serve, one of {', '.join(sorted(models.KNOWN))}; given again for more",
    )

    verify = commands.add_parser(
        "verify-vfx",
        help="verify a parametric 3D VFX operator across 4 settings (default, shifted START, STRENGTH=0.5, both)",
    )
    verify.add_argument(
        "--op",
        choices=sorted(proxy_vfx.OPERATORS),
        required=True,
        help="registered parametric VFX operator to verify",
    )
    verify.add_argument("--mesh", help="optional input .glb subject mesh (defaults to subdivided unit box)")
    verify.add_argument("--start", type=float, default=0.5, help="base VFX onset in seconds")
    verify.add_argument("--delta", type=float, default=0.5, help="onset shift in seconds for shift-equivariance check")
    verify.add_argument("--duration", type=float, default=1.5, help="VFX duration in seconds")
    verify.add_argument("--total", type=float, default=3.0, help="total shot length in seconds")
    verify.add_argument("--fps", type=float, default=24.0, help="frames per second")
    verify.add_argument("--pieces", type=int, default=8, help="fragment count (used by burst)")
    verify.add_argument("--seed", type=int, default=7, help="deterministic RNG seed")
    verify.add_argument("--json", action="store_true", dest="as_json", help="print full JSON report")

    said = parser.parse_args(argv)
    if said.command == "key":
        print(keys.add(said.data, said.name))
        return 0

    if said.command == "verify-vfx":
        mesh = proxy_vfx.read_glb_mesh(said.mesh) if said.mesh else None
        report = vfx_verify.verify_operator(
            said.op,
            mesh=mesh,
            start=said.start,
            delta=said.delta,
            duration=said.duration,
            fps=said.fps,
            total_duration=said.total,
            pieces=said.pieces,
            seed=said.seed,
        )
        if said.as_json:
            print(json.dumps(report, indent=2))
        else:
            status = "PASS" if report["passed"] else "FAIL"
            m = report["metrics"]
            print(
                f"[{status}] {report['operator']} | "
                f"shift={m['observed_shift_full']}/{m['expected_shift_frames']}f | "
                f"strength_diff={m['strength_max_vertex_diff']} | "
                f"regimes={m['regime_transition']}"
            )
            for reason in report["reasons"]:
                print(f"  - {reason}", file=sys.stderr)
        return 0 if report["passed"] else 1

    served = {name: models.load(name) for name in said.model}
    if not len(keys.Keys(said.data)):
        print(
            f"{said.data} has no API key yet: `kerf-gen key add --data {said.data}` makes one",
            file=sys.stderr,
        )
        return 2
    os.makedirs(said.data, exist_ok=True)
    # A model that cannot load says so now, not at its first request.
    for model in served.values():
        if hasattr(model, "prepare"):
            model.prepare()
    httpd = server.make_server(said.data, said.listen, served)
    host, port = httpd.server_address[:2]
    # The first line says where it listens, which a program that started it reads.
    print(f"listening on http://{host}:{port}", flush=True)
    try:
        httpd.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        httpd.worker.stopping.set()
        httpd.server_close()
    return 0
