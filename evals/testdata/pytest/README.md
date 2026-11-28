# pytest fixtures

Real output of pytest 8.3.4 on Python 3.12 (`python:3.12-slim`), read by
`evals/src/testlog.rs` and `evals/src/gate.rs` tests. Do not edit them by hand; regenerate them.

| File | What |
|---|---|
| `run1.rA.txt`, `run1.junit.xml` | The project below, run as the eval's test command runs it |
| `run2.rA.txt`, `run2.junit.xml` | The same with `FLAKE=1`, which fails `test_flaky` only |

The project covers every outcome: pass, fail, setup error, a module that fails to import
(collection error), parametrized ids with spaces, ` - ` and brackets, a class, skip, xfail, xpass,
a module outside any package, and a test that flips between runs.

```
pkg/__init__.py        def answer(): return 42
tests/__init__.py      (empty)
tests/test_broken.py   from pkg import does_not_exist   (+ def test_never)
test_top.py            def test_top(): assert True
tests/test_core.py     test_pass, test_fail, test_error (fixture raises), test_param["a b",
                       "x - y", "[1]", 3], TestGroup.test_method, test_skipped (skip),
                       test_xfail (xfail, fails), test_xpass (xfail, passes),
                       test_flaky (fails when FLAKE=1)
```

Regenerate from that project's folder with:

```sh
F='-rA --tb=no -p no:cacheprovider -p no:randomly -p no:rerunfailures
   --continue-on-collection-errors --maxfail=1000000 -o junit_family=xunit1'
python -m pytest $F --junitxml=run1.junit.xml > run1.rA.txt
FLAKE=1 python -m pytest $F --junitxml=run2.junit.xml > run2.rA.txt
```
