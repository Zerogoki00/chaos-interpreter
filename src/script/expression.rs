use super::source::{quoted_text, width};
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
    random_seed: u32,
}

pub(super) fn variable(name: &[u8]) -> bool {
    matches!(name.first(), Some(b'$' | b'#'))
}

impl Variables {
    /// Seed the guest CRT random stream for a repeatable replay.
    pub fn set_random_seed(&mut self, seed: u32) {
        self.random_seed = seed;
    }

    pub(super) fn clear_score(&mut self, scope: &[u8]) {
        let all = scope.eq_ignore_ascii_case(b"ALL");
        if all || scope.eq_ignore_ascii_case(b"GLOBAL") {
            self.common.clear();
        }
        if all || scope.eq_ignore_ascii_case(b"LOCAL") {
            self.scenario.clear();
        }
    }

    pub(super) fn check_slots<'n>(&self, names: impl Iterator<Item = &'n [u8]>) -> Result<()> {
        let new: HashSet<_> = names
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

    /// Set a common or scenario variable using its original prefixed guest name.
    pub fn set(&mut self, name: &[u8], value: Value) -> Result<()> {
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

pub(super) fn assign(bytes: &[u8], vars: &mut Variables) -> Result<(Vec<u8>, Value)> {
    let (name, op) = split_token(bytes);
    ensure!(
        variable(name) && name.len() > 1,
        "invalid assignment target {:?}",
        display_bytes(name)
    );
    let mut parser = Parser::new(bytes, vars);
    if let Some(rhs) = op.strip_prefix(b"=") {
        parser.rest = rhs;
        let value = parser.logical()?;
        parser.writes.push((name, value));
    } else {
        ensure!(
            op.starts_with(b"+="),
            "unsupported assignment {:?}",
            display_bytes(bytes)
        );
        parser.logical()?;
    }
    parser.finish()?;
    let stored = vars.get(name).context("assignment did not store a value")?;
    Ok((name.into(), stored.clone()))
}

pub(super) fn test_condition(bytes: &[u8], vars: &mut Variables) -> Result<bool> {
    let mut parser = Parser::new(bytes, vars);
    let taken = parser.logical()?.number()? as i32 != 0;
    parser.finish()?;
    Ok(taken)
}

fn split_token(bytes: &[u8]) -> (&[u8], &[u8]) {
    let mut end = 0;
    while end < bytes.len()
        && !b"()+-*/%=<>&|!,\"".contains(&bytes[end])
        && !(bytes[end] == b'.' && variable(bytes))
    {
        end += width(bytes, end);
    }
    bytes.split_at(end)
}

struct Parser<'s, 'v> {
    rest: &'s [u8],
    vars: &'v mut Variables,
    in_addend: bool,
    random_seed: u32,
    // An update is visible to later operands. A failed VM step can be retried at the same PC.
    writes: Vec<(&'s [u8], Value)>,
}

impl<'s, 'v> Parser<'s, 'v> {
    fn new(rest: &'s [u8], vars: &'v mut Variables) -> Self {
        Self {
            rest,
            random_seed: vars.random_seed,
            vars,
            in_addend: false,
            writes: Vec::new(),
        }
    }

    fn get(&self, name: &[u8]) -> Option<&Value> {
        self.writes
            .iter()
            .rev()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value)
            .or_else(|| self.vars.get(name))
    }

    fn finish(self) -> Result<()> {
        ensure!(
            self.rest.is_empty(),
            "unsupported expression suffix {:?}",
            display_bytes(self.rest)
        );
        self.vars
            .check_slots(self.writes.iter().map(|(key, _)| *key))?;
        self.vars.random_seed = self.random_seed;
        for (name, value) in self.writes {
            self.vars.set(name, value)?;
        }
        Ok(())
    }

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
        let writes_before_left = self.writes.len();
        let mut left = self.atom()?;
        loop {
            // Comparisons recurse on the right. Arithmetic takes one atom and folds left.
            let comparison = [b"==" as &[u8], b"!=", b"<=", b">=", b"<", b">"]
                .into_iter()
                .find(|op| self.eat(op));
            if let Some(op) = comparison {
                let right = self.comparison_operand(op)?;
                // Native equality retains an auxiliary operand name even after a numeric update.
                ensure!(
                    !matches!(op, b"==" | b"!=") || self.writes.len() == writes_before_left,
                    "equality with a compound assignment operand is pending"
                );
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

    fn comparison_operand(&mut self, op: &[u8]) -> Result<Value> {
        // The native equality handler recognizes a literal boolean on the right.
        if self.in_addend && matches!(op, b"==" | b"!=") {
            let (token, tail) = split_token(self.rest);
            if tail.is_empty()
                || [b")".as_slice(), b"&&", b"||"]
                    .iter()
                    .any(|end| tail.starts_with(end))
            {
                if let Some(value) = boolean_literal(token) {
                    self.rest = tail;
                    return Ok(boolean(value));
                }
            }
        }
        self.arithmetic()
    }

    fn atom(&mut self) -> Result<Value> {
        let stacked_addend_prefix =
            self.in_addend && matches!(self.rest, [b'+' | b'-' | b'!', b'+' | b'-' | b'!', ..]);
        ensure!(
            !stacked_addend_prefix
                && !self.rest.starts_with(b"++")
                && !self.rest.starts_with(b"--"),
            "multiple unary prefixes are pending"
        );
        if self.eat(b"Random(") {
            let bound = self.logical()?.number()? as i32;
            ensure!(self.eat(b")"), "unclosed Random argument");
            ensure!(bound >= 0, "negative Random bound");
            if bound == 0 {
                return Ok(Value::Number(0.0));
            }
            self.random_seed = self.random_seed.wrapping_mul(214013).wrapping_add(2531011);
            let sample = (self.random_seed >> 16) & 0x7fff;
            return Ok(Value::Number(f64::from(sample % bound as u32)));
        }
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
        if self.rest.starts_with(b"\"") {
            let (text, rest) = quoted_text(self.rest).context("unclosed quoted operand")?;
            self.rest = rest;
            if self.get(text).is_some() {
                return self.variable_atom(text);
            }
            return Ok(Value::Text(text.into()));
        }
        let (token, rest) = split_token(self.rest);
        ensure!(!token.is_empty(), "missing expression operand");
        self.rest = rest;
        if variable(token) {
            self.variable_atom(token)
        } else if let Some(value) = boolean_literal(token) {
            ensure!(
                !self.in_addend || self.rest.is_empty(),
                "nonterminal boolean in numeric += is pending"
            );
            Ok(boolean(value))
        } else {
            ensure!(
                !self.in_addend || !token.starts_with(b"."),
                "numeric += literals require a leading digit"
            );
            let n = std::str::from_utf8(token)
                .ok()
                .filter(|_| token.iter().all(|b| b.is_ascii_digit() || *b == b'.'))
                .and_then(|s| s.parse().ok())
                .with_context(|| format!("unsupported operand {:?}", display_bytes(token)))?;
            Ok(Value::Number(n))
        }
    }

    fn variable_atom(&mut self, name: &'s [u8]) -> Result<Value> {
        ensure!(
            !self.rest.starts_with(b"++") && !self.rest.starts_with(b"--"),
            "postfix increment and decrement are pending"
        );
        if !self.eat(b"+=") {
            return Ok(self.get(name).cloned().unwrap_or(Value::Number(0.0)));
        }
        ensure!(name.len() > 1, "empty += variable name");
        // The numeric += handler consumes one atom, then reads the current destination.
        let was_in_addend = std::mem::replace(&mut self.in_addend, true);
        let right = self.atom();
        self.in_addend = was_in_addend;
        let right = right?.number().context("numeric += operand required")?;
        let left = match self.get(name) {
            Some(Value::Number(n)) => *n,
            Some(Value::Text(_)) => bail!("text += is pending"),
            None => 0.0,
        };
        let value = Value::Number(left + right);
        self.writes.push((name, value.clone()));
        Ok(value)
    }
}

fn boolean_literal(token: &[u8]) -> Option<bool> {
    if token.eq_ignore_ascii_case(b"true") {
        Some(true)
    } else if token.eq_ignore_ascii_case(b"false") {
        Some(false)
    } else {
        None
    }
}

fn boolean(b: bool) -> Value {
    Value::Number(if b { 1.0 } else { 0.0 })
}
