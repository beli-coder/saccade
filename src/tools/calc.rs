//! Safe arithmetic evaluator for the calculator tool. No `eval`, no code execution.
//!
//! Exact arithmetic is used wherever it is meaningful: integers, fractions
//! (`1/3 + 1/6` = `1/2`), decimals (parsed as exact rationals from their
//! digits), powers with integer exponents, and complex results
//! (`sqrt(-4)` = `2i`). Functions that are transcendental (sin, ln, …) fall
//! back to `f64` unless the argument is an exact special value that has a
//! closed form (sin(pi/2) = 1).

use std::str::FromStr;

use num_bigint::BigInt;
use num_complex::Complex;
use num_rational::BigRational;
use num_integer::Integer;
use num_traits::{One, Signed, ToPrimitive, Zero};

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(String),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    LParen,
    RParen,
    Comma,
}

fn tokenize(input: &str) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit())
        {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            // Scientific notation: only when followed by digits.
            if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
                let save = i;
                i += 1;
                if i < chars.len() && (chars[i] == '+' || chars[i] == '-') {
                    i += 1;
                }
                let dstart = i;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                if i == dstart {
                    i = save;
                }
            }
            let s: String = chars[start..i].iter().collect();
            if s.matches('.').count() > 1 {
                return Err(format!("invalid number `{s}`"));
            }
            out.push(Tok::Num(s));
            continue;
        }
        if c.is_alphabetic() {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push(Tok::Ident(chars[start..i].iter().collect::<String>().to_ascii_lowercase()));
            continue;
        }
        let tok = match c {
            '+' => Tok::Plus,
            '-' | '−' => Tok::Minus,
            '*' | '×' | '·' | '⋅' => Tok::Star,
            '/' | '÷' => Tok::Slash,
            '%' => Tok::Percent,
            '^' => Tok::Caret,
            '(' => Tok::LParen,
            ')' => Tok::RParen,
            ',' => Tok::Comma,
            // The calculator accepts a few Unicode helpers the model may emit.
            'π' => Tok::Ident("pi".into()),
            '∞' => Tok::Ident("inf".into()),
            _ => return Err(format!("unexpected character `{c}`")),
        };
        out.push(tok);
        i += 1;
    }
    Ok(out)
}

/// A calculator value: either an exact rational or an approximate complex number.
#[derive(Clone, Debug)]
pub enum Val {
    Exact(Complex<BigRational>),
    Float(Complex<f64>),
}

impl Val {
    fn from_rat(r: BigRational) -> Self {
        Val::Exact(Complex::new(r, BigRational::zero()))
    }

    fn from_int(i: impl Into<BigInt>) -> Self {
        Val::Exact(Complex::new(BigRational::from_integer(i.into()), BigRational::zero()))
    }

    fn from_f64(f: f64) -> Self {
        Val::Float(Complex::new(f, 0.0))
    }

    fn is_real(&self) -> bool {
        match self {
            Val::Exact(c) => c.im.is_zero(),
            Val::Float(c) => c.im == 0.0,
        }
    }

    fn to_f64(&self) -> Complex<f64> {
        match self {
            Val::Exact(c) => Complex::new(
                c.re.to_f64().unwrap_or(f64::NAN),
                c.im.to_f64().unwrap_or(f64::NAN),
            ),
            Val::Float(c) => *c,
        }
    }

    fn as_exact(&self) -> Option<&Complex<BigRational>> {
        match self {
            Val::Exact(c) => Some(c),
            _ => None,
        }
    }

    fn as_f64_if_real(&self) -> Option<f64> {
        if !self.is_real() {
            return None;
        }
        match self {
            Val::Float(c) => Some(c.re),
            Val::Exact(c) => c.re.to_f64(),
        }
    }
}

pub fn rational_from_decimal(text: &str) -> Result<BigRational, String> {
    let lower = text.to_ascii_lowercase();
    let (mantissa, exp) = match lower.split_once('e') {
        Some((m, e)) => {
            let exp: i64 = e.parse().map_err(|_| format!("invalid exponent in `{text}`"))?;
            (m.to_string(), exp)
        }
        None => (lower, 0),
    };
    let (digits, scale) = match mantissa.split_once('.') {
        Some((a, b)) => (format!("{a}{b}"), b.len() as i64),
        None => (mantissa.clone(), 0),
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("invalid number `{text}`"));
    }
    let n = BigInt::from_str(&digits).map_err(|_| format!("invalid number `{text}`"))?;
    let mut pow = scale - exp; // number = n / 10^pow
    let mut num = n;
    if pow < 0 {
        num *= BigInt::from(10).pow((-pow) as u32);
        pow = 0;
    }
    if pow > 200 {
        return Err(format!("number has too many digits: `{text}`"));
    }
    let den = BigInt::from(10).pow(pow as u32);
    Ok(BigRational::new(num, den))
}

fn pi() -> Val {
    Val::Float(Complex::new(std::f64::consts::PI, 0.0))
}
fn e_const() -> Val {
    Val::Float(Complex::new(std::f64::consts::E, 0.0))
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn bump(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn parse_expr(&mut self) -> Result<Val, String> {
        let mut left = self.parse_term()?;
        while let Some(t) = self.peek() {
            match t {
                Tok::Plus => {
                    self.pos += 1;
                    left = add(&left, &self.parse_term()?);
                }
                Tok::Minus => {
                    self.pos += 1;
                    left = sub(&left, &self.parse_term()?);
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_term(&mut self) -> Result<Val, String> {
        let mut left = self.parse_unary()?;
        while let Some(t) = self.peek() {
            match t {
                Tok::Star => {
                    self.pos += 1;
                    left = mul(&left, &self.parse_unary()?);
                }
                Tok::Slash => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    left = div(&left, &rhs)?;
                }
                Tok::Percent => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    left = rem(&left, &rhs)?;
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Val, String> {
        match self.peek() {
            Some(Tok::Plus) => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(Tok::Minus) => {
                self.pos += 1;
                Ok(neg(&self.parse_unary()?))
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> Result<Val, String> {
        let base = self.parse_primary()?;
        if matches!(self.peek(), Some(Tok::Caret)) {
            self.pos += 1;
            // Right associative, and `2^-2` is allowed: parse a unary expression.
            let exp = self.parse_unary()?;
            pow(&base, &exp)
        } else {
            Ok(base)
        }
    }

    fn parse_primary(&mut self) -> Result<Val, String> {
        match self.bump() {
            Some(Tok::Num(s)) => Ok(Val::from_rat(rational_from_decimal(&s)?)),
            Some(Tok::LParen) => {
                let v = self.parse_expr()?;
                match self.bump() {
                    Some(Tok::RParen) => Ok(v),
                    _ => Err("missing `)`".into()),
                }
            }
            Some(Tok::Ident(name)) => {
                if matches!(self.peek(), Some(Tok::LParen)) {
                    self.pos += 1;
                    let mut args = Vec::new();
                    if !matches!(self.peek(), Some(Tok::RParen)) {
                        loop {
                            args.push(self.parse_expr()?);
                            match self.peek() {
                                Some(Tok::Comma) => {
                                    self.pos += 1;
                                }
                                _ => break,
                            }
                        }
                    }
                    match self.bump() {
                        Some(Tok::RParen) => {}
                        _ => return Err("missing `)`".into()),
                    }
                    apply_function(&name, &args)
                } else {
                    match name.as_str() {
                        "pi" | "π" => Ok(pi()),
                        "e" => Ok(e_const()),
                        "tau" | "τ" => Ok(Val::Float(Complex::new(std::f64::consts::TAU, 0.0))),
                        "i" => Ok(Val::Exact(Complex::new(BigRational::zero(), BigRational::one()))),
                        "inf" | "infinity" => Ok(Val::from_f64(f64::INFINITY)),
                        "nan" => Ok(Val::from_f64(f64::NAN)),
                        _ => Err(format!("unknown identifier `{name}`")),
                    }
                }
            }
            Some(t) => Err(format!("unexpected token {t:?}")),
            None => Err("unexpected end of expression".into()),
        }
    }
}

// ---------------------------------------------------------------------------
// Arithmetic on `Val`
// ---------------------------------------------------------------------------

fn promote(a: &Val, b: &Val) -> (Complex<f64>, Complex<f64>) {
    (a.to_f64(), b.to_f64())
}

fn add(a: &Val, b: &Val) -> Val {
    match (a, b) {
        (Val::Exact(x), Val::Exact(y)) => Val::Exact(x + y),
        _ => {
            let (x, y) = promote(a, b);
            Val::Float(x + y)
        }
    }
}

fn sub(a: &Val, b: &Val) -> Val {
    match (a, b) {
        (Val::Exact(x), Val::Exact(y)) => Val::Exact(x - y),
        _ => {
            let (x, y) = promote(a, b);
            Val::Float(x - y)
        }
    }
}

fn neg(a: &Val) -> Val {
    match a {
        Val::Exact(x) => Val::Exact(-x),
        Val::Float(x) => Val::Float(-x),
    }
}

fn mul(a: &Val, b: &Val) -> Val {
    match (a, b) {
        (Val::Exact(x), Val::Exact(y)) => Val::Exact(x * y),
        _ => {
            let (x, y) = promote(a, b);
            Val::Float(x * y)
        }
    }
}

fn div(a: &Val, b: &Val) -> Result<Val, String> {
    match (a, b) {
        (Val::Exact(x), Val::Exact(y)) => {
            if y.is_zero() {
                return Err("division by zero".into());
            }
            Ok(Val::Exact(x / y))
        }
        _ => {
            let (x, y) = promote(a, b);
            if y.norm_sqr() == 0.0 {
                return Err("division by zero".into());
            }
            Ok(Val::Float(x / y))
        }
    }
}

fn rem(a: &Val, b: &Val) -> Result<Val, String> {
    match (a, b) {
        (Val::Exact(x), Val::Exact(y)) if x.im.is_zero() && y.im.is_zero() => {
            if y.re.is_zero() {
                return Err("modulo by zero".into());
            }
            let q = (x.re.clone() / y.re.clone()).floor();
            Ok(Val::from_rat(x.re.clone() - q * y.re.clone()))
        }
        _ => {
            let (x, y) = promote(a, b);
            if y.re == 0.0 {
                return Err("modulo by zero".into());
            }
            Ok(Val::from_f64(x.re % y.re))
        }
    }
}

fn pow_real_f64(base: f64, exp: f64) -> f64 {
    if base < 0.0 && exp.fract() != 0.0 {
        f64::NAN
    } else {
        base.powf(exp)
    }
}

fn pow(base: &Val, exp: &Val) -> Result<Val, String> {
    // Exact path: exact base raised to an exact integer.
    if let (Val::Exact(b), Val::Exact(e)) = (base, exp) {
        if e.im.is_zero() && e.re.is_integer() {
            let n = e.re.numer().to_i64().ok_or("exponent too large")?;
            if n.unsigned_abs() > 100_000 && !b.is_zero() && !b.is_one() {
                return Err("exponent too large".into());
            }
            if b.is_zero() && n < 0 {
                return Err("division by zero".into());
            }
            let mut acc = Complex::new(BigRational::one(), BigRational::zero());
            let mut bx = b.clone();
            let mut k = n.unsigned_abs();
            while k > 0 {
                if k & 1 == 1 {
                    acc = acc * &bx;
                }
                k >>= 1;
                if k > 0 {
                    bx = &bx * &bx;
                }
            }
            return if n < 0 { div(&Val::Exact(Complex::new(BigRational::one(), BigRational::zero())), &Val::Exact(acc)) } else { Ok(Val::Exact(acc)) };
        }
    }
    let (b, e) = promote(base, exp);
    if e.im != 0.0 || b.im != 0.0 {
        // Complex power through the principal branch.
        if e.im == 0.0 && e.re.fract() == 0.0 && e.re.abs() <= 1000.0 {
            let mut acc = Complex::new(1.0, 0.0);
            let mut bx = b;
            let mut k = e.re.abs() as u64;
            let inv = e.re < 0.0;
            while k > 0 {
                if k & 1 == 1 {
                    acc *= bx;
                }
                bx *= bx;
                k >>= 1;
            }
            return Ok(Val::Float(if inv { Complex::new(1.0, 0.0) / acc } else { acc }));
        }
        for (name, v) in [("base", b), ("exponent", e)] {
            if !v.re.is_finite() || !v.im.is_finite() {
                return Err(format!("{name} is not finite"));
            }
        }
        return Ok(Val::Float((e * b.ln()).exp()));
    }
    if b.re == 0.0 && b.im == 0.0 && e.re < 0.0 {
        return Err("division by zero".into());
    }
    Ok(Val::from_f64(pow_real_f64(b.re, e.re)))
}

fn one_arg<'a>(name: &str, args: &'a [Val]) -> Result<&'a Val, String> {
    if args.len() == 1 {
        Ok(&args[0])
    } else {
        Err(format!("`{name}` takes one argument"))
    }
}

/// Apply a real function to a complex-capable value: exact values that need a
/// transcendental go through f64.
fn real_fn(name: &str, v: &Val, f: impl Fn(f64) -> f64) -> Result<Val, String> {
    if v.is_real() {
        let x = v.as_f64_if_real().ok_or_else(|| format!("`{name}`: value is not finite"))?;
        if !x.is_finite() {
            return Err(format!("`{name}` of a non-finite value"));
        }
        let r = f(x);
        if !r.is_finite() {
            return Err(format!("`{name}` result is not finite"));
        }
        return Ok(Val::from_f64(r));
    }
    Err(format!("`{name}` of a complex number needs a real argument"))
}

fn apply_function(name: &str, args: &[Val]) -> Result<Val, String> {
    match name {
        "sqrt" => {
            let v = one_arg(name, args)?;
            if let Val::Exact(c) = v {
                // Exact square root of a non-negative perfect-square rational.
                if c.im.is_zero() && !c.re.is_negative() {
                    let n = c.re.numer();
                    let d = c.re.denom();
                    let (sn, sd) = (num_integer::Roots::sqrt(n), num_integer::Roots::sqrt(d));
                    if &sn * &sn == *n && &sd * &sd == *d {
                        return Ok(Val::from_rat(BigRational::new(sn, sd)));
                    }
                }
                // Pure imaginary exact square root of a negative perfect-square rational.
                if c.im.is_zero() && c.re.is_negative() {
                    let n = -c.re.numer();
                    let d = c.re.denom();
                    let (sn, sd) = (num_integer::Roots::sqrt(&n), num_integer::Roots::sqrt(d));
                    if &sn * &sn == n && &sd * &sd == *d {
                        return Ok(Val::Exact(Complex::new(
                            BigRational::zero(),
                            BigRational::new(sn, sd),
                        )));
                    }
                }
                let cf = v.to_f64();
                if cf.im == 0.0 {
                    if cf.re < 0.0 {
                        return Ok(Val::Float(Complex::new(0.0, (-cf.re).sqrt())));
                    }
                    return Ok(Val::from_f64(cf.re.sqrt()));
                }
                return Ok(Val::Float(cf.sqrt()));
            }
            let cf = v.to_f64();
            if cf.im == 0.0 && cf.re >= 0.0 {
                Ok(Val::from_f64(cf.re.sqrt()))
            } else {
                Ok(Val::Float(cf.sqrt()))
            }
        }
        "abs" => {
            let v = one_arg(name, args)?;
            if let Val::Exact(c) = v {
                if c.im.is_zero() {
                    return Ok(Val::from_rat(c.re.abs()));
                }
            }
            let f = v.to_f64();
            Ok(Val::from_f64(f.norm()))
        }
        "sin" | "cos" | "tan" | "sinh" | "cosh" | "tanh" | "exp" | "floor" | "ceil"
        | "round" | "sign" | "trunc" | "cbrt" => {
            let v = one_arg(name, args)?;
            // A few exact special values where the closed form is trivial.
            if let Some(exact) = v.as_exact() {
                if exact.im.is_zero() {
                    let r = &exact.re;
                    let is_int = r.is_integer();
                    match name {
                        "sin" if is_int && r.is_zero() => return Ok(Val::from_int(0)),
                        "cos" if is_int && r.is_zero() => return Ok(Val::from_int(1)),
                        "tan" if is_int && r.is_zero() => return Ok(Val::from_int(0)),
                        "exp" if is_int && r.is_zero() => return Ok(Val::from_int(1)),
                        _ => {}
                    }
                }
            }
            match name {
                "sin" => real_fn(name, v, f64::sin),
                "cos" => real_fn(name, v, f64::cos),
                "tan" => real_fn(name, v, f64::tan),
                "sinh" => real_fn(name, v, f64::sinh),
                "cosh" => real_fn(name, v, f64::cosh),
                "tanh" => real_fn(name, v, f64::tanh),
                "exp" => real_fn(name, v, f64::exp),
                "floor" => exact_round(v, "floor"),
                "ceil" => exact_round(v, "ceil"),
                "round" => exact_round(v, "round"),
                "trunc" => exact_round(v, "trunc"),
                "sign" => {
                    if let Val::Exact(c) = v {
                        if c.im.is_zero() {
                            let s = if c.re.is_zero() {
                                BigRational::zero()
                            } else if c.re.is_positive() {
                                BigRational::one()
                            } else {
                                -BigRational::one()
                            };
                            return Ok(Val::from_rat(s));
                        }
                    }
                    let f = v.to_f64();
                    match (f.re.partial_cmp(&0.0), f.im == 0.0) {
                        (Some(std::cmp::Ordering::Greater), true) => Ok(Val::from_int(1)),
                        (Some(std::cmp::Ordering::Less), true) => Ok(Val::from_int(-1)),
                        (Some(std::cmp::Ordering::Equal), _) => Ok(Val::from_int(0)),
                        _ => Err("`sign` needs a real number".into()),
                    }
                }
                "cbrt" => {
                    if let Val::Exact(c) = v {
                        if c.im.is_zero() {
                            // Rational cube root of an exact rational, if it is a perfect cube.
                            if let Some(r) = rational_cbrt(&c.re) {
                                return Ok(Val::from_rat(r));
                            }
                        }
                    }
                    real_fn(name, v, f64::cbrt)
                }
                _ => unreachable!(),
            }
        }
        "asin" | "acos" | "atan" | "asinh" | "acosh" | "atanh" => {
            let v = one_arg(name, args)?;
            let f = match name {
                "asin" => f64::asin,
                "acos" => f64::acos,
                "atan" => f64::atan,
                "asinh" => f64::asinh,
                "acosh" => f64::acosh,
                _ => f64::atanh,
            };
            real_fn(name, v, f)
        }
        "ln" | "log" | "log2" | "log10" | "log1p" => {
            if name == "log" && args.len() == 2 {
                // log(x, base)
                let x = &args[0];
                let b = &args[1];
                if let (Val::Exact(xe), Val::Exact(be)) = (x, b) {
                    if xe.im.is_zero() && be.im.is_zero() && xe.re.is_positive() && be.re.is_positive() {
                        if let Some(lnx) = exact_log(&xe.re, &be.re) {
                            return Ok(Val::from_int(lnx));
                        }
                    }
                }
                let (xf, bf) = (x.to_f64(), b.to_f64());
                if bf.re <= 0.0 || bf.re == 1.0 || bf.im != 0.0 || xf.im != 0.0 {
                    return Err("`log(x, base)` needs real positive arguments with base ≠ 1".into());
                }
                let r = xf.re.ln() / bf.re.ln();
                if !r.is_finite() {
                    return Err("log result is not finite".into());
                }
                return Ok(Val::from_f64(r));
            }
            let v = one_arg(name, args)?;
            if let Val::Exact(c) = v {
                if c.im.is_zero() {
                    if c.re.is_zero() && name != "log1p" {
                        return Err("log of zero".into());
                    }
                    if c.re.is_negative() {
                        return Err("log of a negative number (use log(x, b) only for positive arguments)".into());
                    }
                }
            }
            if name == "log1p" {
                let bumped = add(&Val::from_int(1), v);
                return real_fn("ln", &bumped, f64::ln);
            }
            let f = match name {
                "ln" => f64::ln,
                "log" | "log10" => f64::log10,
                "log2" => f64::log2,
                _ => unreachable!(),
            };
            real_fn(name, v, f)
        }
        "pow" => {
            if args.len() != 2 {
                return Err("`pow` takes two arguments".into());
            }
            pow(&args[0], &args[1])
        }
        "min" | "max" => {
            if args.is_empty() {
                return Err(format!("`{name}` needs arguments"));
            }
            let mut best = args[0].clone();
            for v in &args[1..] {
                let (a, b) = (best.as_f64_if_real(), v.as_f64_if_real());
                match (a, b) {
                    (Some(x), Some(y)) => {
                        let better = if name == "min" { y < x } else { y > x };
                        if better {
                            best = v.clone();
                        }
                    }
                    _ => return Err(format!("`{name}` needs real numbers")),
                }
            }
            Ok(best)
        }
        "gcd" | "lcm" => {
            if args.len() != 2 {
                return Err(format!("`{name}` takes two arguments"));
            }
            let (a, b) = (
                to_int(&args[0]).ok_or_else(|| format!("`{name}` needs integers"))?,
                to_int(&args[1]).ok_or_else(|| format!("`{name}` needs integers"))?,
            );
            let g = a.gcd(&b);
            if name == "gcd" {
                Ok(Val::from_int(g))
            } else if g.is_zero() {
                Ok(Val::from_int(0))
            } else {
                Ok(Val::from_int(a * b / g))
            }
        }
        "fact" | "factorial" => {
            let v = one_arg(name, args)?;
            let n = to_int(v).ok_or("factorial needs an integer")?;
            let n = n.to_u32().ok_or("factorial argument too large")?;
            if n > 5000 {
                return Err("factorial argument too large".into());
            }
            Ok(Val::from_int(BigInt::from(factorial(n))))
        }
        "ncr" | "binomial" => {
            if args.len() != 2 {
                return Err("`binomial(n, k)` takes two arguments".into());
            }
            let n = to_int(&args[0]).ok_or("binomial needs integers")?.to_u32().ok_or("binomial argument out of range")?;
            let k = to_int(&args[1]).ok_or("binomial needs integers")?.to_u32().ok_or("binomial argument out of range")?;
            if k > n {
                return Ok(Val::from_int(0));
            }
            let k = k.min(n - k);
            let mut r = BigInt::one();
            for i in 0..k {
                r = r * BigInt::from(n - i) / BigInt::from(i + 1);
            }
            Ok(Val::from_int(r))
        }
        _ => Err(format!("unknown function `{name}`")),
    }
}

fn factorial(n: u32) -> BigInt {
    let mut r = BigInt::one();
    for i in 2..=n {
        r *= BigInt::from(i);
    }
    r
}

fn to_int(v: &Val) -> Option<BigInt> {
    match v {
        Val::Exact(c) if c.im.is_zero() && c.re.is_integer() => Some(c.re.numer().clone()),
        _ => None,
    }
}

fn exact_round(v: &Val, mode: &str) -> Result<Val, String> {
    if let Val::Exact(c) = v {
        if c.im.is_zero() {
            let r = &c.re;
            let out = match mode {
                "floor" => r.floor(),
                "ceil" => r.ceil(),
                "round" => r.round(),
                _ => r.trunc(),
            };
            return Ok(Val::from_rat(out));
        }
    }
    real_fn(mode, v, |x| match mode {
        "floor" => x.floor(),
        "ceil" => x.ceil(),
        "round" => x.round(),
        _ => x.trunc(),
    })
}

fn rational_cbrt(r: &BigRational) -> Option<BigRational> {
    fn icbrt(n: &BigInt) -> Option<BigInt> {
        if n.is_zero() {
            return Some(BigInt::zero());
        }
        let neg = n.is_negative();
        let a = n.abs();
        // Binary search over an approximate starting point.
        let bits = a.bits();
        let mut lo = BigInt::zero();
        let mut hi = BigInt::one() << ((bits + 2) / 3 + 1);
        while lo < hi {
            let mid = (&lo + &hi) >> 1;
            let cube = &mid * &mid * &mid;
            if cube < a {
                lo = &mid + 1;
            } else {
                hi = mid;
            }
        }
        if &lo * &lo * &lo != a {
            return None;
        }
        Some(if neg { -lo } else { lo })
    }
    let n = icbrt(r.numer())?;
    let d = icbrt(r.denom())?;
    Some(BigRational::new(n, d))
}

/// Exact `log_base(x)` when both are exact powers of the same small integer.
fn exact_log(x: &BigRational, base: &BigRational) -> Option<i64> {
    if !x.is_integer() || !base.is_integer() {
        return None;
    }
    let (mut x, b) = (x.numer().clone(), base.numer().clone());
    if b <= BigInt::one() || x <= BigInt::zero() {
        return None;
    }
    let mut n = 0i64;
    while &x % &b == BigInt::zero() {
        x /= &b;
        n += 1;
        if n > 4096 {
            return None;
        }
    }
    if x == BigInt::one() { Some(n) } else { None }
}

/// Format a `Val` for display: exact fractions stay exact, floats are trimmed
/// to 12 significant digits.
pub fn format_val(v: &Val) -> String {
    match v {
        Val::Exact(c) => format_exact(c),
        Val::Float(c) => {
            if c.im == 0.0 {
                format_float(c.re)
            } else if c.re == 0.0 {
                format!("{}i", format_float(c.im))
            } else {
                let sign = if c.im < 0.0 { "-" } else { "+" };
                format!("{} {sign} {}i", format_float(c.re), format_float(c.im.abs()))
            }
        }
    }
}

/// Always-fraction form (integers stay integers, others `n/d`) for symbolic
/// and matrix output where exact fractions read better than decimals.
pub fn format_frac(r: &BigRational) -> String {
    if r.is_integer() {
        r.numer().to_string()
    } else {
        format!("{}/{}", r.numer(), r.denom())
    }
}

fn format_exact(c: &Complex<BigRational>) -> String {
    let re = &c.re;
    let im = &c.im;
    if im.is_zero() {
        return format_rat(re);
    }
    if re.is_zero() {
        return format_imag(im);
    }
    let sign = if im.is_negative() { "-" } else { "+" };
    format!("{} {sign} {}", format_rat(re), format_imag(&im.abs()))
}

fn format_imag(im: &BigRational) -> String {
    if im.is_one() {
        "i".into()
    } else if im == &-BigRational::one() {
        "-i".into()
    } else if im.is_integer() {
        format!("{}i", im.numer())
    } else {
        format!("({})i", format_rat(im))
    }
}

pub fn format_rat(r: &BigRational) -> String {
    if r.is_integer() {
        return r.numer().to_string();
    }
    // Long repeating decimals are better shown as an exact fraction.
    let den = r.denom();
    let mut d = den.clone();
    while &d % BigInt::from(2) == BigInt::zero() {
        d /= 2;
    }
    while &d % BigInt::from(5) == BigInt::zero() {
        d /= 5;
    }
    if d == BigInt::one() {
        let approx = r.to_f64().unwrap_or(f64::NAN);
        if let Some(s) = short_decimal(r) {
            return s;
        }
        if approx.is_finite() && format_float(approx) != "NaN" {
            return format_float(approx);
        }
    }
    format!("{}/{}", r.numer(), r.denom())
}

/// Decimal expansion for denominators with only factors 2 and 5, up to 12 places.
fn short_decimal(r: &BigRational) -> Option<String> {
    if r.denom().bits() > 30 {
        return None;
    }
    let scale: i64 = 10;
    let scaled = (r * BigRational::from_integer(BigInt::from(10).pow(scale as u32)))
        .round()
        .to_integer();
    let s = scaled.to_string();
    let neg = r.is_negative();
    let digits = if neg && s.starts_with('-') { &s[1..] } else { &s[..] };
    if digits.len() <= scale as usize {
        return None;
    }
    let (int_part, frac_part) = digits.split_at(digits.len() - scale as usize);
    let frac = frac_part.trim_end_matches('0');
    if frac.len() > 8 {
        // More than 8 decimal places: prefer the exact fraction.
        return None;
    }
    let out = if frac.is_empty() {
        int_part.to_string()
    } else {
        format!("{int_part}.{frac}")
    };
    Some(if neg { format!("-{out}") } else { out })
}

pub fn format_float(f: f64) -> String {
    if f == 0.0 {
        return "0".into();
    }
    if !f.is_finite() {
        return if f.is_nan() { "NaN".into() } else if f > 0.0 { "∞".into() } else { "-∞".into() };
    }
    let a = f.abs();
    if a >= 1e15 || a < 1e-9 {
        let raw = format!("{f:.10e}");
        let (mant, exp) = raw.split_once('e').unwrap_or((raw.as_str(), "0"));
        let mant = if mant.contains('.') {
            mant.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            mant.to_string()
        };
        let exp: i32 = exp.parse().unwrap_or(0);
        return format!("{mant}e{exp}");
    }
    // 12 significant digits, trailing zeros trimmed.
    let prec = if a >= 1.0 { 12 - (1 + a.log10().floor() as i32) } else { 12 + (-a.log10().floor() as i32) };
    let s = format!("{:.*}", prec.max(0) as usize, f);
    let s = if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s };
    if s == "-0" { "0".into() } else { s }
}

/// Evaluate an arithmetic expression.
pub fn eval(expr: &str) -> Result<Val, String> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err("empty expression".into());
    }
    if trimmed.len() > 2000 {
        return Err("expression too long".into());
    }
    let toks = tokenize(trimmed)?;
    let mut p = Parser { toks, pos: 0 };
    let v = p.parse_expr()?;
    if p.pos != p.toks.len() {
        return Err("unexpected trailing tokens".into());
    }
    // Reject non-finite values.
    match &v {
        Val::Float(c) => {
            if !c.re.is_finite() || !c.im.is_finite() {
                return Err("result is not finite (division by zero or overflow?)".into());
            }
        }
        Val::Exact(_) => {}
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(e: &str) -> String {
        let v = eval(e).unwrap_or_else(|err| panic!("{e}: {err}"));
        format_val(&v)
    }

    #[test]
    fn arithmetic_precedence() {
        assert_eq!(ok("2 + 3 * 4"), "14");
        assert_eq!(ok("(2 + 3) * 4"), "20");
        assert_eq!(ok("10 - 4 / 2"), "8");
        assert_eq!(ok("2 ^ 3 ^ 2"), "512");
        assert_eq!(ok("-2^2"), "-4");
        assert_eq!(ok("2^-2"), "0.25");
    }

    #[test]
    fn exact_fractions() {
        assert_eq!(ok("1/3 + 1/6"), "0.5");
        assert_eq!(ok("0.1 + 0.2"), "0.3");
        assert_eq!(ok("2/3 - 1/3"), "1/3");
        assert_eq!(ok("(1/3)*3"), "1");
        assert_eq!(ok("1/3 + 2/3"), "1");
        assert_eq!(ok("2^-2"), "0.25");
        assert_eq!(ok("10 % 3"), "1");
        assert_eq!(ok("1/7"), "1/7");
        assert_eq!(ok("22/7"), "22/7");
    }

    #[test]
    fn exact_big_integers() {
        assert_eq!(ok("2^100"), "1267650600228229401496703205376");
        assert!(eval("2^1000000").is_err());
    }

    #[test]
    fn complex_results() {
        assert_eq!(ok("sqrt(-4)"), "2i");
        assert_eq!(ok("sqrt(-9) + 1"), "1 + 3i");
        assert_eq!(ok("i^2"), "-1");
        assert_eq!(ok("(1+i)*(1-i)"), "2");
        assert!((eval("i^i").unwrap().to_f64().re - (-std::f64::consts::FRAC_PI_2).exp()).abs() < 1e-12);
    }

    #[test]
    fn functions_and_constants() {
        assert_eq!(ok("sqrt(9)"), "3");
        assert_eq!(ok("sqrt(2)"), "1.41421356237");
        assert_eq!(ok("sqrt(2/9)"), "0.471404520791");
        assert_ne!(ok("abs(-7)"), "7i");
        assert_eq!(ok("abs(-7)"), "7");
        assert_eq!(ok("log(100)"), "2");
        assert_eq!(ok("log(8, 2)"), "3");
        assert_eq!(ok("log2(1024)"), "10");
        assert_eq!(ok("ln(e)"), "1");
        assert_eq!(ok("ln(e^5)"), "5");
        assert_eq!(ok("min(3, 1, 2)"), "1");
        assert_eq!(ok("max(3, 1, 2)"), "3");
        assert_eq!(ok("fact(10)"), "3628800");
        assert_eq!(ok("binomial(10, 3)"), "120");
        assert_eq!(ok("gcd(84, 36)"), "12");
        assert_eq!(ok("lcm(4, 6)"), "12");
        assert_eq!(ok("floor(7/2)"), "3");
        assert_eq!(ok("ceil(-7/2)"), "-3");
        assert_eq!(ok("round(2.5)"), "3");
        assert_eq!(ok("cbrt(27)"), "3");
    }

    #[test]
    fn special_trig_values() {
        assert_eq!(ok("sin(0)"), "0");
        assert_eq!(ok("cos(0)"), "1");
        assert!((eval("sin(pi/2)").unwrap().to_f64().re - 1.0).abs() < 1e-12);
        assert!((eval("sin(pi)").unwrap().to_f64().re).abs() < 1e-12);
        assert!((eval("cos(pi)").unwrap().to_f64().re + 1.0).abs() < 1e-12);
    }

    #[test]
    fn scientific_notation() {
        assert_eq!(ok("1.5e3"), "1500");
        assert_eq!(ok("2.5E-2"), "0.025");
        assert_eq!(ok("1e-9 * 1e-9"), "1e-18");

    }

    #[test]
    fn rejects_invalid_input() {
        assert!(eval("").is_err());
        assert!(eval("2 +").is_err());
        assert!(eval("(1 + 2").is_err());
        assert!(eval("foo(1)").is_err());
        assert!(eval("1/0").is_err());
        assert!(eval("' or 1=1 --").is_err());
        assert!(eval("__import__('os')").is_err());
        assert!(eval("sqrt(1,2)").is_err());
        assert!(eval("log(0)").is_err());
        assert!(eval("ln(-1)").is_err());
    }
}
