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

/// Read-only host and scene query seam for non-pure NSS expression intrinsics.
pub(super) trait EvalContext {
    fn unix_time_secs(&self) -> Result<i64> {
        bail!("expression intrinsic Time is pending")
    }

    fn milli_time_ms(&self) -> Result<u64> {
        bail!("expression intrinsic MilliTime is pending")
    }

    fn direct3d_hal_enabled(&self) -> Result<bool> {
        bail!("expression intrinsic EnableDirect3DHAL is pending")
    }

    fn remain_time(&self, _target: &[u8]) -> Result<u64> {
        bail!("expression intrinsic RemainTime is pending")
    }

    fn duration_time(&self, _target: &[u8]) -> Result<u64> {
        bail!("expression intrinsic DurationTime is pending")
    }

    fn passage_time(&self, _target: &[u8]) -> Result<u64> {
        bail!("expression intrinsic PassageTime is pending")
    }

    fn image_horizon(&self, _target: &[u8]) -> Result<i32> {
        bail!("expression intrinsic ImageHorizon is pending")
    }

    fn image_vertical(&self, _target: &[u8]) -> Result<i32> {
        bail!("expression intrinsic ImageVertical is pending")
    }

    fn strlen(&self, _target: &[u8]) -> Result<i32> {
        bail!("expression intrinsic Strlen is pending")
    }

    fn scrollbar_value(&self, _target: &[u8]) -> Result<f64> {
        bail!("expression intrinsic ScrollbarValue is pending")
    }

    fn sound_amplitude(&self, _target: &[u8], _class: Option<&[u8]>) -> Result<u32> {
        bail!("expression intrinsic SoundAmplitude is pending")
    }

    fn module_file_name(&self) -> Result<Vec<u8>> {
        bail!("expression intrinsic ModuleFileName is pending")
    }

    fn enable_backlog(&self) -> Result<bool> {
        bail!("expression intrinsic EnableBacklog is pending")
    }

    fn backlog_row(&self) -> Result<i32> {
        bail!("expression intrinsic BacklogRow is pending")
    }

    fn backlog_line(&self) -> Result<i32> {
        bail!("expression intrinsic BacklogLine is pending")
    }

    fn exist_save(&self, _slot: u32) -> Result<bool> {
        bail!("expression intrinsic ExistSave is pending")
    }

    fn read_file(&self, _path: &[u8]) -> Result<Vec<u8>> {
        bail!("expression intrinsic ReadFile is pending")
    }
}

pub(super) type SystemWrites = Vec<(Vec<u8>, Value)>;

pub struct Variables {
    common: HashMap<Vec<u8>, Value>,
    scenario: HashMap<Vec<u8>, Value>,
    random_seed: u32,
    max_texture_size: Value,
}

impl Default for Variables {
    fn default() -> Self {
        Self {
            common: HashMap::new(),
            scenario: HashMap::new(),
            random_seed: 0,
            max_texture_size: Value::Number(2048.0),
        }
    }
}

pub(super) fn variable(name: &[u8]) -> bool {
    matches!(name.first(), Some(b'$' | b'#'))
}

fn is_system_variable(name: &[u8]) -> bool {
    name.get(1..)
        .is_some_and(|rest| rest.starts_with(b"SYSTEM_"))
}

impl Variables {
    /// Seed the guest CRT random stream for a repeatable replay.
    pub fn set_random_seed(&mut self, seed: u32) {
        self.random_seed = seed;
    }

    pub fn random_seed(&self) -> u32 {
        self.random_seed
    }

    /// Sorted snapshot of all `#` common variables (deterministic byte order).
    pub fn common_entries(&self) -> Vec<(Vec<u8>, Value)> {
        let mut entries: Vec<_> = self
            .common
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        entries.sort_by(|(a, _), (b, _)| a.cmp(b));
        entries
    }

    /// Sorted snapshot of all `$` scenario variables (deterministic byte order).
    pub fn scenario_entries(&self) -> Vec<(Vec<u8>, Value)> {
        let mut entries: Vec<_> = self
            .scenario
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        entries.sort_by(|(a, _), (b, _)| a.cmp(b));
        entries
    }

    /// Commit a pre-validated `$` scenario table without possibility of failure.
    pub(crate) fn replace_scenario_map(&mut self, next: HashMap<Vec<u8>, Value>) {
        debug_assert!(next.len() <= 2048);
        debug_assert!(next.keys().all(|k| k.starts_with(b"$")));
        self.scenario = next;
    }

    /// Replace the `#` common table transactionally after validating prefixes and capacity.
    pub(crate) fn replace_common(
        &mut self,
        entries: impl IntoIterator<Item = (Vec<u8>, Value)>,
    ) -> Result<()> {
        let mut next = HashMap::new();
        for (name, value) in entries {
            ensure!(
                name.starts_with(b"#"),
                "invalid common variable {:?}",
                display_bytes(&name)
            );
            ensure!(
                !next.contains_key(&name),
                "duplicate common variable {:?}",
                display_bytes(&name)
            );
            next.insert(name, value);
        }
        ensure!(next.len() <= 2048, "NSS variable table full");
        self.common = next;
        Ok(())
    }

    /// Return all `#SYSTEM_*` and `$SYSTEM_*` entries in deterministic order for hook replay.
    pub(crate) fn system_entries(&self) -> Vec<(Vec<u8>, Value)> {
        let mut writes: Vec<_> = self
            .common
            .iter()
            .chain(self.scenario.iter())
            .filter(|(k, _)| is_system_variable(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        writes.sort_by(|(a, _), (b, _)| a.cmp(b));
        writes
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

    pub(crate) fn set_max_texture_size(&mut self, size: u32) {
        self.max_texture_size = Value::Number(f64::from(size));
    }

    pub(super) fn check_slots<'n>(&self, names: impl Iterator<Item = &'n [u8]>) -> Result<()> {
        let new: HashSet<_> = names
            .filter(|name| {
                variable(name)
                    && match name.first() {
                        Some(b'#') => !self.common.contains_key(*name),
                        Some(b'$') => !self.scenario.contains_key(*name),
                        _ => false,
                    }
            })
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
            b'#' => self.common.get(name).or_else(|| {
                (name == b"#SYSTEM_max_texture_size").then_some(&self.max_texture_size)
            }),
            b'$' => self.scenario.get(name),
            _ => None,
        }
    }

    /// Set a common or scenario variable directly using its original prefixed guest name.
    /// Does not trigger reactive `SYSTEM_*` hooks (suitable for test and save seeding).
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

pub(super) fn assign(
    bytes: &[u8],
    vars: &mut Variables,
    ctx: &dyn EvalContext,
) -> Result<(Vec<u8>, Value, SystemWrites)> {
    let (name, op) = split_token(bytes);
    ensure!(
        variable(name) && name.len() > 1,
        "invalid assignment target {:?}",
        display_bytes(name)
    );
    let mut parser = Parser::new(bytes, vars, ctx);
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
    let system_writes = parser.finish()?;
    let stored = vars.get(name).context("assignment did not store a value")?;
    Ok((name.into(), stored.clone(), system_writes))
}

pub(super) fn test_condition(
    bytes: &[u8],
    vars: &mut Variables,
    ctx: &dyn EvalContext,
) -> Result<(bool, SystemWrites)> {
    let mut parser = Parser::new(bytes, vars, ctx);
    let taken = parser.logical()?.number()? as i32 != 0;
    let system_writes = parser.finish()?;
    Ok((taken, system_writes))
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

struct Parser<'s, 'v, 'c> {
    rest: &'s [u8],
    vars: &'v mut Variables,
    ctx: &'c dyn EvalContext,
    in_addend: bool,
    random_seed: u32,
    // An update is visible to later operands. A failed VM step can be retried at the same PC.
    writes: Vec<(&'s [u8], Value)>,
}

impl<'s, 'v, 'c> Parser<'s, 'v, 'c> {
    fn new(rest: &'s [u8], vars: &'v mut Variables, ctx: &'c dyn EvalContext) -> Self {
        Self {
            rest,
            random_seed: vars.random_seed,
            vars,
            ctx,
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

    fn finish(self) -> Result<SystemWrites> {
        ensure!(
            self.rest.is_empty(),
            "unsupported expression suffix {:?}",
            display_bytes(self.rest)
        );
        self.vars
            .check_slots(self.writes.iter().map(|(key, _)| *key))?;
        self.vars.random_seed = self.random_seed;
        let mut system_writes = Vec::new();
        for (name, value) in self.writes {
            if is_system_variable(name) {
                system_writes.push((name.to_vec(), value.clone()));
            }
            self.vars.set(name, value)?;
        }
        Ok(system_writes)
    }

    fn eat(&mut self, token: &[u8]) -> bool {
        if let Some(rest) = self.rest.strip_prefix(token) {
            self.rest = rest;
            true
        } else {
            false
        }
    }

    fn parse_token_arg(&mut self, intrinsic: &str) -> Result<Vec<u8>> {
        let token = self.logical()?.token();
        ensure!(self.eat(b")"), "unclosed {intrinsic} argument");
        Ok(token)
    }

    fn try_intrinsic(&mut self) -> Result<Option<Value>> {
        if self.eat(b"Random(") {
            let bound = self.logical()?.number()? as i32;
            ensure!(self.eat(b")"), "unclosed Random argument");
            ensure!(bound >= 0, "negative Random bound");
            if bound == 0 {
                return Ok(Some(Value::Number(0.0)));
            }
            self.random_seed = self.random_seed.wrapping_mul(214013).wrapping_add(2531011);
            let sample = (self.random_seed >> 16) & 0x7fff;
            return Ok(Some(Value::Number(f64::from(sample % bound as u32))));
        }
        if self.eat(b"Integer(") {
            let value = self.logical()?.number()?;
            ensure!(self.eat(b")"), "unclosed Integer argument");
            return Ok(Some(Value::Number(value.trunc())));
        }
        if self.eat(b"String(") {
            let arg_start = self.rest;
            let first = self.logical()?;
            let result = if self.eat(b",") {
                let second = self.logical()?;
                ensure!(self.eat(b")"), "unclosed String argument");
                format_string_intrinsic(&first.token(), &second)
            } else {
                let arg_end = arg_start.len() - self.rest.len();
                ensure!(self.eat(b")"), "unclosed String argument");
                let formatted = first.token();
                // Native `0x42F6D7`: if a numeric variable was passed directly by name,
                // retag it as Text in place (transactionally via `self.writes`).
                let arg_slice = &arg_start[..arg_end];
                if matches!(first, Value::Number(_)) && variable(arg_slice) {
                    let (tok, tail) = split_token(arg_slice);
                    if tail.is_empty() && tok.len() > 1 {
                        self.writes.push((tok, Value::Text(formatted.clone())));
                    }
                }
                formatted
            };
            return Ok(Some(Value::Text(result)));
        }
        if self.eat(b"Time(") {
            ensure!(self.eat(b")"), "unclosed Time argument");
            return Ok(Some(Value::Number(self.ctx.unix_time_secs()? as f64)));
        }
        if self.eat(b"MilliTime(") {
            ensure!(self.eat(b")"), "unclosed MilliTime argument");
            return Ok(Some(Value::Number(self.ctx.milli_time_ms()? as f64)));
        }
        if self.eat(b"EnableDirect3DHAL(") {
            ensure!(self.eat(b")"), "unclosed EnableDirect3DHAL argument");
            return Ok(Some(boolean(self.ctx.direct3d_hal_enabled()?)));
        }
        if self.eat(b"RemainTime(") {
            let target = self.parse_token_arg("RemainTime")?;
            return Ok(Some(Value::Number(self.ctx.remain_time(&target)? as f64)));
        }
        if self.eat(b"DurationTime(") {
            let target = self.parse_token_arg("DurationTime")?;
            return Ok(Some(Value::Number(self.ctx.duration_time(&target)? as f64)));
        }
        if self.eat(b"PassageTime(") {
            let target = self.parse_token_arg("PassageTime")?;
            return Ok(Some(Value::Number(self.ctx.passage_time(&target)? as f64)));
        }
        if self.eat(b"ImageHorizon(") {
            let target = self.parse_token_arg("ImageHorizon")?;
            return Ok(Some(Value::Number(f64::from(
                self.ctx.image_horizon(&target)?,
            ))));
        }
        if self.eat(b"ImageVertical(") {
            let target = self.parse_token_arg("ImageVertical")?;
            return Ok(Some(Value::Number(f64::from(
                self.ctx.image_vertical(&target)?,
            ))));
        }
        if self.eat(b"Strlen(") {
            let target = self.parse_token_arg("Strlen")?;
            return Ok(Some(Value::Number(f64::from(self.ctx.strlen(&target)?))));
        }
        if self.eat(b"ScrollbarValue(") {
            let target = self.parse_token_arg("ScrollbarValue")?;
            return Ok(Some(Value::Number(self.ctx.scrollbar_value(&target)?)));
        }
        if self.eat(b"SoundAmplitude(") {
            let target = self.logical()?.token();
            let class = if self.eat(b",") {
                Some(self.logical()?.token())
            } else {
                None
            };
            ensure!(self.eat(b")"), "unclosed SoundAmplitude argument");
            return Ok(Some(Value::Number(f64::from(
                self.ctx.sound_amplitude(&target, class.as_deref())?,
            ))));
        }
        if self.eat(b"ModuleFileName(") {
            ensure!(self.eat(b")"), "unclosed ModuleFileName argument");
            return Ok(Some(Value::Text(self.ctx.module_file_name()?)));
        }
        if self.eat(b"EnableBacklog(") {
            ensure!(self.eat(b")"), "unclosed EnableBacklog argument");
            return Ok(Some(boolean(self.ctx.enable_backlog()?)));
        }
        if self.eat(b"BacklogRow(") {
            ensure!(self.eat(b")"), "unclosed BacklogRow argument");
            return Ok(Some(Value::Number(f64::from(self.ctx.backlog_row()?))));
        }
        if self.eat(b"BacklogLine(") {
            ensure!(self.eat(b")"), "unclosed BacklogLine argument");
            return Ok(Some(Value::Number(f64::from(self.ctx.backlog_line()?))));
        }
        if self.eat(b"ExistSave(") {
            let slot = self.logical()?.number()? as i32;
            ensure!(self.eat(b")"), "unclosed ExistSave argument");
            let exists = match u32::try_from(slot) {
                Ok(slot) => self.ctx.exist_save(slot)?,
                Err(_) => false,
            };
            return Ok(Some(boolean(exists)));
        }
        if self.eat(b"ReadFile(") {
            let path = self.parse_token_arg("ReadFile")?;
            return Ok(Some(Value::Text(self.ctx.read_file(&path)?)));
        }
        Ok(None)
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
        if let Some(value) = self.try_intrinsic()? {
            return Ok(value);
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

/// Format a 2-argument `String(fmt, val)` call supporting `%d`, `%0Nd`, `%Nd`, `%s`, and `%%`.
fn format_string_intrinsic(fmt: &[u8], value: &Value) -> Vec<u8> {
    let mut out = Vec::with_capacity(fmt.len() + 16);
    let mut p = 0;
    let mut substituted = false;
    while p < fmt.len() {
        if fmt[p] == b'%' && !substituted {
            if fmt.get(p + 1) == Some(&b'%') {
                out.push(b'%');
                p += 2;
                continue;
            }
            let mut q = p + 1;
            let zero_pad = if fmt.get(q) == Some(&b'0') {
                q += 1;
                true
            } else {
                false
            };
            let w_start = q;
            while fmt.get(q).is_some_and(u8::is_ascii_digit) {
                q += 1;
            }
            let pad_width: usize = std::str::from_utf8(&fmt[w_start..q])
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            match fmt.get(q) {
                Some(b'd' | b'i') => {
                    let n = match value {
                        Value::Number(v) => *v as i32,
                        Value::Text(bytes) => std::str::from_utf8(bytes)
                            .ok()
                            .and_then(|s| s.trim().parse::<i32>().ok())
                            .unwrap_or(0),
                    };
                    let formatted = if zero_pad && pad_width > 0 {
                        format!("{n:0pad_width$}")
                    } else if pad_width > 0 {
                        format!("{n:pad_width$}")
                    } else {
                        format!("{n}")
                    };
                    out.extend_from_slice(formatted.as_bytes());
                    substituted = true;
                    p = q + 1;
                    continue;
                }
                Some(b's') => {
                    out.extend_from_slice(&value.token());
                    substituted = true;
                    p = q + 1;
                    continue;
                }
                _ => {}
            }
        }
        let len = width(fmt, p);
        out.extend_from_slice(&fmt[p..p + len]);
        p += len;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct PendingEvalContext;
    impl EvalContext for PendingEvalContext {}

    #[test]
    fn default_eval_context_reports_pending_for_all_non_pure_intrinsics() {
        let mut vars = Variables::default();
        let ctx = PendingEvalContext;
        for (expr, name) in [
            (b"$x=Time()".as_slice(), "Time"),
            (b"$x=MilliTime()", "MilliTime"),
            (b"$x=EnableDirect3DHAL()", "EnableDirect3DHAL"),
            (b"$x=RemainTime(\"a\")", "RemainTime"),
            (b"$x=DurationTime(\"a\")", "DurationTime"),
            (b"$x=PassageTime(\"a\")", "PassageTime"),
            (b"$x=ImageHorizon(\"a\")", "ImageHorizon"),
            (b"$x=ImageVertical(\"a\")", "ImageVertical"),
            (b"$x=Strlen(\"a\")", "Strlen"),
            (b"$x=ScrollbarValue(\"a\")", "ScrollbarValue"),
            (b"$x=SoundAmplitude(\"a\")", "SoundAmplitude"),
            (b"$x=SoundAmplitude(\"a\",\"b\")", "SoundAmplitude"),
            (b"$x=ModuleFileName()", "ModuleFileName"),
            (b"$x=EnableBacklog()", "EnableBacklog"),
            (b"$x=BacklogRow()", "BacklogRow"),
            (b"$x=BacklogLine()", "BacklogLine"),
            (b"$x=ExistSave(1)", "ExistSave"),
            (b"$x=ReadFile(\"f\")", "ReadFile"),
        ] {
            let err = assign(expr, &mut vars, &ctx).unwrap_err().to_string();
            assert_eq!(err, format!("expression intrinsic {name} is pending"));
        }
    }

    #[test]
    fn string_intrinsic_formats_numbers_retags_variable_and_supports_format_spec() -> Result<()> {
        let mut vars = Variables::default();
        let ctx = PendingEvalContext;
        vars.set(b"$no", Value::Number(7.9))?;
        let (_, padded, _) = assign(b"$out=\"0\"+String($no)", &mut vars, &ctx)?;
        assert_eq!(padded, Value::Text(b"07".to_vec()));
        // Native 0x42F6D7 retags the numeric variable argument to Text in place.
        assert_eq!(vars.get(b"$no"), Some(&Value::Text(b"7".to_vec())));

        let (_, expr_val, _) = assign(b"$neg=String(-42.8)", &mut vars, &ctx)?;
        assert_eq!(expr_val, Value::Text(b"-42".to_vec()));

        let (_, fmt_val, _) = assign(b"$fmt=String(\"@icon%02d\",5)", &mut vars, &ctx)?;
        assert_eq!(fmt_val, Value::Text(b"@icon05".to_vec()));
        Ok(())
    }

    #[test]
    fn integer_intrinsic_truncates_toward_zero() -> Result<()> {
        let mut vars = Variables::default();
        let ctx = PendingEvalContext;
        let (_, pos, _) = assign(b"$a=Integer(2.9)", &mut vars, &ctx)?;
        let (_, neg, _) = assign(b"$b=Integer(-2.9)", &mut vars, &ctx)?;
        assert_eq!(pos, Value::Number(2.0));
        assert_eq!(neg, Value::Number(-2.0));
        Ok(())
    }
}
