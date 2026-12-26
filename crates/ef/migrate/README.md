# rust-webx-ef-migrate

Migration check/apply CLI and library for the `rust-webx-*` rust-ef adapters.

- `webx-ef-migrate check --dialect sqlite --database <url> --dir <migrations>` — report pending / drift; exit `0` when up to date, `1` when pending or drifted.
- `webx-ef-migrate apply ...` — gated by the check: refuses on drift, applies pending migrations.

`--format json` prints one machine-readable JSON object.