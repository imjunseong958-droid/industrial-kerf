//! Forward-mode automatic differentiation (`Dual64`, `Jet64<K>`) and the [`SimScalar`] ring trait.
//!
//! Physics rollouts (`kerf-sim`) and differentiable 4D solvers run generically over `S: SimScalar`:
//! - `S = f64` executes bit-for-bit identical zero-overhead primal arithmetic.
//! - `S = Dual64` propagates a single directional derivative `(val, der)`.
//! - `S = Jet64<K>` propagates `K` exact partial derivatives `(val, [d/dx_0, ..., d/dx_{K-1}])`
//!   in a single forward pass (e.g., `Jet64<3>` replaces 6 finite-difference rollouts with 1 exact
//!   AD pass when solving 3-DOF launch velocities).

use std::ops::{Add, Div, Mul, Neg, Sub};

/// The ordered scalar ring over which deterministic physics substeps and 4D kinematic kernels run.
///
/// Running with `f64` gives exact primal determinism; running with [`Dual64`] or [`Jet64`]
/// computes exact forward-mode derivatives through the same code path without duplicating physics.
pub trait SimScalar:
    Copy
    + Add<Output = Self>
    + Sub<Output = Self>
    + Mul<Output = Self>
    + Div<Output = Self>
    + Neg<Output = Self>
{
    const ZERO: Self;
    const ONE: Self;

    fn from_f64(v: f64) -> Self;
    fn val(self) -> f64;
    fn scale_f64(self, s: f64) -> Self;
    fn sqrt(self) -> Self;
    fn sin_cos(self) -> (Self, Self);
    fn atan2(self, x: Self) -> Self;
    fn exp(self) -> Self;
    fn abs(self) -> Self;
    fn clamp_scalar(self, lo: Self, hi: Self) -> Self;
    /// `max(self, other)` with strict primal tie-breaking (`> other`) so inactive clamping
    /// produces zero tangent.
    fn max_f64(self, other: f64) -> Self;
    /// Non-negative clamp (`>= 0.0`) preserving the right-hand derivative at `0.0` (used for
    /// non-negative physical parameters such as damping).
    fn max_nonneg(self) -> Self;
}

impl SimScalar for f64 {
    const ZERO: Self = 0.0;
    const ONE: Self = 1.0;

    #[inline]
    fn from_f64(v: f64) -> Self {
        v
    }

    #[inline]
    fn val(self) -> f64 {
        self
    }

    #[inline]
    fn scale_f64(self, s: f64) -> Self {
        self * s
    }

    #[inline]
    fn sqrt(self) -> Self {
        f64::sqrt(self)
    }

    #[inline]
    fn sin_cos(self) -> (Self, Self) {
        f64::sin_cos(self)
    }

    #[inline]
    fn atan2(self, x: Self) -> Self {
        f64::atan2(self, x)
    }

    #[inline]
    fn exp(self) -> Self {
        f64::exp(self)
    }

    #[inline]
    fn abs(self) -> Self {
        f64::abs(self)
    }

    #[inline]
    fn clamp_scalar(self, lo: Self, hi: Self) -> Self {
        f64::clamp(self, lo, hi)
    }

    #[inline]
    fn max_f64(self, other: f64) -> Self {
        f64::max(self, other)
    }

    #[inline]
    fn max_nonneg(self) -> Self {
        f64::max(self, 0.0)
    }
}

/// First-order scalar dual number $a + b\varepsilon$ ($\varepsilon^2 = 0$).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Dual64 {
    pub val: f64,
    pub der: f64,
}

impl Dual64 {
    pub const ZERO: Self = Self { val: 0.0, der: 0.0 };
    pub const ONE: Self = Self { val: 1.0, der: 0.0 };

    #[inline]
    pub const fn new(val: f64, der: f64) -> Self {
        Self { val, der }
    }

    #[inline]
    pub const fn constant(val: f64) -> Self {
        Self { val, der: 0.0 }
    }

    #[inline]
    pub const fn variable(val: f64) -> Self {
        Self { val, der: 1.0 }
    }
}

impl Add for Dual64 {
    type Output = Self;
    #[inline]
    fn add(self, rhs: Self) -> Self {
        Self {
            val: self.val + rhs.val,
            der: self.der + rhs.der,
        }
    }
}

impl Sub for Dual64 {
    type Output = Self;
    #[inline]
    fn sub(self, rhs: Self) -> Self {
        Self {
            val: self.val - rhs.val,
            der: self.der - rhs.der,
        }
    }
}

impl Mul for Dual64 {
    type Output = Self;
    #[inline]
    fn mul(self, rhs: Self) -> Self {
        Self {
            val: self.val * rhs.val,
            der: self.der * rhs.val + self.val * rhs.der,
        }
    }
}

impl Div for Dual64 {
    type Output = Self;
    #[inline]
    fn div(self, rhs: Self) -> Self {
        let q = self.val / rhs.val;
        Self {
            val: q,
            der: (self.der - q * rhs.der) / rhs.val,
        }
    }
}

impl Neg for Dual64 {
    type Output = Self;
    #[inline]
    fn neg(self) -> Self {
        Self {
            val: -self.val,
            der: -self.der,
        }
    }
}

impl SimScalar for Dual64 {
    const ZERO: Self = Self::ZERO;
    const ONE: Self = Self::ONE;

    #[inline]
    fn from_f64(v: f64) -> Self {
        Self::constant(v)
    }

    #[inline]
    fn val(self) -> f64 {
        self.val
    }

    #[inline]
    fn scale_f64(self, s: f64) -> Self {
        Self {
            val: self.val * s,
            der: self.der * s,
        }
    }

    #[inline]
    fn sqrt(self) -> Self {
        let r = self.val.sqrt();
        let der = if r > 0.0 {
            self.der / (2.0 * r)
        } else if r.is_nan() {
            f64::NAN
        } else {
            0.0
        };
        Self { val: r, der }
    }

    #[inline]
    fn sin_cos(self) -> (Self, Self) {
        let (s, c) = self.val.sin_cos();
        (
            Self {
                val: s,
                der: c * self.der,
            },
            Self {
                val: c,
                der: -s * self.der,
            },
        )
    }

    #[inline]
    fn atan2(self, x: Self) -> Self {
        let val = self.val.atan2(x.val);
        let r2 = x.val * x.val + self.val * self.val;
        let der = if r2 > 0.0 {
            (x.val * self.der - self.val * x.der) / r2
        } else {
            0.0
        };
        Self { val, der }
    }

    #[inline]
    fn exp(self) -> Self {
        let e = self.val.exp();
        Self {
            val: e,
            der: e * self.der,
        }
    }

    #[inline]
    fn abs(self) -> Self {
        if self.val.is_nan() {
            Self {
                val: f64::NAN,
                der: f64::NAN,
            }
        } else if self.val > 0.0 {
            self
        } else if self.val < 0.0 {
            -self
        } else {
            Self { val: 0.0, der: 0.0 }
        }
    }

    #[inline]
    fn clamp_scalar(self, lo: Self, hi: Self) -> Self {
        if self.val < lo.val {
            lo
        } else if self.val > hi.val {
            hi
        } else {
            self
        }
    }

    #[inline]
    fn max_f64(self, other: f64) -> Self {
        if self.val > other {
            self
        } else {
            Self::constant(other)
        }
    }

    #[inline]
    fn max_nonneg(self) -> Self {
        if self.val > 0.0 {
            self
        } else if self.val == 0.0 {
            Self {
                val: 0.0,
                der: self.der,
            }
        } else {
            Self::ZERO
        }
    }
}

/// First-order multi-variable forward-mode jet carrying `val` and `K` partial derivatives `grad`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Jet64<const K: usize> {
    pub val: f64,
    pub grad: [f64; K],
}

impl<const K: usize> Default for Jet64<K> {
    fn default() -> Self {
        Self::ZERO
    }
}

impl<const K: usize> Jet64<K> {
    pub const ZERO: Self = Self {
        val: 0.0,
        grad: [0.0; K],
    };
    pub const ONE: Self = Self {
        val: 1.0,
        grad: [0.0; K],
    };

    #[inline]
    pub const fn new(val: f64, grad: [f64; K]) -> Self {
        Self { val, grad }
    }

    #[inline]
    pub const fn constant(val: f64) -> Self {
        Self {
            val,
            grad: [0.0; K],
        }
    }

    /// Seed the `axis`-th independent variable (with `grad[axis] = 1.0`, others `0.0`).
    /// If `axis >= K`, returns a constant with zero gradient.
    #[inline]
    pub const fn variable(val: f64, axis: usize) -> Self {
        let mut grad = [0.0; K];
        if axis < K {
            grad[axis] = 1.0;
        }
        Self { val, grad }
    }
}

impl<const K: usize> Add for Jet64<K> {
    type Output = Self;
    #[inline]
    fn add(self, rhs: Self) -> Self {
        let mut grad = [0.0; K];
        let mut i = 0;
        while i < K {
            grad[i] = self.grad[i] + rhs.grad[i];
            i += 1;
        }
        Self {
            val: self.val + rhs.val,
            grad,
        }
    }
}

impl<const K: usize> Sub for Jet64<K> {
    type Output = Self;
    #[inline]
    fn sub(self, rhs: Self) -> Self {
        let mut grad = [0.0; K];
        let mut i = 0;
        while i < K {
            grad[i] = self.grad[i] - rhs.grad[i];
            i += 1;
        }
        Self {
            val: self.val - rhs.val,
            grad,
        }
    }
}

impl<const K: usize> Mul for Jet64<K> {
    type Output = Self;
    #[inline]
    fn mul(self, rhs: Self) -> Self {
        let mut grad = [0.0; K];
        let mut i = 0;
        while i < K {
            grad[i] = self.grad[i] * rhs.val + self.val * rhs.grad[i];
            i += 1;
        }
        Self {
            val: self.val * rhs.val,
            grad,
        }
    }
}

impl<const K: usize> Div for Jet64<K> {
    type Output = Self;
    #[inline]
    fn div(self, rhs: Self) -> Self {
        let q = self.val / rhs.val;
        let mut grad = [0.0; K];
        let mut i = 0;
        while i < K {
            grad[i] = (self.grad[i] - q * rhs.grad[i]) / rhs.val;
            i += 1;
        }
        Self { val: q, grad }
    }
}

impl<const K: usize> Neg for Jet64<K> {
    type Output = Self;
    #[inline]
    fn neg(self) -> Self {
        let mut grad = [0.0; K];
        let mut i = 0;
        while i < K {
            grad[i] = -self.grad[i];
            i += 1;
        }
        Self {
            val: -self.val,
            grad,
        }
    }
}

impl<const K: usize> SimScalar for Jet64<K> {
    const ZERO: Self = Self::ZERO;
    const ONE: Self = Self::ONE;

    #[inline]
    fn from_f64(v: f64) -> Self {
        Self::constant(v)
    }

    #[inline]
    fn val(self) -> f64 {
        self.val
    }

    #[inline]
    fn scale_f64(self, s: f64) -> Self {
        let mut grad = [0.0; K];
        let mut i = 0;
        while i < K {
            grad[i] = self.grad[i] * s;
            i += 1;
        }
        Self {
            val: self.val * s,
            grad,
        }
    }

    #[inline]
    fn sqrt(self) -> Self {
        let r = self.val.sqrt();
        let mut grad = [0.0; K];
        if r > 0.0 {
            let inv = 0.5 / r;
            let mut i = 0;
            while i < K {
                grad[i] = self.grad[i] * inv;
                i += 1;
            }
        } else if r.is_nan() {
            grad = [f64::NAN; K];
        }
        Self { val: r, grad }
    }

    #[inline]
    fn sin_cos(self) -> (Self, Self) {
        let (s, c) = self.val.sin_cos();
        let mut sin_g = [0.0; K];
        let mut cos_g = [0.0; K];
        let mut i = 0;
        while i < K {
            sin_g[i] = c * self.grad[i];
            cos_g[i] = -s * self.grad[i];
            i += 1;
        }
        (
            Self {
                val: s,
                grad: sin_g,
            },
            Self {
                val: c,
                grad: cos_g,
            },
        )
    }

    #[inline]
    fn atan2(self, x: Self) -> Self {
        let val = self.val.atan2(x.val);
        let r2 = x.val * x.val + self.val * self.val;
        let mut grad = [0.0; K];
        if r2 > 0.0 {
            let inv = 1.0 / r2;
            let mut i = 0;
            while i < K {
                grad[i] = (x.val * self.grad[i] - self.val * x.grad[i]) * inv;
                i += 1;
            }
        }
        Self { val, grad }
    }

    #[inline]
    fn exp(self) -> Self {
        let e = self.val.exp();
        let mut grad = [0.0; K];
        let mut i = 0;
        while i < K {
            grad[i] = e * self.grad[i];
            i += 1;
        }
        Self { val: e, grad }
    }

    #[inline]
    fn abs(self) -> Self {
        if self.val.is_nan() {
            Self {
                val: f64::NAN,
                grad: [f64::NAN; K],
            }
        } else if self.val > 0.0 {
            self
        } else if self.val < 0.0 {
            -self
        } else {
            Self::ZERO
        }
    }

    #[inline]
    fn clamp_scalar(self, lo: Self, hi: Self) -> Self {
        if self.val < lo.val {
            lo
        } else if self.val > hi.val {
            hi
        } else {
            self
        }
    }

    #[inline]
    fn max_f64(self, other: f64) -> Self {
        if self.val > other {
            self
        } else {
            Self::constant(other)
        }
    }

    #[inline]
    fn max_nonneg(self) -> Self {
        if self.val > 0.0 {
            self
        } else if self.val == 0.0 {
            Self {
                val: 0.0,
                grad: self.grad,
            }
        } else {
            Self::ZERO
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn composite<S: SimScalar>(x: S, y: S, z: S) -> S {
        let (sx, cx) = x.sin_cos();
        let r = (x * x + y * y + S::from_f64(0.5)).sqrt();
        let ang = y.atan2(x + S::from_f64(2.5));
        (sx * r + cx * ang) / (z.exp() + S::ONE)
    }

    proptest::proptest! {
        #[test]
        fn jet64_matches_central_differences(
            x in -1.5f64..1.5,
            y in -1.5f64..1.5,
            z in -1.5f64..1.5,
        ) {
            let jx = Jet64::<3>::variable(x, 0);
            let jy = Jet64::<3>::variable(y, 1);
            let jz = Jet64::<3>::variable(z, 2);
            let out = composite(jx, jy, jz);
            let primal = composite(x, y, z);
            proptest::prop_assert!((out.val - primal).abs() < 1e-14);

            let eps = 1e-6;
            let fd = [
                (composite(x + eps, y, z) - composite(x - eps, y, z)) / (2.0 * eps),
                (composite(x, y + eps, z) - composite(x, y - eps, z)) / (2.0 * eps),
                (composite(x, y, z + eps) - composite(x, y, z - eps)) / (2.0 * eps),
            ];
            for k in 0..3 {
                let err = (out.grad[k] - fd[k]).abs();
                let tol = 1e-6 * (1.0 + fd[k].abs());
                proptest::prop_assert!(err < tol, "axis {k}: ad={} fd={} err={err}", out.grad[k], fd[k]);
            }

            // Dual64 along x must match Jet64 axis 0 to machine epsilon.
            let d = composite(Dual64::variable(x), Dual64::constant(y), Dual64::constant(z));
            proptest::prop_assert!((d.val - out.val).abs() < 1e-14);
            proptest::prop_assert!((d.der - out.grad[0]).abs() < 1e-14);
        }
    }

    #[test]
    fn non_smooth_tie_breaking_matches_physics_contract() {
        let z = Jet64::<2>::variable(0.0, 0);
        // max_f64 uses strict `>` so at 0.0 tangent is zero.
        assert_eq!(z.max_f64(0.0).grad, [0.0, 0.0]);
        // max_nonneg uses `>=` so at 0.0 right-hand derivative is preserved.
        assert_eq!(z.max_nonneg().grad, [1.0, 0.0]);
        // sqrt(0) and abs(0) remain finite with zero tangent.
        assert_eq!(z.sqrt().grad, [0.0, 0.0]);
        assert_eq!(z.abs().grad, [0.0, 0.0]);
        assert_eq!(z.atan2(Jet64::ZERO).grad, [0.0, 0.0]);
    }
}
