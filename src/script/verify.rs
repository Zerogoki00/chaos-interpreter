use super::{index_file, Frame, Kind};
use crate::vfs::{guest_bytes, Vfs};
use anyhow::{ensure, Context, Result};
use serde_json::json;
use sha2::{Digest, Sha256};

const REFERENCE: &str = include_str!("../../fixtures/native_index.tsv");

pub fn counts(frames: &[Frame]) -> [usize; 7] {
    let mut counts = [0; 7];
    for frame in frames {
        let index = match frame.kind {
            Kind::Chapter => 0,
            Kind::Scene => 1,
            Kind::Cut => 2,
            Kind::Function => 3,
            Kind::Inline => 4,
        };
        counts[index] += 1;
        counts[5] += frame.labels.len();
        counts[6] += frame.skips.len();
    }
    counts
}

fn index_digest(frames: &[Frame]) -> String {
    let rows: Vec<_> = frames
        .iter()
        .map(|f| {
            let formals: Vec<_> = f
                .formals
                .iter()
                .map(|a| (if a.quoted { 1 } else { 2 }, hex::encode(&a.name)))
                .collect();
            let labels: Vec<_> = f
                .labels
                .iter()
                .map(|t| {
                    (
                        t.skip,
                        hex::encode(&t.box_name),
                        hex::encode(&t.text_id),
                        t.start,
                        t.end,
                    )
                })
                .collect();
            json!([
                f.kind as u8,
                hex::encode(&f.name),
                f.body,
                f.begin,
                f.end,
                formals,
                f.skips,
                labels
            ])
        })
        .collect();
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&rows).expect("JSON arrays of strings and integers"))
    )
}

/// Index each reference file as an independent root, as in the x86 capture.
pub fn verify_installation(vfs: &Vfs) -> Result<usize> {
    let mut verified = 0;
    for line in REFERENCE.lines().skip(1) {
        let row: Vec<_> = line.split('\t').collect();
        ensure!(row.len() == 11, "invalid reference row {}", verified + 2);
        let name = row[0];
        let bytes = vfs
            .resolve(&guest_bytes(&format!("nss/{name}"))?)?
            .read_all()?;
        ensure!(
            bytes.len() == row[1].parse::<usize>()?
                && format!("{:x}", Sha256::digest(&bytes)) == row[2],
            "{name}: source differs from native reference"
        );
        let frames = index_file(&bytes, true).with_context(|| format!("indexing {name}"))?;
        let expected: Vec<usize> = row[3..10]
            .iter()
            .map(|n| n.parse())
            .collect::<Result<_, _>>()?;
        let actual = counts(&frames);
        ensure!(
            actual.as_slice() == expected,
            "{name}: got {actual:?}, expected {expected:?}"
        );
        let digest = index_digest(&frames);
        ensure!(
            digest == row[10],
            "{name}: index digest {digest}, expected {}",
            row[10]
        );
        verified += 1;
    }
    Ok(verified)
}
