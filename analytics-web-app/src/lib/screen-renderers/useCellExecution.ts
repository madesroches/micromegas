import { useState, useCallback, useEffect, useRef } from 'react'
import { Table, tableFromIPC } from 'apache-arrow'
import { useLatestRef } from '@/hooks/useLatestRef'
import type { CellConfig, CellState, VariableValue } from './notebook-types'
import { getCellTypeMetadata, CellExecutionContext } from './cell-registry'
import { streamQuery, fetchQueryIPC } from '@/lib/arrow-stream'
import { getTimeRangeForApi } from '@/lib/time-range'
import { resolveCellDataSource, findUnresolvedSelectionMacro, findUnresolvedViewerMacro, resolveQueryTimeRange, collectAvailableVariables } from './notebook-utils'
import type { QueryCellConfig, QueryBackedCellConfig } from './notebook-types'

/** Minimal interface for the WASM query engine (decoupled from WASM module type) */
export interface NotebookQueryEngine {
  register_table(name: string, ipc_bytes: Uint8Array): number
  execute_and_register(sql: string, register_as: string): Promise<Uint8Array>
  deregister_table(name: string): boolean
  reset(): void
}

/** Values fixed for a whole run so every cell of that run sees the same admin mode and time window. */
interface RunOptions {
  adminMode: boolean
  globalTimeRange: { begin: string; end: string }
}

interface UseCellExecutionParams {
  /** Cell configurations from notebook config */
  cells: CellConfig[]
  /** Raw time range (relative strings like "now-1h") resolved once per run */
  rawTimeRange: { from: string; to: string }
  /** Ref for synchronous access to variable values during execution */
  variableValuesRef: React.MutableRefObject<Record<string, VariableValue>>
  /** Callback to set a variable value (for auto-selecting first option) */
  setVariableValue: (cellName: string, value: VariableValue) => void
  /** Refresh trigger from parent (increments to trigger re-execution) */
  refreshTrigger: number
  /** Data source name for query routing */
  dataSource?: string
  /** WASM query engine for notebook-local queries (null when not loaded yet) */
  engine: NotebookQueryEngine | null
  /** Originating notebook name, for query attribution. Undefined for an unsaved new screen. */
  notebookName?: string
  /** Signed-in viewer, injected as the `me` variable. Undefined when there's no real viewer. */
  viewer?: Record<string, string>
  /**
   * Viewer opted into admin mode for this page visit: queries go to the admin endpoint and
   * nothing runs unless the viewer explicitly asks.
   */
  adminMode?: boolean
}

export interface UseCellExecutionResult {
  /** Current state of each cell (keyed by cell name) */
  cellStates: Record<string, CellState>
  /** Execute a single cell by index */
  executeCell: (cellIndex: number) => Promise<boolean>
  /** Execute from a cell index through all cells below */
  executeFromCell: (startIndex: number) => Promise<void>
  /** Abort the in-flight run and mark loading cells as cancelled */
  cancelExecution: () => void
  /** Migrate cell state when a cell is renamed */
  migrateCellState: (oldName: string, newName: string) => void
  /** Remove cell state when a cell is deleted */
  removeCellState: (cellName: string) => void
  /** Update selection for a cell and re-execute downstream cells */
  updateCellSelection: (cellName: string, selectedRow: Record<string, unknown> | null) => void
  /** Ref for synchronous access to cell selections */
  cellSelectionsRef: React.MutableRefObject<Record<string, Record<string, unknown>>>
}

// Execute a single SQL query and return the result table
async function executeSql(
  sql: string,
  timeRange: { begin: string; end: string },
  abortSignal: AbortSignal,
  attribution: { dataSource?: string; notebookName?: string; cellName?: string; adminMode?: boolean } = {}
): Promise<Table> {
  const { dataSource, notebookName, cellName, adminMode } = attribution
  const batches: import('apache-arrow').RecordBatch[] = []

  for await (const result of streamQuery(
    {
      sql,
      params: { begin: timeRange.begin, end: timeRange.end },
      begin: timeRange.begin,
      end: timeRange.end,
      dataSource,
      notebook: notebookName,
      cell: cellName,
      adminMode,
    },
    abortSignal
  )) {
    if (result.type === 'batch') {
      batches.push(result.batch)
    } else if (result.type === 'error') {
      throw new Error(result.error.message)
    }
  }

  if (batches.length === 0) {
    return new Table()
  }
  return new Table(batches)
}

/**
 * Manages cell execution state for notebooks.
 *
 * Handles:
 * - Tracking loading/success/error states for each cell
 * - Sequential execution with variable substitution
 * - Abort handling for cancelled queries
 * - Auto-execution on mount and refresh
 * - Delegating execution to cell-specific execute methods
 */
export function useCellExecution({
  cells,
  rawTimeRange,
  variableValuesRef,
  setVariableValue,
  refreshTrigger,
  dataSource,
  engine,
  notebookName,
  viewer,
  adminMode = false,
}: UseCellExecutionParams): UseCellExecutionResult {
  const [cellStates, setCellStates] = useState<Record<string, CellState>>({})
  const abortControllerRef = useRef<AbortController | null>(null)
  const runGenerationRef = useRef(0)
  const cellResultsRef = useRef<Record<string, Table>>({})
  const cellSelectionsRef = useRef<Record<string, Record<string, unknown>>>({})
  // Ref for synchronous access during execution, so a mid-session auth refresh
  // doesn't change executeCell's identity (same pattern as variableValuesRef).
  const viewerRef = useLatestRef(viewer)
  // Read through a ref so toggling the mode never changes callback identities and re-runs cells.
  const adminModeRef = useLatestRef(adminMode)

  // Helper: update both the ref (for synchronous access) and React state atomically
  const completeCellExecution = useCallback((name: string, state: CellState) => {
    if (state.data.length > 0) {
      cellResultsRef.current = { ...cellResultsRef.current, [name]: state.data[0] }
    } else if (name in cellResultsRef.current) {
      const next = { ...cellResultsRef.current }
      delete next[name]
      cellResultsRef.current = next
    }
    setCellStates((prev) => ({ ...prev, [name]: state }))
  }, [])

  // Cells whose fetch was aborted write no state themselves, so they would stay
  // `loading` forever without this.
  const markLoadingCancelled = useCallback((exceptName?: string) => {
    setCellStates((prev) => {
      let next: Record<string, CellState> | null = null
      for (const [name, state] of Object.entries(prev)) {
        if (state.status === 'loading' && name !== exceptName) {
          next ??= { ...prev }
          next[name] = { ...state, status: 'cancelled', fetchProgress: undefined }
        }
      }
      return next ?? prev
    })
  }, [])

  // Execute a single cell without touching the run generation (used by the sequential loop)
  const runCell = useCallback(
    async (cellIndex: number, run: RunOptions): Promise<boolean> => {
      const cell = cells[cellIndex]
      if (!cell) return false

      const meta = getCellTypeMetadata(cell.type)

      // Cell doesn't have an execute method (e.g., hg — its children execute individually)
      if (!meta.execute) {
        completeCellExecution(cell.name, { status: 'success', data: [] })
        return true
      }

      // Gather variables, cell results, and selections from cells above
      // (use refs for synchronous access during execution)
      const availableCellResults: Record<string, Table> = {}
      const availableCellSelections: Record<string, Record<string, unknown>> = {}
      for (let i = 0; i < cellIndex; i++) {
        const prevCell = cells[i]
        const table = cellResultsRef.current[prevCell.name]
        if (table) availableCellResults[prevCell.name] = table
        const selection = cellSelectionsRef.current[prevCell.name]
        if (selection) availableCellSelections[prevCell.name] = selection
      }
      const availableVariables: Record<string, VariableValue> = collectAvailableVariables(
        cells.slice(0, cellIndex),
        variableValuesRef.current,
        viewerRef.current,
      )

      // Resolve the cell's effective data source before the unresolved-selection check:
      // a `notebook`-source cell's timeRange override has no effect (resolveQueryTimeRange
      // ignores it below), so it must not be able to block execution over an unresolved
      // selection macro either (#1513). The SQL clause stays unconditional — a notebook
      // cell's own SQL can still legitimately reference a selection macro.
      const cellDataSource = resolveCellDataSource(cell, availableVariables, dataSource)
      const isNotebookSource = cellDataSource === 'notebook'

      // Check for unresolved $cell.selected.column macros — if any SQL query the cell
      // will execute, or the cell's timeRange override, contains a selection reference
      // but no row is selected, show a waiting placeholder. Multi-query cell types
      // (e.g. chart's v2 `queries[]`) provide every SQL string via getSqlSources;
      // other cells fall back to their single top-level `sql`.
      const cellSqlSources = meta.getSqlSources
        ? meta.getSqlSources(cell)
        : (cell as QueryCellConfig).sql
          ? [(cell as QueryCellConfig).sql]
          : []
      const cellTimeRange = 'timeRange' in cell ? (cell as QueryBackedCellConfig).timeRange : undefined
      const unresolvedCell =
        cellSqlSources.map((sql) => findUnresolvedSelectionMacro(sql, availableCellSelections)).find(Boolean) ||
        (!isNotebookSource && cellTimeRange?.from && findUnresolvedSelectionMacro(cellTimeRange.from, availableCellSelections)) ||
        (!isNotebookSource && cellTimeRange?.to && findUnresolvedSelectionMacro(cellTimeRange.to, availableCellSelections))
      if (unresolvedCell) {
        completeCellExecution(cell.name, {
          status: 'blocked',
          data: [],
          error: `Select a row in "${unresolvedCell}" to view results`,
        })
        return false // halt execution — downstream cells should wait for selection
      }

      // Check for an unresolved $me.* viewer macro — no signed-in viewer (or the IdP
      // omitted the referenced claim) blocks the cell instead of running against the
      // literal source text.
      const unresolvedViewerMacro =
        cellSqlSources.map((sql) => findUnresolvedViewerMacro(sql, availableVariables)).find(Boolean) ||
        (!isNotebookSource && cellTimeRange?.from && findUnresolvedViewerMacro(cellTimeRange.from, availableVariables)) ||
        (!isNotebookSource && cellTimeRange?.to && findUnresolvedViewerMacro(cellTimeRange.to, availableVariables))
      if (unresolvedViewerMacro) {
        completeCellExecution(cell.name, {
          status: 'blocked',
          data: [],
          error: unresolvedViewerMacro.noViewer
            ? `${unresolvedViewerMacro.macro} is unavailable: no signed-in viewer`
            : `${unresolvedViewerMacro.macro} is not available for the signed-in viewer`,
        })
        return false // halt execution — downstream cells should wait
      }

      // Mark cell as loading (preserve previous data for re-renders during loading)
      setCellStates((prev) => {
        const prevData = prev[cell.name]?.data ?? []
        return {
          ...prev,
          [cell.name]: { ...prev[cell.name], status: 'loading', error: undefined, fetchProgress: undefined, data: prevData },
        }
      })

      const startTime = performance.now()

      // Create new abort controller for this execution
      abortControllerRef.current?.abort()
      const controller = new AbortController()
      abortControllerRef.current = controller
      const reportProgress = (progress: { bytes: number; rows: number }) => {
        if (controller.signal.aborted) return
        setCellStates((prev) => ({
          ...prev,
          [cell.name]: { ...prev[cell.name], fetchProgress: progress },
        }))
      }

      try {
        // Resolve the cell's effective time range (per-cell override, falling back to
        // the global range). Shadows `run.globalTimeRange` under the original `timeRange`
        // name so `runQuery`/`runQueryAs`/`executeSql` (params.begin/end) and
        // `context.timeRange` ($from/$to macro substitution) both pick it up.
        const timeRange = resolveQueryTimeRange(cell, {
          variables: availableVariables,
          timeRange: run.globalTimeRange,
          cellResults: availableCellResults,
          cellSelections: availableCellSelections,
          cellDataSource,
        })

        // Create execution context - use per-cell data source with fallback to global
        const context: CellExecutionContext = {
          variables: availableVariables,
          cellResults: availableCellResults,
          cellSelections: availableCellSelections,
          timeRange,
          cellDataSource,
          registerTable: engine
            ? (ipcBytes: Uint8Array) => { engine.register_table(cell.name, ipcBytes) }
            : undefined,
          runQuery: async (sql) => {
            if (isNotebookSource) {
              // Execute locally in WASM engine
              if (!engine) throw new Error('WASM engine not loaded')
              const ipcBytes = await engine.execute_and_register(sql, cell.name)
              return tableFromIPC(ipcBytes)
            } else if (engine) {
              // Remote execution, but register result in WASM for downstream notebook cells
              const ipcBytes = await fetchQueryIPC(
                {
                  sql,
                  params: { begin: timeRange.begin, end: timeRange.end },
                  begin: timeRange.begin,
                  end: timeRange.end,
                  dataSource: cellDataSource,
                  notebook: notebookName,
                  cell: cell.name,
                  adminMode: run.adminMode,
                },
                controller.signal,
                reportProgress,
              )
              if (!controller.signal.aborted) engine.register_table(cell.name, ipcBytes)
              return tableFromIPC(ipcBytes)
            } else {
              // Remote execution without WASM engine
              return executeSql(sql, timeRange, controller.signal, {
                dataSource: cellDataSource,
                notebookName,
                cellName: cell.name,
                adminMode: run.adminMode,
              })
            }
          },
          runQueryAs: async (sql, tableName, queryDataSource) => {
            // Resolve per-query data source independently (not from cellDataSource).
            // Variable references ($varname) are substituted, fallback is notebook-level default.
            let resolvedDs = queryDataSource || dataSource
            if (resolvedDs?.startsWith('$')) {
              const varValue = availableVariables[resolvedDs.slice(1)]
              resolvedDs = (typeof varValue === 'string' && varValue) ? varValue : dataSource
            }
            const isLocal = resolvedDs === 'notebook'
            if (isLocal) {
              if (!engine) throw new Error('WASM engine not loaded')
              const ipcBytes = await engine.execute_and_register(sql, tableName)
              return tableFromIPC(ipcBytes)
            } else if (engine) {
              const ipcBytes = await fetchQueryIPC(
                {
                  sql,
                  params: { begin: timeRange.begin, end: timeRange.end },
                  begin: timeRange.begin,
                  end: timeRange.end,
                  dataSource: resolvedDs,
                  notebook: notebookName,
                  cell: cell.name,
                  adminMode: run.adminMode,
                },
                controller.signal,
                reportProgress,
              )
              if (!controller.signal.aborted) engine.register_table(tableName, ipcBytes)
              return tableFromIPC(ipcBytes)
            } else {
              return executeSql(sql, timeRange, controller.signal, {
                dataSource: resolvedDs,
                notebookName,
                cellName: cell.name,
                adminMode: run.adminMode,
              })
            }
          },
        }

        // Delegate to cell's execute method
        const result = await meta.execute(cell, context)

        // Local-engine queries ignore the signal, so their result can arrive after a cancel
        if (controller.signal.aborted) return false

        // If result is null, nothing was executed (e.g., text variables)
        const elapsedMs = performance.now() - startTime
        const newState: CellState = result
          ? { status: 'success', data: result.data ?? [], ...result, elapsedMs }
          : { status: 'success', data: [] }

        completeCellExecution(cell.name, newState)

        // Post-execution side effects (e.g., validate/auto-select value for variables)
        if (meta.onExecutionComplete) {
          meta.onExecutionComplete(cell, newState, {
            setVariableValue,
            currentValue: variableValuesRef.current[cell.name],
          })
        }

        return true
      } catch (err) {
        if (controller.signal.aborted || (err instanceof Error && err.name === 'AbortError')) {
          return false
        }
        const errorMessage = err instanceof Error ? err.message : String(err)
        completeCellExecution(cell.name, { status: 'error', error: errorMessage, data: [] })
        return false
      }
    },
    [cells, variableValuesRef, viewerRef, setVariableValue, dataSource, engine, notebookName, completeCellExecution]
  )

  // A direct run supersedes any in-flight sequential loop
  const executeCell = useCallback(
    async (cellIndex: number): Promise<boolean> => {
      runGenerationRef.current++
      const name = cells[cellIndex]?.name
      markLoadingCancelled(name)
      abortControllerRef.current?.abort()
      return runCell(cellIndex, {
        adminMode: adminModeRef.current,
        globalTimeRange: getTimeRangeForApi(rawTimeRange.from, rawTimeRange.to),
      })
    },
    [cells, runCell, markLoadingCancelled, adminModeRef, rawTimeRange]
  )

  const cancelExecution = useCallback(() => {
    runGenerationRef.current++
    abortControllerRef.current?.abort()
    markLoadingCancelled()
  }, [markLoadingCancelled])

  // Execute from a cell index (that cell and all below)
  const executeFromCell = useCallback(
    async (startIndex: number) => {
      const generation = ++runGenerationRef.current
      // Fixed for the whole run so toggling admin mode mid-run cannot send later cells to the admin endpoint,
      // and so every cell sees the same `now` rather than drifting as earlier cells execute
      const run: RunOptions = {
        adminMode: adminModeRef.current,
        globalTimeRange: getTimeRangeForApi(rawTimeRange.from, rawTimeRange.to),
      }
      markLoadingCancelled()
      abortControllerRef.current?.abort()
      // Reset WASM engine when re-executing from the top
      if (startIndex === 0 && engine) {
        engine.reset()
        cellResultsRef.current = {}
      }
      // Reset selections for cells being re-executed
      if (startIndex === 0) {
        cellSelectionsRef.current = {}
      } else {
        const next = { ...cellSelectionsRef.current }
        for (let i = startIndex; i < cells.length; i++) {
          delete next[cells[i].name]
        }
        cellSelectionsRef.current = next
      }
      // Reset statuses to idle so useFadeOnIdle detects a change even for
      // fast cells where React would batch loading→success into one render.
      setCellStates((prev) => {
        const next = { ...prev }
        for (let i = startIndex; i < cells.length; i++) {
          const name = cells[i].name
          if (next[name]) {
            next[name] = { ...next[name], status: 'idle' }
          }
        }
        return next
      })
      for (let i = startIndex; i < cells.length; i++) {
        if (runGenerationRef.current !== generation) break
        const success = await runCell(i, run)
        // Cancelled or superseded: an aborted cell is not a failure
        if (runGenerationRef.current !== generation) break
        if (!success) {
          const failedMeta = getCellTypeMetadata(cells[i].type)
          // Only mark downstream cells as blocked and halt execution if this
          // cell's failure actually blocks downstream cells (e.g. Perfetto's
          // validation-only execute has no data dependency and shouldn't stop
          // or falsely flag the rest of the notebook as blocked).
          if (failedMeta.canBlockDownstream) {
            // Mark remaining cells as blocked (except those that don't block)
            for (let j = i + 1; j < cells.length; j++) {
              const blockedCell = cells[j]
              const blockedMeta = getCellTypeMetadata(blockedCell.type)
              if (blockedMeta.canBlockDownstream) {
                setCellStates((prev) => ({
                  ...prev,
                  [blockedCell.name]: { status: 'blocked', data: [] },
                }))
              }
            }
            break
          }
        }
      }
    },
    [cells, runCell, engine, markLoadingCancelled, adminModeRef, rawTimeRange]
  )

  // Execute all cells once the WASM engine is ready. Waiting for the engine
  // avoids a race where an eager auto-execute kicked off a fetch that was then
  // aborted (and replaced) by a second executeFromCell when the engine loaded
  // — the aborted fetch's stream cancellation surfaces as an unhandled
  // DOMException in Firefox even though the consumer-side catch handles it.
  const hasExecutedRef = useRef(false)
  useEffect(() => {
    if (!hasExecutedRef.current && cells.length > 0 && engine !== null) {
      hasExecutedRef.current = true
      // In admin mode the initial run is consumed without executing, so turning the mode off
      // later doesn't replay it on the next unrelated change of these deps.
      if (!adminModeRef.current) executeFromCell(0)
    }
  }, [cells.length, engine, executeFromCell, adminModeRef])

  // Re-execute on refresh trigger
  const prevRefreshRef = useRef(refreshTrigger)
  useEffect(() => {
    if (prevRefreshRef.current !== refreshTrigger) {
      prevRefreshRef.current = refreshTrigger
      executeFromCell(0)
    }
  }, [refreshTrigger, executeFromCell])

  // Re-execute when time range changes
  const prevTimeRangeRef = useRef(rawTimeRange)
  useEffect(() => {
    if (
      prevTimeRangeRef.current.from !== rawTimeRange.from ||
      prevTimeRangeRef.current.to !== rawTimeRange.to
    ) {
      prevTimeRangeRef.current = rawTimeRange
      if (!adminModeRef.current) executeFromCell(0)
    }
  }, [rawTimeRange, executeFromCell, adminModeRef])

  // Update selection for a cell and re-execute downstream cells
  const updateCellSelection = useCallback(
    (cellName: string, selectedRow: Record<string, unknown> | null) => {
      const hadSelection = cellName in cellSelectionsRef.current
      if (selectedRow) {
        cellSelectionsRef.current = { ...cellSelectionsRef.current, [cellName]: selectedRow }
      } else {
        if (!hadSelection) return // no-op: nothing to clear, skip re-execution
        const next = { ...cellSelectionsRef.current }
        delete next[cellName]
        cellSelectionsRef.current = next
      }
      // Re-execute cells below the one that changed selection
      const idx = cells.findIndex((c) => c.name === cellName)
      if (!adminModeRef.current && idx !== -1 && idx + 1 < cells.length) {
        executeFromCell(idx + 1)
      }
    },
    [cells, executeFromCell, adminModeRef]
  )

  // Migrate cell state when a cell is renamed
  const migrateCellState = useCallback((oldName: string, newName: string) => {
    engine?.deregister_table(oldName)
    if (oldName in cellResultsRef.current) {
      const next = { ...cellResultsRef.current }
      next[newName] = next[oldName]
      delete next[oldName]
      cellResultsRef.current = next
    }
    if (oldName in cellSelectionsRef.current) {
      const next = { ...cellSelectionsRef.current }
      next[newName] = next[oldName]
      delete next[oldName]
      cellSelectionsRef.current = next
    }
    setCellStates((prev) => {
      const next = { ...prev }
      if (oldName in next) {
        next[newName] = next[oldName]
        delete next[oldName]
      }
      return next
    })
  }, [engine])

  // Remove cell state when a cell is deleted
  const removeCellState = useCallback((cellName: string) => {
    engine?.deregister_table(cellName)
    if (cellName in cellResultsRef.current) {
      const next = { ...cellResultsRef.current }
      delete next[cellName]
      cellResultsRef.current = next
    }
    if (cellName in cellSelectionsRef.current) {
      const next = { ...cellSelectionsRef.current }
      delete next[cellName]
      cellSelectionsRef.current = next
    }
    setCellStates((prev) => {
      const next = { ...prev }
      delete next[cellName]
      return next
    })
  }, [engine])

  return {
    cellStates,
    executeCell,
    executeFromCell,
    cancelExecution,
    migrateCellState,
    removeCellState,
    updateCellSelection,
    cellSelectionsRef,
  }
}
