import { CoreClient } from '../CoreClient';
import {
  dispatchSwarmMemberRun,
  runSwarmMemberViaCore,
  type CoreSwarmDeps,
  type SwarmMemberRunInput,
} from '../coreSwarmAgentRunner';
import { resetCoreChatState } from '../coreChatRuntime';
import { ev, FakeTransport, tick } from './fakeTransport';
import * as repo from '@/services/swarm/repository';
import { sendMessage } from '@/services/swarm/messageService';
import { cancelMemberRun, isMemberRunActive } from '@/services/swarm/memberRuns';
import { disbandTeam } from '@/services/swarm/lifecycle';
import { expireAllPending } from '@/services/swarm/permissionBridge';
import { useUIStore } from '@/store/uiStore';

jest.mock('../cliCoreSeam', () => ({
  getSharedCoreClient: jest.fn(),
  readActiveProviderConfig: jest.fn(() => null),
  requestPermissionViaModal: jest.fn(async () => 'deny'),
  shouldUseCliCore: jest.fn(() => true),
}));

type Body = Record<string, unknown>;
let seq = 0;

function scriptTurns(t: FakeTransport, turns: Array<Body[] | ((n: number) => void)>) {
  let n = 0;
  t.handlers['turn.send'] = () => {
    const step = turns[n++] ?? [{ type: 'turn_complete' }];
    const turnId = `t${n}`;
    setTimeout(() => {
      if (typeof step === 'function') step(n);
      else step.forEach((b) => t.emit(ev(++seq, b, turnId)));
    }, 0);
    return { turnId };
  };
}

function setup(over: Partial<CoreSwarmDeps> = {}) {
  resetCoreChatState();
  seq = 0;
  const t = new FakeTransport();
  const client = new CoreClient(t, { reconnectDelayMs: 0, maxReconnectAttempts: 1 });
  const deps: Partial<CoreSwarmDeps> = { getClient: async () => client, getGlobalProvider: () => null, ...over };
  return { t, client, deps };
}

const text = (c: string): Body => ({ type: 'text_delta', content: c });
const done: Body = { type: 'turn_complete' };

let leaderId: string;
let memberId: string;
let teamId: string;

function seedSwarm() {
  const now = Date.now();
  teamId = 'team-1';
  leaderId = 'agent-leader';
  memberId = 'agent-member';
  repo.createTeam({
    id: teamId, name: 't', leaderId, status: 'active', sessionId: 'chat-1', createdAt: now, updatedAt: now,
  });
  repo.createAgent({
    id: leaderId, teamId, name: 'leader', role: 'leader', status: 'idle', sessionId: 'chat-1', createdAt: now, updatedAt: now,
  });
  repo.createAgent({
    id: memberId, teamId, name: 'alice', role: 'member', status: 'working', sessionId: 'chat-1', createdAt: now, updatedAt: now,
  });
}

function input(over: Partial<SwarmMemberRunInput> = {}): SwarmMemberRunInput {
  return { agentId: memberId, sessionId: 'chat-1', prompt: 'do the task', systemPrompt: 'be alice', ...over };
}

const transcriptOf = (id: string) => repo.getTranscriptForAgent(id);

describe('runSwarmMemberViaCore', () => {
  beforeEach(async () => {
    const storage = new Map<string, string>();
    Object.defineProperty(global, 'localStorage', {
      configurable: true,
      value: {
        getItem: (k: string) => storage.get(k) ?? null,
        setItem: (k: string, v: string) => void storage.set(k, v),
        removeItem: (k: string) => void storage.delete(k),
      },
    });
    await repo.clearAll();
    expireAllPending();
    useUIStore.setState({ permissionQueue: [], permissionLedger: [] });
    seedSwarm();
  });
  afterEach(async () => {
    expireAllPending();
    await repo.flushPendingSaveForTests();
    await repo.clearAll();
  });

  it('runs a member on its own core session with per-turn overrides and captures the transcript', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [[
      text('hello '),
      { type: 'tool_call', tool: { id: 'c1', name: 'read_file', arguments: '{"path":"a"}' } },
      { type: 'tool_result', id: 'c1', content: 'file body' },
      text('world'),
      done,
    ]]);
    const res = await runSwarmMemberViaCore(input({ workDir: '/w', model: 'm1', allowedTools: ['read_file'] }), deps);
    expect(res).toMatchObject({ success: true, content: 'hello world', turns: 1 });

    expect(t.callsOf('session.create')).toHaveLength(1);
    expect(t.callsOf('session.create')[0].params).toMatchObject({ projectFolder: '/w', model: 'm1' });
    expect(t.callsOf('turn.send')[0].params).toMatchObject({
      sessionId: 'core-s1',
      text: 'do the task',
      systemPrompt: 'be alice',
      permissionMode: 'allow-all',
      allowedTools: ['read_file'],
      model: 'm1',
    });
    const tx = transcriptOf(memberId);
    expect(tx.find((e) => e.eventType === 'tool_called')).toMatchObject({ toolName: 'read_file', content: '{"path":"a"}' });
    expect(tx.find((e) => e.eventType === 'tool_result')).toMatchObject({ toolName: 'read_file', content: 'file body' });
    expect(isMemberRunActive(memberId)).toBe(false);
  });

  it('delivers an inbox answer that arrives mid-run as a follow-up turn on the same core session', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [
      (n) => {
        // The leader answers while the member is still streaming its first turn.
        sendMessage({ teamId, fromAgentId: leaderId, toAgentId: memberId, messageType: 'answer', content: 'use port 8080' });
        [text('asked'), done].forEach((b) => t.emit(ev(++seq, b, `t${n}`)));
      },
      [text('final with 8080'), done],
    ]);
    const res = await runSwarmMemberViaCore(input(), deps);
    expect(res).toMatchObject({ success: true, content: 'final with 8080', turns: 2 });
    const sends = t.callsOf('turn.send');
    expect(sends).toHaveLength(2);
    expect(sends[1].params.sessionId).toBe(sends[0].params.sessionId);
    expect(sends[1].params.text).toContain('[Message from leader (answer)]');
    expect(sends[1].params.text).toContain('use port 8080');
    expect(t.callsOf('session.create')).toHaveLength(1);
    // Intermediate output + injected message are in the transcript; message consumed.
    const tx = transcriptOf(memberId);
    expect(tx.some((e) => e.eventType === 'user_prompt_injected' && e.content.includes('use port 8080'))).toBe(true);
    expect(tx.some((e) => e.eventType === 'agent_output' || e.role === 'assistant')).toBe(true);
    expect(repo.getUnreadMessages(memberId)).toHaveLength(0);
  });

  it('does not run a follow-up for informational status_update messages', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [
      (n) => {
        sendMessage({ teamId, fromAgentId: leaderId, toAgentId: memberId, messageType: 'status_update', content: 'fyi' });
        [text('ok'), done].forEach((b) => t.emit(ev(++seq, b, `t${n}`)));
      },
    ]);
    const res = await runSwarmMemberViaCore(input(), deps);
    expect(res.turns).toBe(1);
  });

  async function runWithPermission(approve: boolean) {
    const { t, deps } = setup();
    scriptTurns(t, [[
      {
        type: 'permission_request',
        requestId: 'perm-core-1',
        tool: { id: 'c1', name: 'write_file', arguments: '{"path":"x"}' },
        risk: 'high',
      },
      text('after'),
      done,
    ]]);
    const run = runSwarmMemberViaCore(input(), deps);
    // Wait for the request to surface in the leader/host permission queue.
    let queued = useUIStore.getState().permissionQueue;
    for (let i = 0; i < 50 && queued.length === 0; i++) {
      await tick();
      queued = useUIStore.getState().permissionQueue;
    }
    expect(queued).toHaveLength(1);
    const req = queued[0] as any;
    expect(req.agentBadge).toMatchObject({ name: 'alice', agentId: memberId, teamId });
    expect(req.sessionId).toBe('chat-1');
    expect(req.toolName).toBe('write_file');
    req._resolve(approve);
    const res = await run;
    return { t, res };
  }

  it('routes a core permission_request to the leader bridge and allows', async () => {
    const { t, res } = await runWithPermission(true);
    expect(t.callsOf('permission.respond')[0].params).toEqual({ requestId: 'perm-core-1', decision: 'allow_once' });
    expect(res.success).toBe(true);
    const perms = repo.getAllPermissionRequests();
    expect(perms).toHaveLength(1);
    expect(perms[0]).toMatchObject({ status: 'approved', toolName: 'write_file', agentId: memberId });
    expect(transcriptOf(memberId).some((e) => e.eventType === 'permission_resolved')).toBe(true);
  });

  it('routes a core permission_request to the leader bridge and denies', async () => {
    const { t, res } = await runWithPermission(false);
    expect(t.callsOf('permission.respond')[0].params).toEqual({ requestId: 'perm-core-1', decision: 'deny' });
    expect(res.success).toBe(true);
    expect(repo.getAllPermissionRequests()[0].status).toBe('denied');
  });

  it('denies when the permission handler throws', async () => {
    const { t, deps } = setup({ requestPermission: async () => { throw new Error('boom'); } });
    scriptTurns(t, [[
      { type: 'permission_request', requestId: 'p9', tool: { id: 'c', name: 'bash', arguments: '{}' }, risk: 'high' },
      done,
    ]]);
    await runSwarmMemberViaCore(input(), deps);
    expect(t.callsOf('permission.respond')[0].params.decision).toBe('deny');
  });

  it('cancels via the member-run registry: cancels the core turn and reports cancelled', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [[text('partial')]]); // never completes
    const run = runSwarmMemberViaCore(input(), deps);
    for (let i = 0; i < 20 && !isMemberRunActive(memberId); i++) await tick();
    await tick();
    await tick();
    expect(cancelMemberRun(memberId)).toBe(true);
    const res = await run;
    expect(res).toMatchObject({ success: false, cancelled: true, error: 'cancelled' });
    expect(t.callsOf('turn.cancel')).toHaveLength(1);
    expect(isMemberRunActive(memberId)).toBe(false);
  });

  it('cancels via AbortSignal and via team disband', async () => {
    const a = setup();
    scriptTurns(a.t, [[text('x')]]);
    const ac = new AbortController();
    const run1 = runSwarmMemberViaCore(input({ signal: ac.signal }), a.deps);
    await tick();
    await tick();
    ac.abort();
    expect(await run1).toMatchObject({ cancelled: true });

    const b = setup();
    scriptTurns(b.t, [[text('y')]]);
    const run2 = runSwarmMemberViaCore(input(), b.deps);
    for (let i = 0; i < 20 && !isMemberRunActive(memberId); i++) await tick();
    await tick();
    await tick();
    disbandTeam(teamId);
    expect(await run2).toMatchObject({ cancelled: true });
  });

  it('core crash mid-run (reconnect exhausted) fails the run with the exit reason', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [(n) => {
      t.emit(ev(++seq, text('half'), `t${n}`));
      t.failStarts = 5;
      t.exit({ code: 137, reason: 'killed' });
    }]);
    const res = await runSwarmMemberViaCore(input(), deps);
    expect(res.success).toBe(false);
    expect(res.coreUnavailable).toBeUndefined();
    expect(res.error).toMatch(/core exited \(code 137: killed\); reconnect failed/);
  });

  it('turn timeout cancels the core turn', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [[text('slow')]]);
    const res = await runSwarmMemberViaCore(input({ timeoutMs: 30 }), deps);
    expect(res.success).toBe(false);
    expect(res.error).toMatch(/timed out/);
    expect(t.callsOf('turn.cancel')).toHaveLength(1);
  });

  it('surfaces a core error event as a failed result', async () => {
    const { t, deps } = setup();
    scriptTurns(t, [[{ type: 'error', error: 'provider 500' }]]);
    const res = await runSwarmMemberViaCore(input(), deps);
    expect(res).toMatchObject({ success: false, error: 'provider 500' });
  });
});

describe('dispatchSwarmMemberRun (legacy fallback)', () => {
  beforeEach(async () => {
    await repo.clearAll();
    seedSwarm();
  });
  const shape = (r: { content: string; success: boolean }) => ({ content: r.content, success: r.success, via: 'core' });

  it('uses legacy when the core flag is off', async () => {
    const legacy = jest.fn(async () => ({ content: 'L', success: true, via: 'legacy' }));
    const getClient = jest.fn();
    const res = await dispatchSwarmMemberRun(input(), legacy, shape, { enabled: () => false, getClient });
    expect(res.via).toBe('legacy');
    expect(getClient).not.toHaveBeenCalled();
  });

  it('uses legacy when the core cannot start, and never double-runs when it did start', async () => {
    const legacy = jest.fn(async () => ({ content: 'L', success: true, via: 'legacy' }));
    const res = await dispatchSwarmMemberRun(input(), legacy, shape, {
      enabled: () => true,
      getClient: async () => { throw new Error('no sidecar'); },
    });
    expect(res.via).toBe('legacy');

    const { t, deps } = setup();
    scriptTurns(t, [[text('C'), done]]);
    const legacy2 = jest.fn(async () => ({ content: 'L', success: true, via: 'legacy' }));
    const res2 = await dispatchSwarmMemberRun(input(), legacy2, shape, { ...deps, enabled: () => true });
    expect(res2).toEqual({ content: 'C', success: true, via: 'core' });
    expect(legacy2).not.toHaveBeenCalled();
  });
});
