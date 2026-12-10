"""Backward-compatible alias for `kpy.kernel`."""

import sys as _sys
import kpy.kernel as _target

_sys.modules[__name__] = _target
