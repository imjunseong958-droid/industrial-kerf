"""Backward-compatible alias for `kpy.posterior`."""

import sys as _sys
import kpy.posterior as _target

_sys.modules[__name__] = _target
