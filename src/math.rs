//! Lightweight math support: split Markdown into prose and math segments, and
//! render a common subset of LaTeX as readable Unicode text.
//!
//! This is deliberately not a full TeX typesetter: fractions become `a/b`,
//! square roots become `√(x)`, and superscripts/subscripts use Unicode when
//! possible (`x²`, `aᵢ`), with a `^(…)` fallback. It keeps the binary small and
//! the rendering fast, which is the priority for a quick-glance assistant.

#[derive(Debug, PartialEq, Eq)]
pub enum Segment<'a> {
    Markdown(&'a str),
    Math { latex: &'a str, display: bool },
}

/// Split Markdown into Markdown and math segments. Math inside fenced code blocks
/// and inline code spans is left untouched.
pub fn split_math(md: &str) -> Vec<Segment<'_>> {
    let bytes = md.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut md_start = 0usize;
    let mut i = 0usize;
    let mut in_fence = false;

    while i < len {
        // Line-start fence detection.
        if i == 0 || bytes[i - 1] == b'\n' {
            let line_end = memchr(bytes, i, b'\n').unwrap_or(len);
            let line = &md[i..line_end];
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
                i = if line_end < len { line_end + 1 } else { len };
                continue;
            }
        }
        if in_fence {
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < len && bytes[i + 1] == b'$' {
            i += 2;
            continue;
        }
        // Skip inline code spans.
        if bytes[i] == b'`' {
            let line_end = memchr(bytes, i, b'\n').unwrap_or(len);
            let mut ticks = 0;
            while i + ticks < line_end && bytes[i + ticks] == b'`' {
                ticks += 1;
            }
            let needle = &bytes[i..i + ticks];
            let mut j = i + ticks;
            let mut found = None;
            while j + ticks <= line_end {
                if &bytes[j..j + ticks] == needle {
                    found = Some(j + ticks);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                i = end;
                continue;
            }
            i += ticks;
            continue;
        }
        if bytes[i] == b'$' {
            if i + 1 < len && bytes[i + 1] == b'$' {
                // Display math: find a closing `$$`.
                if let Some(rel) = find_sub(bytes, i + 2, b"$$") {
                    let latex = &md[i + 2..rel];
                    if !latex.trim().is_empty() {
                        if md_start < i {
                            out.push(Segment::Markdown(&md[md_start..i]));
                        }
                        out.push(Segment::Math { latex, display: true });
                        i = rel + 2;
                        md_start = i;
                        continue;
                    }
                }
                i += 2;
                continue;
            }
            // Inline math: closing `$` on the same line.
            let line_end = memchr(bytes, i + 1, b'\n').unwrap_or(len);
            let mut j = i + 1;
            let mut close = None;
            while j < line_end {
                if bytes[j] == b'$' && bytes[j - 1] != b'\\' {
                    close = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = close {
                let latex = &md[i + 1..end];
                let starts_space = latex.chars().next().is_some_and(|c| c.is_whitespace());
                let ends_space = latex.chars().last().is_some_and(|c| c.is_whitespace());
                if !latex.is_empty() && !starts_space && !ends_space {
                    if md_start < i {
                        out.push(Segment::Markdown(&md[md_start..i]));
                    }
                    out.push(Segment::Math { latex, display: false });
                    i = end + 1;
                    md_start = i;
                    continue;
                }
            }
        }
        i += 1;
    }
    if md_start < len {
        out.push(Segment::Markdown(&md[md_start..len]));
    }
    out
}

fn memchr(bytes: &[u8], from: usize, needle: u8) -> Option<usize> {
    bytes
        .get(from..)?
        .iter()
        .position(|b| *b == needle)
        .map(|p| p + from)
}

fn find_sub(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from >= bytes.len() {
        return None;
    }
    bytes[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// Convert a LaTeX-ish expression to readable Unicode text.
pub fn latex_to_text(latex: &str) -> String {
    let chars: Vec<char> = latex.chars().collect();
    let mut parser = Parser { s: &chars, pos: 0 };
    let text = parser.parse_until(None);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct Parser<'a> {
    s: &'a [char],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<char> {
        self.s.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn skip_spaces(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.pos += 1;
        }
    }

    fn parse_until(&mut self, closing: Option<char>) -> String {
        let mut out = String::new();
        while let Some(c) = self.peek() {
            if Some(c) == closing {
                self.pos += 1;
                break;
            }
            match c {
                '\\' => {
                    self.pos += 1;
                    out.push_str(&self.parse_command());
                }
                '{' => {
                    self.pos += 1;
                    out.push_str(&self.parse_until(Some('}')));
                }
                '}' => {
                    // Stray closing brace: ignore.
                    self.pos += 1;
                }
                '^' => {
                    self.pos += 1;
                    let arg = self.parse_arg();
                    out.push_str(&superscript(&arg));
                }
                '_' => {
                    self.pos += 1;
                    let arg = self.parse_arg();
                    out.push_str(&subscript(&arg));
                }
                '&' => {
                    self.pos += 1;
                    out.push(' ');
                }
                '~' => {
                    self.pos += 1;
                    out.push(' ');
                }
                '\n' => {
                    self.pos += 1;
                    out.push(' ');
                }
                _ => {
                    self.pos += 1;
                    out.push(c);
                }
            }
        }
        out
    }

    fn parse_command(&mut self) -> String {
        let Some(c) = self.peek() else {
            return "\\".into();
        };
        if !c.is_alphabetic() {
            self.pos += 1;
            return match c {
                ',' | ';' | ':' | ' ' => " ".into(),
                '!' => String::new(),
                '{' => "{".into(),
                '}' => "}".into(),
                '|' => "‖".into(),
                '%' => "%".into(),
                '$' => "$".into(),
                '#' => "#".into(),
                '&' => "&".into(),
                '\\' => " ; ".into(),
                other => other.to_string(),
            };
        }
        let start = self.pos;
        while matches!(self.peek(), Some(ch) if ch.is_alphabetic()) {
            self.pos += 1;
        }
        let name: String = self.s[start..self.pos].iter().collect();
        match name.as_str() {
            "frac" | "dfrac" | "tfrac" | "cfrac" => {
                let a = self.parse_arg();
                let b = self.parse_arg();
                fraction(&a, &b)
            }
            "sqrt" => {
                self.skip_spaces();
                if self.peek() == Some('[') {
                    // Optional root index: skip it.
                    while let Some(c) = self.bump() {
                        if c == ']' {
                            break;
                        }
                    }
                }
                let a = self.parse_arg();
                if a.chars().count() == 1 {
                    format!("√{a}")
                } else {
                    format!("√({a})")
                }
            }
            "text" | "textrm" | "mathrm" | "mathbf" | "mathit" | "textbf" | "textit"
            | "operatorname" | "mbox" => self.parse_arg(),
            "vec" => {
                let a = self.parse_arg();
                format!("vec({a})")
            }
            "hat" | "bar" | "tilde" | "dot" | "overline" | "underline" => self.parse_arg(),
            "left" | "right" | "big" | "Big" | "bigl" | "bigr" | "Bigl" | "Bigr" | "middle"
            | "limits" | "nolimits" | "displaystyle" | "textstyle" => String::new(),
            "begin" | "end" => {
                let _ = self.parse_arg();
                String::new()
            }
            "quad" | "qquad" | "enspace" | "thinspace" => " ".into(),
            "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "arcsin" | "arccos" | "arctan"
            | "sinh" | "cosh" | "tanh" | "ln" | "log" | "exp" | "lim" | "max" | "min"
            | "det" | "gcd" | "mod" => name + " ",
            _ => symbol(&name).map(str::to_owned).unwrap_or(name),
        }
    }

    /// Parse one argument: a `{...}` group, a command, or a single character.
    fn parse_arg(&mut self) -> String {
        self.skip_spaces();
        match self.peek() {
            Some('{') => {
                self.pos += 1;
                self.parse_until(Some('}'))
            }
            Some('\\') => {
                self.pos += 1;
                self.parse_command()
            }
            Some(c) => {
                self.pos += 1;
                c.to_string()
            }
            None => String::new(),
        }
    }
}

fn needs_parens(s: &str) -> bool {
    s.chars().count() > 1
        && s.chars()
            .any(|c| matches!(c, '+' | '-' | '−' | '=' | ',' | ' ' | '/'))
}

fn fraction(a: &str, b: &str) -> String {
    if a.is_empty() && b.is_empty() {
        return String::new();
    }
    let ap = if needs_parens(a) { format!("({a})") } else { a.to_string() };
    let bp = if needs_parens(b) { format!("({b})") } else { b.to_string() };
    format!("{ap}/{bp}")
}

fn superscript(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    if let Some(mapped) = map_chars(s, SUPERSCRIPTS) {
        return mapped;
    }
    if s.chars().count() == 1 {
        format!("^{s}")
    } else {
        format!("^({s})")
    }
}

fn subscript(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    if let Some(mapped) = map_chars(s, SUBSCRIPTS) {
        return mapped;
    }
    if s.chars().count() == 1 {
        format!("_{s}")
    } else {
        format!("_({s})")
    }
}

fn map_chars(s: &str, table: &[(char, char)]) -> Option<String> {
    let mut out = String::new();
    for c in s.chars() {
        let mapped = table.iter().find(|(from, _)| *from == c).map(|(_, to)| *to)?;
        out.push(mapped);
    }
    Some(out)
}

const SUPERSCRIPTS: &[(char, char)] = &[
    ('0', '⁰'), ('1', '¹'), ('2', '²'), ('3', '³'), ('4', '⁴'), ('5', '⁵'), ('6', '⁶'),
    ('7', '⁷'), ('8', '⁸'), ('9', '⁹'), ('+', '⁺'), ('-', '⁻'), ('−', '⁻'), ('=', '⁼'),
    ('(', '⁽'), (')', '⁾'), ('a', 'ᵃ'), ('b', 'ᵇ'), ('c', 'ᶜ'), ('d', 'ᵈ'), ('e', 'ᵉ'),
    ('f', 'ᶠ'), ('g', 'ᵍ'), ('h', 'ʰ'), ('i', 'ⁱ'), ('j', 'ʲ'), ('k', 'ᵏ'), ('l', 'ˡ'),
    ('m', 'ᵐ'), ('n', 'ⁿ'), ('o', 'ᵒ'), ('p', 'ᵖ'), ('r', 'ʳ'), ('s', 'ˢ'), ('t', 'ᵗ'),
    ('u', 'ᵘ'), ('v', 'ᵛ'), ('w', 'ʷ'), ('x', 'ˣ'), ('y', 'ʸ'), ('z', 'ᶻ'),
];

const SUBSCRIPTS: &[(char, char)] = &[
    ('0', '₀'), ('1', '₁'), ('2', '₂'), ('3', '₃'), ('4', '₄'), ('5', '₅'), ('6', '₆'),
    ('7', '₇'), ('8', '₈'), ('9', '₉'), ('+', '₊'), ('-', '₋'), ('−', '₋'), ('=', '₌'),
    ('(', '₍'), (')', '₎'), ('a', 'ₐ'), ('e', 'ₑ'), ('h', 'ₕ'), ('i', 'ᵢ'), ('j', 'ⱼ'),
    ('k', 'ₖ'), ('l', 'ₗ'), ('m', 'ₘ'), ('n', 'ₙ'), ('o', 'ₒ'), ('p', 'ₚ'), ('r', 'ᵣ'),
    ('s', 'ₛ'), ('t', 'ₜ'), ('u', 'ᵤ'), ('v', 'ᵥ'), ('x', 'ₓ'),
];

/// Public lookup for the LaTeX symbol table (used by the layout renderer).
pub fn symbol_name(name: &str) -> Option<&'static str> {
    symbol(name)
}

fn symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        "alpha" => "α", "beta" => "β", "gamma" => "γ", "delta" => "δ", "epsilon" => "ε",
        "varepsilon" => "ε", "zeta" => "ζ", "eta" => "η", "theta" => "θ", "vartheta" => "ϑ",
        "iota" => "ι", "kappa" => "κ", "lambda" => "λ", "mu" => "μ", "nu" => "ν", "xi" => "ξ",
        "pi" => "π", "rho" => "ρ", "sigma" => "σ", "tau" => "τ", "upsilon" => "υ", "phi" => "φ",
        "varphi" => "φ", "chi" => "χ", "psi" => "ψ", "omega" => "ω",
        "Gamma" => "Γ", "Delta" => "Δ", "Theta" => "Θ", "Lambda" => "Λ", "Xi" => "Ξ", "Pi" => "Π",
        "Sigma" => "Σ", "Phi" => "Φ", "Psi" => "Ψ", "Omega" => "Ω",
        "cdot" => "·", "times" => "×", "div" => "÷", "pm" => "±", "mp" => "∓",
        "leq" | "le" => "≤", "geq" | "ge" => "≥", "neq" | "ne" => "≠", "approx" => "≈",
        "equiv" => "≡", "sim" => "∼", "simeq" => "≃", "propto" => "∝", "ll" => "≪", "gg" => "≫",
        "infty" => "∞", "partial" => "∂", "nabla" => "∇", "sum" => "∑", "prod" => "∏",
        "int" => "∫", "oint" => "∮", "to" | "rightarrow" => "→", "leftarrow" | "gets" => "←",
        "Rightarrow" | "implies" => "⇒", "Leftarrow" => "⇐", "leftrightarrow" => "↔",
        "Leftrightarrow" | "iff" => "⇔", "mapsto" => "↦", "uparrow" => "↑", "downarrow" => "↓",
        "degree" => "°", "circ" => "∘", "angle" => "∠", "perp" => "⊥", "parallel" => "∥",
        "in" => "∈", "notin" => "∉", "subset" => "⊂", "subseteq" => "⊆", "supset" => "⊃",
        "cup" => "∪", "cap" => "∩", "forall" => "∀", "exists" => "∃", "emptyset" => "∅",
        "hbar" => "ℏ", "ell" => "ℓ", "Re" => "ℜ", "Im" => "ℑ", "aleph" => "ℵ",
        "ldots" | "dots" => "…", "cdots" => "⋯", "vdots" => "⋮", "ddots" => "⋱",
        "prime" => "′", "neg" | "lnot" => "¬", "land" | "wedge" => "∧", "lor" | "vee" => "∨",
        "oplus" => "⊕", "otimes" => "⊗", "star" => "⋆", "ast" => "∗",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_simple_expression() {
        assert_eq!(latex_to_text("E = mc^2"), "E = mc²");
        assert_eq!(latex_to_text("v = v_0 + at"), "v = v₀ + at");
    }

    #[test]
    fn converts_commands() {
        assert_eq!(latex_to_text("\\alpha \\cdot \\beta"), "α · β");
        assert_eq!(latex_to_text("\\sin\\theta"), "sin θ");
        assert_eq!(latex_to_text("a \\leq b \\neq c"), "a ≤ b ≠ c");
    }

    #[test]
    fn converts_frac_and_sqrt() {
        let t = latex_to_text("\\frac{-b \\pm \\sqrt{b^2 - 4ac}}{2a}");
        assert!(t.contains('√'), "{t}");
        assert!(t.contains("2a"), "{t}");
        assert!(t.contains('/'), "{t}");
        let simple = latex_to_text("\\frac{1}{2}");
        assert_eq!(simple, "1/2");
    }

    #[test]
    fn superscript_fallback_for_unknown_chars() {
        assert_eq!(latex_to_text("x^{ab}"), "xᵃᵇ");
        assert_eq!(latex_to_text("e^{-x}"), "e⁻ˣ");
        assert_eq!(latex_to_text("x^{q}"), "x^q");
    }

    #[test]
    fn nested_braces() {
        assert_eq!(latex_to_text("\\frac{\\frac{1}{2}}{3}"), "(1/2)/3");
        assert_eq!(latex_to_text("\\text{velocity}"), "velocity");
        assert_eq!(latex_to_text("\\vec{F} = m\\vec{a}"), "vec(F) = mvec(a)");
    }

    #[test]
    fn splits_inline_math() {
        let segs = split_math("The value is $x^2 + 1$ here.");
        assert_eq!(segs.len(), 3);
        assert!(matches!(segs[0], Segment::Markdown("The value is ")));
        assert!(matches!(segs[1], Segment::Math { latex: "x^2 + 1", display: false }));
        assert!(matches!(segs[2], Segment::Markdown(" here.")));
    }

    #[test]
    fn splits_display_math() {
        let segs = split_math("Before\n$$\nE = mc^2\n$$\nAfter");
        let math = segs.iter().find(|s| matches!(s, Segment::Math { .. })).unwrap();
        match math {
            Segment::Math { latex, display } => {
                assert!(*display);
                assert!(latex.contains("E = mc^2"));
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn ignores_math_in_code() {
        let segs = split_math("```\n$x^2$\n```\n\nand `$y$` but $z$");
        let math_count = segs.iter().filter(|s| matches!(s, Segment::Math { .. })).count();
        assert_eq!(math_count, 1);
    }

    #[test]
    fn escaped_dollar_is_literal() {
        let segs = split_math("costs \\$5 and $x$");
        let math_count = segs.iter().filter(|s| matches!(s, Segment::Math { .. })).count();
        assert_eq!(math_count, 1);
    }

    #[test]
    fn unclosed_dollar_is_plain_text() {
        let segs = split_math("only $one symbol");
        assert_eq!(segs.len(), 1);
        assert!(matches!(segs[0], Segment::Markdown(_)));
    }

    #[test]
    fn currency_heuristic_keeps_spaces() {
        // "$5 and $10" would otherwise be eaten as math; the whitespace rule stops it.
        let segs = split_math("Between $5 and $10 dollars");
        let math_count = segs.iter().filter(|s| matches!(s, Segment::Math { .. })).count();
        assert_eq!(math_count, 0);
    }
}
