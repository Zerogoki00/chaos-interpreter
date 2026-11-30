use std::f64::consts::{FRAC_PI_2, PI};

#[derive(Clone, Copy, Debug)]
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
    fn fraction(self, t: f64) -> f64 {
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

#[derive(Clone, Copy, Debug)]
pub(crate) struct Tween<const N: usize> {
    start: u64,
    end: u64,
    from: [i32; N],
    to: [i32; N],
    ease: Ease,
}
impl<const N: usize> Tween<N> {
    pub(crate) fn new(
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
    pub(crate) fn value(&self, now: u64) -> [i32; N] {
        if now >= self.end {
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
    pub(crate) fn advance(active: &mut Option<Self>, now: u64) -> Option<[i32; N]> {
        let tween = (*active)?;
        let value = tween.value(now);
        if tween.left(now) == 0 {
            *active = None;
        }
        Some(value)
    }
}
