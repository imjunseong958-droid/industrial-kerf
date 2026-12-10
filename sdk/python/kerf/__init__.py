"""Backward-compatible `kerf` alias for `kpy` (the canonical Kerf Python SDK).

All new scripts should use `import kpy` / `from kpy import ...`. Existing scripts
importing `kerf` or `kerf.<submodule>` continue to resolve to the exact same `kpy`
modules, classes, and exceptions.
"""

from kpy import *  # noqa: F401, F403
from kpy import (  # noqa: F401
    __all__,
    __version__,
    _kernel_catalog,
    contract,
    glb,
    kernel,
    posterior,
    project,
    solve,
    vision,
    world,
)
