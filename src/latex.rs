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

/// A laid-out math box. `asc` is how far the box reaches above the math
/// baseline, `desc` how far below; every box built here shares one baseline so
/// symbols, operators and scripts line up like real typeset math.
struct Laid {
    shapes: Vec<Shape>,
    w: f32,
    asc: f32,
    desc: f32,
}

impl Laid {
    fn h(&self) -> f32 {
        self.asc + self.desc
    }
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

/// Baseline offset (from the top of the galley) and total height of a galley.
fn galley_metrics(g: &Galley, size: f32) -> (f32, f32) {
    let baseline = g
        .rows
        .first()
        .map(|row| {
            row.row
                .glyphs
                .first()
                .map(|gl| row.pos.y + gl.pos.y)
                .unwrap_or(row.pos.y + size * 0.8)
        })
        .unwrap_or(size * 0.8);
    (baseline.clamp(size * 0.5, size * 1.4), g.size().y.max(size * 0.9))
}

fn layout_text(ui: &Ui, text: &str, size: f32, color: Color32) -> Laid {
    let font = FontId::new(size, FontFamily::Proportional);
    let galley: Arc<Galley> = ui.ctx().fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font, color));
    let (baseline, height) = galley_metrics(&galley, size);
    let w = galley.size().x;
    Laid {
        shapes: vec![Shape::galley(Pos2::ZERO, galley, color)],
        w,
        asc: baseline,
        desc: (height - baseline).max(0.0),
    }
}

/// Place a box so its baseline sits at `baseline_y` inside the parent box.
fn placed(l: &Laid, x: f32, baseline_y: f32) -> Vec<Shape> {
    shift_all(l.shapes.clone(), x, baseline_y - l.asc)
}

fn layout(ui: &Ui, node: &Node, size: f32, color: Color32) -> Laid {
    match node {
        Node::Text(t) => layout_text(ui, t, size, color),
        Node::Row(nodes) => {
            let parts: Vec<Laid> = nodes.iter().map(|n| layout(ui, n, size, color)).collect();
            let w: f32 = parts.iter().map(|p| p.w).sum();
            let asc = parts.iter().map(|p| p.asc).fold(0.0f32, f32::max);
            let desc = parts.iter().map(|p| p.desc).fold(0.0f32, f32::max);
            let mut shapes = Vec::new();
            let mut x = 0.0f32;
            for p in &parts {
                shapes.extend(placed(p, x, asc));
                x += p.w;
            }
            Laid { shapes, w, asc, desc }
        }
        Node::Sup(base, exp) => {
            let b = layout(ui, base, size, color);
            let e = layout(ui, exp, size * 0.68, color);
            let raise = size * 0.40;
            let w = b.w + e.w;
            let asc = b.asc.max(raise + e.asc);
            let desc = b.desc;
            let mut shapes = placed(&b, 0.0, asc);
            shapes.extend(placed(&e, b.w, asc - raise));
            Laid { shapes, w, asc, desc }
        }
        Node::Sub(base, sub) => {
            let b = layout(ui, base, size, color);
            let sb = layout(ui, sub, size * 0.68, color);
            let drop = size * 0.22;
            let w = b.w + sb.w;
            let asc = b.asc;
            let desc = b.desc.max(drop + sb.desc);
            let mut shapes = placed(&b, 0.0, asc);
            shapes.extend(placed(&sb, b.w, asc + drop));
            Laid { shapes, w, asc, desc }
        }
        Node::Scripts(base, sub, sup) => {
            let b = layout(ui, base, size, color);
            let sb = layout(ui, sub, size * 0.68, color);
            let sp = layout(ui, sup, size * 0.68, color);
            let raise = size * 0.40;
            let drop = size * 0.24;
            let w = b.w + sb.w.max(sp.w);
            let asc = b.asc.max(raise + sp.asc);
            let desc = b.desc.max(drop + sb.desc);
            let mut shapes = placed(&b, 0.0, asc);
            shapes.extend(placed(&sp, b.w, asc - raise));
            shapes.extend(placed(&sb, b.w, asc + drop));
            Laid { shapes, w, asc, desc }
        }
        Node::Frac(num, den) => {
            let small = size * 0.9;
            let n = layout(ui, num, small, color);
            let d = layout(ui, den, small, color);
            let pad = size * 0.2;
            let gap = size * 0.2;
            let axis = size * 0.28;
            let bar_w = n.w.max(d.w);
            let w = bar_w + 2.0 * pad;
            let asc = axis + gap + n.h();
            let desc = (gap + d.h() - axis).max(size * 0.1);
            let mid = w / 2.0;
            let bar_y = asc - axis;
            let mut shapes = placed(&n, mid - n.w / 2.0, bar_y - gap - n.desc);
            shapes.push(Shape::line_segment(
                [pos2(0.0, bar_y), pos2(w, bar_y)],
                Stroke::new((size * 0.06).max(1.0), color),
            ));
            shapes.extend(placed(&d, mid - d.w / 2.0, bar_y + gap + d.asc));
            Laid { shapes, w, asc, desc }
        }
        Node::Sqrt(index, radicand) => {
            let r = layout(ui, radicand, size, color);
            let idx = index.as_ref().map(|i| layout(ui, i, size * 0.55, color));
            let idx_w = idx.as_ref().map(|l| l.w * 0.7).unwrap_or(0.0);
            let hook_w = size * 0.5;
            let pad = size * 0.16;
            let top_pad = size * 0.26;
            let bottom_pad = size * 0.12;
            let w = idx_w + hook_w + pad + r.w + pad;
            let asc = top_pad + r.asc;
            let desc = r.desc + bottom_pad;
            let stroke = Stroke::new((size * 0.07).max(1.0), color);
            let ox = idx_w;
            // Radical: small tick down, steep stroke down to the vertex, long
            // rise up to the top-right corner where the overline begins.
            let over_y = top_pad * 0.45;
            let base_y = asc + desc - bottom_pad - r.desc * 0.15;
            let p0 = pos2(ox, asc - r.asc * 0.15);
            let p1 = pos2(ox + hook_w * 0.32, p0.y + size * 0.12);
            let p2 = pos2(ox + hook_w * 0.62, base_y);
            let p3 = pos2(ox + hook_w, over_y);
            let mut shapes = vec![
                Shape::line_segment([p0, p1], stroke),
                Shape::line_segment([p1, p2], stroke),
                Shape::line_segment([p2, p3], stroke),
                Shape::line_segment(
                    [pos2(ox + hook_w, over_y), pos2(ox + hook_w + pad + r.w, over_y)],
                    stroke,
                ),
            ];
            shapes.extend(placed(&r, ox + hook_w + pad, asc));
            if let Some(i) = idx {
                let iy = (over_y + size * 0.35 - i.h() * 0.5).max(0.0);
                shapes.extend(placed(&i, 0.0, iy + i.asc));
            }
            Laid { shapes, w, asc, desc }
        }
    }
}

/// Metrics of a plain text line at the surrounding body font, so inline math
/// reserves no extra line height and shares the text baseline.
fn line_metrics(ui: &Ui, size: f32, color: Color32) -> (f32, f32) {
    let font = FontId::new(size, FontFamily::Proportional);
    let g = ui.ctx().fonts_mut(|f| f.layout_no_wrap("Mg".to_owned(), font, color));
    galley_metrics(&g, size)
}

/// Draw a parsed math node inside `ui`. Returns the size used.
pub fn show(ui: &mut Ui, node: &Node, size: f32, color: Color32, display: bool) -> Vec2 {
    let laid = layout(ui, node, size, color);
    let w = laid.w;
    let h = laid.h();
    let painter = ui.painter().clone();
    if display {
        // A display formula takes a whole line of the flow, even when the
        // formula itself is narrower, and is centered on that line.
        let full = ui.max_rect().width().max(laid.w + 2.0 * size);
        let (rect, _) = ui.allocate_exact_size(vec2(full, laid.h() + size * 0.5), egui::Sense::hover());
        let origin_x = rect.left() + ((full - laid.w) / 2.0).max(0.0);
        let origin_y = rect.top() + size * 0.25;
        for s in laid.shapes {
            painter.add(shift(s, origin_x, origin_y));
        }
        vec2(w, h)
    } else {
        // Inline math occupies exactly one text line's height and sits on the
        // same baseline; tall parts (superscripts, small fractions) overflow
        // visually without disturbing line spacing.
        let (baseline, line_h) = line_metrics(ui, size, color);
        let (rect, _) = ui.allocate_exact_size(vec2(w.max(1.0), line_h), egui::Sense::hover());
        let dy = rect.top() + baseline - laid.asc;
        for s in laid.shapes {
            painter.add(shift(s, rect.left(), dy));
        }
        vec2(w, line_h)
    }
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

    // --- layout regression tests (headless egui) ---------------------------

    /// Visible bounds of every text run painted in the frame, keyed by text.
    fn texts(out: &egui::FullOutput) -> Vec<(String, Rect)> {
        fn walk(shape: &Shape, v: &mut Vec<(String, Rect)>) {
            match shape {
                Shape::Text(t) => {
                    let r = t.visual_bounding_rect();
                    if !t.galley.job.text.trim().is_empty() {
                        v.push((t.galley.job.text.clone(), r));
                    }
                }
                Shape::Vec(shapes) => {
                    for s in shapes {
                        walk(s, v);
                    }
                }
                _ => {}
            }
        }
        let mut v = Vec::new();
        for cs in &out.shapes {
            walk(&cs.shape, &mut v);
        }
        v
    }

    fn find<'a>(t: &'a [(String, Rect)], needle: &str) -> &'a (String, Rect) {
        t.iter()
            .find(|(s, _)| s.contains(needle))
            .unwrap_or_else(|| panic!("no shape containing {needle:?} in {t:?}"))
    }

    /// Painted bounds of a whole inline/display formula: union of its parts.
    fn formula_bounds(t: &[(String, Rect)], parts: &[&str]) -> Rect {
        let mut r = Rect::NOTHING;
        for p in parts {
            r = r.union(find(t, p).1);
        }
        r
    }

    fn frame(width: f32, f: impl FnOnce(&mut Ui)) -> Vec<(String, Rect)> {
        let mut f = Some(f);
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(width, 400.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let layout = egui::Layout::left_to_right(egui::Align::BOTTOM).with_main_wrap(true);
            ui.allocate_ui_with_layout(vec2(width - 40.0, 0.0), layout, |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                (f.take().unwrap())(ui);
            });
        });
        out.textures_delta.clear();
        texts(&out)
    }

    #[test]
    fn inline_math_flows_in_the_text_line() {
        let t = frame(360.0, |ui| {
            ui.label("The two forces ");
            show_latex(ui, "F", 13.0, Color32::WHITE, false);
            ui.label(" form a pair of magnitude ");
            show_latex(ui, "M_{couple}", 13.0, Color32::WHITE, false);
            ui.label(" acting on the object.");
        });
        let before = find(&t, "The two forces").1;
        let f = find(&t, "F").1;
        let second = find(&t, "form a pair").1;
        // "F" sits directly after the text on the same line.
        let gap = f.left() - before.right();
        assert!(
            (-2.0..=10.0).contains(&gap),
            "F left={} but text ends at {} (gap {gap})",
            f.left(),
            before.right()
        );
        assert!(
            f.center().y > before.top() && f.center().y < before.bottom(),
            "F [{}..{}] not on text line [{}..{}]",
            f.top(),
            f.bottom(),
            before.top(),
            before.bottom()
        );
        // Text continues right after the inline math, still on the same line.
        let gap2 = second.left() - f.right();
        assert!(
            (-2.0..=10.0).contains(&gap2),
            "text after F left={} F right={} (gap {gap2})",
            second.left(),
            f.right()
        );
        assert!((second.center().y - before.center().y).abs() < 3.0);
        // The wider formula is drawn inline too and its subscript stays put.
        let m = formula_bounds(&t, &["M", "couple"]);
        assert!(m.left() >= second.right() - 4.0, "M starts after preceding text ({} vs {})", m.left(), second.right());
        let last = find(&t, "acting on the object").1;
        // Not enough room remains on this line: trailing text wraps below,
        // back at the left margin (math does not leave the cursor mid-line).
        assert!(last.top() >= m.bottom() - 1.0, "trailing text wraps below the formula: {last:?} vs {m:?}");
        assert!((last.left() - before.left()).abs() < 2.0, "wrapped text returns to the left margin");
        assert!(
            m.center().y > second.top() - 2.0 && m.center().y < second.bottom() + 2.0,
            "formula [{:?}] shares the text line [{:?}]",
            m,
            second
        );
        let sub = find(&t, "couple").1;
        assert!(sub.bottom() > m.top() + m.height() * 0.5, "subscript sits below the baseline");
    }

    #[test]
    fn display_math_is_centered_on_its_own_line() {
        let t = frame(360.0, |ui| {
            ui.label("We have ");
            show_latex(ui, "M_{total} = 280", 15.0, Color32::WHITE, true);
            ui.label("end.");
        });
        let before = find(&t, "We have").1;
        let after = find(&t, "end.").1;
        let m = formula_bounds(&t, &["M", "total", "=", "280"]);
        assert!(m.top() > before.bottom(), "display math sits below the preceding text");
        assert!(after.top() >= m.bottom() - 1.0, "text after display math wraps below it");
        // Centered in the 320-wide column starting at x=0.
        let center = m.center().x;
        assert!(
            (center - 160.0).abs() < 20.0,
            "display math center x={center} (bounds {m:?}), should be ~160"
        );
    }

    #[test]
    fn text_commands_keep_spaces() {
        let p = to_plain(&parse(r"\text{if } x > 0"));
        assert!(p.contains("if"), "{p}");
    }
}
