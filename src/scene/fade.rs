use super::{
    decimal,
    time::{Ease, Tween},
    Node, Scene, SceneScope,
};
use anyhow::{Context, Result};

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

impl Scene {
    #[cfg(test)]
    pub(crate) fn fade(&mut self, scope: SceneScope<'_>, args: &FadeArgs) -> Result<()> {
        self.fade_with_vars(scope, args, &|_| None)
    }

    pub(crate) fn fade_with_vars(
        &mut self,
        scope: SceneScope<'_>,
        args: &FadeArgs,
        resolve_var: &dyn Fn(&[u8]) -> Option<f64>,
    ) -> Result<()> {
        if args.target.is_empty() {
            return Ok(());
        }
        let duration = decimal(
            args.duration
                .as_deref()
                .context("missing Fade argument 2")?,
        );
        let ids: Vec<_> = self
            .selected_recursive(scope.manager, &args.target)
            .into_iter()
            .filter(|&id| self.node(id).is_some_and(Node::drawable))
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let now = self.action_now;
        let ease = Ease::parse(args.ease.as_deref().unwrap_or_default());
        let token = args.opacity.as_deref().context("missing Fade argument 3")?;
        let relative = token.strip_prefix(b"@");
        let value = match relative {
            Some(rest) if matches!(rest.first(), Some(b'$' | b'#')) => {
                let Some(v) = resolve_var(rest) else {
                    return Ok(());
                };
                v as i32
            }
            Some(rest) => decimal(rest),
            None => decimal(token),
        };
        for id in ids {
            let node = self.node_mut(id).unwrap();
            let level = if relative.is_some() {
                value.wrapping_add(i32::from(node.opacity) * 1000 / 255)
            } else {
                value
            };
            let opacity = level.clamp(0, 1000) * 255 / 1000;
            node.fade = Tween::changing(now, duration, [i32::from(node.opacity)], [opacity], ease);
            if node.fade.is_none() {
                node.opacity = opacity as u8;
            }
        }
        Ok(())
    }
}
