//! Pure-Rust symbolic math for the `math` tool: exact rational algebra,
//! simplification/expansion, differentiation, polynomial integration, numeric
//! definite integration, equation solving, substitution and evaluation.
//!
//! Expressions are kept in a polynomial normal form over rational numbers
//! (`Term` = coefficient × product of atomic powers), which makes expansion and
//! like-term collection exact. Anything that is not a polynomial (sin(x),
//! division by a variable, non-integer powers) is treated structurally: atoms
//! are kept symbolic and only the rules that are certainly valid are applied.

use std::collections::BTreeMap;

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{One, Signed, ToPrimitive, Zero};

use super::calc::{format_float, format_frac, rational_from_decimal};

pub type Rat = BigRational;

/// Canonical expression tree. A `Poly` is a sum of monomials; `Quot` keeps an
/// unexpanded quotient so `1/(x+1)` stays readable.
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    /// Sum of c · ∏ atom^exp, keyed by BTreeMap<String, i64> with a canonical atom key.
    Poly(Vec<Term>),
    /// An opaque non-polynomial node (function call, or a quotient).
    Fun(String, Vec<Expr>),
    Quot(Box<Expr>, Box<Expr>),
    Pow(Box<Expr>, Box<Expr>),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Atom {
    pub key: String,
    pub display: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Term {
    pub coeff: Rat,
    /// Atom key → exponent (integer, can be negative inside quotients handled separately).
    pub factors: BTreeMap<String, i64>,
    /// Display names for the atoms referenced in `factors`.
    pub names: BTreeMap<String, String>,
}

impl Term {
    fn constant(c: Rat) -> Self {
        Term { coeff: c, factors: BTreeMap::new(), names: BTreeMap::new() }
    }

    fn atom(key: String, display: String) -> Self {
        let mut factors = BTreeMap::new();
        factors.insert(key.clone(), 1);
        let mut names = BTreeMap::new();
        names.insert(key, display);
        Term { coeff: Rat::one(), factors, names }
    }

    fn is_constant(&self) -> bool {
        self.factors.is_empty()
    }

    fn key(&self) -> String {
        self.factors
            .iter()
            .map(|(k, e)| format!("{k}^{e}"))
            .collect::<Vec<_>>()
            .join("*")
    }
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(String),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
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
        if c.is_ascii_digit() || (c == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit()) {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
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
            out.push(Tok::Num(chars[start..i].iter().collect()));
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            // `pi` is a constant, not a variable called p times i.
            out.push(Tok::Ident(chars[start..i].iter().collect::<String>()));
            continue;
        }
        let tok = match c {
            '+' => Tok::Plus,
            '-' | '−' => Tok::Minus,
            '*' | '×' | '·' => Tok::Star,
            '/' | '÷' => Tok::Slash,
            '^' => Tok::Caret,
            '(' => Tok::LParen,
            ')' => Tok::RParen,
            ',' => Tok::Comma,
            _ => return Err(format!("unexpected character `{c}`")),
        };
        // `**` is a synonym for `^`.
        if tok == Tok::Star && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 1;
            out.push(Tok::Caret);
        } else {
            out.push(tok);
        }
        i += 1;
    }
    Ok(out)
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

    fn parse_sum(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_product()?;
        loop {
            match self.peek() {
                Some(Tok::Plus) => {
                    self.pos += 1;
                    let right = self.parse_product()?;
                    left = add(&left, &right);
                }
                Some(Tok::Minus) => {
                    self.pos += 1;
                    let right = self.parse_product()?;
                    left = add(&left, &scale(&right, &Rat::from_integer((-1).into())));
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_product(&mut self) -> Result<Expr, String> {
        let mut left = self.parse_unary()?;
        loop {
            match self.peek() {
                Some(Tok::Star) => {
                    self.pos += 1;
                    let right = self.parse_unary()?;
                    left = mul(&left, &right);
                }
                Some(Tok::Slash) => {
                    self.pos += 1;
                    let right = self.parse_unary()?;
                    left = div(&left, &right)?;
                }
                // Implicit multiplication: 2x, 3(x+1), x sin(x), (x+1)(x-1).
                Some(Tok::Ident(_)) | Some(Tok::LParen) => {
                    let right = self.parse_unary()?;
                    left = mul(&left, &right);
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        match self.peek() {
            Some(Tok::Plus) => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(Tok::Minus) => {
                self.pos += 1;
                let v = self.parse_unary()?;
                Ok(scale(&v, &Rat::from_integer((-1).into())))
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> Result<Expr, String> {
        let base = self.parse_primary()?;
        if matches!(self.peek(), Some(Tok::Caret)) {
            self.pos += 1;
            let exp = self.parse_unary()?;
            Ok(pow(base, exp))
        } else {
            Ok(base)
        }
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.bump() {
            Some(Tok::Num(s)) => Ok(constant(rational_from_decimal(&s)?)),
            Some(Tok::LParen) => {
                let v = self.parse_sum()?;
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
                            args.push(self.parse_sum()?);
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
                    Ok(func(&name, args))
                } else {
                    match name.as_str() {
                        "pi" | "π" => Ok(func("pi", vec![])),
                        "e" => Ok(func("e", vec![])),
                        other => Ok(variable(other)),
                    }
                }
            }
            Some(t) => Err(format!("unexpected token {t:?}")),
            None => Err("unexpected end of expression".into()),
        }
    }
}

/// Parse a symbolic expression string.
pub fn parse(input: &str) -> Result<Expr, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("empty expression".into());
    }
    if trimmed.len() > 2000 {
        return Err("expression too long (max 2000 characters)".into());
    }
    let toks = tokenize(trimmed)?;
    let mut p = Parser { toks, pos: 0 };
    let e = p.parse_sum()?;
    if p.pos != p.toks.len() {
        return Err("unexpected trailing input".into());
    }
    Ok(e)
}

fn constant(c: Rat) -> Expr {
    if c.is_zero() {
        Expr::Poly(vec![])
    } else {
        Expr::Poly(vec![Term::constant(c)])
    }
}

fn variable(name: &str) -> Expr {
    let key = format!("var:{name}");
    Expr::Poly(vec![Term::atom(key, name.to_string())])
}

/// Canonical atom key for a function call, so equal subexpressions merge.
fn func_display(name: &str, args: &[Expr]) -> String {
    let args: Vec<String> = args.iter().map(render).collect();
    format!("{name}({})", args.join(", "))
}

fn func(name: &str, args: Vec<Expr>) -> Expr {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "pi" => Expr::Fun("pi".into(), vec![]),
        "e" => Expr::Fun("e".into(), vec![]),
        "ln" | "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "sinh" | "cosh" | "tanh"
        | "exp" | "sqrt" | "abs" | "log" | "log2" | "log10" => Expr::Fun(lower, args),
        other => {
            if other == "log" {
                Expr::Fun("log".into(), args)
            } else {
                Expr::Fun(other.to_string(), args)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Polynomial normal form
// ---------------------------------------------------------------------------

/// Turn an expression that is already a sum of terms into a merged Poly.
fn poly_from_terms(terms: Vec<Term>) -> Expr {
    let mut map: BTreeMap<String, Term> = BTreeMap::new();
    for t in terms {
        if t.coeff.is_zero() {
            continue;
        }
        let key = t.key();
        match map.get_mut(&key) {
            Some(existing) => {
                existing.coeff += &t.coeff;
            }
            None => {
                map.insert(key, t);
            }
        }
    }
    let mut out: Vec<Term> = map.into_values().filter(|t| !t.coeff.is_zero()).collect();
    // Highest total degree first, then atom key, so x^2 comes before x, and
    // constants come last: "x^2 - 1" rather than "-1 + x^2".
    out.sort_by(|a, b| {
        let deg = |t: &Term| -> i64 { t.factors.values().sum() };
        deg(b).cmp(&deg(a)).then_with(|| a.key().cmp(&b.key()))
    });
    Expr::Poly(out)
}

/// Split any Expr into a list of additive terms if it is polynomial-additive;
/// non-polynomial leaves become single-term atoms.
fn terms_of(e: &Expr) -> Vec<Term> {
    match e {
        Expr::Poly(ts) => ts.clone(),
        Expr::Fun(name, args) => {
            let display = if args.is_empty() {
                name.clone()
            } else {
                func_display(name, args)
            };
            let key = if args.is_empty() {
                format!("const:{name}")
            } else {
                format!("fn:{display}")
            };
            vec![Term::atom(key, display)]
        }
        Expr::Quot(_, _) | Expr::Pow(_, _) => {
            let display = render(e);
            vec![Term::atom(format!("exp:{display}"), display)]
        }
    }
}

fn add(a: &Expr, b: &Expr) -> Expr {
    let mut ts = terms_of(a);
    ts.extend(terms_of(b));
    poly_from_terms(ts)
}

fn scale(e: &Expr, k: &Rat) -> Expr {
    if k.is_zero() {
        return Expr::Poly(vec![]);
    }
    let ts: Vec<Term> = terms_of(e)
        .into_iter()
        .map(|mut t| {
            t.coeff = &t.coeff * k;
            t
        })
        .collect();
    poly_from_terms(ts)
}

fn term_mul(a: &Term, b: &Term) -> Term {
    let mut factors = a.factors.clone();
    for (k, v) in &b.factors {
        *factors.entry(k.clone()).or_insert(0) += v;
    }
    let mut names = a.names.clone();
    for (k, v) in &b.names {
        names.entry(k.clone()).or_insert_with(|| v.clone());
    }
    Term { coeff: &a.coeff * &b.coeff, factors, names }
}

fn mul(a: &Expr, b: &Expr) -> Expr {
    let at = terms_of(a);
    let bt = terms_of(b);
    if at.is_empty() || bt.is_empty() {
        return Expr::Poly(vec![]);
    }
    // Polynomial × polynomial when both are Poly (keeps sin(x)*x symbolic but expandable).
    let mut out = Vec::with_capacity(at.len() * bt.len());
    for x in &at {
        for y in &bt {
            let t = term_mul(x, y);
            // x^0 factors disappear; x^1 stays; a factor with exponent 0 is dropped.
            let mut t = t;
            t.factors.retain(|_, e| *e != 0);
            out.push(t);
        }
    }
    poly_from_terms(out)
}

fn div(a: &Expr, b: &Expr) -> Result<Expr, String> {
    // Constant divisor: exact rational division.
    if let Expr::Poly(ts) = b {
        if ts.len() == 1 && ts[0].is_constant() {
            if ts[0].coeff.is_zero() {
                return Err("division by zero".into());
            }
            return Ok(scale(a, &ts[0].coeff.recip()));
        }
    }
    // Divide a polynomial by a single monomial term: subtract exponents.
    if let Expr::Poly(bts) = b {
        if bts.len() == 1 {
            let bt = &bts[0];
            let at = terms_of(a);
            if at.iter().all(|t| {
                bt.factors.iter().all(|(k, e)| t.factors.get(k).copied().unwrap_or(0) >= *e)
            }) && !at.is_empty()
            {
                let mut out = Vec::new();
                for t in &at {
                    let mut nt = t.clone();
                    for (k, e) in &bt.factors {
                        let cur = nt.factors.get(k).copied().unwrap_or(0) - e;
                        if cur == 0 {
                            nt.factors.remove(k);
                        } else {
                            nt.factors.insert(k.clone(), cur);
                        }
                    }
                    nt.coeff = &nt.coeff / &bt.coeff;
                    out.push(nt);
                }
                return Ok(poly_from_terms(out));
            }
        }
    }
    // Both sides are polynomials: factor out a common monomial when each is a single term.
    if let (Expr::Poly(at), Expr::Poly(bt)) = (a, b) {
        // Factor out a common rational coefficient when both sides are a single term.
        if at.len() == 1 && bt.len() == 1 {
            let (ta, tb) = (&at[0], &bt[0]);
            let ratio = &ta.coeff / &tb.coeff;
            let mut factors = ta.factors.clone();
            let mut ok = true;
            for (k, e) in &tb.factors {
                let cur = factors.get(k).copied().unwrap_or(0) - e;
                if cur < 0 {
                    ok = false;
                    break;
                }
                if cur == 0 {
                    factors.remove(k);
                } else {
                    factors.insert(k.clone(), cur);
                }
            }
            if ok {
                let mut names = ta.names.clone();
                for (k, v) in &tb.names {
                    names.entry(k.clone()).or_insert_with(|| v.clone());
                }
                return Ok(poly_from_terms(vec![Term { coeff: ratio, factors, names }]));
            }
        }
    }
    Ok(Expr::Quot(Box::new(a.clone()), Box::new(b.clone())))
}

fn constant_of(ts: &[Term]) -> Option<Rat> {
    if ts.is_empty() {
        return Some(Rat::zero());
    }
    if ts.len() == 1 && ts[0].is_constant() {
        return Some(ts[0].coeff.clone());
    }
    None
}

fn pow(base: Expr, exp: Expr) -> Expr {
    // Integer exponent.
    if let Some(n) = int_value(&exp) {
        if n == 0 {
            return constant(Rat::one());
        }
        if n == 1 {
            return base;
        }
        if n < 0 {
            let positive = pow(base.clone(), constant(Rat::from_integer((-n).into())));
            return match div(&constant(Rat::one()), &positive) {
                Ok(v) => v,
                Err(_) => Expr::Pow(Box::new(base), Box::new(exp)),
            };
        }
        // Expand polynomials with a modest power.
        if let Expr::Poly(_) = base {
            if n <= 24 {
                let mut acc = constant(Rat::one());
                for _ in 0..n {
                    acc = mul(&acc, &base);
                }
                return acc;
            }
        }
        // Non-polynomial base with integer exponent: keep as a factored atom
        // like sin(x)^2 so it can still combine in products.
        let ts = terms_of(&base);
        if ts.len() == 1 && ts[0].is_constant() && ts[0].coeff.is_integer() {
            if let Some(base) = ts[0].coeff.numer().to_i64() {
                if let Some(v) = base.checked_pow(n as u32) {
                    return constant(Rat::from_integer(v.into()));
                }
            }
        }
        let display = render(&base);
        let key = format!("pw:{display}^{n}");
        let mut t = Term::atom(key, format!("({display})^{n}"));
        let mut names = BTreeMap::new();
        names.insert(format!("pw:{display}^{n}"), format!("{display}^{n}"));
        t.names = names;
        return Expr::Poly(vec![t]);
    }
    // Fractional or symbolic exponent.
    if let Expr::Poly(ts) = &exp {
        if let Some(c) = constant_of(ts) {
            if c == Rat::from_integer(BigInt::from(1) / BigInt::from(2))
                || c == Rat::new(BigInt::from(1), BigInt::from(2))
            {
                return func("sqrt", vec![base]);
            }
        }
    }
    // Numeric power of a function atom such as e^x is kept as a Pow node.
    Expr::Pow(Box::new(base), Box::new(exp))
}

fn int_value(e: &Expr) -> Option<i64> {
    let ts = terms_of(e);
    let c = constant_of(&ts)?;
    if c.is_integer() {
        c.numer().to_string().parse::<i64>().ok()
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn precedence(e: &Expr) -> u8 {
    match e {
        Expr::Poly(ts) => {
            if ts.is_empty() || ts.len() == 1 {
                3
            } else {
                1
            }
        }
        Expr::Quot(_, _) => 2,
        Expr::Pow(_, _) | Expr::Fun(_, _) => 3,
    }
}

/// Render an expression as readable plain-text math.
pub fn render(e: &Expr) -> String {
    match e {
        Expr::Poly(ts) => {
            if ts.is_empty() {
                return "0".into();
            }
            let mut out = String::new();
            for (i, t) in ts.iter().enumerate() {
                let (neg, coeff) = if t.coeff.is_negative() {
                    (true, -t.coeff.clone())
                } else {
                    (false, t.coeff.clone())
                };
                let is_one = coeff.is_one();
                let body = render_term(&coeff, &t.factors, &t.names);
                if i == 0 {
                    if neg {
                        out.push('-');
                    }
                } else if neg {
                    out.push_str(" - ");
                } else {
                    out.push_str(" + ");
                }
                let _ = is_one;
                out.push_str(&body);
            }
            out
        }
        Expr::Quot(a, b) => format!("({}) / ({})", render(a), render(b)),
        Expr::Pow(a, b) => format!("{}^{}", render(a), render(b)),
        Expr::Fun(name, args) => {
            if args.is_empty() {
                name.clone()
            } else {
                format!("{}({})", name, args.iter().map(render).collect::<Vec<_>>().join(", "))
            }
        }
    }
}

fn render_factor(name: &str, exp: i64) -> String {
    let base = if needs_parens(name) {
        format!("({name})")
    } else {
        name.to_string()
    };
    match exp {
        1 => base,
        _ => format!("{base}^{exp}"),
    }
}

/// True when a display name has a top-level operator or space and must be
/// parenthesized before applying a power or multiplying it.
fn needs_parens(name: &str) -> bool {
    let mut depth = 0i32;
    let mut prev = ' ';
    for c in name.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            '+' | '-' | '*' | '/' if depth == 0 && !(c == '-' && (prev == 'e' || prev == 'E')) => {
                return true;
            }
            ' ' if depth == 0 => return true,
            _ => {}
        }
        prev = c;
    }
    false
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_alphanumeric() || c == '_' || c == '^')
}

fn render_term(coeff: &Rat, factors: &BTreeMap<String, i64>, names: &BTreeMap<String, String>) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (k, exp) in factors {
        let name = names.get(k).map(|s| s.as_str()).unwrap_or(k.as_str());
        parts.push(render_factor(name, *exp));
    }
    if parts.is_empty() {
        return format_frac(coeff);
    }
    let product = parts.join("*");
    if coeff.is_one() {
        product
    } else if coeff.is_integer() && !coeff.is_negative() {
        format!("{}*{}", format_frac(coeff), product)
    } else {
        format!("({})*{}", format_frac(coeff), product)
    }
}

// ---------------------------------------------------------------------------
// Evaluation to f64 / exact rational
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum Num {
    Exact(Rat),
    Float(f64),
}

impl Num {
    fn as_f64(&self) -> f64 {
        match self {
            Num::Exact(r) => r.to_f64().unwrap_or(f64::NAN),
            Num::Float(f) => *f,
        }
    }
}

/// Evaluate a rendered expression or a tree with a variable map to f64.
pub fn eval_f64(e: &Expr, vars: &BTreeMap<String, f64>) -> Result<f64, String> {
    match e {
        Expr::Poly(ts) => {
            let mut sum = 0.0;
            for t in ts {
                let mut v = t.coeff.to_f64().unwrap_or(f64::NAN);
                for (k, exp) in &t.factors {
                    let atom = atom_value(k, &t.names, vars)?;
                    v *= if *exp >= 0 {
                        atom.powi(*exp as i32)
                    } else {
                        atom.powi(*exp as i32)
                    };
                }
                sum += v;
            }
            Ok(sum)
        }
        Expr::Fun(name, args) => {
            let a: Vec<f64> = args
                .iter()
                .map(|x| eval_f64(x, vars))
                .collect::<Result<_, _>>()?;
            let one = if a.len() == 1 {
                Some(a[0])
            } else {
                None
            };
            Ok(match name.as_str() {
                "pi" => std::f64::consts::PI,
                "e" => std::f64::consts::E,
                "sin" => one.map(f64::sin).unwrap_or(f64::NAN),
                "cos" => one.map(f64::cos).unwrap_or(f64::NAN),
                "tan" => one.map(f64::tan).unwrap_or(f64::NAN),
                "asin" => one.map(f64::asin).unwrap_or(f64::NAN),
                "acos" => one.map(f64::acos).unwrap_or(f64::NAN),
                "atan" => one.map(f64::atan).unwrap_or(f64::NAN),
                "sinh" => one.map(f64::sinh).unwrap_or(f64::NAN),
                "cosh" => one.map(f64::cosh).unwrap_or(f64::NAN),
                "tanh" => one.map(f64::tanh).unwrap_or(f64::NAN),
                "exp" => one.map(f64::exp).unwrap_or(f64::NAN),
                "ln" => one.map(f64::ln).unwrap_or(f64::NAN),
                "log" if a.len() == 2 => a[0].log(a[1]),
                "log" | "log10" => one.map(f64::log10).unwrap_or(f64::NAN),
                "log2" => one.map(f64::log2).unwrap_or(f64::NAN),
                "sqrt" => one.map(f64::sqrt).unwrap_or(f64::NAN),
                "abs" => one.map(f64::abs).unwrap_or(f64::NAN),
                other => return Err(format!("cannot evaluate function `{other}` numerically")),
            })
        }
        Expr::Quot(a, b) => {
            let bv = eval_f64(b, vars)?;
            if bv == 0.0 {
                return Err("division by zero while evaluating".into());
            }
            Ok(eval_f64(a, vars)? / bv)
        }
        Expr::Pow(a, b) => {
            let av = eval_f64(a, vars)?;
            let bv = eval_f64(b, vars)?;
            if av < 0.0 && bv.fract() != 0.0 {
                return Err("negative base with a fractional exponent is not real".into());
            }
            Ok(av.powf(bv))
        }
    }
}

fn atom_value(key: &str, names: &BTreeMap<String, String>, vars: &BTreeMap<String, f64>) -> Result<f64, String> {
    if let Some(v) = key.strip_prefix("var:") {
        return vars.get(v).copied().ok_or_else(|| format!("no value given for variable `{v}`"));
    }
    if key.starts_with("const:") {
        // Function atoms with no arguments (pi, e). Fall back to eval through Fun.
        let name = key.strip_prefix("const:").unwrap_or(key);
        return match name {
            "pi" => Ok(std::f64::consts::PI),
            "e" => Ok(std::f64::consts::E),
            _ => Err(format!("unknown constant `{name}`")),
        };
    }
    if let Some(body) = key.strip_prefix("fn:") {
        let parsed = parse(body)?;
        return eval_f64(&parsed, vars);
    }
    if let Some(body) = key.strip_prefix("exp:") {
        let parsed = parse(body)?;
        return eval_f64(&parsed, vars);
    }
    if let Some(body) = names.get(key) {
        if body != key {
            let parsed = parse(body)?;
            return eval_f64(&parsed, vars);
        }
    }
    Err(format!("cannot evaluate `{key}`"))
}

/// Exact evaluation when the expression contains no free variables.
pub fn eval_exact(e: &Expr) -> Option<Rat> {
    match e {
        Expr::Poly(ts) => {
            if ts.len() == 1 && ts[0].is_constant() {
                return Some(ts[0].coeff.clone());
            }
            if ts.is_empty() {
                return Some(Rat::zero());
            }
            None
        }
        Expr::Quot(a, b) => {
            let av = eval_exact(a)?;
            let bv = eval_exact(b)?;
            if bv.is_zero() {
                None
            } else {
                Some(av / bv)
            }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Differentiation
// ---------------------------------------------------------------------------

/// Differentiate with respect to `var`.
pub fn diff(e: &Expr, var: &str) -> Result<Expr, String> {
    let d = derive(e, var)?;
    Ok(simplify(d))
}

fn depend_on(e: &Expr, var: &str) -> bool {
    let key = format!("var:{var}");
    match e {
        Expr::Poly(ts) => ts.iter().any(|t| {
            t.factors.keys().any(|k| {
                k == &key
                    || k.starts_with("fn:") && names_var(k, var)
                    || k.starts_with("exp:") && names_var(k, var)
                    || k.starts_with("pw:") && names_var(k, var)
            }) || t.names.values().any(|n| contains_var(n, var))
        }),
        Expr::Fun(_, _) => contains_var(&render(e), var),
        Expr::Quot(a, b) | Expr::Pow(a, b) => depend_on(a, var) || depend_on(b, var),
    }
}

fn contains_var(text: &str, var: &str) -> bool {
    let mut start = 0;
    let bytes = text.as_bytes();
    let v = var.as_bytes();
    while let Some(pos) = text[start..].find(var) {
        let i = start + pos;
        let before_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
        let after = i + v.len();
        let after_ok = after >= bytes.len() || !is_ident_byte(bytes[after]);
        if before_ok && after_ok {
            return true;
        }
        start = i + 1;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn names_var(key: &str, var: &str) -> bool {
    key.strip_prefix("fn:")
        .or_else(|| key.strip_prefix("exp:"))
        .or_else(|| key.strip_prefix("pw:"))
        .map(|s| contains_var(s, var))
        .unwrap_or(false)
}

fn derive(e: &Expr, var: &str) -> Result<Expr, String> {
    match e {
        Expr::Poly(ts) => {
            // Sum rule; each term is c · x^n · (other atoms)^... → differentiate
            // as x-polynomial when the term involves the variable.
            let mut out: Vec<Term> = Vec::new();
            for t in ts {
                out.extend(derive_term(t, var)?);
            }
            Ok(poly_from_terms(out))
        }
        Expr::Fun(name, args) if args.is_empty() => {
            // Named constants (pi, e) do not depend on the variable.
            let _ = name;
            Ok(constant(Rat::zero()))
        }
        Expr::Fun(name, args) => derive_func(name, args, var),
        Expr::Quot(a, b) => {
            let (da, db) = (derive(a, var)?, derive(b, var)?);
            // (da*b - a*db) / b^2
            let num = add(&mul(&da, b), &scale(&mul(a, &db), &Rat::from_integer((-1).into())));
            Ok(div(&num, &pow((**b).clone(), constant(Rat::from_integer(BigInt::from(2)))))?)
        }
        Expr::Pow(a, b) => {
            if let Expr::Fun(base_name, base_args) = a.as_ref() {
                if base_name == "e" && base_args.is_empty() {
                    // d/dx e^u = e^u * u'
                    let du = derive(b, var)?;
                    return Ok(mul(&pow((**a).clone(), (**b).clone()), &du));
                }
            }
            if !depend_on(b, var) {
                // d/dx a^b = b * a^(b-1) * a'
                let da = derive(a, var)?;
                let bm1 = add(b, &constant(Rat::from_integer((-1).into())));
                Ok(mul(&mul(b, &pow((**a).clone(), simplify(bm1))), &da))
            } else {
                // General: a^b (b' ln a + b a'/a)
                let da = derive(a, var)?;
                let db = derive(b, var)?;
                let ln_a = Expr::Fun("ln".into(), vec![(**a).clone()]);
                let term = add(&mul(&db, &ln_a), &div(&mul(b, &da), a)?);
                Ok(mul(&pow((**a).clone(), (**b).clone()), &term))
            }
        }
    }
}

fn derive_term(t: &Term, var: &str) -> Result<Vec<Term>, String> {
    let vkey = format!("var:{var}");
    if let Some(exp) = t.factors.get(&vkey) {
        let n = *exp;
        let mut nt = t.clone();
        nt.coeff = &nt.coeff * &Rat::from_integer(n.into());
        if n == 1 {
            nt.factors.remove(&vkey);
        } else {
            nt.factors.insert(vkey, n - 1);
        }
        return Ok(vec![nt]);
    }
    // Variable could be inside a function atom: product rule over atoms.
    let Some(atom_key) = t.factors.keys().find(|k| {
        k.starts_with("fn:") && names_var(k, var) || k.starts_with("exp:") && names_var(k, var)
            || k.starts_with("pw:") && names_var(k, var)
    }) else {
        return Ok(Vec::new()); // independent of var → derivative 0
    };
    let atom_name = t.names.get(atom_key).cloned().unwrap_or_else(|| atom_key.clone());
    let atom_expr = parse(&atom_name)?;
    let d_atom = derive(&atom_expr, var)?;
    let power = t.factors[atom_key];
    // d/dt (atom^p) = p atom^(p-1) * atom'
    let mut rest = t.clone();
    rest.factors.remove(atom_key);
    let rest_expr = Expr::Poly(vec![rest]);
    let low = if power == 1 {
        constant(Rat::one())
    } else {
        pow(atom_expr.clone(), constant(Rat::from_integer((power - 1).into())))
    };
    let prod = mul(
        &mul(&rest_expr, &scale(&low, &Rat::from_integer(power.into()))),
        &d_atom,
    );
    Ok(terms_of(&prod))
}

fn derive_func(name: &str, args: &[Expr], var: &str) -> Result<Expr, String> {
    if args.len() != 1 {
        if name == "log" && args.len() == 2 {
            // log_b(x) = ln x / ln b
            let rewritten = Expr::Quot(
                Box::new(Expr::Fun("ln".into(), vec![args[0].clone()])),
                Box::new(Expr::Fun("ln".into(), vec![args[1].clone()])),
            );
            return derive(&rewritten, var);
        }
        return Err(format!("cannot differentiate `{name}` with {} arguments", args.len()));
    }
    let u = &args[0];
    let du = derive(u, var)?;
    let inner = match name {
        "sin" => Expr::Fun("cos".into(), vec![u.clone()]),
        "cos" => scale(&Expr::Fun("sin".into(), vec![u.clone()]), &Rat::from_integer((-1).into())),
        "tan" => pow(Expr::Fun("sec".into(), vec![u.clone()]), constant(Rat::from_integer(2.into()))),
        "exp" => Expr::Fun("exp".into(), vec![u.clone()]),
        "ln" => div(&constant(Rat::one()), u)?,
        "sqrt" => div(&constant(Rat::from_integer(BigInt::from(1) / BigInt::from(2))), &func("sqrt", vec![u.clone()]))?,
        "asin" => div(&constant(Rat::one()), &func("sqrt", vec![add(&constant(Rat::one()), &scale(&pow(u.clone(), constant(Rat::from_integer(2.into()))), &Rat::from_integer((-1).into())))])  )?,
        "acos" => scale(&div(&constant(Rat::one()), &func("sqrt", vec![add(&constant(Rat::one()), &scale(&pow(u.clone(), constant(Rat::from_integer(2.into()))), &Rat::from_integer((-1).into())))]) )?, &Rat::from_integer((-1).into())),
        "atan" => div(&constant(Rat::one()), &add(&constant(Rat::one()), &pow(u.clone(), constant(Rat::from_integer(2.into())))))?,
        "sinh" => Expr::Fun("cosh".into(), vec![u.clone()]),
        "cosh" => Expr::Fun("sinh".into(), vec![u.clone()]),
        "tanh" => add(&constant(Rat::one()), &scale(&pow(Expr::Fun("tanh".into(), vec![u.clone()]), constant(Rat::from_integer(2.into()))), &Rat::from_integer((-1).into()))),
        "abs" => Expr::Fun("sign".into(), vec![u.clone()]),
        other => return Err(format!("don't know the derivative of `{other}`")),
    };
    Ok(mul(&inner, &du))
}

fn simplify(e: Expr) -> Expr {
    // The normal form already merged terms on construction. Combine a Pow node
    // back into the polynomial if possible.
    match e {
        Expr::Pow(a, b) => pow((*a).clone(), (*b).clone()),
        Expr::Quot(a, b) => {
            let a = simplify(*a);
            let b = simplify(*b);
            div(&a, &b).unwrap_or_else(|_| Expr::Quot(Box::new(a), Box::new(b)))
        }
        Expr::Fun(name, args) => Expr::Fun(name, args.into_iter().map(simplify).collect()),
        Expr::Poly(ts) => {
            if ts.len() == 1 && ts[0].is_constant() {
                return constant(ts[0].coeff.clone());
            }
            Expr::Poly(ts)
        }
    }
}

// ---------------------------------------------------------------------------
// Univariate polynomials, solving, integration
// ---------------------------------------------------------------------------

/// Convert to a univariate polynomial in `var`: coefficients low → high.
/// Returns None if the expression is not a polynomial in that variable.
pub fn univariate_poly(e: &Expr, var: &str) -> Option<Vec<Rat>> {
    let vkey = format!("var:{var}");
    let mut coeffs: Vec<Rat> = Vec::new();
    match e {
        Expr::Poly(ts) => {
            for t in ts {
                // Any factor other than this variable means it is not univariate.
                let mut degree = 0i64;
                for k in t.factors.keys() {
                    if k == &vkey {
                        degree = t.factors[k];
                    } else if k.starts_with("const:") {
                        // pi, e: not rational coefficients → not a rational polynomial.
                        return None;
                    } else {
                        return None;
                    }
                }
                if degree < 0 {
                    return None;
                }
                if degree > 64 {
                    return None;
                }
                let idx = degree as usize;
                if coeffs.len() <= idx {
                    coeffs.resize(idx + 1, Rat::zero());
                }
                coeffs[idx] += &t.coeff;
            }
        }
        _ => return None,
    }
    while coeffs.len() > 1 && coeffs.last().map(|c| c.is_zero()).unwrap_or(true) {
        coeffs.pop();
    }
    Some(coeffs)
}

fn poly_eval(coeffs: &[Rat], x: &Rat) -> Rat {
    let mut acc = Rat::zero();
    for c in coeffs.iter().rev() {
        acc = acc * x + c;
    }
    acc
}

fn format_poly(coeffs: &[Rat], var: &str) -> String {
    render_coeffs(coeffs)
        .replace("x^", &format!("{var}^"))
        .replace("*x", &format!("*{var}"))
}

fn render_coeffs(coeffs: &[Rat]) -> String {
    // Build through the polynomial renderer using a synthetic variable named x.
    let mut terms = Vec::new();
    for (i, c) in coeffs.iter().enumerate() {
        if c.is_zero() {
            continue;
        }
        let mut t = Term::constant(c.clone());
        if i > 0 {
            t.factors.insert("var:x".into(), i as i64);
            t.names.insert("var:x".into(), "x".into());
        }
        terms.push(t);
    }
    render(&poly_from_terms(terms))
}

/// Solve a polynomial equation `e = 0` for `var`.
pub fn solve(e: &Expr, var: &str) -> Result<String, String> {
    let coeffs = univariate_poly(e, var)
        .ok_or_else(|| format!("can only solve polynomial equations in `{var}` exactly (without SymPy) — got: {}", render(e)))?;
    // Strip leading zeros.
    let mut c = coeffs.clone();
    while c.len() > 1 && c.last().map(|x| x.is_zero()).unwrap_or(true) {
        c.pop();
    }
    match c.len() {
        0 | 1 => {
            if c.first().map(|x| x.is_zero()).unwrap_or(true) {
                Ok("identity: true for every value of the variable".into())
            } else {
                Ok("no solution (contradiction)".into())
            }
        }
        2 => {
            // a x + b = 0
            let root = -&c[0] / &c[1];
            Ok(format!("{var} = {}", format_frac(&root)))
        }
        3 => {
            // a x^2 + b x + c = 0
            let a = c[2].clone();
            let b = c[1].clone();
            let cc = c[0].clone();
            let disc = &b * &b - Rat::from_integer(BigInt::from(4)) * &a * &cc;
            let denom = Rat::from_integer(BigInt::from(2)) * &a;
            if disc.is_negative() {
                // Complex conjugate roots: x = -b/(2a) ± i·sqrt(|disc|)/(2a)
                let d = -disc;
                let real = -&b / &denom;
                match simplify_sqrt_rat(&d) {
                    Some((outer, inner)) if inner.is_one() => {
                        let imag = outer / denom.abs();
                        Ok(format!(
                            "{var} = {} ± {}i",
                            format_frac(&real),
                            format_frac(&imag)
                        ))
                    }
                    _ => Ok(format!(
                        "{var} = {} ± sqrt({}) i / {}",
                        format_frac(&real),
                        format_frac(&d),
                        format_frac(&denom.abs())
                    )),
                }
            } else {
                match simplify_sqrt_rat(&disc) {
                    Some((outer, inner)) if inner.is_one() => {
                        let r1 = (-&b - &outer) / &denom;
                        let r2 = (-&b + &outer) / &denom;
                        Ok(format!("{var} = {} or {var} = {}", format_frac(&r1), format_frac(&r2)))
                    }
                    _ => {
                        // Irrational or larger square root: keep the exact radical form.
                        let sq = if disc.is_zero() {
                            "0".to_string()
                        } else {
                            format!("sqrt({})", format_frac(&disc))
                        };
                        Ok(format!(
                            "{var} = {} ± {sq} / {}  (i.e. (-({}) ± {sq}) / {})",
                            format_frac(&(-&b / &denom)),
                            format_frac(&denom.abs()),
                            format_frac(&b),
                            format_frac(&denom)
                        ))
                    }
                }
            }
        }
        _ => Err(format!(
            "exact solving is implemented for linear and quadratic equations; this one has degree {} (use numeric methods or SymPy)",
            c.len() - 1
        )),
    }
}

/// Return `Some((outer, inner))` when `r = outer^2 * inner` with inner square-free
/// and small, otherwise None (caller keeps `sqrt(r)` symbolic).
fn simplify_sqrt_rat(r: &Rat) -> Option<(Rat, Rat)> {
    if !r.is_positive() {
        return None;
    }
    let n = r.numer().clone();
    let d = r.denom().clone();
    if n.bits() > 32 || d.bits() > 32 {
        return None;
    }
    let (on, in_) = factor_square(&n);
    let (od, id) = factor_square(&d);
    if in_ == BigInt::one() && id == BigInt::one() {
        return Some((Rat::new(on, od), Rat::one()));
    }
    // sqrt(n/d) = sqrt(n*d)/d = sqrt(on^2*in_ * od^2*id)/d
    let outer = Rat::new(on * od.clone(), d.clone());
    let inner = in_ * id;
    // Move any square factor out of inner too.
    let (o2, i2) = factor_square(&inner);
    if i2 == BigInt::one() {
        return Some((outer * Rat::from_integer(o2), Rat::one()));
    }
    Some((outer * Rat::from_integer(o2), Rat::from_integer(i2)))
}

fn factor_square(n: &BigInt) -> (BigInt, BigInt) {
    let mut outer = BigInt::one();
    let mut inner = n.clone();
    let mut p = BigInt::from(2);
    while &p * &p <= inner && p.bits() < 20 {
        let p2 = &p * &p;
        while &inner % &p2 == BigInt::zero() {
            inner /= &p2;
            outer *= &p;
        }
        p += BigInt::one();
        if p > BigInt::from(10000) {
            break;
        }
    }
    (outer, inner)
}



/// Integrate. Indefinite: polynomials only (exact). Definite: numeric quadrature
/// on the parsed expression.
pub fn integrate(e: &Expr, var: &str, bounds: Option<(&str, &str)>) -> Result<String, String> {
    match bounds {
        None => {
            let coeffs = univariate_poly(e, var).ok_or_else(|| {
                "indefinite integration here handles polynomials exactly; give `lower` and `upper` for a numeric definite integral".to_string()
            })?;
            let mut out = Vec::new();
            for (i, c) in coeffs.iter().enumerate() {
                if c.is_zero() {
                    continue;
                }
                let n = i as i64 + 1;
                let mut t = Term::constant(c / Rat::from_integer(n.into()));
                t.factors.insert(format!("var:{var}"), n);
                t.names.insert(format!("var:{var}"), var.to_string());
                out.push(t);
            }
            Ok(format!("{} + C", render(&poly_from_terms(out))))
        }
        Some((lo, hi)) => {
            let lo = parse_bound(lo)?;
            let hi = parse_bound(hi)?;
            let vars = std::cell::RefCell::new(BTreeMap::new());
            let f = |x: f64| -> f64 {
                vars.borrow_mut().insert(var.to_string(), x);
                eval_f64(e, &vars.borrow()).unwrap_or(f64::NAN)
            };
            let v = simpson(f, lo, hi)?;
            Ok(format!("≈ {}", format_float_trim(v)))
        }
    }
}

fn format_float_trim(v: f64) -> String {
    format_float(v)
}

fn parse_bound(text: &str) -> Result<f64, String> {
    let t = text.trim().to_ascii_lowercase();
    match t.as_str() {
        "pi" | "π" => return Ok(std::f64::consts::PI),
        "-pi" | "-π" => return Ok(-std::f64::consts::PI),
        "e" => return Ok(std::f64::consts::E),
        "inf" | "+inf" | "infinity" | "oo" => return Ok(f64::INFINITY),
        "-inf" | "-infinity" | "-oo" => return Ok(f64::NEG_INFINITY),
        _ => {}
    }
    let e = parse(&t)?;
    eval_f64(&e, &BTreeMap::new()).map_err(|err| format!("invalid bound `{text}`: {err}"))
}

/// Adaptive Simpson quadrature on a finite interval.
fn simpson(f: impl Fn(f64) -> f64, a: f64, b: f64) -> Result<f64, String> {
    if !a.is_finite() || !b.is_finite() {
        return Err("numeric definite integrals need finite bounds".into());
    }
    fn rec(f: &dyn Fn(f64) -> f64, a: f64, b: f64, fa: f64, fm: f64, fb: f64, whole: f64, depth: u32) -> f64 {
        let m = (a + b) / 2.0;
        let lm = (a + m) / 2.0;
        let rm = (m + b) / 2.0;
        let flm = f(lm);
        let frm = f(rm);
        let left = (m - a) / 6.0 * (fa + 4.0 * flm + fm);
        let right = (b - m) / 6.0 * (fm + 4.0 * frm + fb);
        if depth == 0 || (left + right - whole).abs() < 1e-10 * (1.0 + whole.abs()) {
            left + right + (left + right - whole) / 15.0
        } else {
            rec(f, a, m, fa, flm, fm, left, depth - 1) + rec(f, m, b, fm, frm, fb, right, depth - 1)
        }
    }
    let fa = f(a);
    let fb = f(b);
    let m = (a + b) / 2.0;
    let fm = f(m);
    if [fa, fm, fb].iter().any(|v| !v.is_finite()) {
        return Err("the integrand is not finite on the interval (or has a singularity)".into());
    }
    let whole = (b - a) / 6.0 * (fa + 4.0 * fm + fb);
    Ok(rec(&f, a, b, fa, fm, fb, whole, 24))
}

/// Substitute `var = value` in an expression.
pub fn substitute(e: &Expr, var: &str, value: &Expr) -> Expr {
    let vkey = format!("var:{var}");
    match e {
        Expr::Poly(ts) => {
            let mut out = constant(Rat::zero());
            for t in ts {
                if let Some(exp) = t.factors.get(&vkey) {
                    let mut nt = t.clone();
                    nt.factors.remove(&vkey);
                    nt.names.remove(&vkey);
                    let base = Expr::Poly(vec![nt]);
                    let part = mul(&base, &pow(value.clone(), constant(Rat::from_integer((*exp).into()))));
                    out = add(&out, &part);
                } else {
                    out = add(&out, &Expr::Poly(vec![t.clone()]));
                }
            }
            out
        }
        Expr::Fun(name, args) => func(
            name,
            args.iter().map(|a| substitute(a, var, value)).collect(),
        ),
        Expr::Quot(a, b) => div(&substitute(a, var, value), &substitute(b, var, value))
            .unwrap_or_else(|_| Expr::Quot(Box::new(substitute(a, var, value)), Box::new(substitute(b, var, value)))),
        Expr::Pow(a, b) => pow(substitute(a, var, value), substitute(b, var, value)),
    }
}

/// Entry point for the `math` tool: dispatch one operation from JSON arguments.
pub fn execute_tool(args: &serde_json::Value) -> Result<String, String> {
    let operation = args
        .get("operation")
        .and_then(|v| v.as_str())
        .ok_or("missing `operation`")?;
    let var = args
        .get("variable")
        .and_then(|v| v.as_str())
        .unwrap_or("x")
        .trim()
        .to_string();
    // Matrix operations are handled by the linear algebra module.
    if operation == "matrix" {
        return super::linalg::execute_tool(args);
    }
    let expr_text = args
        .get("expression")
        .and_then(|v| v.as_str())
        .ok_or("missing `expression`")?;
    if operation == "solve" {
        // Accept an equation "lhs = rhs" by moving everything to one side.
        let (lhs, rhs) = match expr_text.split_once('=') {
            Some((a, b)) => (parse(a)?, parse(b)?),
            None => (parse(expr_text)?, constant(Rat::zero())),
        };
        let equation = add(&lhs, &scale(&rhs, &Rat::from_integer((-1).into())));
        return solve(&equation, &var);
    }
    let e = parse(expr_text)?;
    match operation {
        "simplify" | "expand" => Ok(format!("{} = {}", expr_text.trim(), render(&simplify(e)))),
        "differentiate" => {
            let d = diff(&e, &var)?;
            Ok(format!("d/d{var} ({}) = {}", expr_text.trim(), render(&d)))
        }
        "integrate" => {
            let lower = args.get("lower").and_then(|v| v.as_str());
            let upper = args.get("upper").and_then(|v| v.as_str());
            let bounds = match (lower, upper) {
                (Some(l), Some(u)) => Some((l, u)),
                (None, None) => None,
                _ => return Err("give both `lower` and `upper` for a definite integral".into()),
            };
            let out = integrate(&e, &var, bounds)?;
            match bounds {
                Some((l, u)) => Ok(format!("integral from {l} to {u} of {} {out}", expr_text.trim())),
                None => Ok(out),
            }
        }
        "substitute" => {
            let value_text = args.get("value").and_then(|v| v.as_str()).ok_or("missing `value`")?;
            let value = parse(value_text)?;
            let out = simplify(substitute(&e, &var, &value));
            Ok(format!("{} with {var} = {} → {}", expr_text.trim(), value_text.trim(), render(&out)))
        }
        "evaluate" => {
            if let Some(r) = eval_exact(&simplify(e.clone())) {
                return Ok(format_frac(&r));
            }
            match eval_f64(&e, &BTreeMap::new()) {
                Ok(v) => Ok(format_float(v)),
                Err(_) => Err(format!(
                    "the expression contains variables; use substitute with a `value` for {var} instead"
                )),
            }
        }
        other => Err(format!("unknown math operation `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Expr {
        parse(s).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    fn show(e: &Expr) -> String {
        render(e)
    }

    #[test]
    fn parses_and_renders_normal_form() {
        assert_eq!(show(&p("2*x + 3*x")), "5*x");
        assert_eq!(show(&p("(x + 1)*(x - 1)")), "x^2 - 1");
        assert_eq!(show(&p("x*x*x")), "x^3");
        assert_eq!(show(&p("1/2*x^2 + 1/2*x^2")), "x^2");
        assert_eq!(show(&p("2x + 1")), "2*x + 1");
        assert_eq!(show(&p("(x+1)(x+2)")), "x^2 + 3*x + 2");
        assert_eq!(show(&p("x - x")), "0");
    }

    #[test]
    fn implicit_multiplication_and_functions() {
        assert_eq!(show(&p("2(x + 1)")), "2*x + 2");
        assert_eq!(show(&p("x sin(x)")), render(&p("x*sin(x)")));
        assert_eq!(show(&p("sin(pi)")), "sin(pi)");
    }

    #[test]
    fn differentiation_rules() {
        let d = |s: &str, v: &str| show(&diff(&p(s), v).unwrap());
        assert_eq!(d("x^3", "x"), "3*x^2");
        assert_eq!(d("2*x^2 + 3*x + 1", "x"), "4*x + 3");
        assert_eq!(d("sin(x)", "x"), "cos(x)");
        assert_eq!(d("cos(x)", "x"), "-sin(x)");
        assert_eq!(d("x^4 - 3*x^2 + 6*x", "x"), "4*x^3 - 6*x + 6");
        assert_eq!(d("e^x", "x"), "e^x");
        assert_eq!(d("x^2 + 7", "y"), "0");
    }

    #[test]
    fn quadratic_solve() {
        assert_eq!(solve(&p("x^2 - 5*x + 6"), "x").unwrap(), "x = 2 or x = 3");
        assert_eq!(solve(&p("x^2 - 4"), "x").unwrap(), "x = -2 or x = 2");
        assert_eq!(solve(&p("2*x^2 - 8"), "x").unwrap(), "x = -2 or x = 2");
        let irr = solve(&p("x^2 - 2"), "x").unwrap();
        assert!(irr.contains("sqrt(8)"), "{irr}");
        let cx = solve(&p("x^2 + 1"), "x").unwrap();
        assert!(cx.contains('i'), "{cx}");
        assert!(solve(&p("cos(x) - 1"), "x").is_err());
    }


    #[test]
    fn linear_solve_and_contradiction() {
        assert_eq!(solve(&p("2*x - 4"), "x").unwrap(), "x = 2");
        assert!(solve(&p("x - x + 1"), "x").unwrap().contains("no solution"));
        assert!(solve(&p("x - x"), "x").unwrap().contains("identity"));
    }

    #[test]
    fn integration_polynomials_and_definite() {
        let out = integrate(&p("3*x^2 + 2*x"), "x", None).unwrap();
        assert_eq!(out, "x^3 + x^2 + C");
        let out = integrate(&p("x^2"), "x", Some(("0", "3"))).unwrap();
        assert!(out.contains("9"), "{out}");
        let out = integrate(&p("sin(x)"), "x", Some(("0", "pi"))).unwrap();
        assert!(out.contains("2"), "{out}");
        assert!(integrate(&p("sin(x) + 1"), "x", None).is_err());
    }

    #[test]
    fn substitution_and_evaluation() {
        let e = substitute(&p("x^2 + 2*x"), "x", &p("1/2"));
        assert_eq!(show(&e), "5/4");
        let mut vars = BTreeMap::new();
        vars.insert("x".to_string(), 2.0);
        assert!((eval_f64(&p("x^2 + 3"), &vars).unwrap() - 7.0).abs() < 1e-12);
        assert!((eval_f64(&p("sin(x)"), &vars).unwrap() - 2.0f64.sin()).abs() < 1e-12);
    }
}
