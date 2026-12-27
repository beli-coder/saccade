//! Exact linear algebra over rationals for the `math` tool: matrices, det,
//! inverse, RREF, rank, transpose, trace, multiply, power and linear solves.
//! Pure Rust; no Python and no floating point, so results are exact.

use std::str::FromStr;

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::{One, Signed, Zero};

pub type Rat = BigRational;

#[derive(Clone, Debug, PartialEq)]
pub struct Mat {
    pub rows: usize,
    pub cols: usize,
    pub cells: Vec<Vec<Rat>>,
}

impl Mat {
    pub fn new(cells: Vec<Vec<Rat>>) -> Result<Self, String> {
        let rows = cells.len();
        if rows == 0 {
            return Err("empty matrix".into());
        }
        let cols = cells[0].len();
        if cols == 0 || cells.iter().any(|r| r.len() != cols) {
            return Err("matrix rows must all have the same length".into());
        }
        if rows > 12 || cols > 12 {
            return Err("matrix is too large (max 12×12)".into());
        }
        Ok(Self { rows, cols, cells })
    }

    fn identity(n: usize) -> Self {
        let mut cells = vec![vec![Rat::zero(); n]; n];
        for (i, row) in cells.iter_mut().enumerate() {
            row[i] = Rat::one();
        }
        Self { rows: n, cols: n, cells }
    }

    pub fn transpose(&self) -> Self {
        let mut cells = vec![vec![Rat::zero(); self.rows]; self.cols];
        for i in 0..self.rows {
            for j in 0..self.cols {
                cells[j][i] = self.cells[i][j].clone();
            }
        }
        Self { rows: self.cols, cols: self.rows, cells }
    }

    pub fn is_square(&self) -> bool {
        self.rows == self.cols
    }

    /// Row echelon / reduced row echelon form. Returns (rref, pivot columns).
    pub fn rref(&self) -> (Self, Vec<usize>) {
        let mut a = self.cells.clone();
        let (m, n) = (self.rows, self.cols);
        let mut pivots = Vec::new();
        let mut row = 0;
        for col in 0..n {
            if row >= m {
                break;
            }
            let Some(pivot) = (row..m).find(|&r| !a[r][col].is_zero()) else {
                continue;
            };
            a.swap(row, pivot);
            let inv = a[row][col].clone();
            for c in 0..n {
                a[row][c] = &a[row][c] / &inv;
            }
            for r in 0..m {
                if r != row && !a[r][col].is_zero() {
                    let factor = a[r][col].clone();
                    for c in 0..n {
                        let sub = &factor * &a[row][c];
                        a[r][c] = &a[r][c] - &sub;
                    }
                }
            }
            pivots.push(col);
            row += 1;
        }
        (Self { rows: m, cols: n, cells: a }, pivots)
    }

    pub fn rank(&self) -> usize {
        self.rref().1.len()
    }

    pub fn det(&self) -> Result<Rat, String> {
        if !self.is_square() {
            return Err("determinant needs a square matrix".into());
        }
        let n = self.rows;
        let mut a = self.cells.clone();
        let mut sign = 1i64;
        let mut det = Rat::one();
        for col in 0..n {
            let Some(pivot) = (col..n).find(|&r| !a[r][col].is_zero()) else {
                return Ok(Rat::zero());
            };
            if pivot != col {
                a.swap(col, pivot);
                sign = -sign;
            }
            let p = a[col][col].clone();
            det = &det * &p;
            for r in (col + 1)..n {
                if a[r][col].is_zero() {
                    continue;
                }
                let factor = &a[r][col] / &p;
                for c in col..n {
                    let sub = &factor * &a[col][c];
                    a[r][c] = &a[r][c] - &sub;
                }
            }
        }
        Ok(if sign < 0 { -det } else { det })
    }

    pub fn inverse(&self) -> Result<Self, String> {
        if !self.is_square() {
            return Err("inverse needs a square matrix".into());
        }
        let n = self.rows;
        let mut aug = vec![vec![Rat::zero(); 2 * n]; n];
        for i in 0..n {
            for j in 0..n {
                aug[i][j] = self.cells[i][j].clone();
            }
            aug[i][n + i] = Rat::one();
        }
        for col in 0..n {
            let Some(pivot) = (col..n).find(|&r| !aug[r][col].is_zero()) else {
                return Err("matrix is singular (determinant 0), so it has no inverse".into());
            };
            aug.swap(col, pivot);
            let p = aug[col][col].clone();
            for c in 0..2 * n {
                aug[col][c] = &aug[col][c] / &p;
            }
            for r in 0..n {
                if r == col || aug[r][col].is_zero() {
                    continue;
                }
                let factor = aug[r][col].clone();
                for c in 0..2 * n {
                    let sub = &factor * &aug[col][c];
                    aug[r][c] = &aug[r][c] - &sub;
                }
            }
        }
        let cells: Vec<Vec<Rat>> = (0..n).map(|i| aug[i][n..2 * n].to_vec()).collect();
        Self::new(cells)
    }

    pub fn trace(&self) -> Result<Rat, String> {
        if !self.is_square() {
            return Err("trace needs a square matrix".into());
        }
        let mut t = Rat::zero();
        for i in 0..self.rows {
            t += &self.cells[i][i];
        }
        Ok(t)
    }

    pub fn mul(&self, other: &Self) -> Result<Self, String> {
        if self.cols != other.rows {
            return Err(format!(
                "cannot multiply a {}×{} matrix by a {}×{} matrix",
                self.rows, self.cols, other.rows, other.cols
            ));
        }
        let mut cells = vec![vec![Rat::zero(); other.cols]; self.rows];
        for i in 0..self.rows {
            for j in 0..other.cols {
                let mut sum = Rat::zero();
                for k in 0..self.cols {
                    sum += &self.cells[i][k] * &other.cells[k][j];
                }
                cells[i][j] = sum;
            }
        }
        Self::new(cells)
    }

    pub fn pow(&self, n: i64) -> Result<Self, String> {
        if !self.is_square() {
            return Err("matrix power needs a square matrix".into());
        }
        if n.unsigned_abs() > 32 {
            return Err("matrix exponent too large (max 32)".into());
        }
        let mut base = if n < 0 { self.inverse()? } else { self.clone() };
        let mut acc = Self::identity(self.rows);
        let mut k = n.unsigned_abs();
        while k > 0 {
            if k & 1 == 1 {
                acc = acc.mul(&base)?;
            }
            k >>= 1;
            if k > 0 {
                base = base.mul(&base)?;
            }
        }
        Ok(acc)
    }

    /// Solve `A x = b` for a column vector `b` (or `None` for the RREF of A).
    pub fn linsolve(&self, b: &[Rat]) -> Result<String, String> {
        if b.len() != self.rows {
            return Err(format!(
                "right-hand side has {} entries but the matrix has {} rows",
                b.len(),
                self.rows
            ));
        }
        let n = self.cols;
        let mut cells = self.cells.clone();
        for (i, row) in cells.iter_mut().enumerate() {
            row.push(b[i].clone());
        }
        let aug = Self::new(cells)?;
        let (rref, pivots) = aug.rref();
        if let Some(&p) = pivots.last() {
            if p == n {
                return Err("system is inconsistent (no solution)".into());
            }
        }
        let mut parts = Vec::new();
        for &c in &pivots {
            if c >= n {
                continue;
            }
            let name = var_name(c);
            let rhs = render_row(&rref.cells[c][n..n + 1]);
            // Free variables in this row.
            let mut expr = rhs;
            for f in 0..n {
                if f == c || pivots.contains(&f) {
                    continue;
                }
                let coeff = &rref.cells[c][f];
                if coeff.is_zero() {
                    continue;
                }
                let sign = if coeff.is_negative() { "-" } else { "+" };
                let mag = coeff.abs();
                let term = if mag.is_one() {
                    var_name(f)
                } else {
                    format!("{}*{}", super::calc::format_frac(&mag), var_name(f))
                };
                expr = format!("{expr} {sign} {term}");
            }
            parts.push(format!("{name} = {expr}"));
        }
        if parts.is_empty() {
            return Ok("only the zero solution (all variables are free)".into());
        }
        let free: Vec<String> = (0..n)
            .filter(|c| !pivots.contains(c))
            .map(var_name)
            .collect();
        let mut out = parts.join("; ");
        if !free.is_empty() {
            out.push_str(&format!(" (free: {})", free.join(", ")));
        }
        Ok(out)
    }
}

fn var_name(i: usize) -> String {
    // x, y, z, then x4, x5, ...
    const NAMES: [&str; 3] = ["x", "y", "z"];
    match NAMES.get(i) {
        Some(n) => n.to_string(),
        None => format!("x{}", i + 1),
    }
}

fn render_row(row: &[Rat]) -> String {
    row.iter()
        .map(super::calc::format_frac)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parse `[[1, 2], [3, 4]]` or `[1, 2, 3]` (one row / vector).
pub fn parse_matrix(text: &str) -> Result<Mat, String> {
    let t = text.trim();
    if !t.starts_with('[') || !t.ends_with(']') {
        return Err("matrix must be written as [[a, b], [c, d]]".into());
    }
    let inner = &t[1..t.len() - 1];
    let rows: Vec<&str> = split_top_level(inner);
    let mut cells = Vec::new();
    for row in rows {
        let row = row.trim();
        if row.is_empty() {
            continue;
        }
        if row.starts_with('[') {
            if !row.ends_with(']') {
                return Err("malformed matrix row".into());
            }
            let inner = &row[1..row.len() - 1];
            let mut vals = Vec::new();
            for cell in inner.split(',') {
                vals.push(parse_rat(cell)?);
            }
            cells.push(vals);
        } else {
            // Flat list: a vector (single row).
            let mut vals = Vec::new();
            for cell in row.split(',') {
                vals.push(parse_rat(cell)?);
            }
            cells.push(vals);
        }
    }
    Mat::new(cells)
}

/// Parse a flat vector `[1, 2, 3]` or `[[1],[2],[3]]`.
pub fn parse_vector(text: &str) -> Result<Vec<Rat>, String> {
    let t = text.trim();
    if !t.starts_with('[') || !t.ends_with(']') {
        return Err("vector must be written as [a, b, c]".into());
    }
    let inner = &t[1..t.len() - 1];
    if inner.trim().starts_with('[') {
        let m = parse_matrix(text)?;
        if m.cols != 1 {
            return Err("expected a column vector".into());
        }
        return Ok(m.cells.into_iter().map(|r| r[0].clone()).collect());
    }
    let mut out = Vec::new();
    for cell in inner.split(',') {
        if !cell.trim().is_empty() {
            out.push(parse_rat(cell)?);
        }
    }
    if out.is_empty() {
        return Err("empty vector".into());
    }
    Ok(out)
}

/// Split on commas that are not inside brackets.
fn split_top_level(inner: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, c) in inner.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&inner[start..]);
    out
}

/// Exact rational from an integer, decimal or fraction string.
pub fn parse_rat(text: &str) -> Result<Rat, String> {
    let t = text.trim();
    if t.is_empty() {
        return Err("empty number".into());
    }
    if let Some((a, b)) = t.split_once('/') {
        let a = parse_rat(a)?;
        let b = parse_rat(b)?;
        if b.is_zero() {
            return Err("division by zero in fraction".into());
        }
        return Ok(a / b);
    }
    if t.contains('.') || t.contains('e') || t.contains('E') {
        return super::calc::rational_from_decimal(t);
    }
    let n = BigInt::from_str(t).map_err(|_| format!("invalid number `{t}`"))?;
    Ok(Rat::from_integer(n))
}

/// Render a matrix as `[[a, b], [c, d]]`.
pub fn render_matrix(m: &Mat) -> String {
    let rows: Vec<String> = m
        .cells
        .iter()
        .map(|r| format!("[{}]", r.iter().map(super::calc::format_frac).collect::<Vec<_>>().join(", ")))
        .collect();
    format!("[{}]", rows.join(", "))
}

/// Entry point for `math` with `operation = "matrix"`.
pub fn execute_tool(args: &serde_json::Value) -> Result<String, String> {
    let text = args
        .get("matrix")
        .and_then(|v| v.as_str())
        .ok_or("missing `matrix`")?;
    let op = args
        .get("matrix_op")
        .and_then(|v| v.as_str())
        .unwrap_or("rref");
    let a = parse_matrix(text)?;
    match op {
        "det" => Ok(format!("det({}) = {}", render_matrix(&a), crate::tools::calc::format_frac(&a.det()?))),
        "inverse" => Ok(format!("inverse = {}", render_matrix(&a.inverse()?))),
        "rref" => Ok(format!("rref = {}", render_matrix(&a.rref().0))),
        "rank" => Ok(format!("rank = {}", a.rank())),
        "transpose" => Ok(format!("transpose = {}", render_matrix(&a.transpose()))),
        "trace" => Ok(format!("trace = {}", crate::tools::calc::format_frac(&a.trace()?))),
        "multiply" => {
            let btext = args.get("matrix_b").and_then(|v| v.as_str()).ok_or("missing `matrix_b`")?;
            let b = parse_matrix(btext)?;
            Ok(format!("product = {}", render_matrix(&a.mul(&b)?)))
        }
        "power" => {
            let n = args.get("power").and_then(|v| v.as_i64()).unwrap_or(2);
            Ok(format!("power = {}", render_matrix(&a.pow(n)?)))
        }
        "linsolve" => {
            let btext = args.get("matrix_b").and_then(|v| v.as_str()).ok_or("missing `matrix_b` vector")?;
            let b = parse_vector(btext)?;
            Ok(a.linsolve(&b)?)
        }
        other => Err(format!("unknown matrix_op `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(s: &str) -> Mat {
        parse_matrix(s).unwrap()
    }

    #[test]
    fn determinant_inverse_rref() {
        let a = m("[[1, 2], [3, 4]]");
        assert_eq!(super::super::calc::format_frac(&a.det().unwrap()), "-2");
        let inv = a.inverse().unwrap();
        assert_eq!(render_matrix(&inv), "[[-2, 1], [3/2, -1/2]]");
        let prod = a.mul(&inv).unwrap();
        assert_eq!(render_matrix(&prod), "[[1, 0], [0, 1]]");
        let (rref, piv) = m("[[1, 2], [3, 4]]").rref();
        assert_eq!(piv, vec![0, 1]);
        assert_eq!(render_matrix(&rref), "[[1, 0], [0, 1]]");
    }

    #[test]
    fn singular_and_rank() {
        assert!(m("[[1, 2], [2, 4]]").inverse().is_err());
        assert_eq!(m("[[1, 2], [2, 4]]").det().unwrap(), Rat::zero());
        assert_eq!(m("[[1, 2, 3], [4, 5, 6], [7, 8, 9]]").rank(), 2);
        assert_eq!(render_matrix(&m("[[1,2],[3,4]]").transpose()), "[[1, 3], [2, 4]]");
        assert_eq!(m("[[1,2],[3,4]]").trace().unwrap(), Rat::from_integer(5.into()));
    }

    #[test]
    fn multiply_and_power() {
        assert_eq!(render_matrix(&m("[[1,2],[3,4]]").mul(&m("[[5,6],[7,8]]")).unwrap()), "[[19, 22], [43, 50]]");
        assert_eq!(render_matrix(&m("[[1,1],[1,0]]").pow(5).unwrap()), "[[8, 5], [5, 3]]");
    }

    #[test]
    fn linear_solves() {
        let a = m("[[2, 1], [1, -1]]");
        let x = a.linsolve(&[parse_rat("5").unwrap(), parse_rat("1").unwrap()]).unwrap();
        assert_eq!(x, "x = 2; y = 1");
        assert!(m("[[1, 1], [2, 2]]").linsolve(&[parse_rat("1").unwrap(), parse_rat("3").unwrap()]).is_err());
        // Underdetermined: one pivot, one free variable.
        let x = m("[[1, 1, 1]]").linsolve(&[parse_rat("3").unwrap()]).unwrap();
        assert!(x.contains("free"), "{x}");
    }

    #[test]
    fn parse_errors() {
        assert!(parse_matrix("[[1, 2], [3]]").is_err());
        assert!(parse_matrix("[1, x]").is_err());
        assert!(parse_matrix("1,2,3").is_err());
    }
}
