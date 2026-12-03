use super::super::call::argument;
use super::super::source::{closing_brace, space, width};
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
    // Native `0x4657B0`: accepts quoted or unquoted case targets (including `@alias` and variable
    // references), with an optional `:` separator before the `{ ... }` body.
    let (mut value, after_token) = if bytes.get(start) == Some(&b'"') {
        let mut p = start + 1;
        while p < bytes.len() && bytes[p] != b'"' {
            p += width(bytes, p);
        }
        ensure!(p < bytes.len(), "unterminated select case string");
        (&bytes[start..=p], p + 1)
    } else {
        let mut p = start;
        while p < bytes.len() && !matches!(bytes[p], b':' | b';' | b'{') && !space(bytes, p) {
            p += width(bytes, p);
        }
        (&bytes[start..p], p)
    };
    let (name, _) =
        argument(&mut value, true, frame, locals, variables).context("empty select case name")?;
    let mut cursor = trivia(bytes, after_token);
    if bytes.get(cursor) == Some(&b':') {
        cursor = trivia(bytes, cursor + 1);
    }
    ensure!(bytes.get(cursor) == Some(&b'{'), "expected a braced case");
    let close = closing_brace(bytes, cursor)?;
    Ok(Case {
        name: process.qualify(name),
        body: cursor,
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
