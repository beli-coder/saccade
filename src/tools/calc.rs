//! Safe arithmetic evaluator for the calculator tool. No `eval`, no code execution.

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(f64),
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
        if c.is_ascii_digit() || c == '.' {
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
            let n: f64 = s.parse().map_err(|_| format!("invalid number `{s}`"))?;
            out.push(Tok::Num(n));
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
            '*' | '×' | '·' => Tok::Star,
            '/' | '÷' => Tok::Slash,
            '%' => Tok::Percent,
            '^' => Tok::Caret,
            '(' => Tok::LParen,
            ')' => Tok::RParen,
            ',' => Tok::Comma,
            _ => return Err(format!("unexpected character `{c}`")),
        };
        out.push(tok);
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

    fn parse_expr(&mut self) -> Result<f64, String> {
        let mut left = self.parse_term()?;
        while let Some(t) = self.peek() {
            match t {
                Tok::Plus => {
                    self.pos += 1;
                    left += self.parse_term()?;
                }
                Tok::Minus => {
                    self.pos += 1;
                    left -= self.parse_term()?;
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_term(&mut self) -> Result<f64, String> {
        let mut left = self.parse_unary()?;
        while let Some(t) = self.peek() {
            match t {
                Tok::Star => {
                    self.pos += 1;
                    left *= self.parse_unary()?;
                }
                Tok::Slash => {
                    self.pos += 1;
                    let rhs = self.parse_unary()?;
                    left /= rhs;
                }
                Tok::Percent => {
                    self.pos += 1;
                    left %= self.parse_unary()?;
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<f64, String> {
        match self.peek() {
            Some(Tok::Plus) => {
                self.pos += 1;
                self.parse_unary()
            }
            Some(Tok::Minus) => {
                self.pos += 1;
                Ok(-self.parse_unary()?)
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> Result<f64, String> {
        let base = self.parse_primary()?;
        if matches!(self.peek(), Some(Tok::Caret)) {
            self.pos += 1;
            let exp = self.parse_unary()?;
            Ok(base.powf(exp))
        } else {
            Ok(base)
        }
    }

    fn parse_primary(&mut self) -> Result<f64, String> {
        match self.bump() {
            Some(Tok::Num(n)) => Ok(n),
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
                        "pi" => Ok(std::f64::consts::PI),
                        "e" => Ok(std::f64::consts::E),
                        "tau" => Ok(std::f64::consts::TAU),
                        _ => Err(format!("unknown identifier `{name}`")),
                    }
                }
            }
            Some(t) => Err(format!("unexpected token {t:?}")),
            None => Err("unexpected end of expression".into()),
        }
    }
}

fn apply_function(name: &str, args: &[f64]) -> Result<f64, String> {
    let one = |args: &[f64]| -> Result<f64, String> {
        if args.len() == 1 {
            Ok(args[0])
        } else {
            Err(format!("`{name}` takes one argument"))
        }
    };
    Ok(match name {
        "sqrt" => one(args)?.sqrt(),
        "abs" => one(args)?.abs(),
        "sin" => one(args)?.sin(),
        "cos" => one(args)?.cos(),
        "tan" => one(args)?.tan(),
        "asin" => one(args)?.asin(),
        "acos" => one(args)?.acos(),
        "atan" => one(args)?.atan(),
        "sinh" => one(args)?.sinh(),
        "cosh" => one(args)?.cosh(),
        "tanh" => one(args)?.tanh(),
        "ln" => one(args)?.ln(),
        "log2" => one(args)?.log2(),
        "exp" => one(args)?.exp(),
        "floor" => one(args)?.floor(),
        "ceil" => one(args)?.ceil(),
        "round" => one(args)?.round(),
        "sign" => one(args)?.signum(),
        "log" => match args.len() {
            1 => args[0].log10(),
            2 => args[0].log(args[1]),
            _ => return Err("`log` takes one or two arguments".into()),
        },
        "min" => {
            if args.is_empty() {
                return Err("`min` needs arguments".into());
            }
            args.iter().copied().fold(f64::INFINITY, f64::min)
        }
        "max" => {
            if args.is_empty() {
                return Err("`max` needs arguments".into());
            }
            args.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        }
        "pow" => {
            if args.len() != 2 {
                return Err("`pow` takes two arguments".into());
            }
            args[0].powf(args[1])
        }
        _ => return Err(format!("unknown function `{name}`")),
    })
}

/// Evaluate an arithmetic expression.
pub fn eval(expr: &str) -> Result<f64, String> {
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
    if !v.is_finite() {
        return Err("result is not finite (division by zero or overflow?)".into());
    }
    Ok(v)
}

/// Format a result for display without noisy trailing zeros.
pub fn format_result(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    if v.abs() < 1e15 && v.fract() == 0.0 {
        return format!("{}", v as i64);
    }
    let s = format!("{:.10}", v);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(e: &str) -> f64 {
        eval(e).unwrap_or_else(|err| panic!("{e}: {err}"))
    }

    #[test]
    fn arithmetic_precedence() {
        assert_eq!(ok("2 + 3 * 4"), 14.0);
        assert_eq!(ok("(2 + 3) * 4"), 20.0);
        assert_eq!(ok("10 - 4 / 2"), 8.0);
        assert_eq!(ok("2 ^ 3 ^ 2"), 512.0); // right associative
        assert_eq!(ok("-2^2"), -4.0);
        assert_eq!(ok("2^-2"), 0.25);
    }

    #[test]
    fn functions_and_constants() {
        assert!((ok("sqrt(9)") - 3.0).abs() < 1e-12);
        assert!((ok("sin(pi/2)") - 1.0).abs() < 1e-12);
        assert!((ok("log(100)") - 2.0).abs() < 1e-12);
        assert!((ok("log(8, 2)") - 3.0).abs() < 1e-12);
        assert_eq!(ok("min(3, 1, 2)"), 1.0);
        assert_eq!(ok("abs(-7)"), 7.0);
    }

    #[test]
    fn scientific_notation() {
        assert!((ok("1.5e3") - 1500.0).abs() < 1e-9);
        assert!((ok("2.5E-2") - 0.025).abs() < 1e-12);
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
    }

    #[test]
    fn formatting() {
        assert_eq!(format_result(3.0), "3");
        assert_eq!(format_result(2.5), "2.5");
        assert_eq!(format_result(0.0), "0");
        assert_eq!(format_result(1.0 / 3.0), "0.3333333333");
    }
}
