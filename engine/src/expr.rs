//! Formulas for computed channels, evaluated on whole columns at a time.

use crate::{
    math,
    numbers::{Builder, CHUNK, Numbers},
    series::register,
};
use std::{ops::Range, sync::Arc};

pub const HELP: &str = "\
Channels by name; quote names with other characters: \"Outlet temp\" - inlet
t is the x value (seconds on a time axis)
+ - * / % ^   < <= > >= == !=   && || !
abs sqrt exp ln log10 sin cos tan floor ceil round sign
min(a, b, …)  max(a, b, …)  clamp(x, lo, hi)  if(cond, a, b)  bit(x, n)
delta(x)  deriv(x)  integral(x)  mean(x, width)";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Op {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    And,
    Or,
}

impl Op {
    /// Replaces the first numbers by the results.
    fn apply(self, a: &mut [f64], b: &[f64]) {
        fn each(a: &mut [f64], b: &[f64], f: impl Fn(f64, f64) -> f64) {
            a.iter_mut().zip(b).for_each(|(a, b)| *a = f(*a, *b));
        }
        fn test(a: &mut [f64], b: &[f64], f: impl Fn(f64, f64) -> bool) {
            // Empty cells stay empty instead of comparing as false.
            let truth = |a: f64, b: f64| if f(a, b) { 1.0 } else { 0.0 };
            each(a, b, |a, b| if a.is_nan() | b.is_nan() { f64::NAN } else { truth(a, b) });
        }
        match self {
            Op::Add => each(a, b, |a, b| a + b),
            Op::Sub => each(a, b, |a, b| a - b),
            Op::Mul => each(a, b, |a, b| a * b),
            Op::Div => each(a, b, |a, b| a / b),
            Op::Rem => math::rem(a, b),
            Op::Pow => math::pow(a, b),
            Op::Lt => test(a, b, |a, b| a < b),
            Op::Le => test(a, b, |a, b| a <= b),
            Op::Gt => test(a, b, |a, b| a > b),
            Op::Ge => test(a, b, |a, b| a >= b),
            Op::Eq => test(a, b, |a, b| a == b),
            Op::Ne => test(a, b, |a, b| a != b),
            Op::And => test(a, b, |a, b| (a != 0.0) & (b != 0.0)),
            Op::Or => test(a, b, |a, b| (a != 0.0) | (b != 0.0)),
        }
    }
}

/// A function of one number.
#[derive(Clone, Copy, Debug)]
enum One {
    Abs,
    Sqrt,
    Exp,
    Ln,
    Log10,
    Sin,
    Cos,
    Tan,
    Floor,
    Ceil,
    Round,
    Sign,
    Neg,
    Not,
}

impl One {
    fn apply(self, all: &mut [f64]) {
        fn each(all: &mut [f64], f: impl Fn(f64) -> f64) {
            all.iter_mut().for_each(|v| *v = f(*v));
        }
        match self {
            One::Abs => each(all, f64::abs),
            One::Sqrt => each(all, f64::sqrt),
            One::Exp => math::exp(all),
            One::Ln => math::ln(all),
            One::Log10 => math::log10(all),
            One::Sin => math::sin(all),
            One::Cos => math::cos(all),
            One::Tan => math::tan(all),
            One::Floor => each(all, f64::floor),
            One::Ceil => each(all, f64::ceil),
            One::Round => each(all, f64::round),
            One::Sign => each(all, |v| if v == 0.0 { 0.0 } else { v.signum() }),
            One::Neg => each(all, |v| -v),
            One::Not => each(all, |v| match v {
                v if v.is_nan() => v,
                0.0 => 1.0,
                _ => 0.0,
            }),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Func {
    One(One),
    Min,
    Max,
    Clamp,
    If,
    Bit,
    Delta,
    Deriv,
    Integral,
    Mean,
}

#[derive(Debug)]
enum Node {
    Number(f64),
    X,
    Channel(String),
    Binary(Op, Box<Node>, Box<Node>),
    Call(Func, Vec<Node>),
}

pub struct Expr(Node);

/// Where formulas get their inputs from.
pub trait Scope {
    fn x(&self) -> Arc<Numbers>;
    fn channel(&mut self, name: &str) -> Result<Arc<Numbers>, String>;
    /// Every bit of a channel's values, if they are too large for `channel`.
    fn exact(&mut self, name: &str) -> Option<Arc<Vec<u64>>>;
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    /// The channels named so far and where.
    names: Vec<(Range<usize>, String)>,
}

impl Parser<'_> {
    fn rest(&mut self) -> &str {
        let r = &self.src[self.pos..];
        self.pos += r.len() - r.trim_start().len();
        &self.src[self.pos..]
    }

    fn eat(&mut self, token: &str) -> bool {
        let hit = self.rest().starts_with(token);
        self.pos += if hit { token.len() } else { 0 };
        hit
    }

    fn expect(&mut self, token: &str) -> Result<(), String> {
        if self.eat(token) {
            return Ok(());
        }
        let found = self.rest().chars().next().map_or("the end".into(), |c| format!("“{c}”"));
        Err(format!("Expected “{token}” but found {found}"))
    }

    fn binary(&mut self, level: usize) -> Result<Node, String> {
        const LEVELS: [&[(&str, Op)]; 5] = [
            &[("||", Op::Or)],
            &[("&&", Op::And)],
            &[("<=", Op::Le), (">=", Op::Ge), ("==", Op::Eq), ("!=", Op::Ne), ("<", Op::Lt), (">", Op::Gt)],
            &[("+", Op::Add), ("-", Op::Sub)],
            &[("*", Op::Mul), ("/", Op::Div), ("%", Op::Rem)],
        ];
        let Some(ops) = LEVELS.get(level) else { return self.unary() };
        let mut left = self.binary(level + 1)?;
        while let Some((_, op)) = ops.iter().find(|(t, _)| self.eat(t)) {
            left = Node::Binary(*op, left.into(), self.binary(level + 1)?.into());
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Node, String> {
        if self.eat("-") {
            return Ok(Node::Call(Func::One(One::Neg), vec![self.unary()?]));
        }
        if self.eat("!") {
            return Ok(Node::Call(Func::One(One::Not), vec![self.unary()?]));
        }
        let base = self.atom()?;
        if self.eat("^") {
            return Ok(Node::Binary(Op::Pow, base.into(), self.unary()?.into()));
        }
        Ok(base)
    }

    fn atom(&mut self) -> Result<Node, String> {
        if self.eat("(") {
            let inner = self.binary(0)?;
            self.expect(")")?;
            return Ok(inner);
        }
        let rest = self.rest();
        let Some(first) = rest.chars().next() else { return Err("The formula ends too early".into()) };
        if matches!(first, '"' | '\'' | '`') {
            let body = &rest[1..];
            let Some(end) = body.find(first) else { return Err(format!("Missing closing {first}")) };
            let name = body[..end].to_owned();
            let start = self.pos;
            self.pos += end + 2;
            self.names.push((start..self.pos, name.clone()));
            return Ok(Node::Channel(name));
        }
        if first.is_ascii_digit() || first == '.' {
            let b = rest.as_bytes();
            let mut n = 0;
            while n < b.len()
                && (b[n].is_ascii_digit()
                    || b[n] == b'.'
                    || matches!(b[n], b'e' | b'E')
                    || (matches!(b[n], b'+' | b'-') && matches!(b[n - 1], b'e' | b'E')))
            {
                n += 1;
            }
            let token = rest[..n].to_owned();
            self.pos += n;
            return token.parse().map(Node::Number).map_err(|_| format!("“{token}” is not a number"));
        }
        let len = rest.find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '.'))).unwrap_or(rest.len());
        if len == 0 {
            return Err(format!("Unexpected “{first}”"));
        }
        let word = rest[..len].to_owned();
        let start = self.pos;
        self.pos += len;
        if self.eat("(") {
            return self.call(&word);
        }
        Ok(match word.as_str() {
            "t" => Node::X,
            "pi" => Node::Number(std::f64::consts::PI),
            _ => {
                self.names.push((start..start + len, word.clone()));
                Node::Channel(word)
            }
        })
    }

    fn call(&mut self, name: &str) -> Result<Node, String> {
        let (func, arity) = match name {
            "abs" => (Func::One(One::Abs), 1..=1),
            "sqrt" => (Func::One(One::Sqrt), 1..=1),
            "exp" => (Func::One(One::Exp), 1..=1),
            "ln" => (Func::One(One::Ln), 1..=1),
            "log10" => (Func::One(One::Log10), 1..=1),
            "sin" => (Func::One(One::Sin), 1..=1),
            "cos" => (Func::One(One::Cos), 1..=1),
            "tan" => (Func::One(One::Tan), 1..=1),
            "floor" => (Func::One(One::Floor), 1..=1),
            "ceil" => (Func::One(One::Ceil), 1..=1),
            "round" => (Func::One(One::Round), 1..=1),
            "sign" => (Func::One(One::Sign), 1..=1),
            "min" => (Func::Min, 2..=64),
            "max" => (Func::Max, 2..=64),
            "clamp" => (Func::Clamp, 3..=3),
            "if" => (Func::If, 3..=3),
            "bit" => (Func::Bit, 2..=2),
            "delta" => (Func::Delta, 1..=1),
            "deriv" => (Func::Deriv, 1..=1),
            "integral" => (Func::Integral, 1..=1),
            "mean" => (Func::Mean, 2..=2),
            _ => return Err(format!("Unknown function “{name}”")),
        };
        let mut args = Vec::new();
        if !self.eat(")") {
            loop {
                args.push(self.binary(0)?);
                if !self.eat(",") {
                    break;
                }
            }
            self.expect(")")?;
        }
        if !arity.contains(&args.len()) {
            return Err(format!("{name}() takes {} argument(s), not {}", arity.start(), args.len()));
        }
        Ok(Node::Call(func, args))
    }
}

/// The channels that a formula names and where. After a mistake, only those before it.
pub fn names(src: &str) -> Vec<(Range<usize>, String)> {
    let mut p = Parser { src, pos: 0, names: Vec::new() };
    let _ = p.binary(0);
    p.names
}

/// How to write a channel's name in a formula, with quotes if it needs them.
pub fn reference(name: &str) -> Option<String> {
    let plain = !name.is_empty()
        && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.'))
        && !name.starts_with(|c: char| c.is_ascii_digit() || c == '.')
        && !matches!(name, "t" | "pi");
    if plain {
        return Some(name.to_owned());
    }
    // Nothing helps with a name that has all three.
    let quote = ['"', '\'', '`'].into_iter().find(|q| !name.contains(*q))?;
    Some(format!("{quote}{name}{quote}"))
}

impl Expr {
    pub fn parse(src: &str) -> Result<Self, String> {
        if src.trim().is_empty() {
            return Err("Enter a formula".into());
        }
        let mut p = Parser { src, pos: 0, names: Vec::new() };
        let node = p.binary(0)?;
        match p.rest().chars().next() {
            None => Ok(Self(node)),
            Some(c) => Err(format!("Unexpected “{c}”")),
        }
    }

    pub fn eval(&self, scope: &mut dyn Scope) -> Result<Arc<Numbers>, String> {
        let rows = scope.x().len();
        Ok(numbers(step(&self.0, scope)?, rows))
    }
}

/// How many rows are evaluated at once. They become a chunk of the result, and are few enough for the fast memory.
const ROWS: usize = CHUNK;

/// A part of a formula with the values that it needs, and room for the results of some rows.
struct Step {
    what: What,
    of: Vec<Step>,
    out: Vec<f64>,
}

enum What {
    Constant(f64),
    Values(Arc<Numbers>),
    Binary(Op),
    One(One),
    /// Whichever has a value counts.
    Least,
    Most,
    /// The same with a constant, which must not fill rows without a value.
    AtMost,
    AtLeast,
    If,
    /// With every bit of the values, if they are too large to have them.
    Bit(Option<Arc<Vec<u64>>>),
    /// These also get x, and go on from the last value that was not empty and where that was.
    Delta(f64),
    Deriv(f64, f64),
    Integral(f64, f64, f64),
}

impl Step {
    fn new(what: What, of: Vec<Step>) -> Self {
        let all = !of.is_empty() && of.iter().all(|s| s.constant().is_some());
        let pure = matches!(
            what,
            What::Binary(_) | What::One(_) | What::Least | What::Most | What::AtMost | What::AtLeast | What::Bit(None)
        );
        let fixed = if let What::Constant(v) = what { v } else { 0.0 };
        let mut step = Self { what, of, out: vec![fixed; ROWS] };
        if all && pure {
            // It is the same in all rows.
            return Self::constantly(step.run(0, 1)[0]);
        }
        step
    }

    fn constantly(v: f64) -> Self {
        Self::new(What::Constant(v), Vec::new())
    }

    fn constant(&self) -> Option<f64> {
        if let What::Constant(v) = self.what { Some(v) } else { None }
    }

    /// The results of up to `ROWS` rows. They come one after the other.
    fn run(&mut self, from: usize, n: usize) -> &[f64] {
        self.of.iter_mut().for_each(|s| _ = s.run(from, n));
        let out = &mut self.out[..n];
        let of = |k: usize| &self.of[k].out[..n];
        if let Some(first) = self.of.first().filter(|_| !matches!(self.what, What::If)) {
            out.copy_from_slice(&first.out[..n]);
        }
        fn pick(out: &mut [f64], by: &[f64], f: impl Fn(f64, f64) -> f64) {
            out.iter_mut().zip(by).for_each(|(v, by)| *v = f(*v, *by));
        }
        match &mut self.what {
            What::Constant(_) => {}
            What::Values(v) => v.read(from, out),
            What::Binary(op) => op.apply(out, of(1)),
            What::One(f) => f.apply(out),
            What::Least => pick(out, of(1), f64::min),
            What::Most => pick(out, of(1), f64::max),
            What::AtMost => pick(out, of(1), |v, by| if v > by { by } else { v }),
            What::AtLeast => pick(out, of(1), |v, by| if v < by { by } else { v }),
            What::If => {
                for (((out, test), a), b) in out.iter_mut().zip(of(0)).zip(of(1)).zip(of(2)) {
                    let picked = if *test == 0.0 { *b } else { *a };
                    *out = if test.is_nan() { *test } else { picked };
                }
            }
            What::Bit(exact) => {
                let bit = |v: u64, n: f64| (v >> (n as u32).min(63) & 1) as f64;
                match (exact, self.of[1].constant()) {
                    (None, Some(n)) => {
                        let one = 1 << (n as u32).min(63);
                        for v in out {
                            let on = if register(*v) & one == 0 { 0.0 } else { 1.0 };
                            *v = if v.is_nan() { *v } else { on };
                        }
                    }
                    (Some(e), _) => {
                        for ((v, n), e) in out.iter_mut().zip(of(1)).zip(&e[from..]) {
                            *v = if v.is_nan() { *v } else { bit(*e, *n) };
                        }
                    }
                    _ => pick(out, of(1), |v, n| if v.is_nan() { v } else { bit(register(v), n) }),
                }
            }
            What::Delta(last) => {
                let v = of(0);
                if follow(v, out, *last, |v, was| v - was) {
                    *last = v[n - 1];
                    return &self.out[..n];
                }
                for (out, v) in out.iter_mut().zip(v) {
                    *out = v - *last;
                    *last = if v.is_nan() { *last } else { *v };
                }
            }
            What::Deriv(last, before) => {
                let (v, x) = (of(0), of(1));
                let slope = |dy: f64, dx: f64| if dx == 0.0 { f64::NAN } else { dy / dx };
                if follow(v, out, *last, |v, was| v - was) {
                    out[0] = slope(out[0], x[0] - *before);
                    for (out, [a, b]) in out[1..].iter_mut().zip(x.array_windows()) {
                        *out = slope(*out, b - a);
                    }
                    (*last, *before) = (v[n - 1], x[n - 1]);
                    return &self.out[..n];
                }
                for ((out, v), x) in out.iter_mut().zip(v).zip(x) {
                    *out = slope(v - *last, x - *before);
                    (*last, *before) = if v.is_nan() { (*last, *before) } else { (*v, *x) };
                }
            }
            What::Integral(last, before, sum) => {
                for ((out, v), x) in out.iter_mut().zip(of(0)).zip(of(1)) {
                    let more = (v + *last) / 2.0 * (x - *before);
                    // Nothing is added before the second value.
                    let new = if last.is_nan() { *sum } else { *sum + more };
                    let empty = v.is_nan();
                    *out = if empty { *v } else { new };
                    (*sum, *last, *before) = if empty { (*sum, *last, *before) } else { (new, *v, *x) };
                }
            }
        }
        &self.out[..n]
    }
}

/// Fills `out` from each value and the one before. False if some are empty.
fn follow(v: &[f64], out: &mut [f64], last: f64, f: impl Fn(f64, f64) -> f64) -> bool {
    if v.iter().fold(false, |any, v| any | v.is_nan()) {
        return false;
    }
    out[0] = f(v[0], last);
    for (out, [was, v]) in out[1..].iter_mut().zip(v.array_windows()) {
        *out = f(*v, *was);
    }
    true
}

/// The results of all rows.
fn numbers(mut s: Step, rows: usize) -> Arc<Numbers> {
    let mut out = Builder::default();
    match s.what {
        What::Values(v) => return v,
        What::Constant(v) => out.fill(v, rows),
        _ => (0..rows).step_by(ROWS).for_each(|from| out.extend(s.run(from, (rows - from).min(ROWS)))),
    }
    Arc::new(out.finish())
}

fn step(node: &Node, s: &mut dyn Scope) -> Result<Step, String> {
    Ok(match node {
        Node::Number(v) => Step::constantly(*v),
        Node::X => Step::new(What::Values(s.x()), Vec::new()),
        Node::Channel(name) => Step::new(What::Values(s.channel(name)?), Vec::new()),
        Node::Binary(op, a, b) => Step::new(What::Binary(*op), vec![step(a, s)?, step(b, s)?]),
        Node::Call(f, args) => call(*f, args, s)?,
    })
}

fn call(f: Func, args: &[Node], s: &mut dyn Scope) -> Result<Step, String> {
    let mut of = args.iter().map(|a| step(a, s)).collect::<Result<Vec<_>, _>>()?;
    let x = s.x();
    let mut with_x = |what: What| {
        of.push(Step::new(What::Values(x.clone()), Vec::new()));
        Step::new(what, std::mem::take(&mut of))
    };
    Ok(match f {
        Func::One(f) => Step::new(What::One(f), of),
        Func::Min | Func::Max => {
            let least = matches!(f, Func::Min);
            // Empty channels do not count, but a constant must not fill rows where all of them are empty.
            let (constants, channels): (Vec<_>, Vec<_>) = of.into_iter().partition(|s| s.constant().is_some());
            let all = |of: Vec<Step>| {
                of.into_iter().reduce(|a, b| Step::new(if least { What::Least } else { What::Most }, vec![a, b]))
            };
            match (all(channels), all(constants)) {
                (Some(a), Some(b)) => Step::new(if least { What::AtMost } else { What::AtLeast }, vec![a, b]),
                (a, b) => a.or(b).unwrap(),
            }
        }
        Func::Clamp => {
            let hi = of.pop().unwrap();
            Step::new(What::AtMost, vec![Step::new(What::AtLeast, of), hi])
        }
        Func::If => Step::new(What::If, of),
        Func::Bit => {
            let exact = if let Node::Channel(name) = &args[0] { s.exact(name) } else { None };
            Step::new(What::Bit(exact), of)
        }
        Func::Delta => Step::new(What::Delta(f64::NAN), of),
        Func::Deriv => with_x(What::Deriv(f64::NAN, f64::NAN)),
        Func::Integral => with_x(What::Integral(f64::NAN, f64::NAN, 0.0)),
        Func::Mean => {
            let width = of.pop().and_then(|w| w.constant()).ok_or("mean() needs a constant width")?;
            let v = numbers(of.pop().unwrap(), x.len());
            Step::new(What::Values(Arc::new(mean(&x, &v, width))), Vec::new())
        }
    })
}

/// How many rows `mean` looks at together.
const RUN: usize = 64;

/// Goes through numbers from one row to the next.
struct Cursor<'a> {
    of: &'a Numbers,
    some: [f64; 1024],
    /// The first row that is at hand, and the current one.
    from: usize,
    row: usize,
}

impl<'a> Cursor<'a> {
    fn new(of: &'a Numbers) -> Self {
        let mut new = Self { of, some: [f64::NAN; 1024], from: 0, row: 0 };
        new.fill();
        new
    }

    fn fill(&mut self) {
        let n = self.of.len().saturating_sub(self.row).min(self.some.len());
        self.of.read(self.row, &mut self.some[..n]);
        self.from = self.row;
    }

    #[inline(always)]
    fn get(&self) -> f64 {
        self.some[self.row - self.from]
    }

    #[inline(always)]
    fn step(&mut self) {
        self.row += 1;
        if self.row - self.from == self.some.len() {
            self.fill();
        }
    }

    /// The numbers from the current one on.
    fn run(&mut self) -> &[f64; RUN + 1] {
        if self.row - self.from + RUN >= self.some.len() {
            self.fill();
        }
        self.some[self.row - self.from..].first_chunk().expect("enough of them")
    }

    fn skip(&mut self, n: usize) {
        self.row += n;
        if self.row - self.from >= self.some.len() {
            self.fill();
        }
    }
}

/// The mean of all that is within half the width of each row.
fn mean(x: &Numbers, v: &Numbers, width: f64) -> Numbers {
    let (rows, half) = (x.len(), width / 2.0);
    let mut out = Builder::default();
    let mut some = [0.0; ROWS];
    // The rows that come into the window, those that leave it, and the one in its middle.
    let (mut new_x, mut new) = (Cursor::new(x), Cursor::new(v));
    let (mut old_x, mut old) = (Cursor::new(x), Cursor::new(v));
    let (mut at, mut middle) = (Cursor::new(x), Cursor::new(v));
    // How many values the window has, and infinite ones. In the sum, these would spoil all that follows.
    let (mut n, mut infinite) = (0usize, 0usize);
    // Neumaier summation keeps the running sum from drifting.
    let add = |(sum, carry): (f64, f64), v: f64| {
        let t = sum + v;
        (t, carry + if sum.abs() >= v.abs() { (sum - t) + v } else { (v - t) + sum })
    };
    let mut sum = (0.0f64, 0.0f64);
    let finite = |v: f64| if v.is_finite() { v } else { 0.0 };
    let (mut row, mut filled) = (0, 0);
    while row < rows {
        if filled + RUN > some.len() {
            out.extend(&some[..filled]);
            filled = 0;
        }
        // Mostly one row comes and one goes with each.
        if new.row + RUN < rows && n > 0 && infinite == 0 {
            let (now, come, go) = (at.run(), new_x.run(), old_x.run());
            let (coming, going, here) = (new.run(), old.run(), middle.run());
            let one = (0..RUN).fold(true, |all, i| {
                let (first, last) = (now[i] - half, now[i] + half);
                let comes = (come[i] <= last) & (come[i + 1] > last);
                let goes = (go[i] < first) & (go[i + 1] >= first);
                all & comes & goes & coming[i].is_finite() & going[i].is_finite() & !here[i].is_nan()
            });
            if one {
                for (i, out) in some[filled..filled + RUN].iter_mut().enumerate() {
                    sum = add(add(sum, coming[i]), -going[i]);
                    *out = (sum.0 + sum.1) / n as f64;
                }
                for c in [&mut at, &mut new_x, &mut old_x, &mut new, &mut old, &mut middle] {
                    c.skip(RUN);
                }
                (row, filled) = (row + RUN, filled + RUN);
                continue;
            }
        }
        for _ in 0..(rows - row).min(RUN) {
            let (first, last) = (at.get() - half, at.get() + half);
            while new.row < rows && new_x.get() <= last {
                let v = new.get();
                sum = add(sum, finite(v));
                n += v.is_finite() as usize;
                infinite += v.is_infinite() as usize;
                new.step();
                new_x.step();
            }
            while old.row < new.row && old_x.get() < first {
                let v = old.get();
                sum = add(sum, -finite(v));
                n -= v.is_finite() as usize;
                infinite -= v.is_infinite() as usize;
                old.step();
                old_x.step();
            }
            let empty = n == 0 || infinite > 0 || middle.get().is_nan();
            some[filled] = if empty { f64::NAN } else { (sum.0 + sum.1) / n as f64 };
            filled += 1;
            row += 1;
            at.step();
            middle.step();
        }
    }
    out.extend(&some[..filled]);
    out.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture;
    impl Scope for Fixture {
        fn x(&self) -> Arc<Numbers> {
            Arc::new(vec![0.0, 1.0, 2.0, 4.0].into())
        }
        fn channel(&mut self, name: &str) -> Result<Arc<Numbers>, String> {
            match name {
                "a" => Ok(Arc::new(vec![1.0, 2.0, 3.0, 5.0].into())),
                "gap" => Ok(Arc::new(vec![1.0, f64::NAN, 3.0, 3.0].into())),
                "Outlet temp" => Ok(Arc::new(vec![5.0; 4].into())),
                _ => Err(format!("No channel “{name}”")),
            }
        }
        fn exact(&mut self, _: &str) -> Option<Arc<Vec<u64>>> {
            None
        }
    }

    fn run(src: &str) -> Result<Vec<f64>, String> {
        Ok(Expr::parse(src)?.eval(&mut Fixture)?.to_vec())
    }

    #[test]
    fn names_are_found_and_quoted() {
        let src = "mean( a,2) + \"Outlet temp\"*t - max(été, 'x\"') / pi";
        let found: Vec<_> = names(src).into_iter().map(|(at, n)| (src[at].to_owned(), n)).collect();
        let want = [("a", "a"), ("\"Outlet temp\"", "Outlet temp"), ("été", "été"), ("'x\"'", "x\"")];
        assert_eq!(found, want.map(|(a, b)| (a.to_owned(), b.to_owned())));
        assert_eq!(names("a + (b").len(), 2, "also in an unfinished formula");
        for name in ["a", "été_2.x", "Outlet temp", "x\"", "t", "pi", "2nd", "", "min", "a-b"] {
            let r = reference(name).unwrap();
            assert_eq!(names(&r), [(0..r.len(), name.to_owned())]);
        }
        assert_eq!(reference("'\"`"), None);
    }

    #[test]
    fn arithmetic_and_precedence() {
        assert_eq!(run("1 + 2 * 3 ^ 2").unwrap(), [19.0; 4]);
        assert_eq!(run("-2 ^ 2").unwrap(), [-4.0; 4]);
        assert_eq!(run("(a - 1) * 1e1 / 2").unwrap(), [0.0, 5.0, 10.0, 20.0]);
        assert_eq!(run("\"Outlet temp\" - a").unwrap(), [4.0, 3.0, 2.0, 0.0]);
        assert_eq!(run("a > 2 && a < 5").unwrap(), [0.0, 0.0, 1.0, 0.0]);
        assert_eq!(run("if(a >= 3, max(a, 4), -1)").unwrap(), [-1.0, -1.0, 4.0, 5.0]);
        assert_eq!(run("bit(a, 1)").unwrap(), [0.0, 1.0, 1.0, 0.0]);
        assert_eq!(run("clamp(a, 2, 3)").unwrap(), [2.0, 2.0, 3.0, 3.0]);
    }

    #[test]
    fn over_time() {
        assert_eq!(run("deriv(a)").unwrap()[1..], [1.0, 1.0, 1.0]);
        assert_eq!(run("integral(2)").unwrap(), [0.0, 2.0, 4.0, 8.0]);
        assert_eq!(run("mean(a, 2)").unwrap(), [1.5, 2.0, 2.5, 5.0]);
        assert_eq!(run("t").unwrap(), [0.0, 1.0, 2.0, 4.0]);
        // Only where the window has the infinite value.
        let v = run("mean(1 / (a - 1), 2)").unwrap();
        assert!(v[..2].iter().all(|v| v.is_nan()) && v[2..] == [0.75, 0.25], "{v:?}");
    }

    struct Long(Vec<f64>, Vec<f64>);
    impl Scope for Long {
        fn x(&self) -> Arc<Numbers> {
            Arc::new(self.0.clone().into())
        }
        fn channel(&mut self, _: &str) -> Result<Arc<Numbers>, String> {
            Ok(Arc::new(self.1.clone().into()))
        }
        fn exact(&mut self, _: &str) -> Option<Arc<Vec<u64>>> {
            None
        }
    }

    #[test]
    fn many_rows_are_like_single_ones() {
        // Even steps with a pause and some that vary, and values with gaps and infinite ones.
        let x = |i: usize| i as f64 / 10.0 + if i > 5000 { 30.0 } else { 0.0 } + if i % 900 < 9 { 0.05 } else { 0.0 };
        let v = |i: usize| match i {
            _ if (3000..3300).contains(&i) || i % 1777 == 5 => f64::NAN,
            7000 => f64::INFINITY,
            _ => ((i * 7919 % 10_007) as f64 / 100.0 - 50.0) * if i > 8000 { 0.123_456_7 } else { 1.0 },
        };
        let mut s = Long((0..10_000).map(x).collect(), (0..10_000).map(v).collect());
        let (x, v) = (s.0.clone(), s.1.clone());
        let mut run = |f: &str| Expr::parse(f).unwrap().eval(&mut s).unwrap().to_vec();
        let same = |a: f64, b: f64| a == b || a.is_nan() && b.is_nan() || (a - b).abs() <= 1e-9 * (1.0 + b.abs());
        let last = |i: usize| (0..i).rev().find(|k| !v[*k].is_nan());
        let mut sum = 0.0f64;
        let (delta, deriv, integral) = (run("delta(v)"), run("deriv(v)"), run("integral(v)"));
        for i in 0..x.len() {
            let step = |f: &dyn Fn(usize) -> f64| last(i).filter(|_| !v[i].is_nan()).map_or(f64::NAN, f);
            assert!(same(delta[i], step(&|k| v[i] - v[k])), "{i}");
            assert!(same(deriv[i], step(&|k| (v[i] - v[k]) / (x[i] - x[k]))), "{i}");
            let more = step(&|k| (v[i] + v[k]) / 2.0 * (x[i] - x[k]));
            sum += if more.is_nan() && sum.is_finite() { 0.0 } else { more };
            assert!(i >= 7000 || same(integral[i], if v[i].is_nan() { f64::NAN } else { sum }), "{i}");
        }
        for width in [0.1, 1.0, 7.0, 100.0, 5000.0] {
            let mean = run(&format!("mean(v, {width})"));
            for i in (0..x.len()).step_by(7) {
                let near = (0..x.len()).filter(|k| x[*k] >= x[i] - width / 2.0 && x[*k] <= x[i] + width / 2.0);
                let near: Vec<f64> = near.map(|k| v[k]).filter(|v| !v.is_nan()).collect();
                let want = near.iter().sum::<f64>() / near.len() as f64;
                let want = if want.is_infinite() || v[i].is_nan() { f64::NAN } else { want };
                assert!(same(mean[i], want), "{width} {i}: {} instead of {want}", mean[i]);
            }
        }
        let (picked, bits) = (run("if(v > 0, v ^ 2, -v)"), run("bit(v, 2) + bit(v, 1 + (v > 5)) * 2"));
        for (i, v) in v.iter().enumerate() {
            assert!(same(picked[i], if *v > 0.0 { v * v } else { -v }), "{i}");
            let bit = |n: u64| (register(*v) >> n & 1) as f64;
            let want = if v.is_nan() { *v } else { bit(2) + bit(1 + (*v > 5.0) as u64) * 2.0 };
            assert!(same(bits[i], want), "{i}");
        }
    }

    #[test]
    fn empty_cells_stay_empty() {
        let v = run("gap > 0").unwrap();
        assert!(v[0] == 1.0 && v[1].is_nan() && v[2] == 1.0);
        let d = run("delta(gap)").unwrap();
        assert!(d[1].is_nan() && d[2] == 2.0);
        for f in ["clamp(gap, 2, 9)", "max(gap, 2)", "max(1, gap, 2)"] {
            let v = run(f).unwrap();
            assert!(v[0] == 2.0 && v[1].is_nan() && v[2] == 3.0, "{f}: {v:?}");
        }
        assert_eq!(run("max(gap, a, 1)").unwrap(), [1.0, 2.0, 3.0, 5.0], "one of the channels has a value");
        assert_eq!(run("min(4, 2, 3)").unwrap(), [2.0; 4]);
    }

    #[test]
    fn errors_are_readable() {
        for (src, want) in [
            ("", "Enter a formula"),
            ("a +", "ends too early"),
            ("(a", "Expected “)”"),
            ("foo(a)", "Unknown function"),
            ("min(a)", "takes 2"),
            ("nope", "No channel"),
            ("a b", "Unexpected “b”"),
            ("\"a", "Missing closing"),
        ] {
            let e = run(src).unwrap_err();
            assert!(e.contains(want), "{src}: {e}");
        }
    }
}
