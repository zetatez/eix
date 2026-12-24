# Harbor adapter for eix

`EixAgent` installs the prebuilt `target/local/eix` and `target/local/eixd`
binaries into a task container, writes a provider config pointing at Harbor's
resolved model connection, and drives one session (`eix new` then `eix send`).

## Run one task

```sh
cargo build --profile local
PYTHONPATH=. harbor run \
  -d frontier-harness-eval/frontier-harness-eval@v1.1.0 \
  -a evals.harbor.eix_agent:EixAgent \
  -m openai/<model> -l 1 --jobs-dir ./jobs
```

`-m` takes Harbor's `provider/model` form; eix talks OpenAI-compatible chat
completions. Credentials come from Harbor's normal resolution: an ambient
`OPENAI_API_KEY` (or `--ae OPENAI_API_KEY=...`), and `--base-url` /
`OPENAI_BASE_URL` for a non-OpenAI endpoint.

Useful `--ak` options: `eix_bin_dir=<path>` (default `target/local`),
`eix_mode=full`, `eix_timeout_sec=3600`. Env `--ae` are forwarded to the run.

## Notes

- The uploaded binaries are dynamically linked against glibc; a musl/Alpine
  task image cannot run them. `install()` fails loudly when `eix --version`
  cannot start in the container.
- The adapter runs eix with `--mode full` and no sandbox inside the container.
- Dry-run without docker: add `--dry-run`.

## Tests

```sh
PYTHONPATH=. python3 -m unittest evals.harbor.test_eix_agent -v
```
