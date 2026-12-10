"""Backward-compatible alias for `kpy.vision`."""

import sys as _sys
import kpy.vision as _target

_sys.modules[__name__] = _target
