"""Backward-compatible alias for `kpy.solve`."""

import sys as _sys
import kpy.solve as _target

_sys.modules[__name__] = _target
