"""Backward-compatible alias for `kpy._kernel_catalog`."""

import sys as _sys
import kpy._kernel_catalog as _target

_sys.modules[__name__] = _target
