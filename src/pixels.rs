use anyhow::{bail, ensure, Result};
use chaos_interpreter::render::{BlendMode, SpritePixel, Vulkan};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::io::Read;

const CAPTURE: &[u8] = include_bytes!("../fixtures/sprite_pixels.u32le.gz");
const COUNT: usize = 9072;
const EXPECTED_SHA: &str = "b884483ef7fb853d16b1a55e2084b691bd72d6acf2908d6535aff7cff645ed02";

pub struct NativePixels {
    pixels: Vec<SpritePixel>,
    expected: Vec<u32>,
}

impl NativePixels {
    pub fn load() -> Result<Self> {
        let mut bytes = Vec::new();
        GzDecoder::new(CAPTURE).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() == COUNT * 32,
            "unexpected native pixel fixture size"
        );
        let mut pixels = Vec::with_capacity(COUNT);
        let mut expected = Vec::with_capacity(COUNT);
        let mut digest = Sha256::new();
        for row in bytes.as_chunks::<32>().0 {
            let word = |i: usize| u32::from_le_bytes(row[i * 4..i * 4 + 4].try_into().unwrap());
            let mode = match word(0) {
                0x101 => BlendMode::Normal,
                2 => BlendMode::Add,
                3 => BlendMode::Subtract,
                n => bail!("unknown blend mode {n:#x} in native fixture"),
            };
            pixels.push(SpritePixel {
                mode,
                opacity: word(1).try_into()?,
                has_alpha: word(2) != 0,
                source: word(3),
                neighbor: (word(5) != 0).then(|| word(4)),
                destination: word(6),
            });
            expected.push(word(7));
            digest.update(&row[28..]);
        }
        ensure!(
            format!("{:x}", digest.finalize()) == EXPECTED_SHA,
            "unexpected native pixel results digest"
        );
        Ok(Self { pixels, expected })
    }

    fn compare(&self, backend: &str, results: impl Iterator<Item = u32>) -> Result<usize> {
        let mut count = 0;
        for (index, result) in results.enumerate() {
            let expected = self.expected[index];
            ensure!(
                result == expected,
                "{backend} record {index}: {:?} produced {result:08x}, expected {expected:08x}",
                self.pixels[index]
            );
            count += 1;
        }
        ensure!(
            count == self.expected.len(),
            "{backend} returned {count} pixels"
        );
        Ok(count)
    }

    pub fn check_cpu(&self) -> Result<usize> {
        self.compare("CPU", self.pixels.iter().map(|&p| p.blend()))
    }

    pub fn check_vulkan(&self, gpu: &mut Vulkan) -> Result<usize> {
        let mut out: Vec<_> = self.expected.iter().map(|&v| !v).collect();
        gpu.blend(&self.pixels, &mut out)?;
        self.compare("Vulkan", out.into_iter())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_matches_x86() -> Result<()> {
        assert_eq!(NativePixels::load()?.check_cpu()?, COUNT);
        Ok(())
    }

    #[test]
    #[ignore = "requires a Vulkan 1.1 compute device"]
    fn vulkan_matches_x86_and_can_reuse_the_pipeline() -> Result<()> {
        let capture = NativePixels::load()?;
        let mut gpu = Vulkan::new()?;
        assert_eq!(capture.check_vulkan(&mut gpu)?, COUNT);
        let mut last = [!capture.expected[COUNT - 1]];
        gpu.blend(&capture.pixels[COUNT - 1..], &mut last)?;
        assert_eq!(last, [capture.expected[COUNT - 1]]);
        Ok(())
    }
}
