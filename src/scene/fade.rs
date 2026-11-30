use super::{decimal, exact_target, integer_token, matches_target, Scene};
use anyhow::{ensure, Context, Result};

/// Bound Fade operands. Only the target uses the NSS string reader.
#[derive(Debug, PartialEq)]
pub struct FadeArgs {
    pub target: Vec<u8>,
    pub duration: Option<Vec<u8>>,
    pub opacity: Option<Vec<u8>>,
    pub ease: Option<Vec<u8>>,
    pub wait: Option<Vec<u8>>,
}

impl FadeArgs {
    pub fn parameters(&self) -> [Option<&[u8]>; 4] {
        [
            self.duration.as_deref(),
            self.opacity.as_deref(),
            self.ease.as_deref(),
            self.wait.as_deref(),
        ]
    }
}

impl Scene<'_> {
    pub(crate) fn fade(&mut self, args: &FadeArgs) -> Result<()> {
        if args.target.is_empty() {
            return Ok(());
        }
        exact_target(&args.target)?;
        let duration = decimal(
            args.duration
                .as_deref()
                .context("missing Fade argument 2")?,
        );
        let wait = args.wait.as_deref().unwrap_or_default();
        // A numeric nonzero wait enters the native wait routine even at zero duration.
        let needs_wait = (wait.eq_ignore_ascii_case(b"true") && duration != 0)
            || integer_token(wait).is_some_and(|n| n != 0);
        ensure!(!needs_wait, "Fade wait is pending");

        let mut targets = self
            .rectangles
            .iter_mut()
            .filter(|rect| matches_target(&rect.name, rect.alias.as_deref(), &args.target))
            .peekable();
        if targets.peek().is_none() {
            return Ok(());
        }
        let token = args.opacity.as_deref().context("missing Fade argument 3")?;
        let relative = token.strip_prefix(b"@");
        ensure!(
            !matches!(relative.and_then(|s| s.first()), Some(b'$' | b'#')),
            "relative Fade variable lookup is pending"
        );
        let value = decimal(relative.unwrap_or(token));
        for rect in targets {
            let level = if relative.is_some() {
                // The native callback starts each offset from the stored sprite byte.
                value.wrapping_add(i32::from(rect.opacity) * 1000 / 255)
            } else {
                value
            };
            let opacity = (level.clamp(0, 1000) * 255 / 1000) as u8;
            ensure!(
                duration == 0 || rect.opacity == opacity,
                "timed Fade is pending"
            );
            rect.opacity = opacity;
        }
        Ok(())
    }
}
