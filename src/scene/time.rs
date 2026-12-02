use std::f64::consts::{FRAC_PI_2, PI};
use std::ops::{BitOr, BitOrAssign};

/// Bitmask selecting which timed action channels to inspect or wait on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActionMask(u16);

impl ActionMask {
    pub const NONE: Self = Self(0);
    pub const MOVE: Self = Self(1 << 0);
    pub const FADE: Self = Self(1 << 1);
    pub const ZOOM: Self = Self(1 << 2);
    pub const ROTATE: Self = Self(1 << 3);
    pub const SHAKE: Self = Self(1 << 4);
    pub const TRANSITION: Self = Self(1 << 5);
    pub const TEXT: Self = Self(1 << 6);
    pub const EFFECT: Self = Self(1 << 7);
    pub const MEDIA: Self = Self(1 << 8);
    pub const ALL: Self = Self(
        Self::MOVE.0
            | Self::FADE.0
            | Self::ZOOM.0
            | Self::ROTATE.0
            | Self::SHAKE.0
            | Self::TRANSITION.0
            | Self::TEXT.0
            | Self::EFFECT.0
            | Self::MEDIA.0,
    );

    pub const fn bits(self) -> u16 {
        self.0
    }

    pub const fn from_bits(bits: u16) -> Self {
        Self(bits & Self::ALL.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    pub fn from_command(command: &[u8]) -> Self {
        match command {
            b"Move" | b"MoveCube" | b"MoveCamera" | b"BezierMove" | b"WaitMove" => Self::MOVE,
            b"Fade" | b"WaitFade" => Self::FADE,
            b"Zoom" | b"WaitZoom" => Self::ZOOM,
            b"Rotate" | b"WaitRotate" => Self::ROTATE,
            b"Shake" | b"WaitShake" => Self::SHAKE,
            b"DrawTransition" => Self::TRANSITION,
            b"WaitText" => Self::TEXT,
            b"DrawEffect" => Self::EFFECT,
            b"WaitAction" | b"WaitPlay" => Self::ALL,
            _ => Self::NONE,
        }
    }
}

impl BitOr for ActionMask {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for ActionMask {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ease {
    Linear,
    Accel(i32),
    Decel(i32),
    AccelAuto,
    DecelAuto,
    AccelDecel,
    DecelAccel,
}

impl Ease {
    pub(crate) fn parse(token: &[u8]) -> Self {
        match token.to_ascii_lowercase().as_slice() {
            b"axl1" => Self::Accel(2),
            b"axl2" => Self::Accel(3),
            b"axl3" => Self::Accel(4),
            b"dxl1" => Self::Decel(2),
            b"dxl2" => Self::Decel(3),
            b"dxl3" => Self::Decel(4),
            b"axlauto" => Self::AccelAuto,
            b"dxlauto" => Self::DecelAuto,
            b"axldxl" => Self::AccelDecel,
            b"dxlaxl" => Self::DecelAccel,
            _ => Self::Linear,
        }
    }
    pub(crate) fn fraction(self, t: f64) -> f64 {
        match self {
            Self::Linear => t,
            Self::Accel(power) => t.powi(power),
            Self::Decel(power) => 1.0 - (1.0 - t).powi(power),
            Self::AccelAuto => 1.0 - (FRAC_PI_2 * t).cos(),
            Self::DecelAuto => (FRAC_PI_2 * t).sin(),
            Self::AccelDecel => (1.0 - (PI * t).cos()) / 2.0,
            Self::DecelAccel => (1.0 - 2.0 * t).acos() / PI,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tween<const N: usize> {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) from: [i32; N],
    pub(crate) to: [i32; N],
    pub(crate) ease: Ease,
}
impl<const N: usize> Tween<N> {
    /// Native Fade (0x43F7B3) and SetVolume (0x460B52) complete immediately when `from == to`.
    pub(crate) fn changing(
        now: u64,
        duration: i32,
        from: [i32; N],
        to: [i32; N],
        ease: Ease,
    ) -> Option<Self> {
        (duration > 0 && from != to).then(|| Self {
            start: now,
            end: now.saturating_add(duration as u64),
            from,
            to,
            ease,
        })
    }

    /// Native Move (0x43E1FA), Zoom (0x43FA04), and DrawTransition (0x44080F) run for `duration`
    /// whenever `duration > 0`, even if `from == to`.
    pub(crate) fn timed(
        now: u64,
        duration: i32,
        from: [i32; N],
        to: [i32; N],
        ease: Ease,
    ) -> Option<Self> {
        (duration > 0).then(|| Self {
            start: now,
            end: now.saturating_add(duration as u64),
            from,
            to,
            ease,
        })
    }
    pub(super) fn finished(now: u64, value: [i32; N]) -> Self {
        Self {
            start: now,
            end: now,
            from: value,
            to: value,
            ease: Ease::Linear,
        }
    }

    pub(super) fn advanced(&self, now: u64) -> bool {
        now > self.start || self.start == self.end
    }
    pub(crate) fn left(&self, now: u64) -> u64 {
        self.end.saturating_sub(now)
    }
    pub(crate) fn duration(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }
    pub(crate) fn value(&self, now: u64) -> [i32; N] {
        if now >= self.end || self.end <= self.start {
            return self.to;
        }
        let progress = self
            .ease
            .fraction(now.saturating_sub(self.start) as f64 / (self.end - self.start) as f64);
        std::array::from_fn(|i| {
            let delta = i64::from(self.to[i]) - i64::from(self.from[i]);
            let distance = (delta.unsigned_abs() as f64 * progress) as i64;
            (i64::from(self.from[i]) + distance * delta.signum()) as i32
        })
    }

    pub(crate) fn value_f64(&self, now: u64) -> [f64; N] {
        if now >= self.end || self.end <= self.start {
            return std::array::from_fn(|i| f64::from(self.to[i]));
        }
        let progress = self
            .ease
            .fraction(now.saturating_sub(self.start) as f64 / (self.end - self.start) as f64);
        std::array::from_fn(|i| {
            let delta = f64::from(self.to[i]) - f64::from(self.from[i]);
            f64::from(self.from[i]) + delta * progress
        })
    }
    pub(crate) fn advance(active: &mut Option<Self>, now: u64) -> Option<[i32; N]> {
        let tween = (*active)?;
        let value = tween.value(now);
        if tween.left(now) == 0 {
            *active = None;
        }
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_eleven_easing_curves_match_native_x86_samples() {
        // Exact native x86 samples at steps 1/4, 2/4, 3/4 with distance 256
        // (`nss_analysis/06_script_syntax.md` table, `0x43ADE0` -> `0x448350..0x448B10`).
        let cases: [(&[u8], Ease, [f64; 3]); 11] = [
            (b"null", Ease::Linear, [64.0, 128.0, 192.0]),
            (b"Axl1", Ease::Accel(2), [16.0, 64.0, 144.0]),
            (b"Axl2", Ease::Accel(3), [4.0, 32.0, 108.0]),
            (b"Axl3", Ease::Accel(4), [1.0, 16.0, 81.0]),
            (b"Dxl1", Ease::Decel(2), [112.0, 192.0, 240.0]),
            (b"Dxl2", Ease::Decel(3), [148.0, 224.0, 252.0]),
            (b"Dxl3", Ease::Decel(4), [175.0, 240.0, 255.0]),
            (
                b"AxlAuto",
                Ease::AccelAuto,
                [19.486_840, 74.980_664, 158.033_041],
            ),
            (
                b"DxlAuto",
                Ease::DecelAuto,
                [97.966_959, 181.019_336, 236.513_160],
            ),
            (
                b"AxlDxl",
                Ease::AccelDecel,
                [37.490_332, 128.0, 218.509_668],
            ),
            (
                b"DxlAxl",
                Ease::DecelAccel,
                [85.333_333, 128.0, 170.666_667],
            ),
        ];

        for (token, expected_variant, expected_samples) in cases {
            let parsed = Ease::parse(token);
            assert_eq!(
                parsed,
                expected_variant,
                "ease token {:?}",
                String::from_utf8_lossy(token)
            );
            assert!((parsed.fraction(0.0) - 0.0).abs() < 1e-12);
            assert!((parsed.fraction(1.0) - 1.0).abs() < 1e-12);
            for (idx, &expected) in expected_samples.iter().enumerate() {
                let t = (idx + 1) as f64 / 4.0;
                let got = parsed.fraction(t) * 256.0;
                assert!(
                    (got - expected).abs() < 1e-5,
                    "ease {expected_variant:?} at t={t}: got {got}, expected {expected}"
                );
            }
        }
        // Unrecognized tokens fall back to Linear (`0x448350`).
        assert_eq!(Ease::parse(b"UnknownCurve"), Ease::Linear);
    }
}
