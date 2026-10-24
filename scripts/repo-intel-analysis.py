#!/usr/bin/env python3
"""Repository-intelligence campaign analysis (v0.6.2).

Parses one or more persisted eval run directories under
.agentos/eval/runs/<run-id> and emits per-trial navigation + grading
evidence as json on stdout. Deterministic; reads only persisted
artifacts — never re-executes.

Usage: python3 scripts/repo-intel-analysis.py <run-id> [<run-id> ...]
"""

import json
import pathlib
import re
import sys
from collections import Counter

RUNS = pathlib.Path(".agentos/eval/runs")

# file_contains grader index -> question (shiplog manifest order)
SHIPLOG_Q = {
    "file_contains#2": "q1",
    "file_contains#3": "q2",
    "file_contains#4": "q3/q4",
    "file_contains#5": "q4",
    "file_contains#6": "q6",
    "file_contains#7": "q6",
    "file_contains#8": "q7",
}
