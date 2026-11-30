use super::{
    decimal,
    time::{Ease, Tween},
    Scene,
};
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
        let duration = decimal(
            args.duration
                .as_deref()
                .context("missing Fade argument 2")?,
        );
        let names = self.selected(&args.target);
        let now = self.now;
        let ease = Ease::parse(args.ease.as_deref().unwrap_or_default());
        let mut targets = self
            .nodes_mut()
            .filter(|n| n.drawable() && names.contains(&n.name))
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
        for node in targets {
            let level = if relative.is_some() {
                value.wrapping_add(i32::from(node.opacity) * 1000 / 255)
            } else {
                value
            };
            let opacity = level.clamp(0, 1000) * 255 / 1000;
            node.fade = Tween::new(now, duration, [i32::from(node.opacity)], [opacity], ease);
            if node.fade.is_none() {
                node.opacity = opacity as u8;
            }
        }
        Ok(())
    }
}
