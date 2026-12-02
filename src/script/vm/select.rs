use super::super::call::{argument, unquoted};
use super::super::source::closing_brace;
use super::{trivia, Process, Variables};
use crate::script::Frame;
use anyhow::{ensure, Context, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    pub pc: usize,
    pub body: usize,
    pub close: usize,
}

pub(super) struct Case {
    pub name: Vec<u8>,
    pub body: usize,
    pub close: usize,
}

pub(super) fn case(
    bytes: &[u8],
    start: usize,
    frame: &Frame,
    process: &Process,
    locals: &[Vec<u8>],
    variables: &Variables,
) -> Result<Case> {
    let colon = unquoted(bytes, start, b":");
    ensure!(colon < bytes.len(), "missing select case colon");
    let mut value = bytes[start..colon].trim_ascii_end();
    let (name, _) =
        argument(&mut value, true, frame, locals, variables).context("empty select case name")?;
    let body = trivia(bytes, colon + 1);
    ensure!(bytes.get(body) == Some(&b'{'), "expected a braced case");
    let close = closing_brace(bytes, body)?;
    Ok(Case {
        name: process.qualify(name),
        body,
        close,
    })
}

pub(super) fn selection(bytes: &[u8], pc: usize, body: usize) -> Result<Selection> {
    ensure!(bytes.get(body) == Some(&b'{'), "expected a braced select");
    Ok(Selection {
        pc,
        body,
        close: closing_brace(bytes, body)?,
    })
}
