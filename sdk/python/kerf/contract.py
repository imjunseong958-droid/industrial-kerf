"""Backward-compatible alias for `kpy.contract`."""

import sys as _sys
import kpy.contract as _target

_sys.modules[__name__] = _target
