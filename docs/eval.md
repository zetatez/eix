# Evaluation entry point

The agent eval has four tiers. Pick the cheapest one that answers the question:

| tier | command | network | what it checks |
| --- | --- | --- | --- |
| selftest | `make eval-selftest` | none | `test_score.py`, `test_tasks.py`, `test_verify_references.py`, `verify_references.py` |
| offline | `make eval-offline` | none | `evals/agent/offline_eval.py` if present, otherwise skipped with a notice |
| real | `RUN_EVAL=1 make eval` or `make eval-real` | provider | `evals/agent/run_eval.py` against the built `eix`/`eixd` |
| compare | `python3 evals/agent/compare.py before.json after.json` | none | regressions and noise between two reports |

`make eval` runs selftest, then offline, then real only with `RUN_EVAL=1`, then
`eix doctor`. `EVAL_TASKS=a,b` narrows the real run and the reference-solution
check. `make eval-verify` runs only the reference-solution check.

Outputs go to `evals/agent/reports/` (`<output>.json` and `.md`, ignored by git);
fold a finished arm into `HISTORY.md` instead of committing raw reports.

Environment: `python3` (stdlib only), `cargo` for the offline template/hidden
tests, provider credentials in `~/.config/eix/config.toml` for the real tier,
and `uv` only if a script needs it. `eix doctor` is skipped when `eix` is not on
`PATH`.

See [`evals/agent/README.md`](../evals/agent/README.md) for the task layout,
score axes and flags, and [`evals/agent/METHOD.md`](../evals/agent/METHOD.md)
for tiers, the dev/holdout split and the evidence thresholds. This page does
not repeat them.

## Reference solutions

A reference solution lives at `evals/agent/tasks/<task>/solution/`:

- `solution/apply.sh` (or a `patch` file) is the solution. `apply.sh` is run
  from the copied `template/` root and must rewrite or patch the work tree so
  the hidden tests pass; it must be executable.
- `verify_references.py` copies `template/` to a temporary directory, runs the
  visible `verify` command, expects it to fail, applies the solution, copies
  `hidden/` in, and runs the hidden tests with `cargo test --offline`.
- Tasks without `solution/` are reported as `uncovered` and do not fail the
  check. Exit code is 0 only when every covered task fails before the solution
  and passes after it.

Run it with:

```sh
python3 evals/agent/verify_references.py --tasks fix_pagination,instruction_no_unsafe,math_gcd_lcm
python3 evals/agent/verify_references.py --limit 3
```

The output ends with `coverage: C/T (uncovered U)`, where `C` is the number of
tasks with a solution and `T` is every task in the suite.
