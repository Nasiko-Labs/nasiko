# Pytest parser fixtures

The two summaries retain the status lines from actual pytest 7.4.4 and 8.3.5 runs on Python 3.12.14. Both runs used `python -m pytest -rA --tb=no --color=no --continue-on-collection-errors` with local arithmetic checks, two parameter labels containing spaces, a skipped test, an expected failure, an unexpected pass and a collection error. Timing and the local checkout path were omitted.

The expected public map was produced by executing the pinned SWE-bench `parse_log_pytest` function and its skip-count helper on each summary, then projecting its statuses into the three Nasiko statuses. Both runs produced the same five entries. The public parser truncates both spaced parameter names to the same key. The native grading entry point rejects that ambiguous evidence. It also rejects collection errors and contradictory outcomes for one test key. [SWE-bench parser](https://github.com/SWE-bench/SWE-bench/blob/02e7a74ffd0b707aab73d203fe87bdc7c76afc8e/swebench/harness/log_parsers/python.py)

The native summary retains full parameter IDs, records collection errors separately, includes XPASS and keeps a failed outcome when the same test later passes. Both grading entry points compare that summary to the pinned public projection before publishing test lists. A discrepancy holds the run with a typed reason.
