const mockRunChatTurn = jest.fn();
const mockExecuteBatch = jest.fn();
const mockPartitionTools = jest.fn();
let currentResolveAll: ((results: unknown[]) => void) | null = null;
const mockSubmitToolResults = jest.fn((_requestId: string, results: unknown[]) => {
  currentResolveAll?.(results);
});
const createMockSessionHandle = (sessionId?: string) => ({
  runTurn: (request: any) => {
    return mockRunChatTurn(
      sessionId ?? request.sessionId,
      request.initialMessages,
      request.systemPrompt,
      request.projectRoot,
      request.allowBrowserTools,
      request.requestConfig,
      request.options,
      request.pipiOutputDir,
    );
  },
  submitToolResults: (...args: unknown[]) => mockSubmitToolResults(...args),
  cancel: jest.fn(),
  isTurnActive: jest.fn(() => true),
});

jest.mock('@/core/runtime', () => ({
  getSessionHandle: jest.fn((sessionId?: string) => createMockSessionHandle(sessionId)),
  submitSessionToolResults: (...args: unknown[]) => mockSubmitToolResults(...args),
  cancelSessionRuntime: jest.fn(),
  releaseSessionRuntime: jest.fn(),
}));

jest.mock('@/core/QueryEngine', () => ({
  runChatTurn: (...args: unknown[]) => mockRunChatTurn(...args),
}));

jest.mock('@/services/tools/toolMetadata', () => ({
  partitionToolsByMetadata: jest.fn(async (tools: any[]) => mockPartitionTools(tools)),
  toolNamesRequireWorkspace: jest.fn(async (names: string[]) => {
    return names.some((n) => [
      'read_file', 'write_file', 'create_directory', 'path_exists',
      'list_files', 'search_files', 'glob_search', 'grep_files',
      'execute_command', 'compile_typst_file', 'render_typst_to_pdf',
    ].includes(n));
  }),
}));

jest.mock('@/services/StreamingToolExecutor', () => ({
  StreamingToolExecutor: jest.fn().mockImplementation(() => ({
    executeBatch: (...args: unknown[]) => mockExecuteBatch(...args),
  })),
  partitionTools: (...args: unknown[]) => mockPartitionTools(...args),
}));

jest.mock('@/store', () => ({
  useSettingsStore: {
    getState: () => ({
      agentSettings: {},
      getActiveConfig: () => null,
    }),
  },
  useChatStore: {
    getState: () => ({
      sessions: [],
    }),
  },
}));

function createAsyncGenerator(events: unknown[]) {
  return (async function* generate() {
    for (const event of events) {
      if (event && typeof event === 'object' && '_resolveAll' in event) {
        currentResolveAll = (event as { _resolveAll?: (results: unknown[]) => void })._resolveAll ?? null;
      }
      yield event;
    }
  })();
}

describe('runHeadlessAgentTurn', () => {
  beforeEach(() => {
    jest.resetModules();
    jest.clearAllMocks();
    mockPartitionTools.mockImplementation((tools: unknown[]) => ({
      concurrent: tools,
      serial: [],
    }));
    mockExecuteBatch.mockResolvedValue({
      results: [
        {
          id: 'tool-2',
          content: 'file contents',
          is_error: false,
          execution_time_ms: 7,
        },
      ],
      totalExecutionTime: 1,
      errors: [],
    });
  });

  it('resolves a workDir for workspace-sensitive tools and merges manual tool results', async () => {
    const resolveAll = jest.fn();
    mockRunChatTurn.mockReturnValue(
      createAsyncGenerator([
        { type: 'status_update', message: 'planning' },
        { type: 'text_delta', content: 'Hello' },
        { type: 'reasoning_delta', content: ' step' },
        {
          type: 'tool_batch_request',
          tools: [
            { id: 'tool-1', name: 'get_current_workspace', arguments: '{}' },
            { id: 'tool-2', name: 'read_file', arguments: '{"path":"README.md"}' },
          ],
          _resolveAll: resolveAll,
        },
        {
          type: 'turn_complete',
          tokenUsage: {
            inputTokens: 10,
            outputTokens: 5,
            totalTokens: 15,
          },
        },
      ]),
    );

    const onStatus = jest.fn();
    const onTextDelta = jest.fn();
    const onReasoningDelta = jest.fn();
    const onToolSummary = jest.fn();
    const onAssistantMessage = jest.fn();
    const onToolCall = jest.fn();
    const onToolResult = jest.fn();
    const onWorkDirResolved = jest.fn();
    const resolveWorkDir = jest.fn().mockResolvedValue('/tmp/headless');

    const { runHeadlessAgentTurn } = await import('../agentRunner');
    const result = await runHeadlessAgentTurn({
      sessionId: 'session-1',
      initialMessages: [{ role: 'user', content: 'Summarize the repo' }],
      systemPrompt: 'system prompt',
      resolveWorkDir,
      onWorkDirResolved,
      onStatus,
      onTextDelta,
      onReasoningDelta,
      onToolSummary,
      onAssistantMessage,
      onToolCall,
      onToolResult,
    });

    expect(resolveWorkDir).toHaveBeenCalledTimes(1);
    expect(onWorkDirResolved).toHaveBeenCalledWith('/tmp/headless');
    expect(mockExecuteBatch).toHaveBeenCalledWith(
      [
        {
          id: 'tool-2',
          name: 'read_file',
          arguments: { path: 'README.md' },
        },
      ],
      expect.objectContaining({
        sessionId: 'session-1',
        workDir: '/tmp/headless',
        source: 'headless_agent',
      }),
    );
    expect(resolveAll).toHaveBeenCalledWith([
      {
        id: 'tool-1',
        content: JSON.stringify({
          work_dir: '/tmp/headless',
          message: 'Current working directory: /tmp/headless',
        }),
      },
      {
        id: 'tool-2',
        content: 'file contents',
      },
    ]);
    expect(onStatus).toHaveBeenCalledWith('planning');
    expect(onTextDelta).toHaveBeenCalledWith('Hello');
    expect(onReasoningDelta).toHaveBeenCalledWith(' step');
    expect(onToolSummary).toHaveBeenCalledWith(
      'get_current_workspace',
      JSON.stringify({
        work_dir: '/tmp/headless',
        message: 'Current working directory: /tmp/headless',
      }),
    );
    expect(onToolSummary).toHaveBeenCalledWith('read_file', 'file contents');
    expect(onToolCall).toHaveBeenNthCalledWith(1, {
      id: 'tool-1',
      name: 'get_current_workspace',
      arguments: '{}',
    });
    expect(onToolCall).toHaveBeenNthCalledWith(2, {
      id: 'tool-2',
      name: 'read_file',
      arguments: '{"path":"README.md"}',
    });
    expect(onToolResult).toHaveBeenNthCalledWith(1, {
      id: 'tool-1',
      name: 'get_current_workspace',
      result: JSON.stringify({
        work_dir: '/tmp/headless',
        message: 'Current working directory: /tmp/headless',
      }),
      durationMs: 0,
    });
    expect(onToolResult).toHaveBeenNthCalledWith(2, {
      id: 'tool-2',
      name: 'read_file',
      result: 'file contents',
      durationMs: 7,
    });
    expect(onAssistantMessage).toHaveBeenCalledWith('Hello');
    expect(result).toEqual({
      finalText: 'Hello',
      finalReasoning: ' step',
      tokenUsage: {
        inputTokens: 10,
        outputTokens: 5,
        totalTokens: 15,
      },
      toolBudgetSummary: expect.objectContaining({
        successfulCalls: 2,
        failedCalls: 0,
      }),
    });
  });

  it('returns a targeted error result for tools that are disallowed by the caller', async () => {
    const resolveAll = jest.fn();
    mockRunChatTurn.mockReturnValue(
      createAsyncGenerator([
        {
          type: 'tool_batch_request',
          tools: [
            { id: 'tool-1', name: 'write_file', arguments: '{"path":"README.md","content":"oops"}' },
          ],
          _resolveAll: resolveAll,
        },
        {
          type: 'turn_complete',
          tokenUsage: {
            inputTokens: 1,
            outputTokens: 1,
            totalTokens: 2,
          },
        },
      ]),
    );

    const onToolSummary = jest.fn();
    const onToolResult = jest.fn();

    const { runHeadlessAgentTurn } = await import('../agentRunner');
    await runHeadlessAgentTurn({
      sessionId: 'session-2',
      initialMessages: [{ role: 'user', content: 'Do a thing' }],
      systemPrompt: 'system prompt',
      allowedTools: ['ssh_exec'],
      onToolSummary,
      onToolResult,
    });

    expect(mockExecuteBatch).not.toHaveBeenCalled();
    expect(mockRunChatTurn).toHaveBeenCalledWith(
      'session-2',
      [{ role: 'user', content: 'Do a thing' }],
      expect.stringContaining('HARD RULE: do not call list_files.'),
      undefined,
      false,
      undefined,
      expect.objectContaining({
        allowedTools: ['ssh_exec'],
      }),
      undefined,
    );
    expect(resolveAll).toHaveBeenCalledWith([
      {
        id: 'tool-1',
        content: JSON.stringify({
          error: true,
          error_kind: 'tool_disabled',
          tool: 'write_file',
          message: 'Tool "write_file" is disabled for this AutoResearch run. Allowed tools: ssh_exec',
          cause: 'Allowed tools: ssh_exec',
        }),
      },
    ]);
    expect(onToolSummary).toHaveBeenCalledWith(
      'write_file',
      JSON.stringify({
        error: true,
        error_kind: 'tool_disabled',
        tool: 'write_file',
        message: 'Tool "write_file" is disabled for this AutoResearch run. Allowed tools: ssh_exec',
        cause: 'Allowed tools: ssh_exec',
      }),
    );
    expect(onToolResult).toHaveBeenCalledWith({
      id: 'tool-1',
      name: 'write_file',
      result: JSON.stringify({
        error: true,
        error_kind: 'tool_disabled',
        tool: 'write_file',
        message: 'Tool "write_file" is disabled for this AutoResearch run. Allowed tools: ssh_exec',
        cause: 'Allowed tools: ssh_exec',
      }),
      durationMs: 0,
    });
  });

  it('times out and cleans up when the underlying stream never resolves', async () => {
    const mockReturn = jest.fn().mockResolvedValue({ done: true, value: undefined });
    let passedSignal: AbortSignal | undefined;
    const iterator = {
      next: () => new Promise<IteratorResult<unknown>>(() => {}),
      return: mockReturn,
      [Symbol.asyncIterator]() {
        return this;
      },
    };
    mockRunChatTurn.mockImplementation((_a, _b, _c, _d, _e, _f, options) => {
      passedSignal = options?.signal;
      return iterator;
    });

    const { runHeadlessAgentTurn } = await import('../agentRunner');

    const promise = runHeadlessAgentTurn({
      sessionId: 'session-never-resolving',
      initialMessages: [{ role: 'user', content: 'Stalled' }],
      systemPrompt: 'system prompt',
      timeoutMs: 50,
    });

    await expect(promise).rejects.toThrow(/Headless agent turn timed out after \d+ms/);
    expect(mockReturn).toHaveBeenCalled();
    expect(passedSignal?.aborted).toBe(true);
  });

  it('aborts immediately when AbortSignal triggers during a never-resolving stream', async () => {
    const mockReturn = jest.fn().mockResolvedValue({ done: true, value: undefined });
    const iterator = {
      next: () => new Promise<IteratorResult<unknown>>(() => {}),
      return: mockReturn,
      [Symbol.asyncIterator]() {
        return this;
      },
    };
    mockRunChatTurn.mockReturnValue(iterator);

    const controller = new AbortController();
    const { runHeadlessAgentTurn } = await import('../agentRunner');

    const promise = runHeadlessAgentTurn({
      sessionId: 'session-never-resolving-abort',
      initialMessages: [{ role: 'user', content: 'Abort test' }],
      systemPrompt: 'system prompt',
      timeoutMs: 10000,
      signal: controller.signal,
    });

    setTimeout(() => {
      controller.abort();
    }, 20);

    await expect(promise).rejects.toThrow('Headless agent turn aborted');
    expect(mockReturn).toHaveBeenCalled();
  });

  it('aborts signal when getNextEngineEvent timeout promise rejects during never resolving next', async () => {
    const mockReturn = jest.fn().mockResolvedValue({ done: true, value: undefined });
    let passedSignal: AbortSignal | undefined;
    const iterator = {
      next: () => new Promise<IteratorResult<unknown>>(() => {}), // never resolving next
      return: mockReturn,
      [Symbol.asyncIterator]() {
        return this;
      },
    };
    mockRunChatTurn.mockImplementation((_a, _b, _c, _d, _e, _f, options) => {
      passedSignal = options?.signal;
      return iterator;
    });

    const { runHeadlessAgentTurn } = await import('../agentRunner');

    const promise = runHeadlessAgentTurn({
      sessionId: 'session-never-resolving-catch-test',
      initialMessages: [{ role: 'user', content: 'Never resolving next' }],
      systemPrompt: 'system prompt',
      timeoutMs: 30,
    });

    await expect(promise).rejects.toThrow(/Headless agent turn timed out after \d+ms/);
    expect(passedSignal?.aborted).toBe(true);
    expect(mockReturn).toHaveBeenCalled();
  });

  it('rewrites tool arguments before execution when rewriteToolArguments is provided', async () => {
    const resolveAll = jest.fn();
    mockRunChatTurn.mockReturnValue(
      createAsyncGenerator([
        {
          type: 'tool_batch_request',
          tools: [
            { id: 'tool-2', name: 'read_file', arguments: '{"path":"/tmp/harness-smoke/train.py"}' },
          ],
          _resolveAll: resolveAll,
        },
        {
          type: 'turn_complete',
          tokenUsage: { inputTokens: 1, outputTokens: 1, totalTokens: 2 },
        },
      ]),
    );
    mockExecuteBatch.mockResolvedValue({
      results: [
        {
          id: 'tool-2',
          content: 'ok',
          is_error: false,
          execution_time_ms: 3,
        },
      ],
      totalExecutionTime: 3,
      errors: [],
    });

    const onToolCall = jest.fn();
    const { runHeadlessAgentTurn } = await import('../agentRunner');
    await runHeadlessAgentTurn({
      sessionId: 'session-rewrite',
      initialMessages: [{ role: 'user', content: 'Read train.py' }],
      systemPrompt: 'system prompt',
      workDir: '/tmp/research/iter/code',
      rewriteToolArguments: (args) => ({
        ...args,
        path: typeof args.path === 'string'
          ? args.path.replace('/tmp/harness-smoke', '/tmp/research/iter/code')
          : args.path,
      }),
      onToolCall,
    });

    expect(onToolCall).toHaveBeenCalledWith({
      id: 'tool-2',
      name: 'read_file',
      arguments: '{"path":"/tmp/research/iter/code/train.py"}',
    });
    expect(mockExecuteBatch).toHaveBeenCalledWith(
      [
        {
          id: 'tool-2',
          name: 'read_file',
          arguments: { path: '/tmp/research/iter/code/train.py' },
        },
      ],
      expect.objectContaining({
        sessionId: 'session-rewrite',
        workDir: '/tmp/research/iter/code',
      }),
    );
  });
});
