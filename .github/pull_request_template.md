<!-- Describe the finished state, not the rounds of work that got here. Closes #<issue>.

Title: one sentence saying what virtx does once this is merged, with no issue number. Problem, Cause, Fix and Result are for a change that fixes something; drop the ones that do not apply. A change with no problem behind it, such as a new document or a refactor, has `## Changes` in place of Fix. Keep Verification and the three checkboxes. -->

## Problem

<!-- What was wrong or missing, as a user of a package or a server meets it. -->

## Cause

<!-- Where in the code it comes from, and why. Where a comment in the diff carries that reason, say so here rather than repeating it. -->

## Fix

<!-- What virtx does now, and the shape of the change: `virtx-core` first, then each package it reaches. -->

## Result

<!-- What a user sees after this, including anything that moved in a package, a README or an example. -->

## Verification

<!-- Fill in the lines below rather than summarizing them. `cargo xtask test` skips the suites that need the servers until they can be built, so say which ran: a green run with them skipped covers less than every suite. AGENTS.md lists the commands. -->

- **Rust** — `cargo xtask check`, and `cargo xtask test` or the suites the change touches, such as `cargo xtask test -p virtx-core`:
- **Python** — `uv run pytest` in `virtx-py`:
- **Node** — `npm test` in `virtx-node`:

- [ ] A test fails without this change
- [ ] A behaviour `virtx-core` gained is reachable from every package, or this PR says which package it is for
- [ ] Comments state what the code does now, not the history of the change
