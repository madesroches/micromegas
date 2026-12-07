# Notebook Run Time Range Plan

**GitHub Issue**: https://github.com/madesroches/micromegas/issues/1848

## Overview

A notebook run executes its cells one after another, and today each cell resolves the notebook's
relative time range (`now-7d … now`) on its own, so cells of a single run query slightly different
windows and their `$from`/`$to` macros disagree. Resolve the global time range once at the start of
`executeFromCell` and hand the same absolute range to every cell of that run, the way
`runAdminMode` is already fixed for the run.

## Current State

`analytics-web-app/src/lib/screen-renderers/useCellExecution.ts`:

- `runCell(cellIndex, runAdminMode = adminModeRef.current)` resolves the global range inside the
  cell, after marking it loading:
  `const globalTimeRange = getTimeRangeForApi(rawTimeRange.from, rawTimeRange.to)`.
  That range is then passed to `resolveQueryTimeRange` (per-cell `timeRange` override, falling back
  to the global range), whose result feeds both the server query `begin`/`end`/`params` and
  `context.timeRange` (`$from`/`$to` substitution).
- `executeCell(cellIndex)` calls `runCell(cellIndex)` directly.
- `executeFromCell(startIndex)` captures `runAdminMode` once, then loops
  `await runCell(i, runAdminMode)`. Every iteration re-resolves `now`.
- `rawTimeRange` is in `runCell`'s `useCallback` deps.

`getTimeRangeForApi` (`src/lib/time-range.ts:175`) parses relative strings against `new Date()`.

## Design

Replace `runCell`'s defaulted `runAdminMode` parameter with a required per-run options object, so
both callers must state what they fix for the run:

```ts
interface RunOptions {
  adminMode: boolean
  globalTimeRange: { begin: string; end: string }
}
const runCell = useCallback(async (cellIndex: number, run: RunOptions) => { ... })
```

- `runCell` drops its own `getTimeRangeForApi` call and uses `run.globalTimeRange` as the
  fallback passed to `resolveQueryTimeRange`; `run.adminMode` replaces `runAdminMode` in the
  query calls. `rawTimeRange` leaves `runCell`'s deps.
- `executeCell` builds a fresh run:
  `{ adminMode: adminModeRef.current, globalTimeRange: getTimeRangeForApi(rawTimeRange.from, rawTimeRange.to) }`
  and adds `rawTimeRange` to its deps.
- `executeFromCell` builds the options once at the top, next to the existing `runAdminMode`
  capture (which it replaces), and passes the same object to every `runCell(i, run)` in the loop;
  `rawTimeRange` joins its deps. Each new invocation resolves a fresh `now`, so refresh, time-range
  change, selection-driven re-runs (`updateCellSelection` → `executeFromCell(idx + 1)`) and
  auto-run all pick up new data.
- Per-cell `timeRange` overrides are untouched: `resolveQueryTimeRange` still resolves them per
  cell; only the global range they fall back to (and that `$from`/`$to` inside an override
  expression substitutes) is shared.

The run-fixed comment on `runAdminMode` is broadened to cover both fields.

## Implementation Steps

1. `useCellExecution.ts`: add the `RunOptions` type, change `runCell`'s signature, remove the
   in-cell `getTimeRangeForApi` call, update the two call sites and the three `useCallback` dep
   lists as above. Update the `rawTimeRange` param doc comment ("resolved once per run"). Delete
   the "Resolve relative time range to absolute times fresh at execution time" comment (~line 252)
   together with the removed call, and reword the try-block comment (~268-271) that says it
   "Shadows `globalTimeRange` under the original `timeRange` name" to refer to
   `run.globalTimeRange`.
2. `__tests__/useCellExecution.test.ts`: add the tests below.
3. `mkdocs/docs/web-app/notebooks/execution.md` (Relative vs. Absolute): say the notebook's global
   relative range is resolved once per run and shared by every cell that doesn't override it;
   per-cell relative overrides resolve when each cell runs.
4. `CHANGELOG.md`: add a `* **Notebooks:** ... (#1848)` line under `## Unreleased`.

## Files to Modify

- `analytics-web-app/src/lib/screen-renderers/useCellExecution.ts`
- `analytics-web-app/src/lib/screen-renderers/__tests__/useCellExecution.test.ts`
- `mkdocs/docs/web-app/notebooks/execution.md`
- `CHANGELOG.md`

## Trade-offs

- **Required options object vs. another optional parameter.** An optional `globalTimeRange?`
  defaulting to a fresh resolve would be smaller, but a silently defaulted value is exactly how a
  future caller would reintroduce per-cell drift; a required argument makes the compiler enumerate
  callers.
- **Resolve in `executeFromCell` vs. lifting to the renderer.** Lifting the resolved range into
  `NotebookRenderer` state would also fix the display of `$from`/`$to` elsewhere, but changes far
  more surface than the issue asks for; the run is the unit the issue defines.

## Documentation

- `mkdocs/docs/web-app/notebooks/execution.md` — the Relative vs. Absolute bullet.

## Testing Strategy

Unit tests in `useCellExecution.test.ts` (existing `mockStreamQuery` harness), using
`vi.useFakeTimers({ toFake: ['Date'] })` + `vi.setSystemTime`, with the `mockStreamQuery`
implementation advancing the system clock by a few seconds on each call so drift would be visible.
Setup: pass `engine: null` (avoids the extra mount auto-run) and a non-`notebook` data source
(per-cell override is ignored for `notebook`-source cells), and call `executeFromCell` by hand. Use
`mockImplementation(() => { vi.setSystemTime(Date.now() + 5000); return createSuccessResults() })`
rather than `mockReturnValue` (which reuses one generator), clear mock calls before the second
run, and call `vi.useRealTimers()` in `afterEach`.

1. **Multi-cell run shares one range**: three table cells with `rawTimeRange`
   `{ from: 'now-7d', to: 'now' }` and SQL referencing `'$from'`/`'$to'`; `executeFromCell(0)`;
   assert every call's `begin`/`end`/`params` are identical and each `sql` contains the same
   substituted values.
2. **A new run resolves a new `now`**: a second `executeFromCell(0)` after the clock advanced sends
   a later `end` than the first run.
3. **Single `executeCell` resolves fresh**: `executeCell` after a run sends a later `end`.
4. **Override unaffected**: in a multi-cell run, a cell with an absolute `timeRange` override sends
   its override while the other cells share the run's global range.

No live-DB or manual checks: the change is fully reachable through the hook with mocked queries.
