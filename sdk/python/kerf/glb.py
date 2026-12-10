"""Backward-compatible alias for `kpy.glb`."""

import sys as _sys
import kpy.glb as _target

_sys.modules[__name__] = _target
