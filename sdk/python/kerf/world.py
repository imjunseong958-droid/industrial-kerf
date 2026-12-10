"""Backward-compatible alias for `kpy.world`."""

import sys as _sys
import kpy.world as _target

_sys.modules[__name__] = _target
