"""Small, deterministic synthetic tasks for checking the independent grader."""

import random


def cases(seed=1217):
    """Return four synthetic tasks with exact, precomputed structural answers.

    These fixtures test task/grader plumbing only; they are not route measurements.
    """
    tasks = [
        {
            "id": "search-cedar",
            "category": "search",
            "prompt": (
                "Synthetic search index: amber=4, birch=6, cedar=9. "
                'Return exactly JSON schema {"winner":"string","score":"integer"}; winner is the label with the maximum score.'
            ),
            "expected": {"winner": "cedar", "score": 9},
        },
        {
            "id": "debug-inclusive-bound",
            "category": "debugging",
            "prompt": (
                "Buggy code: total = 0; for n in range(2, 5): total += n. "
                "The loop must include 2, 3, 4, and 5, so identify the missing inclusive upper bound. "
                'Return exactly JSON schema {"bug":"string","result":"integer"}; set bug to range-stop-exclusive and result to the corrected sum.'
            ),
            "expected": {"bug": "range-stop-exclusive", "result": 14},
        },
        {
            "id": "extract-three-rows",
            "category": "extraction",
            "prompt": (
                "Synthetic records: (A,3), (B,5), (C,9). "
                'Return exactly JSON schema {"rows":"integer","total":"integer"}; total is the sum of values.'
            ),
            "expected": {"rows": 3, "total": 17},
        },
        {
            "id": "tools-lookup-then-sum",
            "category": "tools",
            "prompt": (
                "With synthetic stub tools only: call lookup('left') -> 8, then "
                "lookup('right') -> 9, then sum(8,9). "
                'Return exactly JSON schema {"calls":"array<object>","total":"integer"}. Each call object is either {"tool":"lookup","argument":"string"} or {"tool":"sum","arguments":["integer","integer"]}; include both lookups in order, then sum. Do not call real tools.'
            ),
            "expected": {"calls": [
                {"tool": "lookup", "argument": "left"},
                {"tool": "lookup", "argument": "right"},
                {"tool": "sum", "arguments": [8, 9]},
            ], "total": 17},
        },
    ]
    random.Random(seed).shuffle(tasks)
    return tasks
