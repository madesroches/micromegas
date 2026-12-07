/**
 * Tests for useCellExecution hook
 */

// Mock matchMedia for uPlot (imported via cell-registry -> ChartCell -> XYChart)
Object.defineProperty(window, 'matchMedia', {
  writable: true,
  value: vi.fn().mockImplementation((query) => ({
    matches: false,
    media: query,
    onchange: null,
    addListener: vi.fn(),
    removeListener: vi.fn(),
    addEventListener: vi.fn(),
    removeEventListener: vi.fn(),
    dispatchEvent: vi.fn(),
  })),
})

import { renderHook, act, waitFor } from '@testing-library/react'
import type { Mock } from 'vitest'

// Mock streamQuery and fetchQueryIPC functions
const { mockStreamQuery, mockFetchQueryIPC } = vi.hoisted(() => ({
  mockStreamQuery: vi.fn(),
  mockFetchQueryIPC: vi.fn(),
}))

vi.mock('@/lib/arrow-stream', () => ({
  streamQuery: (...args: unknown[]) => mockStreamQuery(...args),
  fetchQueryIPC: (...args: unknown[]) => mockFetchQueryIPC(...args),
}))

// Mock Apache Arrow
vi.mock('apache-arrow', () => {
  class MockTable {
    numRows: number
    numCols: number
    schema: { fields: { name: string }[] }

    constructor(public batches: unknown[] = []) {
      this.numRows = batches.length > 0 ? 5 : 0
      this.numCols = 2
      this.schema = { fields: [{ name: 'value' }, { name: 'label' }] }
    }

    get(index: number) {
      if (index < this.numRows) {
        return { value: `val${index}`, label: `Label ${index}` }
      }
      return null
    }
  }

  return {
    Table: MockTable,
    tableFromIPC: () => new MockTable([{}]),
    Schema: class MockSchema {
      constructor(public fields: unknown[] = []) {}
    },
    RecordBatch: class MockRecordBatch {
      numRows = 5
    },
  }
})

// Mock cell-registry to prevent uPlot CSS import chain
vi.mock('../cell-registry', async () => {
  const { createCellRegistryMock } = await import('../__test-utils__/cell-registry-mock')
  return createCellRegistryMock({ withSqlExecution: true })
})

import { useCellExecution, NotebookQueryEngine } from '../useCellExecution'
import { CellConfig } from '../notebook-utils'

// Helper to create a mock WASM engine
function createMockEngine(overrides?: Partial<NotebookQueryEngine>): NotebookQueryEngine {
  return {
    register_table: vi.fn().mockReturnValue(5),
    execute_and_register: vi.fn().mockResolvedValue(new Uint8Array([1, 2, 3])),
    deregister_table: vi.fn().mockReturnValue(true),
    reset: vi.fn(),
    ...overrides,
  }
}

// Helper to create mock async generator
function createMockGenerator<T>(results: T[]): AsyncGenerator<T> {
  let index = 0
  return {
    async next() {
      if (index < results.length) {
        return { done: false, value: results[index++] }
      }
      return { done: true, value: undefined }
    },
    async return(value?: unknown) {
      return { done: true, value: value as T }
    },
    async throw(e?: unknown) {
      throw e
    },
    [Symbol.asyncIterator]() {
      return this
    },
  } as AsyncGenerator<T>
}

// Helper to create mock batch results
function createSuccessResults() {
  return createMockGenerator([
    { type: 'batch', batch: { numRows: 5 } },
    { type: 'done' },
  ])
}

// Create a generator that throws an error
function createThrowingGenerator(message: string): AsyncGenerator<unknown> {
  return {
    async next() {
      throw new Error(message)
    },
    async return(value?: unknown) {
      return { done: true, value }
    },
    async throw(e?: unknown) {
      throw e
    },
    [Symbol.asyncIterator]() {
      return this
    },
  } as AsyncGenerator<unknown>
}

describe('useCellExecution', () => {
  const defaultRawTimeRange = { from: '2024-01-01T00:00:00Z', to: '2024-01-02T00:00:00Z' }

  // Create a ref that can be mutated
  function createVariableValuesRef(initialValues: Record<string, string> = {}) {
    return { current: { ...initialValues } }
  }

  beforeEach(() => {
    vi.clearAllMocks()
  })

  describe('initial state', () => {
    it('should return empty cellStates initially', () => {
      const variableValuesRef = createVariableValuesRef()
      const { result } = renderHook(() =>
        useCellExecution({
          cells: [],
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
        })
      )

      expect(result.current.cellStates).toEqual({})
    })

    it('should provide all expected functions', () => {
      const variableValuesRef = createVariableValuesRef()
      const { result } = renderHook(() =>
        useCellExecution({
          cells: [],
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
        })
      )

      expect(typeof result.current.executeCell).toBe('function')
      expect(typeof result.current.executeFromCell).toBe('function')
      expect(typeof result.current.migrateCellState).toBe('function')
      expect(typeof result.current.removeCellState).toBe('function')
    })
  })

  describe('executeCell', () => {
    describe('markdown cells', () => {
      it('routes to engine.execute_and_register (not fetchQueryIPC/streamQuery) since a markdown cell with no dataSource always resolves to notebook, even under a remote notebook default', async () => {
        const engine = createMockEngine()
        const cells: CellConfig[] = [
          { type: 'markdown', name: 'Notes', content: '# Hello', layout: { height: 'auto' } },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
            dataSource: 'remote-src',
            engine,
          })
        )

        let success: boolean = false
        await act(async () => {
          success = await result.current.executeCell(0)
        })

        expect(success).toBe(true)
        expect(engine.execute_and_register).toHaveBeenCalled()
        expect(mockFetchQueryIPC).not.toHaveBeenCalled()
        expect(mockStreamQuery).not.toHaveBeenCalled()
        expect(result.current.cellStates['Notes'].status).toBe('success')
      })
    })

    describe('text variable cells', () => {
      it('should immediately succeed for text variable cells without SQL execution', async () => {
        const cells: CellConfig[] = [
          {
            type: 'variable',
            name: 'TextVar',
            variableType: 'text',
            defaultValue: 'test',
            layout: { height: 'auto' },
          },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          })
        )

        let success: boolean = false
        await act(async () => {
          success = await result.current.executeCell(0)
        })

        expect(success).toBe(true)
        expect(result.current.cellStates['TextVar']).toEqual({ status: 'success', data: [] })
        expect(mockStreamQuery).not.toHaveBeenCalled()
      })
    })

    describe('combobox variable cells', () => {
      it('should execute SQL and extract options for combobox variable cells', async () => {
        mockStreamQuery.mockReturnValue(createSuccessResults())

        const cells: CellConfig[] = [
          {
            type: 'variable',
            name: 'Dropdown',
            variableType: 'combobox',
            sql: 'SELECT name FROM options',
            layout: { height: 'auto' },
          },
        ]
        const setVariableValue = vi.fn()
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue,
            refreshTrigger: 0,
          })
        )

        await act(async () => {
          await result.current.executeCell(0)
        })

        expect(mockStreamQuery).toHaveBeenCalled()
        expect(result.current.cellStates['Dropdown'].status).toBe('success')
        expect(result.current.cellStates['Dropdown'].variableOptions).toBeDefined()
        // Should auto-select first option
        expect(setVariableValue).toHaveBeenCalledWith('Dropdown', 'val0')
      })

      it('should not auto-select if value already set and valid', async () => {
        mockStreamQuery.mockReturnValue(createSuccessResults())

        const cells: CellConfig[] = [
          {
            type: 'variable',
            name: 'Dropdown',
            variableType: 'combobox',
            sql: 'SELECT name FROM options',
            layout: { height: 'auto' },
          },
        ]
        const setVariableValue = vi.fn()
        // Use 'val0' which is a valid option returned by the mock
        const variableValuesRef = createVariableValuesRef({ Dropdown: 'val0' })

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue,
            refreshTrigger: 0,
          })
        )

        await act(async () => {
          await result.current.executeCell(0)
        })

        expect(setVariableValue).not.toHaveBeenCalled()
      })

      it('should replace invalid value with fallback', async () => {
        mockStreamQuery.mockReturnValue(createSuccessResults())

        const cells: CellConfig[] = [
          {
            type: 'variable',
            name: 'Dropdown',
            variableType: 'combobox',
            sql: 'SELECT name FROM options',
            layout: { height: 'auto' },
          },
        ]
        const setVariableValue = vi.fn()
        // Use 'invalid_value' which is NOT in the options
        const variableValuesRef = createVariableValuesRef({ Dropdown: 'invalid_value' })

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue,
            refreshTrigger: 0,
          })
        )

        await act(async () => {
          await result.current.executeCell(0)
        })

        // Should replace invalid value with first option
        expect(setVariableValue).toHaveBeenCalledWith('Dropdown', 'val0')
      })
    })

    describe('query cells (table, chart, log)', () => {
      it('should execute SQL for table cells', async () => {
        mockStreamQuery.mockReturnValue(createSuccessResults())

        const cells: CellConfig[] = [
          { type: 'table', name: 'Results', sql: 'SELECT * FROM logs', layout: { height: 'auto' } },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          })
        )

        await act(async () => {
          await result.current.executeCell(0)
        })

        expect(mockStreamQuery).toHaveBeenCalled()
        expect(result.current.cellStates['Results'].status).toBe('success')
        expect(result.current.cellStates['Results'].data.length).toBeGreaterThan(0)
        const callArgs = mockStreamQuery.mock.calls[0][0]
        expect(callArgs.notebook).toBeUndefined()
        expect(callArgs.cell).toBe('Results')
      })

      it('should pass notebook and cell name to streamQuery when notebookName is provided', async () => {
        mockStreamQuery.mockReturnValue(createSuccessResults())

        const cells: CellConfig[] = [
          { type: 'table', name: 'Results', sql: 'SELECT * FROM logs', layout: { height: 'auto' } },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
            notebookName: 'My Notebook',
          })
        )

        await act(async () => {
          await result.current.executeCell(0)
        })

        const callArgs = mockStreamQuery.mock.calls[0][0]
        expect(callArgs.notebook).toBe('My Notebook')
        expect(callArgs.cell).toBe('Results')
      })

      it('should succeed with null data when SQL is empty', async () => {
        const cells: CellConfig[] = [
          { type: 'table', name: 'Empty', sql: '', layout: { height: 'auto' } },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          })
        )

        await act(async () => {
          await result.current.executeCell(0)
        })

        expect(mockStreamQuery).not.toHaveBeenCalled()
        expect(result.current.cellStates['Empty']).toMatchObject({ status: 'success', data: [] })
      })

      it('should substitute variables from cells above', async () => {
        mockStreamQuery.mockReturnValue(createSuccessResults())

        const cells: CellConfig[] = [
          {
            type: 'variable',
            name: 'Metric',
            variableType: 'text',
            defaultValue: 'cpu',
            layout: { height: 'auto' },
          },
          {
            type: 'table',
            name: 'Results',
            sql: "SELECT * FROM measures WHERE name = '$Metric'",
            layout: { height: 'auto' },
          },
        ]
        const variableValuesRef = createVariableValuesRef({ Metric: 'memory' })

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          })
        )

        await act(async () => {
          await result.current.executeCell(1)
        })

        expect(mockStreamQuery).toHaveBeenCalled()
        const callArgs = mockStreamQuery.mock.calls[0][0]
        expect(callArgs.sql).toContain('memory')
      })

      it('should substitute $me.email and send the query when a viewer is supplied', async () => {
        mockStreamQuery.mockReturnValue(createSuccessResults())

        const cells: CellConfig[] = [
          { type: 'table', name: 'Results', sql: "SELECT * FROM logs WHERE email = '$me.email'", layout: { height: 'auto' } },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
            viewer: { sub: 'idp-123', email: 'viewer@example.com' },
          })
        )

        await act(async () => {
          await result.current.executeCell(0)
        })

        expect(mockStreamQuery).toHaveBeenCalled()
        const callArgs = mockStreamQuery.mock.calls[0][0]
        expect(callArgs.sql).toContain('viewer@example.com')
        expect(result.current.cellStates['Results'].status).toBe('success')
      })

      it('should block the cell and send no query when $me.email has no viewer', async () => {
        mockStreamQuery.mockReturnValue(createSuccessResults())

        const cells: CellConfig[] = [
          { type: 'table', name: 'Results', sql: "SELECT * FROM logs WHERE email = '$me.email'", layout: { height: 'auto' } },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          })
        )

        await act(async () => {
          await result.current.executeCell(0)
        })

        expect(mockStreamQuery).not.toHaveBeenCalled()
        expect(result.current.cellStates['Results'].status).toBe('blocked')
        expect(result.current.cellStates['Results'].error).toContain('$me.email is unavailable: no signed-in viewer')
      })

      it('should block the cell with a viewer-present message when the signed-in viewer lacks the email claim', async () => {
        mockStreamQuery.mockReturnValue(createSuccessResults())

        const cells: CellConfig[] = [
          { type: 'table', name: 'Results', sql: "SELECT * FROM logs WHERE email = '$me.email'", layout: { height: 'auto' } },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
            viewer: { sub: 'idp-123' },
          })
        )

        await act(async () => {
          await result.current.executeCell(0)
        })

        expect(mockStreamQuery).not.toHaveBeenCalled()
        expect(result.current.cellStates['Results'].status).toBe('blocked')
        expect(result.current.cellStates['Results'].error).toContain('$me.email is not available for the signed-in viewer')
      })

      it('should block a v2 chart cell (SQL in queries[], no top-level sql) and send no query when $me.email has no viewer', async () => {
        mockStreamQuery.mockReturnValue(createSuccessResults())

        const cells: CellConfig[] = [
          {
            type: 'chart',
            name: 'Results',
            version: 2,
            queries: [{ sql: "SELECT * FROM logs WHERE email = '$me.email'" }],
            layout: { height: 'auto' },
          } as unknown as CellConfig,
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          })
        )

        await act(async () => {
          await result.current.executeCell(0)
        })

        expect(mockStreamQuery).not.toHaveBeenCalled()
        expect(result.current.cellStates['Results'].status).toBe('blocked')
        expect(result.current.cellStates['Results'].error).toContain('$me.email is unavailable: no signed-in viewer')
      })
    })

    describe('error handling', () => {
      it('should set error status on query failure', async () => {
        mockStreamQuery.mockReturnValue(createThrowingGenerator('Syntax error near SELECT'))

        const cells: CellConfig[] = [
          { type: 'table', name: 'Bad', sql: 'SELECT', layout: { height: 'auto' } },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          })
        )

        let success: boolean = true
        await act(async () => {
          success = await result.current.executeCell(0)
        })

        expect(success).toBe(false)
        expect(result.current.cellStates['Bad'].status).toBe('error')
        expect(result.current.cellStates['Bad'].error).toBe('Syntax error near SELECT')
      })

      it('should return false for invalid cell index', async () => {
        const cells: CellConfig[] = []
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          })
        )

        let success: boolean = true
        await act(async () => {
          success = await result.current.executeCell(5)
        })

        expect(success).toBe(false)
      })
    })
  })

  describe('executeFromCell', () => {
    it('should execute all cells starting from given index', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        { type: 'table', name: 'First', sql: 'SELECT 1', layout: { height: 'auto' } },
        { type: 'table', name: 'Second', sql: 'SELECT 2', layout: { height: 'auto' } },
        { type: 'table', name: 'Third', sql: 'SELECT 3', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
        })
      )

      // Wait for initial auto-execution to complete
      await waitFor(() => {
        expect(result.current.cellStates['First']?.status).toBe('success')
      })

      // Clear mock to track new calls
      mockStreamQuery.mockClear()

      // Execute from second cell
      await act(async () => {
        await result.current.executeFromCell(1)
      })

      // First cell should not have been re-executed (check call count)
      // Second and Third should be executed
      expect(result.current.cellStates['First'].status).toBe('success')
      expect(result.current.cellStates['Second'].status).toBe('success')
      expect(result.current.cellStates['Third'].status).toBe('success')
      // Only 2 new calls (for Second and Third)
      expect(mockStreamQuery).toHaveBeenCalledTimes(2)
    })

    it('should mark remaining cells as blocked when one fails', async () => {
      // First two calls succeed (initial auto-run), then set up failure for manual run
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        { type: 'table', name: 'First', sql: 'SELECT 1', layout: { height: 'auto' } },
        { type: 'table', name: 'Second', sql: 'SELECT 2', layout: { height: 'auto' } },
        { type: 'table', name: 'Third', sql: 'SELECT 3', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
        })
      )

      // Wait for initial auto-execution
      await waitFor(() => {
        expect(result.current.cellStates['Third']?.status).toBe('success')
      })

      // Now set up failure for First, success for any others
      mockStreamQuery
        .mockReturnValueOnce(createThrowingGenerator('Query failed'))
        .mockReturnValue(createSuccessResults())

      await act(async () => {
        await result.current.executeFromCell(0)
      })

      expect(result.current.cellStates['First'].status).toBe('error')
      expect(result.current.cellStates['Second'].status).toBe('blocked')
      expect(result.current.cellStates['Third'].status).toBe('blocked')
    })

    it('blocks a downstream markdown cell after an upstream failure, like table/chart', async () => {
      mockStreamQuery.mockReturnValue(createThrowingGenerator('Query failed'))

      const cells: CellConfig[] = [
        { type: 'table', name: 'Query', sql: 'SELECT 1', layout: { height: 'auto' } },
        { type: 'markdown', name: 'Notes', content: '# Notes', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
        })
      )

      // Wait for initial auto-execution
      await waitFor(() => {
        expect(result.current.cellStates['Query']?.status).toBe('error')
      })

      expect(result.current.cellStates['Query'].status).toBe('error')
      // Markdown now blocks downstream / gets blocked like every other query-backed cell.
      expect(result.current.cellStates['Notes']).toEqual({ status: 'blocked', data: [] })
    })

    it('halts and blocks downstream cells when a markdown cell itself fails', async () => {
      // A markdown cell with no dataSource always resolves to 'notebook', so its
      // failure comes from the WASM engine path, not streamQuery.
      const engine = createMockEngine({
        execute_and_register: vi.fn().mockRejectedValue(new Error('Query failed')),
      })
      const cells: CellConfig[] = [
        { type: 'markdown', name: 'Notes', content: '# Notes', sql: 'SELECT 1', layout: { height: 'auto' } },
        { type: 'table', name: 'Downstream', sql: 'SELECT 2', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
          engine,
        })
      )

      await act(async () => {
        await result.current.executeFromCell(0)
      })

      expect(result.current.cellStates['Notes'].status).toBe('error')
      expect(result.current.cellStates['Notes'].error).toBe('Query failed')
      expect(result.current.cellStates['Downstream']).toEqual({ status: 'blocked', data: [] })
    })

    it('should not halt execution when a canBlockDownstream: false cell fails (e.g. Perfetto export)', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        { type: 'table', name: 'First', sql: 'SELECT 1', layout: { height: 'auto' } },
        { type: 'perfettoexport', name: 'Trace', shouldFail: true, layout: { height: 'auto' } } as unknown as CellConfig,
        { type: 'table', name: 'Third', sql: 'SELECT 3', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
        })
      )

      await waitFor(() => {
        expect(result.current.cellStates['Third']?.status).toBe('success')
      })

      expect(result.current.cellStates['First'].status).toBe('success')
      // Perfetto's execute throws on the bad override -> error state
      expect(result.current.cellStates['Trace'].status).toBe('error')
      // canBlockDownstream: false -> execution continues past it
      expect(result.current.cellStates['Third'].status).toBe('success')
    })

    it('should never transiently render cells two-or-more positions below a canBlockDownstream: false failure as blocked', async () => {
      // Use a fresh generator per streamQuery call (instead of a single shared
      // one via mockReturnValue) with a real macrotask delay, so each
      // downstream cell's query genuinely crosses an await boundary - this is
      // what lets React commit an intermediate render between iterations of
      // the outer executeFromCell loop, which is exactly the window the bug
      // this test guards against only shows up in.
      mockStreamQuery.mockImplementation(async function* () {
        await new Promise((resolve) => setTimeout(resolve, 5))
        yield { type: 'batch', batch: { numRows: 5 } }
        yield { type: 'done' }
      })

      const cells: CellConfig[] = [
        { type: 'table', name: 'First', sql: 'SELECT 1', layout: { height: 'auto' } },
        { type: 'perfettoexport', name: 'Trace', shouldFail: true, layout: { height: 'auto' } } as unknown as CellConfig,
        { type: 'table', name: 'Second', sql: 'SELECT 2', layout: { height: 'auto' } },
        { type: 'table', name: 'Third', sql: 'SELECT 3', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      // Record cellStates on every render so we can inspect transient states
      // that a plain waitFor() on the final state would miss - the bug this
      // guards against only ever shows up as an intermediate render.
      const statusHistory: Record<string, string>[] = []

      const { result } = renderHook(() => {
        const hook = useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
        })
        statusHistory.push(Object.fromEntries(Object.entries(hook.cellStates).map(([name, state]) => [name, state.status])))
        return hook
      })

      await waitFor(() => {
        expect(result.current.cellStates['Third']?.status).toBe('success')
      })

      expect(result.current.cellStates['First'].status).toBe('success')
      expect(result.current.cellStates['Trace'].status).toBe('error')
      expect(result.current.cellStates['Second'].status).toBe('success')
      expect(result.current.cellStates['Third'].status).toBe('success')

      // Second and Third are 2+ positions below the failing cell, so they only
      // get their setCellStates overwrite after crossing an await boundary in
      // the outer loop - if the blocked-marking loop isn't gated on
      // canBlockDownstream, React commits an intermediate 'blocked' render for
      // them even though execution never actually halts.
      expect(statusHistory.some((snapshot) => snapshot['Second'] === 'blocked')).toBe(false)
      expect(statusHistory.some((snapshot) => snapshot['Third'] === 'blocked')).toBe(false)
    })

    it('should halt execution and block downstream cells when a cell has an unresolved selection', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        { type: 'table', name: 'Processes', sql: 'SELECT process_id FROM processes', layout: { height: 'auto' } },
        { type: 'table', name: 'Details', sql: "SELECT * FROM logs WHERE process_id = '$Processes.selected.process_id'", layout: { height: 'auto' } },
        { type: 'table', name: 'Summary', sql: 'SELECT count(*) FROM logs', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
        })
      )

      // Wait for initial auto-execution to settle
      await waitFor(() => {
        expect(result.current.cellStates['Processes']?.status).toBe('success')
      })

      // Details should be blocked (references $Processes.selected.process_id but no row selected)
      expect(result.current.cellStates['Details'].status).toBe('blocked')
      expect(result.current.cellStates['Details'].error).toContain('Processes')

      // Summary should also be blocked because execution halted at Details
      expect(result.current.cellStates['Summary'].status).toBe('blocked')
    })

    describe('per-cell timeRange override', () => {
      it('overrides the server query window and $from/$to substitution', async () => {
        mockStreamQuery.mockReturnValue(createSuccessResults())

        const cells: CellConfig[] = [
          {
            type: 'table',
            name: 'Results',
            sql: "SELECT * FROM logs WHERE time >= '$from' AND time <= '$to'",
            timeRange: { from: '2023-06-01T00:00:00.000Z', to: '2023-06-02T00:00:00.000Z' },
            layout: { height: 'auto' },
          },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          })
        )

        await act(async () => {
          await result.current.executeCell(0)
        })

        expect(mockStreamQuery).toHaveBeenCalled()
        const callArgs = mockStreamQuery.mock.calls[0][0]
        expect(callArgs.begin).toBe('2023-06-01T00:00:00.000Z')
        expect(callArgs.end).toBe('2023-06-02T00:00:00.000Z')
        expect(callArgs.params).toEqual({
          begin: '2023-06-01T00:00:00.000Z',
          end: '2023-06-02T00:00:00.000Z',
        })
        expect(callArgs.sql).toContain("'2023-06-01T00:00:00.000Z'")
        expect(callArgs.sql).toContain("'2023-06-02T00:00:00.000Z'")
      })

      it('falls back to the global range when timeRange is unset', async () => {
        mockStreamQuery.mockReturnValue(createSuccessResults())

        const cells: CellConfig[] = [
          { type: 'table', name: 'Results', sql: 'SELECT 1', layout: { height: 'auto' } },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          })
        )

        await act(async () => {
          await result.current.executeCell(0)
        })

        const callArgs = mockStreamQuery.mock.calls[0][0]
        expect(callArgs.begin).toBe('2024-01-01T00:00:00.000Z')
        expect(callArgs.end).toBe('2024-01-02T00:00:00.000Z')
      })

      it('sets the cell to error status when the override is unparseable', async () => {
        const cells: CellConfig[] = [
          {
            type: 'table',
            name: 'Results',
            sql: 'SELECT 1',
            timeRange: { from: 'not-a-time', to: '' },
            layout: { height: 'auto' },
          },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          })
        )

        await act(async () => {
          await result.current.executeCell(0)
        })

        expect(result.current.cellStates['Results'].status).toBe('error')
        expect(mockStreamQuery).not.toHaveBeenCalled()
      })

      it('blocks when the timeRange override references an unresolved row selection', async () => {
        mockStreamQuery.mockReturnValue(createSuccessResults())

        const cells: CellConfig[] = [
          { type: 'table', name: 'Processes', sql: 'SELECT process_id FROM processes', layout: { height: 'auto' } },
          {
            type: 'table',
            name: 'Details',
            sql: 'SELECT * FROM logs',
            timeRange: { from: '$Processes.selected.start_time', to: 'now' },
            layout: { height: 'auto' },
          },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          })
        )

        await waitFor(() => {
          expect(result.current.cellStates['Processes']?.status).toBe('success')
        })

        expect(result.current.cellStates['Details'].status).toBe('blocked')
        expect(result.current.cellStates['Details'].error).toContain('Processes')
      })

      it('does not block a notebook-source cell whose timeRange override references an unresolved row selection', async () => {
        mockFetchQueryIPC.mockResolvedValue(new Uint8Array([1]))
        const engine = createMockEngine()

        const cells: CellConfig[] = [
          { type: 'table', name: 'Processes', sql: 'SELECT process_id FROM processes', layout: { height: 'auto' } },
          {
            type: 'table',
            name: 'Details',
            sql: 'SELECT * FROM Processes',
            dataSource: 'notebook',
            timeRange: { from: '$Processes.selected.start_time', to: 'now' },
            layout: { height: 'auto' },
          },
        ]
        const variableValuesRef = createVariableValuesRef()

        const { result } = renderHook(() =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
            engine,
          })
        )

        await waitFor(() => {
          expect(result.current.cellStates['Details']?.status).toBe('success')
        })

        expect(result.current.cellStates['Details'].error).toBeUndefined()
      })
    })
  })

  describe('migrateCellState', () => {
    it('should move cell state to new name', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        { type: 'table', name: 'OldName', sql: 'SELECT 1', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
        })
      )

      await act(async () => {
        await result.current.executeCell(0)
      })

      expect(result.current.cellStates['OldName'].status).toBe('success')

      act(() => {
        result.current.migrateCellState('OldName', 'NewName')
      })

      expect(result.current.cellStates['OldName']).toBeUndefined()
      expect(result.current.cellStates['NewName'].status).toBe('success')
    })

    it('should handle migrating non-existent state', () => {
      const cells: CellConfig[] = []
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
        })
      )

      // Should not throw
      act(() => {
        result.current.migrateCellState('NonExistent', 'NewName')
      })

      expect(result.current.cellStates).toEqual({})
    })
  })

  describe('removeCellState', () => {
    it('should remove cell state', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        { type: 'table', name: 'ToDelete', sql: 'SELECT 1', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
        })
      )

      await act(async () => {
        await result.current.executeCell(0)
      })

      expect(result.current.cellStates['ToDelete']).toBeDefined()

      act(() => {
        result.current.removeCellState('ToDelete')
      })

      expect(result.current.cellStates['ToDelete']).toBeUndefined()
    })
  })

  describe('refresh trigger', () => {
    it('should re-execute all cells when refreshTrigger changes', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        { type: 'table', name: 'Query', sql: 'SELECT 1', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result, rerender } = renderHook(
        ({ refreshTrigger }) =>
          useCellExecution({
            cells,
            rawTimeRange: defaultRawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger,
          }),
        { initialProps: { refreshTrigger: 0 } }
      )

      // Wait for initial execution
      await waitFor(() => {
        expect(result.current.cellStates['Query']?.status).toBe('success')
      })

      const callCountAfterInitial = mockStreamQuery.mock.calls.length

      // Trigger refresh
      await act(async () => {
        rerender({ refreshTrigger: 1 })
        await new Promise((resolve) => setTimeout(resolve, 10))
      })

      await waitFor(() => {
        expect(mockStreamQuery.mock.calls.length).toBeGreaterThan(callCountAfterInitial)
      })
    })
  })

  describe('time range change', () => {
    it('should re-execute all cells when rawTimeRange changes', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        { type: 'table', name: 'Query', sql: 'SELECT 1', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result, rerender } = renderHook(
        ({ rawTimeRange }) =>
          useCellExecution({
            cells,
            rawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          }),
        { initialProps: { rawTimeRange: defaultRawTimeRange } }
      )

      // Wait for initial execution
      await waitFor(() => {
        expect(result.current.cellStates['Query']?.status).toBe('success')
      })

      const callCountAfterInitial = mockStreamQuery.mock.calls.length

      // Change time range
      await act(async () => {
        rerender({ rawTimeRange: { from: '2024-02-01T00:00:00Z', to: '2024-02-02T00:00:00Z' } })
        await new Promise((resolve) => setTimeout(resolve, 10))
      })

      await waitFor(() => {
        expect(mockStreamQuery.mock.calls.length).toBeGreaterThan(callCountAfterInitial)
      })
    })

    it('should not re-execute when rawTimeRange object changes but values stay the same', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        { type: 'table', name: 'Query', sql: 'SELECT 1', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result, rerender } = renderHook(
        ({ rawTimeRange }) =>
          useCellExecution({
            cells,
            rawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          }),
        { initialProps: { rawTimeRange: defaultRawTimeRange } }
      )

      // Wait for initial execution
      await waitFor(() => {
        expect(result.current.cellStates['Query']?.status).toBe('success')
      })

      const callCountAfterInitial = mockStreamQuery.mock.calls.length

      // Pass new object with same values
      await act(async () => {
        rerender({ rawTimeRange: { ...defaultRawTimeRange } })
        await new Promise((resolve) => setTimeout(resolve, 10))
      })

      // Should NOT have additional calls
      expect(mockStreamQuery.mock.calls.length).toBe(callCountAfterInitial)
    })

    it('should re-execute when only from changes', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        { type: 'table', name: 'Query', sql: 'SELECT 1', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result, rerender } = renderHook(
        ({ rawTimeRange }) =>
          useCellExecution({
            cells,
            rawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          }),
        { initialProps: { rawTimeRange: defaultRawTimeRange } }
      )

      // Wait for initial execution
      await waitFor(() => {
        expect(result.current.cellStates['Query']?.status).toBe('success')
      })

      const callCountAfterInitial = mockStreamQuery.mock.calls.length

      // Change only from
      await act(async () => {
        rerender({ rawTimeRange: { from: '2024-01-01T12:00:00Z', to: defaultRawTimeRange.to } })
        await new Promise((resolve) => setTimeout(resolve, 10))
      })

      await waitFor(() => {
        expect(mockStreamQuery.mock.calls.length).toBeGreaterThan(callCountAfterInitial)
      })
    })

    it('should re-execute when only to changes', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        { type: 'table', name: 'Query', sql: 'SELECT 1', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result, rerender } = renderHook(
        ({ rawTimeRange }) =>
          useCellExecution({
            cells,
            rawTimeRange,
            variableValuesRef,
            setVariableValue: vi.fn(),
            refreshTrigger: 0,
          }),
        { initialProps: { rawTimeRange: defaultRawTimeRange } }
      )

      // Wait for initial execution
      await waitFor(() => {
        expect(result.current.cellStates['Query']?.status).toBe('success')
      })

      const callCountAfterInitial = mockStreamQuery.mock.calls.length

      // Change only to
      await act(async () => {
        rerender({ rawTimeRange: { from: defaultRawTimeRange.from, to: '2024-01-02T12:00:00Z' } })
        await new Promise((resolve) => setTimeout(resolve, 10))
      })

      await waitFor(() => {
        expect(mockStreamQuery.mock.calls.length).toBeGreaterThan(callCountAfterInitial)
      })
    })
  })

  describe('datasource variable resolution', () => {
    it('should resolve $varname in cell dataSource to variable value', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        {
          type: 'variable',
          name: 'Env',
          variableType: 'datasource',
          layout: { height: 'auto' },
        },
        {
          type: 'table',
          name: 'Results',
          sql: 'SELECT * FROM logs',
          dataSource: '$Env',
          layout: { height: 'auto' },
        },
      ]
      const variableValuesRef = createVariableValuesRef({ Env: 'production' })

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
        })
      )

      await act(async () => {
        await result.current.executeCell(1)
      })

      expect(mockStreamQuery).toHaveBeenCalled()
      const callArgs = mockStreamQuery.mock.calls[0][0]
      expect(callArgs.dataSource).toBe('production')
    })

    it('should fall back to notebook dataSource when referenced variable is missing', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        {
          type: 'table',
          name: 'Results',
          sql: 'SELECT * FROM logs',
          dataSource: '$Missing',
          layout: { height: 'auto' },
        },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
          dataSource: 'fallback-source',
        })
      )

      await act(async () => {
        await result.current.executeCell(0)
      })

      expect(mockStreamQuery).toHaveBeenCalled()
      const callArgs = mockStreamQuery.mock.calls[0][0]
      expect(callArgs.dataSource).toBe('fallback-source')
    })

    it('should use literal dataSource when it does not start with $', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        {
          type: 'table',
          name: 'Results',
          sql: 'SELECT * FROM logs',
          dataSource: 'my-source',
          layout: { height: 'auto' },
        },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
          dataSource: 'default-source',
        })
      )

      await act(async () => {
        await result.current.executeCell(0)
      })

      expect(mockStreamQuery).toHaveBeenCalled()
      const callArgs = mockStreamQuery.mock.calls[0][0]
      expect(callArgs.dataSource).toBe('my-source')
    })
  })

  describe('loading state', () => {
    it('should set loading status before executing', async () => {
      let resolveQuery: () => void
      const queryPromise = new Promise<void>((resolve) => {
        resolveQuery = resolve
      })

      mockStreamQuery.mockImplementation(async function* () {
        await queryPromise
        yield { type: 'done' }
      })

      const cells: CellConfig[] = [
        { type: 'table', name: 'Slow', sql: 'SELECT 1', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
        })
      )

      // Start execution but don't await
      let executePromise: Promise<boolean>
      act(() => {
        executePromise = result.current.executeCell(0)
      })

      // Check loading state
      await waitFor(() => {
        expect(result.current.cellStates['Slow']?.status).toBe('loading')
      })

      // Resolve and complete
      await act(async () => {
        resolveQuery!()
        await executePromise
      })

      expect(result.current.cellStates['Slow'].status).toBe('success')
    })
  })

  describe('WASM engine integration', () => {
    it('should route notebook data source to engine.execute_and_register', async () => {
      const engine = createMockEngine()

      const cells: CellConfig[] = [
        { type: 'table', name: 'Local', sql: 'SELECT * FROM other_cell', dataSource: 'notebook', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
          engine,
        })
      )

      await act(async () => {
        await result.current.executeCell(0)
      })

      expect(engine.execute_and_register).toHaveBeenCalledWith(
        expect.stringContaining('SELECT'),
        'Local'
      )
      expect(mockStreamQuery).not.toHaveBeenCalled()
      expect(mockFetchQueryIPC).not.toHaveBeenCalled()
      expect(result.current.cellStates['Local'].status).toBe('success')
      expect(result.current.cellStates['Local'].data.length).toBeGreaterThan(0)
    })

    it('should use fetchQueryIPC and register result in engine for remote cells', async () => {
      const mockIpcBytes = new Uint8Array([10, 20, 30])
      mockFetchQueryIPC.mockResolvedValue(mockIpcBytes)
      const engine = createMockEngine()

      const cells: CellConfig[] = [
        { type: 'table', name: 'Remote', sql: 'SELECT * FROM logs', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
          engine,
          notebookName: 'My Notebook',
        })
      )

      await act(async () => {
        await result.current.executeCell(0)
      })

      expect(mockFetchQueryIPC).toHaveBeenCalled()
      expect(engine.register_table).toHaveBeenCalledWith('Remote', mockIpcBytes)
      expect(mockStreamQuery).not.toHaveBeenCalled()
      expect(result.current.cellStates['Remote'].status).toBe('success')
      expect(result.current.cellStates['Remote'].data.length).toBeGreaterThan(0)
      const callArgs = mockFetchQueryIPC.mock.calls[0][0]
      expect(callArgs.notebook).toBe('My Notebook')
      expect(callArgs.cell).toBe('Remote')
    })

    it('should fall back to streamQuery when no engine is present', async () => {
      mockStreamQuery.mockReturnValue(createSuccessResults())

      const cells: CellConfig[] = [
        { type: 'table', name: 'NoEngine', sql: 'SELECT 1', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
          engine: null,
        })
      )

      await act(async () => {
        await result.current.executeCell(0)
      })

      expect(mockStreamQuery).toHaveBeenCalled()
      expect(mockFetchQueryIPC).not.toHaveBeenCalled()
      expect(result.current.cellStates['NoEngine'].status).toBe('success')
    })

    it('should call engine.reset() on full re-execution from cell 0', async () => {
      mockFetchQueryIPC.mockResolvedValue(new Uint8Array([1]))
      const engine = createMockEngine()

      const cells: CellConfig[] = [
        { type: 'table', name: 'First', sql: 'SELECT 1', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
          engine,
        })
      )

      // Wait for initial auto-execution
      await waitFor(() => {
        expect(result.current.cellStates['First']?.status).toBe('success')
      })

      ;(engine.reset as Mock).mockClear()

      await act(async () => {
        await result.current.executeFromCell(0)
      })

      expect(engine.reset).toHaveBeenCalledTimes(1)
    })

    it('should not call engine.reset() when executing from a non-zero index', async () => {
      mockFetchQueryIPC.mockResolvedValue(new Uint8Array([1]))
      const engine = createMockEngine()

      const cells: CellConfig[] = [
        { type: 'table', name: 'First', sql: 'SELECT 1', layout: { height: 'auto' } },
        { type: 'table', name: 'Second', sql: 'SELECT 2', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
          engine,
        })
      )

      await waitFor(() => {
        expect(result.current.cellStates['Second']?.status).toBe('success')
      })

      ;(engine.reset as Mock).mockClear()

      await act(async () => {
        await result.current.executeFromCell(1)
      })

      expect(engine.reset).not.toHaveBeenCalled()
    })

    it('should error when notebook data source is used without engine', async () => {
      const cells: CellConfig[] = [
        { type: 'table', name: 'NoEngine', sql: 'SELECT * FROM other', dataSource: 'notebook', layout: { height: 'auto' } },
      ]
      const variableValuesRef = createVariableValuesRef()

      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
          engine: null,
        })
      )

      await act(async () => {
        await result.current.executeCell(0)
      })

      expect(result.current.cellStates['NoEngine'].status).toBe('error')
      expect(result.current.cellStates['NoEngine'].error).toContain('WASM engine not loaded')
    })
  })
  describe('cancellation', () => {
    function deferred<T = void>() {
      let resolve!: (v: T) => void
      let reject!: (e: unknown) => void
      const promise = new Promise<T>((res, rej) => {
        resolve = res
        reject = rej
      })
      return { promise, resolve, reject }
    }

    const tableCell = (name: string, extra: Record<string, unknown> = {}) =>
      ({ type: 'table', name, sql: 'SELECT 1', layout: { height: 'auto' }, ...extra }) as CellConfig

    function setup(cells: CellConfig[], engine?: NotebookQueryEngine) {
      const variableValuesRef = createVariableValuesRef()
      return renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue: vi.fn(),
          refreshTrigger: 0,
          engine: engine ?? null,
        })
      )
    }

    // Each call to the mocked streamQuery blocks on the next gate in the list.
    function gateStreams(gates: ReturnType<typeof deferred>[], signals: AbortSignal[] = []) {
      let call = 0
      mockStreamQuery.mockImplementation(async function* (_params: unknown, signal: AbortSignal) {
        signals.push(signal)
        await gates[call++].promise
        yield { type: 'done' }
      })
    }

    it('aborts the in-flight signal and marks the cell cancelled, keeping previous data', async () => {
      mockStreamQuery.mockImplementationOnce(() => createSuccessResults())
      const gate = deferred()
      const signals: AbortSignal[] = []
      const { result } = setup([tableCell('A')])

      await act(async () => {
        await result.current.executeCell(0)
      })
      const previousData = result.current.cellStates['A'].data
      expect(previousData.length).toBeGreaterThan(0)

      gateStreams([gate], signals)
      let pending!: Promise<boolean>
      act(() => {
        pending = result.current.executeCell(0)
      })
      await waitFor(() => expect(result.current.cellStates['A'].status).toBe('loading'))

      act(() => {
        result.current.cancelExecution()
      })
      expect(signals[0].aborted).toBe(true)
      expect(result.current.cellStates['A'].status).toBe('cancelled')
      expect(result.current.cellStates['A'].data).toBe(previousData)

      await act(async () => {
        gate.resolve()
        await pending
      })
      expect(result.current.cellStates['A'].status).toBe('cancelled')
    })

    it('stops the loop mid-run without marking later cells blocked', async () => {
      const gate = deferred()
      gateStreams([gate])
      const { result } = setup([tableCell('A'), tableCell('B'), tableCell('C')])

      let run!: Promise<void>
      act(() => {
        run = result.current.executeFromCell(0)
      })
      await waitFor(() => expect(result.current.cellStates['A']?.status).toBe('loading'))

      act(() => {
        result.current.cancelExecution()
      })
      await act(async () => {
        gate.resolve()
        await run
      })

      expect(result.current.cellStates['A'].status).toBe('cancelled')
      expect(result.current.cellStates['B']).toBeUndefined()
      expect(result.current.cellStates['C']).toBeUndefined()
      expect(mockStreamQuery).toHaveBeenCalledTimes(1)
    })

    it('does not let a late result or onExecutionComplete overwrite cancelled', async () => {
      const gate = deferred()
      const engine = createMockEngine({
        execute_and_register: vi.fn().mockReturnValue(gate.promise),
      })
      const setVariableValue = vi.fn()
      const cells: CellConfig[] = [
        { type: 'variable', name: 'V', variableType: 'combobox', sql: 'SELECT 1', dataSource: 'notebook', layout: { height: 'auto' } } as CellConfig,
      ]
      const variableValuesRef = createVariableValuesRef()
      const { result } = renderHook(() =>
        useCellExecution({
          cells,
          rawTimeRange: defaultRawTimeRange,
          variableValuesRef,
          setVariableValue,
          refreshTrigger: 0,
          engine,
        })
      )

      let pending!: Promise<boolean>
      act(() => {
        pending = result.current.executeCell(0)
      })
      await waitFor(() => expect(result.current.cellStates['V'].status).toBe('loading'))
      act(() => {
        result.current.cancelExecution()
      })
      await act(async () => {
        gate.resolve(new Uint8Array([1]))
        expect(await pending).toBe(false)
      })

      expect(result.current.cellStates['V'].status).toBe('cancelled')
      expect(setVariableValue).not.toHaveBeenCalled()
      expect(engine.deregister_table).not.toHaveBeenCalled()
    })

    it('does not register a remote result in the engine after abort', async () => {
      const gate = deferred<Uint8Array>()
      mockFetchQueryIPC.mockReturnValue(gate.promise)
      const engine = createMockEngine()
      const { result } = setup([tableCell('A')], engine)

      let pending!: Promise<boolean>
      act(() => {
        pending = result.current.executeCell(0)
      })
      await waitFor(() => expect(result.current.cellStates['A'].status).toBe('loading'))
      act(() => {
        result.current.cancelExecution()
      })
      await act(async () => {
        gate.resolve(new Uint8Array([1]))
        await pending
      })

      expect(engine.register_table).not.toHaveBeenCalled()
    })

    it('does not register a runQueryAs result in the engine after abort', async () => {
      // A cell type whose execute calls runQueryAs directly
      const { getCellTypeMetadata } = await import('../cell-registry')
      const meta = getCellTypeMetadata('table') as unknown as { execute: unknown }
      const original = meta.execute
      const gate = deferred<Uint8Array>()
      mockFetchQueryIPC.mockReturnValue(gate.promise)
      meta.execute = async (_c: unknown, ctx: { runQueryAs: (s: string, t: string) => Promise<unknown> }) => ({
        data: [await ctx.runQueryAs('SELECT 1', 'extra')],
      })
      try {
        const engine = createMockEngine()
        const { result } = setup([tableCell('A')], engine)
        let pending!: Promise<boolean>
        act(() => {
          pending = result.current.executeCell(0)
        })
        await waitFor(() => expect(result.current.cellStates['A'].status).toBe('loading'))
        act(() => {
          result.current.cancelExecution()
        })
        await act(async () => {
          gate.resolve(new Uint8Array([1]))
          await pending
        })
        expect(engine.register_table).not.toHaveBeenCalled()
      } finally {
        meta.execute = original
      }
    })

    it('aborts the old query when the superseding run returns early as blocked', async () => {
      const gate = deferred()
      const signals: AbortSignal[] = []
      gateStreams([gate], signals)
      const { result } = setup([
        tableCell('A'),
        tableCell('B', { sql: 'SELECT $A.selected.id' }),
      ])

      let pending!: Promise<boolean>
      act(() => {
        pending = result.current.executeCell(0)
      })
      await waitFor(() => expect(result.current.cellStates['A'].status).toBe('loading'))

      await act(async () => {
        await result.current.executeFromCell(1)
      })
      expect(signals[0].aborted).toBe(true)
      expect(result.current.cellStates['B'].status).toBe('blocked')

      await act(async () => {
        gate.resolve()
        expect(await pending).toBe(false)
      })
      expect(result.current.cellStates['A'].status).toBe('cancelled')
      expect(result.current.cellStates['B'].status).toBe('blocked')
    })

    it('keeps the cell cancelled when a non-abort error arrives after cancel', async () => {
      const gate = deferred()
      mockStreamQuery.mockImplementation(async function* () {
        await gate.promise
        if (gate.promise) throw new Error('network down')
        yield { type: 'done' }
      })
      const { result } = setup([tableCell('A')])

      let pending!: Promise<boolean>
      act(() => {
        pending = result.current.executeCell(0)
      })
      await waitFor(() => expect(result.current.cellStates['A'].status).toBe('loading'))
      act(() => {
        result.current.cancelExecution()
      })
      await act(async () => {
        gate.resolve()
        await pending
      })

      expect(result.current.cellStates['A'].status).toBe('cancelled')
      expect(result.current.cellStates['A'].error).toBeUndefined()
    })

    it('ignores progress updates after cancel', async () => {
      const gate = deferred<Uint8Array>()
      let onProgress!: (p: { bytes: number; rows: number }) => void
      mockFetchQueryIPC.mockImplementation((_params: unknown, _signal: unknown, cb: typeof onProgress) => {
        onProgress = cb
        return gate.promise
      })
      const { result } = setup([tableCell('A')], createMockEngine())

      let pending!: Promise<boolean>
      act(() => {
        pending = result.current.executeCell(0)
      })
      await waitFor(() => expect(result.current.cellStates['A'].status).toBe('loading'))
      act(() => {
        result.current.cancelExecution()
      })
      act(() => {
        onProgress({ bytes: 10, rows: 1 })
      })
      expect(result.current.cellStates['A'].status).toBe('cancelled')
      expect(result.current.cellStates['A'].fetchProgress).toBeUndefined()

      await act(async () => {
        gate.resolve(new Uint8Array([1]))
        await pending
      })
    })

    it('still marks downstream cells blocked on a genuine failure', async () => {
      mockStreamQuery.mockImplementationOnce(() => createThrowingGenerator('boom'))
      const { result } = setup([tableCell('A'), tableCell('B')])

      await act(async () => {
        await result.current.executeFromCell(0)
      })

      expect(result.current.cellStates['A'].status).toBe('error')
      expect(result.current.cellStates['B'].status).toBe('blocked')
    })

    it('still blocks downstream cells when a macro is unresolved', async () => {
      mockStreamQuery.mockImplementation(() => createSuccessResults())
      const { result } = setup([
        tableCell('A'),
        tableCell('B', { sql: 'SELECT $A.selected.id' }),
        tableCell('C'),
      ])

      await act(async () => {
        await result.current.executeFromCell(0)
      })

      expect(result.current.cellStates['B'].status).toBe('blocked')
      expect(result.current.cellStates['C'].status).toBe('blocked')
    })

    it('stops the old loop when a new executeFromCell starts', async () => {
      const gates = [deferred(), deferred(), deferred()]
      gateStreams(gates)
      const { result } = setup([tableCell('A'), tableCell('B')])

      let first!: Promise<void>
      let second!: Promise<void>
      act(() => {
        first = result.current.executeFromCell(0)
      })
      await waitFor(() => expect(mockStreamQuery).toHaveBeenCalledTimes(1))
      act(() => {
        second = result.current.executeFromCell(0)
      })
      await waitFor(() => expect(mockStreamQuery).toHaveBeenCalledTimes(2))

      await act(async () => {
        gates.forEach((g) => g.resolve())
        await Promise.all([first, second])
      })

      // A ran twice (old loop's, new loop's); B only once, from the new loop
      expect(mockStreamQuery).toHaveBeenCalledTimes(3)
      expect(result.current.cellStates['B'].status).toBe('success')
    })

    it('a direct executeCell supersedes a running loop without blocking downstream', async () => {
      const gates = [deferred(), deferred()]
      gateStreams(gates)
      const { result } = setup([tableCell('A'), tableCell('B'), tableCell('C')])

      let loop!: Promise<void>
      let direct!: Promise<boolean>
      act(() => {
        loop = result.current.executeFromCell(0)
      })
      await waitFor(() => expect(mockStreamQuery).toHaveBeenCalledTimes(1))
      act(() => {
        direct = result.current.executeCell(2)
      })
      await waitFor(() => expect(mockStreamQuery).toHaveBeenCalledTimes(2))

      await act(async () => {
        gates.forEach((g) => g.resolve())
        await Promise.all([loop, direct])
      })

      expect(result.current.cellStates['A'].status).toBe('cancelled')
      expect(result.current.cellStates['B']).toBeUndefined()
      expect(result.current.cellStates['C'].status).toBe('success')
    })

    it('a direct executeCell during a pending cell leaves the pending cell cancelled', async () => {
      const gates = [deferred(), deferred()]
      gateStreams(gates)
      const { result } = setup([tableCell('A'), tableCell('B')])

      let a!: Promise<boolean>
      let b!: Promise<boolean>
      act(() => {
        b = result.current.executeCell(1)
      })
      await waitFor(() => expect(result.current.cellStates['B'].status).toBe('loading'))
      act(() => {
        a = result.current.executeCell(0)
      })
      await waitFor(() => expect(result.current.cellStates['A'].status).toBe('loading'))
      expect(result.current.cellStates['B'].status).toBe('cancelled')

      await act(async () => {
        gates.forEach((g) => g.resolve())
        await Promise.all([a, b])
      })
      expect(result.current.cellStates['A'].status).toBe('success')
      expect(result.current.cellStates['B'].status).toBe('cancelled')
    })
  })
})

describe('useCellExecution admin mode', () => {
  const rawTimeRange = { from: '2024-01-01T00:00:00Z', to: '2024-01-02T00:00:00Z' }
  const sqlCells: CellConfig[] = [
    { type: 'table', name: 'T', sql: 'SELECT 1', layout: { height: 'auto' } } as CellConfig,
  ]
  const noEngineVars = { current: {} as Record<string, never> }

  beforeEach(() => {
    vi.clearAllMocks()
    mockStreamQuery.mockImplementation(() => createSuccessResults())
    mockFetchQueryIPC.mockResolvedValue(new Uint8Array([1]))
  })

  function render(props: { adminMode: boolean; engine?: NotebookQueryEngine | null; range?: typeof rawTimeRange; refreshTrigger?: number; cells?: CellConfig[] }) {
    return renderHook(
      (p: typeof props) =>
        useCellExecution({
          cells: p.cells ?? sqlCells,
          rawTimeRange: p.range ?? rawTimeRange,
          variableValuesRef: noEngineVars,
          setVariableValue: vi.fn(),
          refreshTrigger: p.refreshTrigger ?? 0,
          dataSource: 'remote',
          engine: p.engine ?? null,
          adminMode: p.adminMode,
        }),
      { initialProps: props }
    )
  }

  it('sends adminMode on the streaming path', async () => {
    const { result } = render({ adminMode: true })
    await act(async () => {
      await result.current.executeCell(0)
    })
    expect(mockStreamQuery.mock.calls[0][0].adminMode).toBe(true)
  })

  it('sends adminMode on the IPC path', async () => {
    const { result } = render({ adminMode: true, engine: createMockEngine() })
    await act(async () => {
      await result.current.executeCell(0)
    })
    expect(mockFetchQueryIPC.mock.calls[0][0].adminMode).toBe(true)
  })

  it('does not send adminMode when off', async () => {
    const { result } = render({ adminMode: false })
    await act(async () => {
      await result.current.executeCell(0)
    })
    expect(mockStreamQuery.mock.calls[0][0].adminMode).toBe(false)
  })

  it('flipping the mode runs nothing', async () => {
    const { rerender } = render({ adminMode: false })
    rerender({ adminMode: true })
    rerender({ adminMode: false })
    await act(async () => {})
    expect(mockStreamQuery).not.toHaveBeenCalled()
  })

  it('a time-range change does not execute, but a refresh does', async () => {
    const engine = createMockEngine()
    const { rerender } = render({ adminMode: true, engine })
    await act(async () => {})
    expect(mockFetchQueryIPC).not.toHaveBeenCalled()

    rerender({ adminMode: true, engine, range: { from: 'now-1h', to: 'now' } })
    await act(async () => {})
    expect(mockFetchQueryIPC).not.toHaveBeenCalled()

    rerender({ adminMode: true, engine, range: { from: 'now-1h', to: 'now' }, refreshTrigger: 1 })
    await waitFor(() => expect(mockFetchQueryIPC).toHaveBeenCalled())
  })

  it('the initial run is consumed while on and not replayed afterwards', async () => {
    const engine = createMockEngine()
    const { rerender } = render({ adminMode: true, engine })
    await act(async () => {})
    rerender({ adminMode: false, engine })
    await act(async () => {})
    // A later time-range change after the mode is off must not run anything via the mount effect.
    rerender({ adminMode: false, engine, cells: [...sqlCells] })
    await act(async () => {})
    expect(mockFetchQueryIPC).not.toHaveBeenCalled()
    expect(engine.reset).not.toHaveBeenCalled()
  })

  it('a run started with the mode off keeps it off when the mode is flipped mid-run', async () => {
    const cells = [
      ...sqlCells,
      { type: 'table', name: 'U', sql: 'SELECT 2', layout: { height: 'auto' } } as CellConfig,
    ]
    let release!: () => void
    const gate = new Promise<void>((r) => { release = r })
    mockStreamQuery.mockImplementationOnce(async function* () {
      await gate
      yield* createSuccessResults()
    })
    const { result, rerender } = render({ adminMode: false, cells })
    let run!: Promise<void>
    act(() => {
      run = result.current.executeFromCell(0)
    })
    await waitFor(() => expect(mockStreamQuery).toHaveBeenCalledTimes(1))
    rerender({ adminMode: true, cells })
    await act(async () => {
      release()
      await run
    })
    expect(mockStreamQuery).toHaveBeenCalledTimes(2)
    for (const call of mockStreamQuery.mock.calls) {
      expect(call[0].adminMode).toBe(false)
    }
  })

  it('a selection change does not execute downstream cells', async () => {
    const cells = [
      ...sqlCells,
      { type: 'table', name: 'U', sql: 'SELECT 2', layout: { height: 'auto' } } as CellConfig,
    ]
    const { result } = render({ adminMode: true, cells })
    await act(async () => {
      result.current.updateCellSelection('T', { a: 1 })
    })
    expect(result.current.cellSelectionsRef.current['T']).toEqual({ a: 1 })
    expect(mockStreamQuery).not.toHaveBeenCalled()
  })
})

describe('useCellExecution run time range', () => {
  const relativeRange = { from: 'now-7d', to: 'now' }
  const macroSql = "SELECT * FROM logs WHERE time >= '$from' AND time <= '$to'"
  const noEngineVars = { current: {} as Record<string, never> }

  function tableCell(name: string, extra: Partial<CellConfig> = {}): CellConfig {
    return { type: 'table', name, sql: macroSql, layout: { height: 'auto' }, ...extra } as CellConfig
  }

  function render(cells: CellConfig[]) {
    return renderHook(() =>
      useCellExecution({
        cells,
        rawTimeRange: relativeRange,
        variableValuesRef: noEngineVars,
        setVariableValue: vi.fn(),
        refreshTrigger: 0,
        dataSource: 'remote',
        engine: null,
      })
    )
  }

  beforeEach(() => {
    vi.clearAllMocks()
    vi.useFakeTimers({ toFake: ['Date'] })
    vi.setSystemTime(new Date('2024-06-01T12:00:00Z'))
    // Advance the clock on every query so per-cell resolution of `now` would drift
    mockStreamQuery.mockImplementation(() => {
      vi.setSystemTime(Date.now() + 5000)
      return createSuccessResults()
    })
  })

  afterEach(() => {
    vi.useRealTimers()
  })

  it('shares one resolved range across every cell of a run', async () => {
    const { result } = render([tableCell('A'), tableCell('B'), tableCell('C')])
    mockStreamQuery.mockClear()
    await act(async () => {
      await result.current.executeFromCell(0)
    })
    const calls = mockStreamQuery.mock.calls.map((c) => c[0])
    expect(calls).toHaveLength(3)
    for (const call of calls) {
      expect(call.begin).toBe(calls[0].begin)
      expect(call.end).toBe(calls[0].end)
      expect(call.params).toEqual(calls[0].params)
      expect(call.sql).toContain(`'${calls[0].begin}'`)
      expect(call.sql).toContain(`'${calls[0].end}'`)
    }
  })

  it('resolves a new now for each run', async () => {
    const { result } = render([tableCell('A'), tableCell('B')])
    mockStreamQuery.mockClear()
    await act(async () => {
      await result.current.executeFromCell(0)
    })
    const firstEnd = mockStreamQuery.mock.calls[0][0].end
    mockStreamQuery.mockClear()
    await act(async () => {
      await result.current.executeFromCell(0)
    })
    const secondEnd = mockStreamQuery.mock.calls[0][0].end
    expect(new Date(secondEnd).getTime()).toBeGreaterThan(new Date(firstEnd).getTime())
  })

  it('resolves a fresh range for a single executeCell', async () => {
    const { result } = render([tableCell('A'), tableCell('B')])
    mockStreamQuery.mockClear()
    await act(async () => {
      await result.current.executeFromCell(0)
    })
    const runEnd = mockStreamQuery.mock.calls[0][0].end
    mockStreamQuery.mockClear()
    await act(async () => {
      await result.current.executeCell(1)
    })
    expect(new Date(mockStreamQuery.mock.calls[0][0].end).getTime()).toBeGreaterThan(
      new Date(runEnd).getTime()
    )
  })

  it('keeps a per-cell override while other cells share the run range', async () => {
    const override = { from: '2023-06-01T00:00:00.000Z', to: '2023-06-02T00:00:00.000Z' }
    const { result } = render([
      tableCell('A'),
      tableCell('B', { timeRange: override }),
      tableCell('C'),
    ])
    mockStreamQuery.mockClear()
    await act(async () => {
      await result.current.executeFromCell(0)
    })
    const calls = mockStreamQuery.mock.calls.map((c) => c[0])
    expect(calls).toHaveLength(3)
    expect(calls[1].begin).toBe(override.from)
    expect(calls[1].end).toBe(override.to)
    expect(calls[2].begin).toBe(calls[0].begin)
    expect(calls[2].end).toBe(calls[0].end)
    expect(calls[0].end).not.toBe(override.to)
  })
})
