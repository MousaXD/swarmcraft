# SwarmCraft agent guidance

These instructions apply to the entire repository.

## Mandatory local-first CI policy

- Run formatting, linting, lockfile generation, tests, integration/E2E checks
  and builds directly on the local machine first. Never use GitHub Actions
  as an agent worker, patch applicator, formatter, lockfile generator or
  temporary test harness.
- Do not create temporary, agent-specific or one-off workflows, scheduled
  workflows, cron triggers, or hosted live third-party service probes.
- Batch changes, verify locally, and push once per verified milestone or
  PR. Do not make rapid commit/push loops. If an intermediate push is
  explicitly needed, use `[skip ci]` and account for required-check rules.
- Only the lightweight main/PR metadata workflow may run automatically.
  The explicitly approved P0 hosted qualification exception below is
  operator-triggered by a repository-owner PR label, never by routine pushes.
  It must ignore docs and Markdown-only changes and cancel obsolete runs.
  Heavy E2E, certification and packaging require explicit manual dispatch.
- Use hosted runners only for necessary final PR/release verification or
  native targets unavailable locally. Never dispatch without explicit
  authorization and successful local validation of the exact commit.
  Manual Linux packaging/field-lab workflows require separately approved,
  isolated operator-owned runners; do not register the daily workstation
  or launch a runner to bypass this rule.
- Run `python3 scripts/check_workflow_policy.py` locally after any CI change.
  See `docs/CI_LOCAL_FIRST.md`. Do not push or change repository settings
  while awaiting explicit approval.

## Approved hosted P0 qualification exception (2026-12-01)

The operator explicitly authorized a permanent, narrow exception for the
same-repository `integration/sabathon-p0-20261123` PR targeting `main`.
The repository owner may apply the `p0-hosted-qualification` label to run
`.github/workflows/p0-runtime-qualification.yml` on free standard
`ubuntu-24.04` runners, without a full local-pass attestation. Run feasible
local policy, formatting and harness checks first; retain their real results.
Only the exact PR head is qualified. No fork, privileged runner, secret,
release, branch-rule mutation, automatic merge, scheduled run, live provider
probe or guard bypass is authorized. Official pinned runtime artifact
acquisition for actual disposable Minecraft tests is distinct from provider
probes; reject mismatched bytes before launching. Every incomplete scenario,
capacity skip, failed job or missing receipt blocks the aggregate. Other
workflows and native/field release gates retain their existing policy.
See `docs/P0_HOSTED_RUNTIME_QUALIFICATION.md`.

## Desktop frontend

SwarmCraft's desktop UI is a Tauri 2 application with a deliberately small frontend stack:

- `apps/desktop/src/index.html` — semantic UI structure
- `apps/desktop/src/style.css` — all visual styling
- `apps/desktop/src/app.js` — DOM behavior and Tauri command wiring
- `apps/desktop/src-tauri/` — Rust/Tauri desktop shell

Do not introduce a JavaScript framework, CSS framework, icon pack, font dependency, or build pipeline merely to restyle the UI. Prefer the existing HTML/CSS/JS stack unless the task explicitly requires an architectural change.

For work that creates, changes, reviews, or critiques desktop UI, use the project skills under `.agents/skills/` as applicable:

- `swarmcraft-ui-design` — visual language, hierarchy, density, and anti-vibe-coded rules
- `component-system` — reusable tokens and component patterns
- `desktop-app-ux` — native-feeling desktop interaction and window behavior
- `frontend-quality-gate` — accessibility, states, sizing, and implementation checks
- `visual-review` — screenshot-driven review and iteration

For meaningful frontend changes, `swarmcraft-ui-design` and `frontend-quality-gate` are expected. Use `visual-review` before declaring a visual task complete whenever the environment can render the app or static frontend.

## Product constraints

Preserve SwarmCraft's protocol and safety semantics. Visual simplification must not blur distinctions such as canonical vs. solo/conflicted state, authority vs. replica, membership vs. discovery, or compatible vs. storage-only peers.

Prefer clear, compact desktop information architecture over landing-page presentation. The primary job of the UI is to help a player understand worlds, safety, replication, and the next useful action quickly.

## Validation

When frontend files change:

1. Check the UI at the configured default window size (`980x760`) and minimum window size (`720x560`).
2. Check keyboard focus, overflow, loading/error/empty/disabled states, and long world IDs/text.
3. Keep Tauri command names and payload shapes intact unless the task explicitly changes the Rust API.
4. Run relevant repository checks. For the desktop Rust shell, use `cargo check --manifest-path apps/desktop/src-tauri/Cargo.toml` when the environment has the required toolchain/dependencies.
5. Do not claim visual completion from source inspection alone when rendering is available.
