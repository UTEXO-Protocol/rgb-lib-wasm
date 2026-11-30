# Workflows

## ci.yml — Lint, Check & Test

Runs formatting, clippy, cargo check, docs, native tests, wasm-pack tests, and integration tests.

- **Trigger**: push/PR to `dev` / `stage` / `master`
- **What it does**: fmt → clippy → check → doc → native tests → type check → wasm tests → integration tests (Docker)
- **Type check**: builds the binding and fails if a parameter or result in the `.d.ts` is `any`
- **Integration tests**: parallel jobs, one per test group, each with its own regtest stack. The check `Integration tests (Firefox + regtest)` reports their combined result. They are skipped on a pull request that touches only `*.md` files or `LICENSE`; a push always runs them
- **Regtest images**: the images that compose builds are cached, keyed on the files under `tests/` that define them. esplora is pinned by digest in `tests/esplora/Dockerfile.notor`

## release.yml — Production Release

Builds WASM package and publishes to npm as `@utexo/rgb-lib-wasm`.

- **Trigger**: manual (`workflow_dispatch`)
- **Input**: `version` (e.g. `0.3.0-beta.4`)
- **What it does**: checks → `wasm-pack build --locked` → set version → GitHub Release and tag → `npm publish --provenance`
- **Checks**: runs from `master` only, the tag must be new, and CI must have passed on the commit
- **npm tag**: `latest` (default)

## release-dev.yml — Dev Release

Same as production, with a custom suffix for testing.

- **Trigger**: manual (`workflow_dispatch`)
- **Inputs**: `version` (e.g. `0.3.0-beta.4`) + `suffix` (e.g. `test1`)
- **Published version**: `0.3.0-beta.4.test1`
- **npm tag**: `dev` (not `latest`)
- **Checks**: any branch; the tag must be new, and CI must have passed on the commit

### Example

Run from `dev` with version `0.3.0-beta.4` and suffix `wasm-idb`:

```bash
npm install @utexo/rgb-lib-wasm@0.3.0-beta.4.wasm.idb
```

## Required secrets

- `NPM_TOKEN` — npm access token for publishing `@utexo/rgb-lib-wasm`
