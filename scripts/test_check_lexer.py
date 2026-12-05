"""Tests for check_lexer.py's comparison: cases where it must report a problem.

Run with the oracle's Python (CPython 3.14.10), from the repository root:
PYTHON -m unittest discover -s scripts -p test_check_lexer.py
"""

import unittest

from check_lexer import (
    EOF_PARSING,
    POLICY,
    compare,
    compare_exact,
    compare_expected_diff,
    compare_line_only,
    lexer_verdict,
    message,
)


def error(msg, line):
    return {"error": message((msg, line))}


class Compare(unittest.TestCase):
    def test_eof_without_brackets_translates_to_parser_wording(self):
        self.assertEqual(lexer_verdict("\\\n\\\n"), (EOF_PARSING, 2))
        self.assertEqual(lexer_verdict("x = 1 \\\n\\\n"), (EOF_PARSING, 2))
        self.assertEqual(lexer_verdict("x = (\n"), ("'(' was never closed", 1))

    def test_wrong_eof_line_is_a_problem(self):
        verdict = lexer_verdict("\\\n\\\n")
        want = {"error": message(verdict)}
        wrong_line = error(EOF_PARSING, 1)
        problems, excused = compare(verdict, None, {
            "cc": (want, wrong_line),
            "hal": (want, wrong_line),
        })
        self.assertFalse(excused)
        self.assertEqual(
            [why for why, _, _ in problems],
            ["cc: the lexer's error", "hal: the lexer's error"],
        )

    def test_a_wrong_hal_error_is_a_problem(self):
        verdict = lexer_verdict("0b2\n")
        right = {"error": message(verdict)}
        problems, excused = compare(verdict, None, {
            "cc": (right, right),
            "hal": (right, error("invented", 999)),
        })
        self.assertFalse(excused)
        self.assertEqual([why for why, _, _ in problems], ["hal: the lexer's error"])

    def test_exact_comparison_flags_wrong_line_or_message_or_single_command(self):
        want = error("f-string: invalid conversion character 'z': expected 's', 'r', or 'a'", 1)
        short_msg = error("f-string: invalid conversion character", 1)
        wrong_line = error("f-string: invalid conversion character 'z': expected 's', 'r', or 'a'", 2)
        self.assertEqual(
            [why for why, _, _ in compare_exact({"cc": (want, short_msg), "hal": (want, want), "mi": (want, want)})],
            ["cc: exact diagnostic"],
        )
        self.assertEqual(
            [why for why, _, _ in compare_exact({"cc": (want, want), "hal": (want, wrong_line), "mi": (want, want)})],
            ["hal: exact diagnostic"],
        )
        self.assertEqual(
            [why for why, _, _ in compare_exact({"cc": (want, want), "hal": (want, want), "mi": (want, short_msg)})],
            ["mi: exact diagnostic"],
        )

    def test_line_only_and_expected_diff_flag_mismatches(self):
        want = error("invalid syntax", 1)
        same_line_diff_msg = error("Expected an expression", 1)
        wrong_line = error("unindent does not match any outer indentation level", 4)
        self.assertEqual(compare_line_only({"cc": (want, same_line_diff_msg)}), [])
        self.assertEqual(
            [why for why, _, _ in compare_line_only({"cc": (want, wrong_line)})],
            ["cc: parser-error line"],
        )
        self.assertEqual(
            compare_expected_diff(
                {"cc": (want, wrong_line)},
                want["error"],
                wrong_line["error"],
            ),
            [],
        )
        self.assertEqual(
            [why for why, _, _ in compare_expected_diff(
                {"cc": (want, want)},
                want["error"],
                wrong_line["error"],
            )],
            ["cc: kept-open oxradon drift"],
        )

    def test_no_exemption_past_an_earlier_lexer_error(self):
        text = "if x:\n  x\n x\n\t\\\nx\n"
        verdict = lexer_verdict(text)
        self.assertEqual(verdict[1], 3)
        refusal = (5, error(POLICY, 5))
        right = {"error": message(verdict)}
        problems, excused = compare(verdict, refusal, {
            "cc": (right, refusal[1]),
            "hal": (right, refusal[1]),
        })
        self.assertFalse(excused)
        self.assertEqual([why for why, _, _ in problems], ["cc: the lexer's error", "hal: the lexer's error"])

    def test_the_row_is_excused_where_the_lexer_reaches_it(self):
        refusal = (2, error(POLICY, 2))
        problems, excused = compare(None, refusal, {
            "cc": ({"x": 1}, refusal[1]),
            "hal": ({"x": 1}, refusal[1]),
        })
        self.assertEqual((problems, excused), ([], True))


if __name__ == "__main__":
    unittest.main()
