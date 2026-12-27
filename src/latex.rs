//! LaTeX layout renderer: parses a common math subset into a small node tree
//! and lays it out with egui primitives, so fractions stack over a real bar,
//! superscripts and subscripts are raised/lowered, and square roots get a
//! radical sign with an overline. No TeX engine; unknown commands degrade to
//! readable text.

use std::sync::Arc;

use egui::{Color32, FontFamily, FontId, Galley, Pos2, Rect, Shape, Stroke, Ui, Vec2, pos2, vec2};

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Text(String),
    Row(Vec<Node>),
    /// base, superscript
    Sup(Box<Node>, Box<Node>),
    /// base, subscript
    Sub(Box<Node>, Box<Node>),
    /// base, both scripts
    Scripts(Box<Node>, Box<Node>, Box<Node>),
    Frac(Box<Node>, Box<Node>),
    /// optional index, radicand
    Sqrt(Option<Box<Node>>, Box<Node>),
}

impl Node {
    fn row(nodes: Vec<Node>) -> Node {
        let mut out = Vec::new();
        for n in nodes {
            match n {
                Node::Row(inner) => out.extend(inner),
                Node::Text(t) if t.is_empty() => {}
                other => out.push(other),
            }
        }
        if out.len() == 1 {
            out.pop().unwrap()
        } else {
            Node::Row(out)
        }
    }
}

/// Plain-text rendering of a node tree (used in tests and as a fallback).
pub fn to_plain(n: &Node) -> String {
    match n {
        Node::Text(t) => t.clone(),
        Node::Row(v) => v.iter().map(to_plain).collect(),
        Node::Sup(b, e) => format!("{}^{}", to_plain(b), to_plain(e)),
        Node::Sub(b, e) => format!("{}_{}", to_plain(b), to_plain(e)),
        Node::Scripts(b, sb, sp) => format!("{}_{}^{}", to_plain(b), to_plain(sb), to_plain(sp)),
        Node::Frac(a, b) => format!("({})/({})", to_plain(a), to_plain(b)),
        Node::Sqrt(idx, b) => match idx {
            Some(i) => format!("root{}({})", to_plain(i), to_plain(b)),
            None => format!("sqrt({})", to_plain(b)),
        },
    }
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

struct P<'a> {
    s: &'a [char],
    pos: usize,
}

impl<'a> P<'a> {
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

    fn parse_until(&mut self, closing: Option<char>) -> Vec<Node> {
        let mut out: Vec<Node> = Vec::new();
        while let Some(c) = self.peek() {
            if Some(c) == closing {
                self.pos += 1;
                break;
            }
            match c {
                '\\' => {
                    self.pos += 1;
                    out.push(self.parse_command());
                }
                '{' => {
                    self.pos += 1;
                    out.push(Node::row(self.parse_until(Some('}'))));
                }
                '}' => {
                    self.pos += 1;
                }
                '^' | '_' => {
                    self.pos += 1;
                    let script = self.parse_arg();
                    let base = out.pop().unwrap_or_else(|| Node::Text(String::new()));
                    // Merge a second script onto the same base.
                    out.push(match (c, base) {
                        ('^', Node::Sub(b, sb)) => Node::Scripts(b, sb, Box::new(script)),
                        ('_', Node::Sup(b, sp)) => Node::Scripts(b, Box::new(script), sp),
                        ('^', b) => Node::Sup(Box::new(b), Box::new(script)),
                        (_, b) => Node::Sub(Box::new(b), Box::new(script)),
                    });
                }
                '&' => {
                    self.pos += 1;
                    out.push(Node::Text(" ".into()));
                }
                '~' => {
                    self.pos += 1;
                    out.push(Node::Text(" ".into()));
                }
                '\n' | '\t' | '\r' => {
                    self.pos += 1;
                    out.push(Node::Text(" ".into()));
                }
                _ => {
                    self.pos += 1;
                    // Collect a run of ordinary text so words stay in one galley.
                    let mut text = String::new();
                    text.push(c);
                    while let Some(n) = self.peek() {
                        if matches!(n, '\\' | '{' | '}' | '^' | '_' | '&' | '~' | '\n' | '$') {
                            break;
                        }
                        if n.is_whitespace() {
                            break;
                        }
                        text.push(n);
                        self.pos += 1;
                    }
                    out.push(Node::Text(text));
                }
            }
        }
        out
    }

    fn parse_arg(&mut self) -> Node {
        self.skip_spaces();
        match self.peek() {
            Some('{') => {
                self.pos += 1;
                Node::row(self.parse_until(Some('}')))
            }
            Some('\\') => {
                self.pos += 1;
                self.parse_command()
            }
            Some(_) => match self.bump() {
                Some(ch) => Node::Text(ch.to_string()),
                None => Node::Text(String::new()),
            },
            None => Node::Text(String::new()),
        }
    }

    fn parse_command(&mut self) -> Node {
        let Some(c) = self.peek() else {
            return Node::Text("\\".into());
        };
        if !c.is_alphabetic() {
            self.pos += 1;
            let text = match c {
                ',' | ';' | ':' | ' ' => " ",
                '!' => "",
                '{' => "{",
                '}' => "}",
                '|' => "‖",
                '%' => "%",
                '$' => "$",
                '#' => "#",
                '&' => "&",
                other => return Node::Text(other.to_string()),
            };
            return Node::Text(text.to_string());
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
                Node::Frac(Box::new(a), Box::new(b))
            }
            "sqrt" => {
                self.skip_spaces();
                let mut index = None;
                if self.peek() == Some('[') {
                    self.pos += 1;
                    let inner = self.parse_until(Some(']'));
                    index = Some(Box::new(Node::row(inner)));
                }
                let radicand = self.parse_arg();
                Node::Sqrt(index, Box::new(radicand))
            }
            "text" | "textrm" | "mathrm" | "mathbf" | "mathit" | "textbf" | "textit"
            | "operatorname" | "mbox" | "mathsf" | "mathtt" => self.parse_arg(),
            "vec" | "overrightarrow" => {
                let a = self.parse_arg();
                Node::row(vec![a, Node::Text("\u{20d7}".into())])
            }
            "hat" | "widehat" | "bar" | "tilde" | "dot" | "ddot" | "overline" | "underline"
            | "cancel" => self.parse_arg(),
            "left" | "right" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl"
            | "Bigr" | "middle" | "limits" | "nolimits" | "displaystyle" | "textstyle" => {
                Node::Text(String::new())
            }
            "begin" | "end" => {
                let _ = self.parse_arg();
                Node::Text(String::new())
            }
            "quad" | "qquad" | "enspace" | "thinspace" => Node::Text(" ".into()),
            "sin" | "cos" | "tan" | "cot" | "sec" | "csc" | "arcsin" | "arccos" | "arctan"
            | "sinh" | "cosh" | "tanh" | "ln" | "log" | "exp" | "lim" | "max" | "min" | "det"
            | "gcd" | "mod" => Node::Text(format!("{name} ")),
            "cdot" | "times" => Node::Text("·".into()),
            "div" => Node::Text("÷".into()),
            "pm" => Node::Text("±".into()),
            "mp" => Node::Text("∓".into()),
            "le" | "leq" => Node::Text("≤".into()),
            "ge" | "geq" => Node::Text("≥".into()),
            "ne" | "neq" => Node::Text("≠".into()),
            "approx" => Node::Text("≈".into()),
            "equiv" => Node::Text("≡".into()),
            "to" | "rightarrow" => Node::Text("→".into()),
            "leftarrow" => Node::Text("←".into()),
            "Rightarrow" => Node::Text("⇒".into()),
            "infty" => Node::Text("∞".into()),
            "sum" => Node::Text("∑".into()),
            "prod" => Node::Text("∏".into()),
            "int" => Node::Text("∫".into()),
            "oint" => Node::Text("∮".into()),
            "partial" => Node::Text("∂".into()),
            "nabla" => Node::Text("∇".into()),
            "in" => Node::Text("∈".into()),
            "notin" => Node::Text("∉".into()),
            "subset" => Node::Text("⊂".into()),
            "cup" => Node::Text("∪".into()),
            "cap" => Node::Text("∩".into()),
            "forall" => Node::Text("∀".into()),
            "exists" => Node::Text("∃".into()),
            "degree" => Node::Text("°".into()),
            "angle" => Node::Text("∠".into()),
            "perp" => Node::Text("⊥".into()),
            "parallel" => Node::Text("∥".into()),
            "ldots" | "dots" => Node::Text("…".into()),
            "cdots" => Node::Text("⋯".into()),
            "prime" => Node::Text("′".into()),
            _ => match crate::math::symbol_name(&name) {
                Some(sym) => Node::Text(sym.to_string()),
                None => Node::Text(name),
            },
        }
    }
}

/// Parse a LaTeX math snippet into a layout node.
pub fn parse(latex: &str) -> Node {
    let mut t = latex.trim();
    // Strip math delimiters that the Markdown viewer passes through.
    for (open, close) in [("$$", "$$"), ("$", "$"), ("\\(", "\\)"), ("\\[", "\\]")] {
        if t.starts_with(open) && t.ends_with(close) && t.len() > open.len() + close.len() {
            t = &t[open.len()..t.len() - close.len()];
            break;
        }
    }
    let chars: Vec<char> = t.chars().collect();
    let mut p = P { s: &chars, pos: 0 };
    Node::row(p.parse_until(None))
}

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

struct Laid {
    shapes: Vec<Shape>,
    w: f32,
    h: f32,
}

fn shift(shape: Shape, dx: f32, dy: f32) -> Shape {
    match shape {
        Shape::Text(mut t) => {
            t.pos += vec2(dx, dy);
            Shape::Text(t)
        }
        Shape::LineSegment { mut points, stroke } => {
            points[0] += vec2(dx, dy);
            points[1] += vec2(dx, dy);
            Shape::LineSegment { points, stroke }
        }
        Shape::Path(mut p) => {
            for pt in &mut p.points {
                *pt += vec2(dx, dy);
            }
            Shape::Path(p)
        }
        other => other,
    }
}

fn shift_all(shapes: Vec<Shape>, dx: f32, dy: f32) -> Vec<Shape> {
    shapes.into_iter().map(|s| shift(s, dx, dy)).collect()
}

fn layout_text(ui: &Ui, text: &str, size: f32, color: Color32) -> Laid {
    let font = FontId::new(size, FontFamily::Proportional);
    let galley: Arc<Galley> = ui.ctx().fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font, color));
    let sz = galley.size();
    Laid { shapes: vec![Shape::galley(Pos2::ZERO, galley, color)], w: sz.x, h: sz.y }
}

fn layout(ui: &Ui, node: &Node, size: f32, color: Color32) -> Laid {
    match node {
        Node::Text(t) => layout_text(ui, t, size, color),
        Node::Row(nodes) => {
            let mut parts = Vec::with_capacity(nodes.len());
            let mut w = 0.0f32;
            let mut h = 0.0f32;
            for n in nodes {
                let l = layout(ui, n, size, color);
                w += l.w;
                h = h.max(l.h);
                parts.push(l);
            }
            let mut shapes = Vec::new();
            let mut x = 0.0f32;
            for p in parts {
                let dy = ((h - p.h) / 2.0).max(0.0);
                shapes.extend(shift_all(p.shapes, x, dy));
                x += p.w;
            }
            Laid { shapes, w, h }
        }
        Node::Sup(base, exp) => {
            let b = layout(ui, base, size, color);
            let e = layout(ui, exp, size * 0.68, color);
            let raise = e.h * 0.55;
            let h = (b.h + raise).max(e.h + b.h * 0.55);
            let mut shapes = shift_all(b.shapes, 0.0, raise);
            shapes.extend(shift_all(e.shapes, b.w, 0.0));
            Laid { shapes, w: b.w + e.w, h }
        }
        Node::Sub(base, sub) => {
            let b = layout(ui, base, size, color);
            let s = layout(ui, sub, size * 0.68, color);
            let drop = b.h * 0.45;
            let h = b.h + s.h * 0.5;
            let mut shapes = b.shapes;
            shapes.extend(shift_all(s.shapes, b.w, drop));
            Laid { shapes, w: b.w + s.w, h }
        }
        Node::Scripts(base, sub, sup) => {
            let b = layout(ui, base, size, color);
            let sb = layout(ui, sub, size * 0.68, color);
            let sp = layout(ui, sup, size * 0.68, color);
            let raise = sp.h * 0.55;
            let drop = b.h * 0.45;
            let w = b.w + sb.w.max(sp.w);
            let h = raise + b.h.max(drop + sb.h - b.h * 0.0).max(b.h);
            let mut shapes = shift_all(b.shapes, 0.0, raise);
            shapes.extend(shift_all(sp.shapes, b.w, 0.0));
            shapes.extend(shift_all(sb.shapes, b.w, raise + drop));
            Laid { shapes, w, h }
        }
        Node::Frac(num, den) => {
            let small = size * 0.88;
            let n = layout(ui, num, small, color);
            let d = layout(ui, den, small, color);
            let pad = size * 0.28;
            let gap = size * 0.32;
            let w = n.w.max(d.w) + 2.0 * pad;
            let h = n.h + d.h + gap;
            let mut shapes = shift_all(n.shapes, (w - n.w) / 2.0, 0.0);
            let line_y = n.h + gap / 2.0;
            shapes.push(Shape::line_segment(
                [pos2(0.0, line_y), pos2(w, line_y)],
                Stroke::new((size * 0.06).max(1.0), color),
            ));
            shapes.extend(shift_all(d.shapes, (w - d.w) / 2.0, n.h + gap));
            Laid { shapes, w, h }
        }
        Node::Sqrt(index, radicand) => {
            let r = layout(ui, radicand, size, color);
            let hook_w = size * 0.55;
            let pad = size * 0.18;
            let top_pad = size * 0.28;
            let mut shapes = Vec::new();
            let mut w = hook_w + pad + r.w + pad;
            // Radical sign as strokes: a short tick, a long rising stroke, a down stroke.
            let stroke = Stroke::new((size * 0.07).max(1.0), color);
            let baseline = top_pad + r.h + size * 0.1;
            let p0 = pos2(0.0, baseline - r.h * 0.38);
            let p1 = pos2(hook_w * 0.35, baseline - r.h * 0.38 + size * 0.12);
            let p2 = pos2(hook_w * 0.62, baseline);
            let p3 = pos2(hook_w, top_pad);
            shapes.push(Shape::line_segment([p0, p1], stroke));
            shapes.push(Shape::line_segment([p1, p2], stroke));
            shapes.push(Shape::line_segment([p2, p3], stroke));
            // Overline above the radicand.
            shapes.push(Shape::line_segment(
                [pos2(hook_w, top_pad), pos2(hook_w + pad + r.w, top_pad)],
                stroke,
            ));
            shapes.extend(shift_all(r.shapes, hook_w + pad, top_pad + size * 0.02));
            // Optional root index, small at the top-left of the radical.
            if let Some(idx) = index {
                let i = layout(ui, idx, size * 0.55, color);
                let iy = ((top_pad + size * 0.2) - i.h).max(0.0);
                shapes.extend(shift_all(i.shapes, 0.0, iy));
                w += i.w * 0.4;
            }
            Laid { shapes, w, h: top_pad + r.h + size * 0.22 }
        }
    }
}

/// Draw a parsed math node inside `ui`. Returns the size used.
pub fn show(ui: &mut Ui, node: &Node, size: f32, color: Color32, display: bool) -> Vec2 {
    let laid = layout(ui, node, size, color);
    let avail = ui.available_width().max(1.0);
    let w = laid.w.min(avail.max(size * 2.0)).max(1.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, laid.h + size * 0.15), egui::Sense::hover());
    // Keep the math compact: let it overflow visually to the right if it is
    // wider than the column instead of clipping glyphs.
    let origin_x = if display && laid.w < avail {
        rect.left() + (avail - laid.w) / 2.0
    } else {
        rect.left()
    };
    let origin_y = rect.top() + size * 0.05;
    let painter = ui.painter().clone();
    for s in laid.shapes {
        painter.add(shift(s, origin_x, origin_y));
    }
    vec2(laid.w, laid.h)
}

/// Convenience: parse and draw a LaTeX string.
pub fn show_latex(ui: &mut Ui, latex: &str, size: f32, color: Color32, display: bool) -> Vec2 {
    let node = parse(latex);
    show(ui, &node, size, color, display)
}

/// Bounding rect helper for tests/tools that only need a size estimate.
pub fn estimate_size(node: &Node, size: f32) -> Rect {
    let text_len: usize = to_plain(node).chars().count();
    Rect::from_min_size(Pos2::ZERO, vec2(text_len as f32 * size * 0.5, size * 1.4))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fraction_and_powers() {
        let n = parse(r"\frac{a+b}{c}");
        assert!(matches!(n, Node::Frac(_, _)));
        assert_eq!(to_plain(&n), "(a+b)/(c)");
        let n = parse("x^2 + y_1");
        assert!(matches!(n, Node::Row(_)));
        let plain = to_plain(&n);
        assert!(plain.contains("x^2") && plain.contains("y_1"), "{plain}");
    }

    #[test]
    fn merges_sub_and_superscript_on_one_base() {
        let n = parse("x_i^2");
        match &n {
            Node::Scripts(_, _, _) => {}
            other => panic!("expected Scripts, got {other:?}"),
        }
    }

    #[test]
    fn sqrt_with_index() {
        let n = parse(r"\sqrt[3]{27}");
        match &n {
            Node::Sqrt(Some(_), _) => {}
            other => panic!("expected Sqrt with index, got {other:?}"),
        }
        assert_eq!(to_plain(&parse(r"\sqrt{x+1}")), "sqrt(x+1)");
    }

    #[test]
    fn strips_delimiters_and_unknown_commands_degrade() {
        assert_eq!(to_plain(&parse("$x + 1$")), "x + 1");
        let p = to_plain(&parse(r"\weirdcmd"));
        assert!(p.contains("weirdcmd"), "{p}");
        assert_eq!(to_plain(&parse(r"a \cdot b \le c")), "a · b ≤ c");
    }

    #[test]
    fn text_commands_keep_spaces() {
        let p = to_plain(&parse(r"\text{if } x > 0"));
        assert!(p.contains("if"), "{p}");
    }
}
