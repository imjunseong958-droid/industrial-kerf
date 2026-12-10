"""Backward-compatible alias for `kpy.project`."""

import sys as _sys
import kpy.project as _target

_sys.modules[__name__] = _target
