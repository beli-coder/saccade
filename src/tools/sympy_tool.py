#!/usr/bin/env python3
"""Saccade SymPy helper.

Reads one JSON request from stdin and writes one JSON reply to stdout:
  {"ok": true, "result": "...", "latex": "..."}  or  {"ok": false, "error": "..."}

Requests come from the Rust side, which validates expressions before spawning
this script. This script additionally runs SymPy in a bounded amount of work:
expressions and matrices are size-limited, and the caller enforces a timeout.
"""

import json
import sys

MAX_EXPR_CHARS = 2000
MAX_RESULT_CHARS = 4000
MAX_MATRIX_DIM = 12


def emit(obj):
    # One JSON reply per line (both one-shot mode and --worker mode).
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()


try:
    import sympy as sp
except Exception as exc:  # pragma: no cover - depends on local Python
    emit(
        {
            "ok": False,
            "error": "SymPy is not installed for this Python (%s). Install it with: pip install sympy"
            % exc,
        }
    )
    sys.exit(0)


class ToolFail(Exception):
    """A user-facing tool error (bad arguments, unsupported operation)."""


def fail(message):
    raise ToolFail(str(message))


def clip(text):
    text = str(text)
    if len(text) > MAX_RESULT_CHARS:
        return text[:MAX_RESULT_CHARS] + " ... (truncated)"
    return text


def result(value, extra=None):
    """Wrap a SymPy value (or Python value) as a successful result."""
    try:
        text = sp.sstr(value)
    except Exception:
        text = str(value)
    out = {"ok": True, "result": clip(text)}
    try:
        lx = sp.latex(value)
        if lx:
            out["latex"] = clip(lx)
    except Exception:
        pass
    if extra:
        out.update(extra)
    return out


def parse_expr(text):
    text = str(text).strip()
    if not text:
        raise ValueError("empty expression")
    if len(text) > MAX_EXPR_CHARS:
        raise ValueError("expression too long (max %d characters)" % MAX_EXPR_CHARS)
    # Accept the caret as exponentiation, the way humans and calculators write it.
    # (SymPy itself would read ^ as XOR, which is never what a math question means.)
    if "^" in text:
        text = text.replace("^", "**")
    return sp.sympify(text)


def parse_symbols(spec, real=False):
    if spec is None:
        names = ["x"]
    elif isinstance(spec, list):
        names = [str(v).strip() for v in spec if str(v).strip()]
    else:
        names = [v.strip() for v in str(spec).replace(",", " ").split() if v.strip()]
    if not names:
        names = ["x"]
    out = []
    for name in names:
        if not name.isidentifier():
            raise ValueError("invalid variable name: %r" % name)
        out.append(sp.Symbol(name, real=True) if real else sp.Symbol(name))
    return out


def parse_point(text):
    t = str(text).strip().lower()
    if t in ("oo", "+oo", "inf", "+inf", "infinity", "+infinity"):
        return sp.oo
    if t in ("-oo", "-inf", "-infinity"):
        return -sp.oo
    return parse_expr(text)


def to_matrix(value):
    if value is None or value == "":
        raise ValueError("matrix is required for this operation")
    matrix = value if isinstance(value, list) else sp.sympify(str(value))
    if not isinstance(matrix, sp.MatrixBase):
        if isinstance(matrix, (list, tuple)):
            matrix = sp.Matrix(matrix)
        else:
            matrix = sp.Matrix([matrix])
    if matrix.rows > MAX_MATRIX_DIM or matrix.cols > MAX_MATRIX_DIM:
        raise ValueError("matrix too large (max %dx%d)" % (MAX_MATRIX_DIM, MAX_MATRIX_DIM))
    return matrix


def do_solve(req, real):
    eqs_raw = req.get("equations")
    if not eqs_raw:
        single = req.get("expression")
        if not single:
            raise ValueError("solve needs an equation in `expression` or an `equations` list")
        eqs_raw = [single] if isinstance(single, str) else list(single)
    if isinstance(eqs_raw, str):
        eqs_raw = [eqs_raw]
    symbols = parse_symbols(req.get("variables") or req.get("variable"), real=real)
    equations = []
    for item in eqs_raw:
        s = str(item).strip()
        if "=" in s and "==" not in s and ">=" not in s and "<=" not in s and "!=" not in s:
            lhs, rhs = s.split("=", 1)
            equations.append(sp.Eq(parse_expr(lhs), parse_expr(rhs)))
        else:
            equations.append(parse_expr(s))
    solutions = sp.solve(equations, symbols, dict=True)
    if not solutions:
        return {"ok": True, "result": "No solutions found."}
    lines = []
    for entry in solutions:
        parts = []
        for sym in symbols:
            if sym in entry:
                parts.append("%s = %s" % (sym, entry[sym]))
        for key, val in entry.items():
            if key not in symbols:
                parts.append("%s = %s" % (key, val))
        lines.append(", ".join(parts))
    out = {"ok": True, "result": clip("\n".join(line for line in lines if line))}
    return out


def do_matrix(req, real):
    op = str(req.get("matrix_op") or "det").strip().lower()
    a = to_matrix(req.get("matrix"))
    b_raw = req.get("matrix_b")
    b = to_matrix(b_raw) if b_raw not in (None, "") else None
    if op in ("det", "determinant"):
        return result(a.det())
    if op in ("inverse", "inv"):
        return result(a.inv())
    if op in ("rref", "reduced_row_echelon"):
        rref, pivots = a.rref()
        return {
            "ok": True,
            "result": clip("%s\npivot columns: %s" % (rref.tolist(), list(pivots))),
        }
    if op == "rank":
        return result(a.rank())
    if op in ("eigenvals", "eigenvalues"):
        return result(a.eigenvals())
    if op in ("eigenvects", "eigenvectors"):
        return result(a.eigenvects())
    if op == "transpose":
        return result(a.T)
    if op == "trace":
        return result(a.trace())
    if op == "nullspace":
        basis = a.nullspace()
        if not basis:
            return {"ok": True, "result": "No null space (only the zero vector)."}
        text = "\n".join("v%d = %s" % (i + 1, v.T) for i, v in enumerate(basis))
        return {"ok": True, "result": clip(text)}
    if op == "rowspace":
        basis = a.rowspace()
        return {"ok": True, "result": clip("\n".join(str(v) for v in basis))}
    if op == "columnspace":
        basis = a.columnspace()
        return {"ok": True, "result": clip("\n".join(str(v.T) for v in basis))}
    if op == "charpoly":
        return result(a.charpoly().as_expr())
    if op == "adjugate":
        return result(a.adjugate())
    if op == "multiply":
        if b is None:
            raise ValueError("matrix multiply needs `matrix_b`")
        return result(a * b)
    if op in ("power", "pow"):
        exponent = int(req.get("power", 2))
        if not (-12 <= exponent <= 12):
            raise ValueError("matrix power must be between -12 and 12")
        return result(a**exponent)
    if op in ("linsolve", "linsolve_vector"):
        if b is None:
            raise ValueError("matrix_op=linsolve needs `matrix_b` (right-hand side vector or matrix)")
        return result(sp.linsolve((a, b)))
    raise ValueError("unknown matrix_op: %s" % op)


def do_substitute(req, real):
    expr = parse_expr(req.get("expression", ""))
    subs_raw = req.get("substitutions") or {}
    if not isinstance(subs_raw, dict):
        raise ValueError('`substitutions` must be an object like {"x": 2}')
    subs = {}
    for key, val in subs_raw.items():
        name = str(key).strip()
        if not name.isidentifier():
            raise ValueError("invalid variable name: %r" % name)
        subs[sp.Symbol(name)] = parse_expr(val)
    substituted = expr.subs(subs)
    if bool(req.get("numeric")):
        return result(sp.N(substituted, 15))
    return result(substituted)


def run(req):
    op = str(req.get("operation", "")).strip().lower()
    if not op:
        raise ValueError("`operation` is required")
    real = str(req.get("domain", "complex")).strip().lower() == "real"

    if op == "simplify":
        return result(sp.simplify(parse_expr(req.get("expression", ""))))
    if op == "expand":
        return result(sp.expand(parse_expr(req.get("expression", ""))))
    if op == "factor":
        return result(sp.factor(parse_expr(req.get("expression", ""))))
    if op == "apart":
        sym = parse_symbols(req.get("variable"), real=real)[0]
        return result(sp.apart(parse_expr(req.get("expression", "")), sym))
    if op == "differentiate":
        expr = parse_expr(req.get("expression", ""))
        sym = parse_symbols(req.get("variable"), real=real)[0]
        order = int(req.get("order", 1) or 1)
        if not (1 <= order <= 10):
            raise ValueError("derivative order must be between 1 and 10")
        return result(sp.diff(expr, sym, order))
    if op == "integrate":
        expr = parse_expr(req.get("expression", ""))
        sym = parse_symbols(req.get("variable"), real=real)[0]
        lower = req.get("lower")
        upper = req.get("upper")
        has_lower = lower is not None and str(lower).strip() != ""
        has_upper = upper is not None and str(upper).strip() != ""
        if has_lower != has_upper:
            raise ValueError("definite integration needs both `lower` and `upper`")
        if has_lower:
            value = sp.integrate(expr, (sym, parse_expr(lower), parse_expr(upper)))
            try:
                simplified = sp.simplify(value)
                if sp.count_ops(simplified) < sp.count_ops(value):
                    value = simplified
            except Exception:
                pass
            return result(value)
        return result(sp.integrate(expr, sym))
    if op == "limit":
        expr = parse_expr(req.get("expression", ""))
        sym = parse_symbols(req.get("variable"), real=real)[0]
        if req.get("point") is None or str(req.get("point")).strip() == "":
            raise ValueError("limit needs `point`")
        point = parse_point(req.get("point"))
        direction = str(req.get("direction", "") or "").strip()
        if direction in ("+", "-"):
            return result(sp.limit(expr, sym, point, direction))
        return result(sp.limit(expr, sym, point))
    if op == "series":
        expr = parse_expr(req.get("expression", ""))
        sym = parse_symbols(req.get("variable"), real=real)[0]
        point = parse_point(req.get("point", "0"))
        order = int(req.get("order", 6) or 6)
        if not (1 <= order <= 30):
            raise ValueError("series order must be between 1 and 30")
        return result(sp.series(expr, sym, point, order))
    if op == "solve":
        return do_solve(req, real)
    if op == "substitute" or op == "evaluate":
        return do_substitute(req, real)
    if op == "matrix":
        return do_matrix(req, real)
    raise ValueError("unknown operation: %s" % op)


def handle_raw(raw):
    try:
        req = json.loads(raw or "{}")
        if not isinstance(req, dict):
            raise ValueError("request must be a JSON object")
    except Exception as exc:
        return {"ok": False, "error": "invalid request: %s" % exc}
    try:
        return run(req)
    except ToolFail as exc:
        return {"ok": False, "error": str(exc)}
    except Exception as exc:
        return {"ok": False, "error": "%s: %s" % (type(exc).__name__, exc)}


def main():
    # --worker: long-lived loop, one JSON request per stdin line, one JSON reply
    # per stdout line, so SymPy's import cost (hundreds of ms) is paid once.
    if "--worker" in sys.argv[1:]:
        for line in sys.stdin:
            line = line.strip()
            if not line:
                continue
            if line == "__quit__":
                break
            emit(handle_raw(line))
        return
    raw = sys.stdin.read(200000)
    emit(handle_raw(raw))


if __name__ == "__main__":
    main()
