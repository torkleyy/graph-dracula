//! Formulas for computed channels, evaluated on whole columns at a time.

use crate::{numbers::Numbers, series::register};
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
    fn apply(self, a: f64, b: f64) -> f64 {
        // Empty cells stay empty instead of comparing as false.
        if a.is_nan() || b.is_nan() {
            return f64::NAN;
        }
        let truth = |t: bool| t as u8 as f64;
        match self {
            Op::Add => a + b,
            Op::Sub => a - b,
            Op::Mul => a * b,
            Op::Div => a / b,
            Op::Rem => a.rem_euclid(b),
            Op::Pow => a.powf(b),
            Op::Lt => truth(a < b),
            Op::Le => truth(a <= b),
            Op::Gt => truth(a > b),
            Op::Ge => truth(a >= b),
            Op::Eq => truth(a == b),
            Op::Ne => truth(a != b),
            Op::And => truth(a != 0.0 && b != 0.0),
            Op::Or => truth(a != 0.0 || b != 0.0),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Func {
    Map(fn(f64) -> f64),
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
    Neg(Box<Node>),
    Not(Box<Node>),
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
            return Ok(Node::Neg(self.unary()?.into()));
        }
        if self.eat("!") {
            return Ok(Node::Not(self.unary()?.into()));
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
            "abs" => (Func::Map(f64::abs), 1..=1),
            "sqrt" => (Func::Map(f64::sqrt), 1..=1),
            "exp" => (Func::Map(f64::exp), 1..=1),
            "ln" => (Func::Map(f64::ln), 1..=1),
            "log10" => (Func::Map(f64::log10), 1..=1),
            "sin" => (Func::Map(f64::sin), 1..=1),
            "cos" => (Func::Map(f64::cos), 1..=1),
            "tan" => (Func::Map(f64::tan), 1..=1),
            "floor" => (Func::Map(f64::floor), 1..=1),
            "ceil" => (Func::Map(f64::ceil), 1..=1),
            "round" => (Func::Map(f64::round), 1..=1),
            "sign" => (Func::Map(|v| if v == 0.0 { 0.0 } else { v.signum() }), 1..=1),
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

enum Value {
    Scalar(f64),
    Owned(Vec<f64>),
    Shared(Arc<Numbers>),
}

impl Value {
    #[inline]
    fn get(&self, i: usize) -> f64 {
        match self {
            Value::Scalar(v) => *v,
            Value::Owned(v) => v[i],
            Value::Shared(v) => v.at(i),
        }
    }

    fn map(self, f: impl Fn(f64) -> f64) -> Value {
        match self {
            Value::Scalar(v) => Value::Scalar(f(v)),
            Value::Owned(mut v) => {
                v.iter_mut().for_each(|v| *v = f(*v));
                Value::Owned(v)
            }
            Value::Shared(v) => Value::Owned(v.iter().map(f).collect()),
        }
    }

    fn zip(self, other: Value, f: impl Fn(f64, f64) -> f64) -> Value {
        match (self, other) {
            (a, Value::Scalar(b)) => a.map(|a| f(a, b)),
            (Value::Scalar(a), b) => b.map(|b| f(a, b)),
            (Value::Owned(mut a), b) => {
                a.iter_mut().enumerate().for_each(|(i, a)| *a = f(*a, b.get(i)));
                Value::Owned(a)
            }
            (Value::Shared(a), Value::Shared(b)) => {
                Value::Owned(a.iter().zip(b.iter()).map(|(a, b)| f(a, b)).collect())
            }
            (Value::Shared(a), b) => Value::Owned(a.iter().enumerate().map(|(i, a)| f(a, b.get(i))).collect()),
        }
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

    pub fn eval(&self, scope: &mut impl Scope) -> Result<Arc<Numbers>, String> {
        let rows = scope.x().len();
        Ok(match eval(&self.0, scope)? {
            Value::Scalar(v) => Arc::new(std::iter::repeat_n(v, rows).collect()),
            Value::Owned(v) => Arc::new(v.into()),
            Value::Shared(v) => v,
        })
    }
}

fn eval(node: &Node, s: &mut impl Scope) -> Result<Value, String> {
    Ok(match node {
        Node::Number(v) => Value::Scalar(*v),
        Node::X => Value::Shared(s.x()),
        Node::Channel(name) => Value::Shared(s.channel(name)?),
        Node::Neg(a) => eval(a, s)?.map(|v| -v),
        Node::Not(a) => eval(a, s)?.map(|v| if v.is_nan() { v } else { (v == 0.0) as u8 as f64 }),
        Node::Binary(op, a, b) => {
            let (a, b, op) = (eval(a, s)?, eval(b, s)?, *op);
            a.zip(b, move |a, b| op.apply(a, b))
        }
        Node::Call(f, args) => call(*f, args, s)?,
    })
}

/// Applies `f` to values, and leaves empty ones empty.
fn filled(f: fn(f64, f64) -> f64) -> impl Fn(f64, f64) -> f64 {
    move |v, by| if v.is_nan() { v } else { f(v, by) }
}

fn call(f: Func, args: &[Node], s: &mut impl Scope) -> Result<Value, String> {
    let mut v = args.iter().map(|a| eval(a, s)).collect::<Result<Vec<_>, _>>()?.into_iter();
    let mut next = || v.next().unwrap();
    let x = s.x();
    let rows = x.len();
    Ok(match f {
        Func::Map(f) => next().map(f),
        Func::Min | Func::Max => {
            let pick = if matches!(f, Func::Min) { f64::min } else { f64::max };
            // Empty channels do not count, but a constant must not fill rows where all of them are empty.
            let (constants, channels): (Vec<_>, Vec<_>) = v.partition(|v| matches!(v, Value::Scalar(_)));
            let all = |v: Vec<Value>| v.into_iter().reduce(|a, b| a.zip(b, pick));
            match (all(channels), all(constants)) {
                (Some(a), Some(b)) => a.zip(b, filled(pick)),
                (a, b) => a.or(b).unwrap(),
            }
        }
        Func::Clamp => next().zip(next(), filled(f64::max)).zip(next(), filled(f64::min)),
        Func::If => {
            let (cond, a, b) = (next(), next(), next());
            let pick = |i| match cond.get(i) {
                c if c.is_nan() => c,
                0.0 => b.get(i),
                _ => a.get(i),
            };
            Value::Owned((0..rows).map(pick).collect())
        }
        Func::Bit => {
            let exact = if let Node::Channel(name) = &args[0] { s.exact(name) } else { None };
            let (v, n) = (next(), next());
            let bit = |v: u64, n: f64| (v >> (n as u32).min(63) & 1) as f64;
            match exact {
                Some(e) => {
                    let at = |i| if v.get(i).is_nan() { f64::NAN } else { bit(e[i], n.get(i)) };
                    Value::Owned((0..rows).map(at).collect())
                }
                None => v.zip(n, |v, n| if v.is_nan() { v } else { bit(register(v), n) }),
            }
        }
        Func::Delta | Func::Deriv => {
            let v = next();
            // The last value that was not empty, and where.
            let mut last: Option<(f64, f64)> = None;
            let step = |(i, x): (usize, f64)| {
                let v = v.get(i);
                if v.is_nan() {
                    return v;
                }
                last.replace((x, v)).map_or(f64::NAN, |(before, was)| match (f, x - before) {
                    (Func::Delta, _) => v - was,
                    (_, 0.0) => f64::NAN,
                    (_, dx) => (v - was) / dx,
                })
            };
            Value::Owned(x.iter().enumerate().map(step).collect())
        }
        Func::Integral => {
            let v = next();
            let (mut sum, mut last) = (0.0, None::<(f64, f64)>);
            let step = |(i, x): (usize, f64)| {
                let v = v.get(i);
                if v.is_nan() {
                    return v;
                }
                if let Some((before, was)) = last.replace((x, v)) {
                    sum += (v + was) / 2.0 * (x - before);
                }
                sum
            };
            Value::Owned(x.iter().enumerate().map(step).collect())
        }
        Func::Mean => {
            let (v, width) = (next(), next());
            let Value::Scalar(width) = width else { return Err("mean() needs a constant width".into()) };
            // A centred window. Neumaier summation keeps the running sum from drifting.
            let (mut lo, mut hi, mut n) = (0, 0, 0usize);
            // Infinite values in the window. In the sum, they would spoil all that follows.
            let mut infinite = 0usize;
            let (mut sum, mut carry) = (0.0f64, 0.0f64);
            let mut add = |v: f64| {
                let t = sum + v;
                carry += if sum.abs() >= v.abs() { (sum - t) + v } else { (v - t) + sum };
                sum = t;
                sum + carry
            };
            let mut out = Vec::with_capacity(rows);
            let mut total = 0.0;
            for (i, at) in x.iter().enumerate() {
                while hi < rows && x.at(hi) <= at + width / 2.0 {
                    let v = v.get(hi);
                    if v.is_finite() {
                        total = add(v);
                        n += 1;
                    }
                    infinite += v.is_infinite() as usize;
                    hi += 1;
                }
                while lo < hi && x.at(lo) < at - width / 2.0 {
                    let v = v.get(lo);
                    if v.is_finite() {
                        total = add(-v);
                        n -= 1;
                    }
                    infinite -= v.is_infinite() as usize;
                    lo += 1;
                }
                out.push(if n == 0 || infinite > 0 || v.get(i).is_nan() { f64::NAN } else { total / n as f64 });
            }
            Value::Owned(out)
        }
    })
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
