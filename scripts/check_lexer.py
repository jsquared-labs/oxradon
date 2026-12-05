"""Compare oxradon's port of CPython's lexer with CPython's own, on generated text
and deterministic mixed-error suites.

Usage: python scripts/check_lexer.py RADON OXRADON [COUNT] [SEED] [--record FILE]

Run it with the oracle's Python (the one radon is installed in): it calls that
interpreter's lexer directly, in the mode `ast.parse` uses
(`_tokenize.TokenizerIter(..., extra_tokens=False)`).

oxradon runs CPython's lexer, ported, before Ruff parses a file that contains
`{{` or has a tab or form feed in a line's leading blanks; on any other file it
runs it after Ruff has reported an error. Each generated text is checked twice:
as written, and with a first line `# {{`, a comment that makes the lexer run
first. For every file:

- radon analyzes it: oxradon must give the same result, for `cc` and for `hal`;
- radon reports an error: oxradon must report one, for `cc` and for `hal`;
- radon's error is the one CPython's lexer reports: oxradon's must be the same,
  message and line, for `cc` and for `hal`. (Where CPython's parser fails first
  and its error stands, oxradon has the lexer's error or Ruff's, and the wording
  is not compared in the random suite.)

In addition, a deterministic suite compares `cc`, `hal` and `mi` (JSON plus
terminal `cc`/`mi` and terminal `hal` continuation) on the
continuation-EOF and interpolated-string conversion families, controls,
displacement probes, non-ASCII names that normalize to `None`, `True` or `False`,
and kept-open expected differences. Every required family
must record a non-zero number of checks.

The one accepted difference in the random suite is the COMPATIBILITY.md row on
a tab before a backslash continuation inside indentation. The generator knows
the first line of each text that has that construct in an indentation CPython
uses. oxradon's refusal is excused only as that error on that line, from both
commands, and only where CPython's lexer reaches that line.

`--record FILE` also writes the texts with CPython's lexer verdict, for the
replay test in `src/rawtok.rs`.
"""

import io
import itertools
import json
import os
import random
import re
import sys
import tempfile
import token as tokens
import warnings
from pathlib import Path

import _tokenize

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _common import is_error, run, usage  # noqa: E402

FORCE = "# {{\n"
POLICY = "inconsistent use of tabs and spaces in indentation"
EOF_IN_BRACKETS = "unexpected EOF in multi-line statement"
EOF_PARSING = "unexpected EOF while parsing"
OPENING = {tokens.LPAR: "(", tokens.LSQB: "[", tokens.LBRACE: "{"}
CLOSING = {tokens.RPAR, tokens.RSQB, tokens.RBRACE}

OPENERS = ["if a:", "for i in b:", "while c:", "def g():", "with d:"]
PLAIN = ["x = 1", "pass", "y = x or z"]
BLANKS = [ws for n in range(9) for ws in map("".join, itertools.product(" \t", repeat=n))]
SPACES = [" " * n for n in range(9)]
CONTINUED = ["\\\n", "\\\n    ", "    \\\n", "    \\\n    ", "  \\\n  ", "\\\n\\\n  ", "\t\\\n", "\t  \\\n  ",
             "  \t\\\n\t", "\\\n\t", "       \t\\\n", " \x0c\t\\\n  ", "\x0c", "\x0c  ", "\t\x0c\t"]
NUMBERS = ["0", "1", "12", "0x1f", "0o17", "0b101", "1.5", "1e5", "1j", "1_000", "012", "00", "0_0", "1__0",
           "0x", "0o8", "0b2", "0o", "0b", "1e", "1e+", "1_", "0x_", "1.e2", ".5", "0.0j", "09.5", "0e0"]
SUFFIXES = ["", " ", "abc", "if y else 2", "and y", "or y", "else", "in y", "is y", "not in y", "for", "_", "l",
            "e", "j", "x", "é", ".real", "(", "]"]
BRACKETS = ["(", ")", "[", "]", "{", "}", "a", ",", "1", ":", "\n", "f'{", "}'", "'"]
NAMES = ["a", "é", "aé", "_é", "é1", "a\u00b7", "\u00b7a", "©", "a©", "\u0301x", "x\u0301", "a\u00a0b", "€",
         "a€", "\u1885", "a\u1885", "\u2118", "\u212e", "x\u0660", "\u0660x", "\U0001f600", "a\u200b", "\ufeffa",
         "名前", "a\u0e33", "\u309b", "a\u309b"]
PREFIXES = ["", "b", "r", "u", "f", "t", "rb", "br", "rf", "fr", "rt", "tr", "ub", "ur", "uf", "bf", "ft", "F", "Rb"]
BODIES = ["", "a", "a\\", "a\\'", "a\\\nb", "{x}", "{x", "x}", "{{", "}}", "a\nb", "\\N{BULLET}", "{x!r}", "{x=}"]
SPEC_PIECES = ["", "x", ">10", "{b}", "{b}{c}", "{b:{c}}", "{{", "}}", "{", "}", "{{x}}", "{{x or y}}", "!r", "=",
               "\\", "\\N{BULLET}", "\\{", " ", ":", "{b!r}", "{b=}", "\n", "{{{c}}}", "(", "[1"]
BAD_PREFIXES = ["0b2\n", "x = 012\n", "def f():\n\tif a:\n   return 1\n", "x = )\n", "x = (]\n", "x = 1abc\n",
                "x = 'abc\n", "if a:\n\tx = 1\n        y = 2\n", "x = a©\n", "x = 1 \\ 2\n"]
REPAIRABLE = ["x = f'{a:{b}{{x if y else z}}}'\n", "x = f'{a:{b}{{" + "(" * 300 + "1" + ")" * 300 + "}}}'\n",
              "if a:\n\tx = f'{a:{b}{{y or z}}}'\n\ty = 2\n"]

LINE_RE = re.compile(r"\(<unknown>, line (\d+)\)$")


def scan(ws):
    """CPython's two indentation columns for the blanks `ws`, and whether a
    backslash fixed them at a point where they differ."""
    col = alt = 0
    fixed = None
    i = 0
    while i < len(ws):
        ch = ws[i]
        if ch == " ":
            col, alt = col + 1, alt + 1
        elif ch == "\t":
            col, alt = (col // 8 + 1) * 8, alt + 1
        elif ch == "\x0c":
            col = alt = 0
        elif ch == "\\":
            if fixed is None and col:
                fixed = (col, col != alt)
            i += 1  # the newline
        i += 1
    if fixed:
        return fixed[0], fixed[0], fixed[1]
    return col, alt, False


BY_COLUMNS = {}
for _ws in BLANKS:
    BY_COLUMNS.setdefault(scan(_ws)[:2], []).append(_ws)


def indentation(rng, spaces_only=False):
    """A function whose lines are indented with random blanks, levels often
    respelled with the same two CPython columns. Also the first line, if any,
    where oxradon refuses the indentation (the COMPATIBILITY.md row)."""
    pool = SPACES if spaces_only else BLANKS
    cont_pool = ["\\\n", "\\\n    ", "    \\\n", "    \\\n    ", "  \\\n  ", "\\\n\\\n  "] if spaces_only else CONTINUED
    lines, stack, refused, last_line = ["def f():"], [""], None, 1
    for _ in range(rng.randint(2, 7)):
        roll = rng.random()
        if lines[-1].endswith(":") or roll < 0.3:
            sample = pool if len(pool) <= 40 else rng.sample(pool, 40)
            deeper = [ws for ws in sample
                      if scan(ws)[0] > scan(stack[-1])[0] and scan(ws)[1] > scan(stack[-1])[1]]
            ws = rng.choice(deeper) if deeper and rng.random() < 0.85 else rng.choice(pool)
            stack.append(ws)
        elif roll < 0.8:
            del stack[rng.randint(1, len(stack)):]
            choices = [stack[-1]] if spaces_only else BY_COLUMNS.get(scan(stack[-1])[:2], [stack[-1]])
            ws = rng.choice(choices)
        else:
            ws = rng.choice(pool)
        if rng.random() < 0.15:
            ws = rng.choice(cont_pool) if rng.random() < 0.5 else ws + rng.choice(cont_pool)
        # The line the statement itself is on, after any continuation lines.
        last_line += 1 + ws.count("\n")
        kind = rng.random()
        if kind < 0.08:
            body = "# comment"  # the indentation is not used
        elif kind < 0.12:
            body = ""
        else:
            body = rng.choice(OPENERS) if rng.random() < 0.4 else rng.choice(PLAIN)
            if refused is None and scan(ws)[2]:
                refused = last_line
        lines.append(ws + body)
    if lines[-1].endswith(":"):
        lines.append(stack[-1] + "         pass")
    if rng.random() < 0.1:  # the same blanks inside brackets: not used either
        lines.append("z = (\n" + rng.choice(cont_pool) + "1)")
    return "\n".join(lines) + "\n", refused


def spaces_indentation(rng):
    """Spaces-only (Ruff-first) indentation with continuations."""
    return indentation(rng, spaces_only=True)


def continuations_eof(rng):
    """Spaces-only (Ruff-first) backslash continuation chains reaching EOF."""
    prefix = rng.choice(["", "x = 1 ", "def f():\n    x = 1 ", "if a:\n", "def f():\n    pass\n"])
    count = rng.randint(1, 4)
    pieces = [rng.choice(["", "  ", "    "]) + "\\" for _ in range(count)]
    tail = "\n" if rng.random() < 0.8 else ""
    return prefix + "\n".join(pieces) + tail, None


def numbers(rng):
    return f"x = {rng.choice(NUMBERS)}{rng.choice(SUFFIXES)}\n", None


def brackets(rng):
    return "x = " + "".join(rng.choice(BRACKETS) for _ in range(rng.randint(1, 8))) + "\n", None


def names(rng):
    return f"{rng.choice(NAMES)} = {rng.choice(NAMES)}.{rng.choice(NAMES)}\n", None


def strings(rng):
    quote = rng.choice(["'", '"', "'''", '"""'])
    end = rng.choice([quote, quote, quote, "", quote[0]])
    text = f"x = {rng.choice(PREFIXES)}{quote}{rng.choice(BODIES)}{rng.choice(BODIES)}{end}"
    return text + rng.choice(["\n", "\ny = 1\n", " + 'a'\n"]), None


def format_specs(rng):
    prefix = rng.choice(["f", "f", "t", "rf", "F"])
    quote = rng.choice(["'", "'", '"', "'''"])
    spec = "".join(rng.choice(SPEC_PIECES) for _ in range(rng.randint(0, 5)))
    inner = f"{{a:{spec}}}" if rng.random() < 0.9 else f"{{a{spec}"
    return f"def f():\n    return {prefix}{quote}{inner}{quote} + (p or q)\n", None


def after_an_error(rng):
    return rng.choice(BAD_PREFIXES) + rng.choice(REPAIRABLE), None


GENERATORS = [indentation, indentation, indentation, numbers, brackets, names, strings,
              format_specs, format_specs, after_an_error]
EXTRA_GENERATORS = [continuations_eof, spaces_indentation]


def lexer_verdict(text):
    """None if CPython's parser-mode lexer accepts `text`, else the message and line
    `ast.parse` gives that error. They are the lexer's own, except at EOF: inside
    brackets the parser names the innermost open bracket and its line, and with an
    empty bracket stack it reports `unexpected EOF while parsing` on `error.lineno`."""
    brackets = []
    try:
        for kind, _, start, _, _ in _tokenize.TokenizerIter(io.StringIO(text).readline, extra_tokens=False):
            if kind in OPENING:
                brackets.append((OPENING[kind], start[0]))
            elif kind in CLOSING and brackets:
                brackets.pop()
    except SyntaxError as error:
        if error.msg == EOF_IN_BRACKETS:
            if brackets:
                bracket, line = brackets[-1]
                return f"'{bracket}' was never closed", line
            return EOF_PARSING, error.lineno
        return error.msg, error.lineno
    return None


def normalized(text):
    """Line endings as `ast.parse` and radon's file reading see them."""
    return text.replace("\r\n", "\n").replace("\r", "\n")


def message(verdict):
    return f"{verdict[0]} (<unknown>, line {verdict[1]})"


def error_line(entry):
    if not is_error(entry):
        return None
    m = LINE_RE.search(entry["error"])
    return int(m.group(1)) if m else None


def compare(verdict, refusal, results):
    """The problems in one file, and whether the COMPATIBILITY.md row excuses it.

    `verdict` is CPython's lexer verdict on the file, `refusal` the generated line and
    error where oxradon may refuse the indentation (or None), and `results` maps each
    command to radon's and oxradon's result."""
    if refusal is not None:
        line, error = refusal
        # The row, only as that error on that line from both commands, and only where
        # CPython's lexer gets that far: an earlier lexer error is the file's error.
        if results["cc"][1] == error and (verdict is None or verdict[1] >= line):
            if results["hal"][1] == error:
                return [], True
            return [("hal, where cc refuses the indentation", error, results["hal"][1])], False

    def lexer_error(want, got):
        # Where CPython reports the lexer's error, so must oxradon, to the letter.
        # Where CPython's parser failed first and its error stands, oxradon has the
        # lexer's or Ruff's, and Ruff's wording is not compared.
        if verdict and want["error"] == message(verdict) and got != want:
            return "the lexer's error"
        return None

    return compare_rejections(results, lexer_error), False


def compare_rejections(results, error_problem):
    """The problems in one file: each command must analyze it exactly as radon does, or
    reject it where radon does. `error_problem(want, got)` names what is wrong with a
    pair of errors, or returns None."""
    problems = []
    for command, (want, got) in results.items():
        if not is_error(want):
            why = "radon analyzes it" if want != got else None
        elif not is_error(got):
            why = "radon rejects it"
        else:
            why = error_problem(want, got)
        if why:
            problems.append((f"{command}: {why}", want, got))
    return problems


def compare_exact(results):
    """Compare complete outputs (including exact error message and line) across commands."""
    problems = []
    for command, (want, got) in results.items():
        if want != got:
            problems.append((f"{command}: exact diagnostic", want, got))
    return problems


def compare_line_only(results):
    """Compare rejection and reported line number only (for parser-only wording latitude)."""
    return compare_rejections(
        results,
        lambda want, got: "parser-error line" if error_line(want) != error_line(got) else None,
    )


def compare_expected_diff(results, expected_radon, expected_oxradon):
    """Verify a kept-open row still matches both recorded expectations; fail on drift."""
    problems = []
    want_entry = {"error": expected_radon}
    ox_entry = {"error": expected_oxradon}
    for command, (want, got) in results.items():
        if want != want_entry:
            problems.append((f"{command}: kept-open radon drift", want_entry, want))
        if got != ox_entry:
            problems.append((f"{command}: kept-open oxradon drift", ox_entry, got))
    return problems


def deterministic_cases():
    """The fixed cases: (family, name, bytes, mode, extra)."""
    big = "1" * 4301
    bomb = "(" * 200_000 + "1" + ")" * 200_000
    cases = []

    def add(family, name, text, mode="exact", extra=None):
        raw = text.encode("utf-8") if isinstance(text, str) else text
        cases.append((family, name, raw, mode, extra))

    # 1. Continuation-to-EOF family (plain, forced, LF/CRLF/CR, no trailing newline)
    for label, ending in (("lf", "\n"), ("crlf", "\r\n"), ("cr", "\r")):
        add("cont_eof", f"two_bs_{label}", f"\\{ending}\\{ending}")
        add("cont_eof", f"two_bs_forced_{label}", f"# {{{{{ending}\\{ending}\\{ending}")
        add("cont_eof", f"expr_two_bs_{label}", f"x = 1 \\{ending}\\{ending}")
    add("cont_eof", "two_bs_no_nl", "\\\n\\")
    add("cont_eof", "indented_two_bs", "    \\\n\\\n")
    add("cont_eof", "same_line_bracket_second_pass", "x = (a b\n")
    add("cont_eof", "outer_bracket_reads_to_inner_eof", "x = a{\n[\n")
    add("cont_eof", "outer_bracket_reads_to_fstring_eof", "x = {'}'a\nf'{\n")
    add("cont_eof", "indented_block_before_bad_unindent", "def f():\n    if a:\n  pass\n")
    add("cont_eof", "indented_block_cont_before_unindent", "def f():\n    if a:\n\\\n\\\n  pass\n")

    # 2. Reported conversion diagnostic family
    add("conv_reported", "fstr_conv_0b2", 'f"""{x!z\n0b2\n}"""\n')
    add("conv_reported", "fstr_conv_0b2_forced", '# {{\nf"""{x!z\n0b2\n}"""\n')
    add("conv_reported", "fstr_conv_same_line", 'f"""{x!z 0b2}"""\n')
    add("conv_reported", "fstr_conv_same_line_forced", '# {{\nf"""{x!z 0b2}"""\n')
    add("conv_reported", "fstr_conv_adj", 'f"""{x! z\n0b2\n}"""\n')
    add("conv_reported", "tstr_conv_0b2", 't"""{x!z\n0b2\n}"""\n')
    add("conv_reported", "fstr_conv_kelvin", 'f"""{x!\u212a\n0b2\n}"""\n')

    # 3. Further conversion diagnostics that 0.1.0 got wrong
    add("conv_fixed", "nonname_int", 'f"""{x!1\n0b2\n}"""\n')
    add("conv_fixed", "missing_colon", 'f"""{x!:\n0b2\n}"""\n')
    add("conv_fixed", "missing_rbrace", 'f"""{x!}\n0b2\n}"""\n')
    add("conv_fixed", "separate_nl", 'f"{x!z}"\nf"{0b2}"\n')
    add("conv_fixed", "separate_plus", 'f"{x!z}" + f"{0b2}"\n')
    add("conv_fixed", "then_unterm_str", 'f"""{x!z\n\'abc\n}"""\n')
    add("conv_fixed", "then_single_rb", 'f"""{x!z}\n}"""\n')
    add("conv_fixed", "then_unmatched_rp", 'f"""{x!z\n)\n}"""\n')
    add("conv_fixed", "then_eof", 'f"""{x!z\n')
    add("conv_fixed", "multichar_za", 'f"""{x!za\n0b2\n}"""\n')
    add("conv_fixed", "adj_valid_s", 'f"""{x! s\n0b2\n}"""\n')
    add("conv_fixed", "adj_newline", 'f"""{x!\nz\n0b2\n}"""\n')
    add("conv_fixed", "adj_comment", 'f"""{x! # c\nz\n0b2\n}"""\n')
    add("conv_fixed", "adj_backslash", 'f"""{x!\\\nz\n0b2\n}"""\n')
    add("conv_fixed", "hard_kw_if", 'f"""{x!if\n0b2\n}"""\n')
    add("conv_fixed", "hard_kw_none", 'f"""{x!None\n0b2\n}"""\n')
    add("conv_fixed", "starred_expr", 'f"""{*x!z\n0b2\n}"""\n')
    add("conv_fixed", "second_field", 'f"""{a}{x!z\n0b2\n}"""\n')
    add("conv_fixed", "nested_spec", 'f"""{x:{y!z}\n{0b2}}"""\n')
    add("conv_fixed", "t_in_f", 'f"""{t\'{x!z}\'\n0b2}"""\n')
    add("conv_fixed", "f_in_t", 't"""{f\'{x!z}\'\n0b2}"""\n')
    add("conv_fixed", "tab_repair_before", 'if x:\n\ty = 1\n\tf"""{x!z\n0b2\n}"""\n')
    add("conv_fixed", "brace_repair_before", 'f\'{a:{b}{{x}\'\nf"""{x!z\n0b2\n}"""\n')
    add("conv_fixed", "trailing_200k_bomb", f'f"""{{x!z\n0b2\n}}"""\ny = f\'{{a:{{b}}{{{{{bomb}}}}}}}\'\n')
    add("conv_fixed", "after_future_err", 'from __future__ import nope\nf"""{x!z\n0b2\n}"""\n')
    add("conv_fixed", "soft_kw_type_sep_0b2", 'f"""{x! type\n0b2\n}"""\n')

    # 4. Standalone conversion diagnostics
    add("conv_standalone", "plain_z", 'f"{x!z}"\n')
    add("conv_standalone", "forced_z", '# {{\nf"{x!z}"\n')
    add("conv_standalone", "missing_spec", 'f"{x!:>3}"\n')
    add("conv_standalone", "missing_close", 'f"{x!}"\n')
    for kw in ("match", "case", "type", "lazy", "_"):
        add("conv_standalone", f"soft_kw_{kw}", f'f"{{x!{kw}}}"\n')
    add("conv_standalone", "soft_kw_match_sep", 'f"{x! match}"\n')
    add("conv_standalone", "plain_then_open_paren", 'f"{x!z}"\n(\n')
    add("conv_standalone", "plain_then_two_bs", 'f"{x!z}"\n\\\n\\\n')

    # 5. Controls that already match on 0.1.0 and must continue to match
    add("conv_controls", "outside_0b2", 'f"{x!z}"\n0b2\n')
    add("conv_controls", "reversed_0b2", 'f"{0b2!z}"\n')
    add("conv_controls", "missing_name_0b2", 'f"""{x!\n0b2\n}"""\n')
    add("conv_controls", "missing_name_eof", 'f"""{x!\n')
    add("conv_controls", "valid_long_s_0b2", 'f"""{x!\u017f\n0b2\n}"""\n')
    add("conv_controls", "valid_r_0b2", 'f"""{x!r\n0b2\n}"""\n')
    add("conv_controls", "valid_long_s_ok", 'f"{x!\u017f}"\n')
    add("conv_controls", "literal_text", 'f"""x!z\n{0b2}\n"""\n')
    add("conv_controls", "spec_literal", 'f"""{x:!z\n{0b2}}"""\n')
    add("conv_controls", "not_equal", 'f"""{x != z\n0b2\n}"""\n')
    add("conv_controls", "raw_str_prefix", 'f"{x!r\'abc\n}"\n')
    add("conv_controls", "standalone_adj", 'f"{x! z}"\n')
    add("conv_controls", "standalone_int", 'f"{x!1}"\n')
    add("conv_controls", "standalone_str", 'f"{x!\'a\'}"\n')
    add("conv_controls", "standalone_if", 'f"{x!if}"\n')
    add("conv_controls", "standalone_sep_if", 'f"{x! if}"\n')
    add("conv_controls", "earlier_unindent", 'if x:\n        a\n    b\nf"""{x!z\n0b2\n}"""\n')
    add("conv_controls", "in_string_a_b_0b2", 'f"""{a b\n0b2\n}"""\n')

    # 6. Displacement probes (line-only, independent of exact parser wording)
    add("displacement", "dollar_before_dedent", "a = $\nb = 1\nif x:\n        y\n    z\n", "line_only")
    add("displacement", "qmark_before_dedent", "a = ?\nif x:\n        y\n    z\n", "line_only")
    add("displacement", "backtick_before_dedent", "a = `\nif x:\n        y\n    z\n", "line_only")
    add("displacement", "unicode_esc_before_eof", 'a = "\\u12"\n\\\n\\\n', "line_only")
    add("displacement", "missing_lbrace_before_eof", 'a = "\\Nx"\n\\\n\\\n', "line_only")
    add("displacement", "missing_rbrace_before_eof", 'a = "\\N{x"\n\\\n\\\n', "line_only")
    add("displacement", "bytes_nonascii_before_eof", 'a = b"é"\n\\\n\\\n', "line_only")
    add("displacement", "if_nocolon_plain", "if True\n    pass\n\\\n  pass\n", "line_only")
    add("displacement", "dedent_code_then_later_unindent", "def f():\n    if a:\n    x = 1\nif b:\n        y = 1\n    z = 2\n", "line_only")

    # 7. Kept-open rows (expected differences; fail on drift in either tool)
    add("kept_open", "a_b_two_bs", "a b \\\n\\\n", "expected_diff", (
        "unexpected EOF while parsing (<unknown>, line 2)",
        "Simple statements must be separated by newlines or semicolons (<unknown>, line 1)",
    ))
    add("kept_open", "closed_then_reopened_brace_eof", "x = ']])f'{\n}{\n", "expected_diff", (
        "'{' was never closed (<unknown>, line 2)",
        "Simple statements must be separated by newlines or semicolons (<unknown>, line 1)",
    ))
    add("kept_open", "bad_assign_linecont", "1 = x \\\n\\ a\n", "expected_diff", (
        "unexpected character after line continuation character (<unknown>, line 2)",
        "Invalid assignment target (<unknown>, line 1)",
    ))
    add("kept_open", "big_int_fstr_0b2", f'x = {big}\nf"{{0b2}}"\n', "expected_diff", (
        "Exceeds the limit (4300 digits) for integer string conversion: value has 4301 digits; "
        "use sys.set_int_max_str_digits() to increase the limit - Consider hexadecimal for huge "
        "integer literals to avoid decimal conversion limits. (<unknown>, line 1)",
        "invalid digit '2' in binary literal (<unknown>, line 2)",
    ))
    add("kept_open", "star_comp_fstr_0b2", '[*x for x in y]\nf"{0b2}"\n', "expected_diff", (
        "iterable unpacking cannot be used in comprehension (<unknown>, line 1)",
        "invalid digit '2' in binary literal (<unknown>, line 2)",
    ))
    add("kept_open", "indent_then_0b2", "    x = 1\n0b2\n", "expected_diff", (
        "unexpected indent (<unknown>, line 1)",
        "invalid digit '2' in binary literal (<unknown>, line 2)",
    ))
    add("kept_open", "if_nocolon_forced", "# {{\nif True\n    pass\n\\\n  pass\n", "expected_diff", (
        "expected ':' (<unknown>, line 2)",
        "unindent does not match any outer indentation level (<unknown>, line 5)",
    ))
    add("kept_open", "unexp_indent_cont", "x = 1\n\\\n\\\n  y = 2\n", "expected_diff", (
        "unexpected indent (<unknown>, line 4)",
        "Unexpected indentation (<unknown>, line 2)",
    ))
    add("kept_open", "forced_conv_then_paren", '# {{\nf"{x!z}"\n(\n', "expected_diff", (
        "f-string: invalid conversion character 'z': expected 's', 'r', or 'a' (<unknown>, line 2)",
        "'(' was never closed (<unknown>, line 3)",
    ))
    add("kept_open", "forced_conv_then_bs", '# {{\nf"{x!z}"\n\\\n\\\n', "expected_diff", (
        "f-string: invalid conversion character 'z': expected 's', 'r', or 'a' (<unknown>, line 2)",
        "unexpected EOF while parsing (<unknown>, line 4)",
    ))
    add("kept_open", "same_line_paren_eq", "x = (a = = b\n", "expected_diff", (
        "invalid syntax (<unknown>, line 1)",
        "'(' was never closed (<unknown>, line 1)",
    ))
    add("kept_open", "same_line_sq_eq", "x = [a = = b\n", "expected_diff", (
        "invalid syntax (<unknown>, line 1)",
        "'[' was never closed (<unknown>, line 1)",
    ))
    add("kept_open", "in_string_assign_then_0b2", 'f"""{1 = x!z\n0b2\n}"""\n', "expected_diff", (
        "f-string: expecting '!', or ':', or '}' (<unknown>, line 1)",
        "invalid digit '2' in binary literal (<unknown>, line 2)",
    ))
    add("kept_open", "in_string_empty_bang_0b2", 'f"""{!z\n0b2\n}"""\n', "expected_diff", (
        "f-string: valid expression required before '!' (<unknown>, line 1)",
        "invalid digit '2' in binary literal (<unknown>, line 2)",
    ))
    add("kept_open", "lazy_import_before_conv", 'lazy import x\nf"""{x!z\n0b2\n}"""\n', "expected_diff", (
        "invalid syntax (<unknown>, line 1)",
        "invalid digit '2' in binary literal (<unknown>, line 3)",
    ))
    add("kept_open", "big_int_in_conv_expr", f'f"""{{{big}!z\n0b2\n}}"""\n', "expected_diff", (
        "Exceeds the limit (4300 digits) for integer string conversion: value has 4301 digits; "
        "use sys.set_int_max_str_digits() to increase the limit - Consider hexadecimal for huge "
        "integer literals to avoid decimal conversion limits. (<unknown>, line 1)",
        "invalid digit '2' in binary literal (<unknown>, line 2)",
    ))
    add("kept_open", "star_comp_before_two_bs", "[*x for x in y]\n\\\n\\\n", "expected_diff", (
        "iterable unpacking cannot be used in comprehension (<unknown>, line 1)",
        "unexpected EOF while parsing (<unknown>, line 3)",
    ))
    add("kept_open", "outer_paren_err_inner_sq", "x = (\n    a = = b\n    [\n", "expected_diff", (
        "invalid syntax (<unknown>, line 2)",
        "'[' was never closed (<unknown>, line 3)",
    ))
    add("kept_open", "outer_paren_err_inner_fstr_0b2_l1", '(a = = 1,\nf"{0b2}"\n', "expected_diff", (
        "invalid syntax (<unknown>, line 1)",
        "invalid digit '2' in binary literal (<unknown>, line 2)",
    ))
    add("kept_open", "outer_paren_err_inner_fstr_0b2_l2", '(\na = = 1,\nf"{0b2}"\n', "expected_diff", (
        "invalid syntax (<unknown>, line 2)",
        "invalid digit '2' in binary literal (<unknown>, line 3)",
    ))
    # A missing block, then a lexer error later on the next token's line: the parser's
    # error stands (Ruff names the header's line, CPython the next token's).
    add("kept_open", "missing_block_then_unclosed", "def f():\n    if a:\nx = (\n", "expected_diff", (
        "expected an indented block after 'if' statement on line 2 (<unknown>, line 3)",
        "Expected an indented block after `if` statement (<unknown>, line 2)",
    ))
    add("kept_open", "missing_block_then_linecont", "def f():\n    if a:\nx = 1 \\ 2\n", "expected_diff", (
        "expected an indented block after 'if' statement on line 2 (<unknown>, line 3)",
        "Expected an indented block after `if` statement (<unknown>, line 2)",
    ))

    # 8. Non-ASCII names that normalize to None, True or False: CPython's parser raises
    # ValueError as it builds the name (`_PyPegen_new_identifier`), so the name's error
    # wins over anything the parser has not reached yet, and loses to a parser error
    # before it (a lexer error later in the file is then the file's error).
    none, true, false = "\uff2e\uff4f\uff4e\uff45", "\uff34\uff52\uff55\uff45", "\uff26\uff41\uff4c\uff53\uff45"
    for name, text in (
        ("bare", f"{none}\n"),
        ("bare_forced", f"# {{{{\n{none}\n"),
        ("true_in_expr", f"x = 1 if {true} else 2\n"),
        ("false_attribute", f"x.{false}\n"),
        ("double_struck_n", "\u2115one\n"),
        ("long_s", "Fal\u017fe\n"),
        ("annotation", f"class C:\n    {none}: int\n"),
        ("case_pattern", f"match x:\n    case {none}: pass\n"),
        ("parameter", f"def f({none}): pass\n"),
        ("keyword_argument", f"f({none}=1)\n"),
        ("global", f"global {none}\n"),
        ("import", f"import {none}\n"),
        ("continuation", f"x = 1 +\\\n{none}\n"),
        ("spec_field", f'f"{{x!r:{{{none}}}}}"\n'),
        ("brace_route", f'f"{{x:{{y}}{{{{}}}}}}"\n{none}\n'),
        ("conversion", f'f"{{x!{none}}}"\n'),
        ("conversion_space", f'f"{{x! {none}}}"\n'),
        ("tstr_conversion", f't"{{x!{none}}}"\n'),
        ("conversion_then_0b2", f'f"""{{x!{none}\n0b2\n}}"""\n'),
        ("unterminated_fstring", f'f"{{{none}\n'),
        ("then_parser_error", f"{none} b\n"),
        ("then_parser_error_next_line", f"{none}\na b\n"),
        ("parser_error_on_name", f"x = 1 {none}\n"),
        ("missing_comma_on_name", f"print(1 {none})\n"),
        ("then_0b2", f"{none}\n0b2\n"),
        ("then_0b2_tab", f"if x:\n\tpass\n{none}\n0b2\n"),
        ("after_0b2_tab", f"if x:\n\tpass\n0b2\n{none}\n"),
        ("after_0b2_same_line", f"x = 0b2 + {none}\n"),
        ("after_future_error", f"from __future__ import nope\n{none}\n"),
        ("then_paren_limit", f"{none}\n" + "(" * 201 + "\n"),
        ("unclosed_paren", f"x = (\n{none}\n"),
        ("unclosed_call", f"print({none} if\n"),
        ("parser_error_then_name_0b2", f"a b\n{none}\n0b2\n"),
        ("parser_error_then_name_0b2_tab", f"if x:\n\tpass\na b\n{none}\n0b2\n"),
        ("unclosed_def_then_name_0b2", f"def f(:\n    pass\n{none}\n0b2\n"),
        ("parser_error_then_name_unterminated", f'x = 1 +\n{none}\n"abc\n'),
        ("missing_block_on_name_0b2", f"if x:\n{none}\n0b2\n"),
        ("method_name_then_errors", f"class C:\n    def {none}(self): pass\nx = 1 +\n0b2\n"),
        ("control_suffix", f"{none}_ = 1\n"),
        ("control_comment_string", f'# {none}\nx = "{none}"\n'),
        ("control_spec_text", f'f"{{x:{{y}}{{{{{none}}}}}}}"\n'),
        ("control_fullwidth_if", "\uff49\uff46 = 1\n"),
    ):
        add("constant_name", name, text)
    # Ruff's wording on the same line where CPython's parser stops before the name.
    for name, text in (
        ("after_parser_error", f"a b\n{none}\n"),
        ("after_trailing_operator", f"a = 1 +\n{none}\n"),
        ("after_header_error", f"if a b:\n    {none}\n"),
        ("missing_block_on_name", f"if x:\n{none}\n"),
        ("after_missing_comma", f"x = (1 2\n     {none})\n"),
        ("after_semicolon", f"a b; {none}\n"),
        ("after_unclosed_def", f"def f(:\n    {none}\n"),
    ):
        add("constant_name", name, text, "line_only")
    # Which of the two CPython reports here depends on its error-recovery rules.
    add("kept_open", "constant_name_after_error_same_line", f"a b {none}\n", "expected_diff", (
        "identifier field can't represent 'None' constant",
        "Simple statements must be separated by newlines or semicolons (<unknown>, line 1)",
    ))
    add("kept_open", "constant_name_import_after_module", f"import a {none}\n", "expected_diff", (
        "invalid syntax (<unknown>, line 1)",
        "identifier field can't represent 'None' constant",
    ))
    return cases


def run_deterministic(radon, rs):
    """Run the deterministic suite across cc/hal/mi JSON and terminal modes."""
    cases = deterministic_cases()
    counts = {}
    problems = []
    with tempfile.TemporaryDirectory() as tmp:
        meta = {}
        for i, (family, name, raw, mode, extra) in enumerate(cases):
            filename = f"{i:03d}_{family}_{name}.py"
            Path(tmp, filename).write_bytes(raw)
            meta[filename] = (family, name, raw, mode, extra)
        cmd_outputs = {}
        for cmd in ("cc", "hal", "mi"):
            cmd_outputs[cmd] = (
                json.loads(run([radon, cmd, "-j", "."], cwd=tmp)),
                json.loads(run([rs, cmd, "-j", "."], cwd=tmp)),
            )
        for filename, (family, name, raw, mode, extra) in meta.items():
            counts[family] = counts.get(family, 0) + 1
            results = {cmd: (want.get(filename), got.get(filename)) for cmd, (want, got) in cmd_outputs.items()}
            if mode == "expected_diff":
                found = compare_expected_diff(results, *extra)
            else:
                # A mode this does not know is a mistake in the table: fail on it.
                found = {"exact": compare_exact, "line_only": compare_line_only}[mode](results)
            for why, want, got in found:
                problems.append((f"{family}/{name}", why, raw, want, got))

        # Terminal checks for cc, mi (exact match) and hal (per-file error + continuation).
        term_cases = [
            ("two_bs", b"\\\n\\\n"),
            ("two_bs_forced", b"# {{\n\\\n\\\n"),
            ("fstr_conv_0b2", b'f"""{x!z\n0b2\n}"""\n'),
            ("fstr_conv_0b2_forced", b'# {{\nf"""{x!z\n0b2\n}"""\n'),
            ("constant_name", "\uff2e\uff4f\uff4e\uff45\n".encode("utf-8")),
        ]
        valid_name = "zz_valid.py"
        Path(tmp, valid_name).write_text("def ok(a):\n    return a + 1\n", encoding="utf-8")
        for label, raw in term_cases:
            fname = f"term_{label}.py"
            Path(tmp, fname).write_bytes(raw)
            counts["cli_terminal"] = counts.get("cli_terminal", 0) + 1
            for cmd in ("cc", "mi"):
                want_out = run([radon, cmd, fname], cwd=tmp)
                got_out = run([rs, cmd, fname], cwd=tmp)
                if want_out != got_out:
                    problems.append((f"cli_terminal/{label}", f"{cmd} terminal", raw, want_out, got_out))
            # Terminal hal: oxradon prints radon's JSON error and still analyzes zz_valid.py.
            want_json = json.loads(run([radon, "hal", "-j", fname], cwd=tmp))[fname]
            got_hal = run([rs, "hal", fname, valid_name], cwd=tmp)
            expected_err_line = f"{fname}:\n    ERROR: {want_json['error']}\n"
            if not got_hal.startswith(expected_err_line) or f"{valid_name}:\n" not in got_hal:
                problems.append((
                    f"cli_terminal/{label}",
                    "hal terminal per-file + continue",
                    raw,
                    expected_err_line + f"... + {valid_name}:",
                    got_hal,
                ))
    return counts, problems


def record(cases, path):
    """The fixture for `rawtok`'s replay test: text, then CPython's lexer verdict. Texts
    oxradon refuses on its own account are left out: that is not CPython's verdict."""
    rows, seen = [], set()
    for text, refused in cases:
        text = normalized(text)
        if refused is not None or text in seen:
            continue
        seen.add(text)
        verdict = lexer_verdict(text)
        rows.append([text, list(verdict) if verdict else None])
    Path(path).write_text(json.dumps(rows, ensure_ascii=True, indent=0) + "\n", encoding="utf-8")
    print(f"recorded {len(rows)} texts in {path}")


def main():
    args = [a for a in sys.argv[1:] if a != "--record"]
    recording = sys.argv[sys.argv.index("--record") + 1] if "--record" in sys.argv else None
    if recording:
        args.remove(recording)
    if len(args) < 2:
        usage(__doc__)
    radon, rs = os.path.abspath(args[0]), os.path.abspath(args[1])
    count = int(args[2]) if len(args) > 2 else 4000
    seed = int(args[3]) if len(args) > 3 else 5
    rng = random.Random(seed)
    extra_rng = random.Random(seed + 10_000)
    warnings.simplefilter("ignore")
    cases = [rng.choice(GENERATORS)(rng) for _ in range(count)]
    # Add dedicated spaces-only indentation and continuation-EOF texts without
    # disturbing the original generator stream: a seed still gives the texts it gave.
    extra_count = max(count // 10, 200)
    cases += [extra_rng.choice(EXTRA_GENERATORS)(extra_rng) for _ in range(extra_count)]
    if recording:
        record(cases, recording)
    with tempfile.TemporaryDirectory() as tmp:
        files = {}
        for i, (text, refused) in enumerate(cases):
            newline = rng.choice(["\n", "\n", "\r\n", "\r"])
            for label, body, shift in (("plain", text, 0), ("forced", FORCE + text, 1)):
                name = f"{label}_{i:05}.py"
                Path(tmp, name).write_bytes(body.replace("\n", newline).encode("utf-8"))
                refusal = None if refused is None else (refused + shift, {"error": message((POLICY, refused + shift))})
                files[name] = (body, refusal)
        a, b = (json.loads(run([exe, "cc", "-j", "."], cwd=tmp)) for exe in (radon, rs))
        hal_a, hal_b = (json.loads(run([exe, "hal", "-j", "."], cwd=tmp)) for exe in (radon, rs))
        problems, excused, lexical, exact, gen_eof = [], 0, 0, 0, 0
        for name, (body, refusal) in files.items():
            want, got = a.get(name), b.get(name)
            verdict = lexer_verdict(normalized(body))
            found, was_excused = compare(verdict, refusal, {"cc": (want, got), "hal": (hal_a.get(name), hal_b.get(name))})
            problems += [(name, why, body, w, g) for why, w, g in found]
            excused += was_excused
            if verdict and not was_excused and is_error(want) and is_error(got):
                lexical += 1
                exact += got["error"] == want["error"]
                if verdict[0] == EOF_PARSING and want["error"] == message(verdict):
                    gen_eof += 1
        valid = sum(not is_error(v) for v in a.values())

    det_counts, det_problems = run_deterministic(radon, rs)
    det_counts["generated_eof"] = gen_eof
    required = ("generated_eof", "cont_eof", "conv_reported", "conv_fixed", "conv_standalone",
                "conv_controls", "displacement", "kept_open", "constant_name", "cli_terminal")
    for fam in required:
        if det_counts.get(fam, 0) == 0:
            det_problems.append((fam, "zero comparisons in required family", b"", ">= 1", 0))

    all_problems = problems + det_problems
    print(f"{len(files)} generated files from {count} texts: radon analyzes {valid}; {lexical} fail in CPython's lexer "
          f"({exact} of them with radon's exact error, {gen_eof} continuation-EOF); {excused} excused by the "
          f"COMPATIBILITY.md row")
    summary = ", ".join(f"{fam}={det_counts.get(fam, 0)}" for fam in required)
    print(f"families: {summary}; {len(all_problems)} problems")
    for kind in sorted({why for _, why, _, _, _ in all_problems}):
        print(f"  {sum(why == kind for _, why, _, _, _ in all_problems):6} {kind}")
    for name, why, body, want, got in all_problems[:20]:
        print(f"--- {name} ({why})\n    text:    {body!r}\n    radon:   {want}\n    oxradon: {got}")
    sys.exit(1 if all_problems else 0)


if __name__ == "__main__":
    main()
