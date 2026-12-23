"""Structural grading of a strict JSON object against a trusted reference."""

import json
from decimal import Decimal, InvalidOperation


def _object(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate JSON key")
    return obj


def _invalid_constant(value):
    raise ValueError(f"invalid JSON number: {value}")


def decode(text):
    return json.loads(text, object_pairs_hook=_object, parse_constant=_invalid_constant,
                      parse_int=Decimal, parse_float=Decimal)


def _same(actual, expected):
    if type(actual) is Decimal and type(expected) in (int, float, Decimal):
        return actual == Decimal(str(expected))
    if type(actual) is not type(expected):
        return False
    if isinstance(actual, dict):
        return actual.keys() == expected.keys() and all(
            _same(value, expected[key]) for key, value in actual.items()
        )
    if isinstance(actual, list):
        return len(actual) == len(expected) and all(map(_same, actual, expected))
    return actual == expected


def grade(actual, expected):
    if not isinstance(actual, str) or type(expected) is not dict:
        return False
    try:
        return _same(decode(actual), expected)
    except (ValueError, InvalidOperation, RecursionError):
        return False
