use super::source::width;
use crate::vfs::display_bytes;
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::{HashMap, HashSet},
    fmt,
};

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Number(f64),
    Text(Vec<u8>),
}

impl Value {
    pub(super) fn number(&self) -> Result<f64> {
        match self {
            Self::Number(n) => Ok(*n),
            Self::Text(_) => bail!("numeric operand required"),
        }
    }

    pub(super) fn token(&self) -> Vec<u8> {
        match self {
            Self::Text(s) => s.clone(),
            Self::Number(n) => (*n as i32).to_string().into_bytes(),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(n) => write!(f, "{n}"),
            Self::Text(s) => write!(f, "{:?}", display_bytes(s)),
        }
    }
}

#[derive(Default)]
pub struct Variables {
    common: HashMap<Vec<u8>, Value>,
    scenario: HashMap<Vec<u8>, Value>,
}

pub(super) fn variable(name: &[u8]) -> bool {
    matches!(name.first(), Some(b'$' | b'#'))
}

impl Variables {
    pub(super) fn check_formal_slots(&self, formals: &[super::Formal]) -> Result<()> {
        let new: HashSet<_> = formals
            .iter()
            .map(|f| f.name.as_slice())
            .filter(|name| variable(name) && self.get(name).is_none())
            .collect();
        let common = new.iter().filter(|name| name[0] == b'#').count();
        ensure!(
            self.common.len() + common <= 2048 && self.scenario.len() + new.len() - common <= 2048,
            "NSS variable table full"
        );
        Ok(())
    }

    pub fn get(&self, name: &[u8]) -> Option<&Value> {
        match name.first()? {
            b'#' => self.common.get(name),
            b'$' => self.scenario.get(name),
            _ => None,
        }
    }

    pub(super) fn set(&mut self, name: &[u8], value: Value) -> Result<()> {
        let table = match name.first() {
            Some(b'#') => &mut self.common,
            Some(b'$') => &mut self.scenario,
            _ => bail!("invalid variable {:?}", display_bytes(name)),
        };
        ensure!(
            table.len() < 2048 || table.contains_key(name),
            "NSS variable table full"
        );
        table.insert(name.to_vec(), value);
        Ok(())
    }
}

/// Evaluate a whitespace-stripped expression without changing the source buffer.
pub(super) fn evaluate(bytes: &[u8], vars: &Variables) -> Result<Value> {
    let mut parser = Parser { rest: bytes, vars };
    let result = parser.logical()?;
    ensure!(
        parser.rest.is_empty(),
        "unsupported expression suffix {:?}",
        display_bytes(parser.rest)
    );
    Ok(result)
}

struct Parser<'a> {
    rest: &'a [u8],
    vars: &'a Variables,
}

impl Parser<'_> {
    fn eat(&mut self, token: &[u8]) -> bool {
        if let Some(rest) = self.rest.strip_prefix(token) {
            self.rest = rest;
            true
        } else {
            false
        }
    }

    fn logical(&mut self) -> Result<Value> {
        let mut value = self.arithmetic()?;
        while self.rest.starts_with(b"&&") || self.rest.starts_with(b"||") {
            let and = self.rest[0] == b'&';
            self.rest = &self.rest[2..];
            let right = self.arithmetic()?.number()? != 0.0;
            let left = value.number()? as i32 != 0;
            value = boolean(if and { left && right } else { left || right });
        }
        Ok(value)
    }

    fn arithmetic(&mut self) -> Result<Value> {
        let mut left = self.atom()?;
        loop {
            // Comparisons recurse on the right. Arithmetic takes one atom and folds left.
            let comparison = [b"==" as &[u8], b"!=", b"<=", b">=", b"<", b">"]
                .into_iter()
                .find(|op| self.eat(op));
            if let Some(op) = comparison {
                let right = self.arithmetic()?;
                let answer = match op {
                    b"==" | b"!=" => {
                        let equal = match (&left, &right) {
                            (Value::Number(a), Value::Number(b)) => (*a as i32) == (*b as i32),
                            _ => left == right,
                        };
                        equal == (op == b"==")
                    }
                    _ => {
                        let (a, b) = (left.number()? as i32, right.number()? as i32);
                        match op {
                            b"<=" => a <= b,
                            b">=" => a >= b,
                            b"<" => a < b,
                            _ => a > b,
                        }
                    }
                };
                left = boolean(answer);
                continue;
            }
            let Some((&op, rest)) = self.rest.split_first() else {
                break;
            };
            if !matches!(op, b'+' | b'-' | b'*' | b'/' | b'%') {
                break;
            }
            self.rest = rest;
            let right = self.atom()?;
            if op == b'+' && (matches!(left, Value::Text(_)) || matches!(right, Value::Text(_))) {
                let mut text = left.token();
                text.extend(right.token());
                left = Value::Text(text);
            } else {
                let (a, b) = (left.number()?, right.number()?);
                left = Value::Number(match op {
                    b'+' => a + b,
                    b'-' => a - b,
                    b'*' => a * b,
                    b'/' if b != 0.0 => a / b,
                    b'%' => (a as i32)
                        .checked_rem(b as i32)
                        .context("invalid integer remainder")? as f64,
                    _ => bail!("division by zero in bootstrap VM"),
                });
            }
        }
        Ok(left)
    }

    fn atom(&mut self) -> Result<Value> {
        if self.eat(b"(") {
            let value = self.logical()?;
            ensure!(self.eat(b")"), "unclosed expression parenthesis");
            return Ok(value);
        }
        if self.eat(b"!") {
            return Ok(boolean(self.atom()?.number()? == 0.0));
        }
        if self.eat(b"-") {
            return Ok(Value::Number(-self.atom()?.number()?));
        }
        if self.eat(b"+") {
            return self.atom();
        }
        if self.eat(b"\"") {
            let mut p = 0;
            let mut backslash = false;
            while p < self.rest.len() && (self.rest[p] != b'"' || backslash) {
                backslash = self.rest[p] == b'\\';
                p += width(self.rest, p);
            }
            ensure!(p < self.rest.len(), "unclosed quoted operand");
            let text = &self.rest[..p];
            self.rest = &self.rest[p + 1..];
            return Ok(self
                .vars
                .get(text)
                .cloned()
                .unwrap_or_else(|| Value::Text(text.into())));
        }
        let mut p = 0;
        while p < self.rest.len() && !b"()+-*/%=<>&|!,\"".contains(&self.rest[p]) {
            p += width(self.rest, p);
        }
        ensure!(p > 0, "missing expression operand");
        let token = &self.rest[..p];
        self.rest = &self.rest[p..];
        if variable(token) {
            Ok(self.vars.get(token).cloned().unwrap_or(Value::Number(0.0)))
        } else if token.eq_ignore_ascii_case(b"true") || token.eq_ignore_ascii_case(b"false") {
            Ok(boolean(token.eq_ignore_ascii_case(b"true")))
        } else {
            let n = std::str::from_utf8(token)
                .ok()
                .filter(|_| token.iter().all(|b| b.is_ascii_digit() || *b == b'.'))
                .and_then(|s| s.parse().ok())
                .with_context(|| format!("unsupported operand {:?}", display_bytes(token)))?;
            Ok(Value::Number(n))
        }
    }
}

fn boolean(b: bool) -> Value {
    Value::Number(if b { 1.0 } else { 0.0 })
}
