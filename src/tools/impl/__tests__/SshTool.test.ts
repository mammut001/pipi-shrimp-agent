import { beforeEach, describe, expect, it, jest } from '@jest/globals';
import { useSettingsStore } from '@/store/settingsStore';

const mockInvoke = jest.fn();

jest.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => mockInvoke(...args),
}));

import { runSshExec, runSshUpload } from '../SshTool';

describe('SshTool helpers', () => {
  beforeEach(() => {
    jest.clearAllMocks();
    useSettingsStore.setState({ windowsShellProfile: 'auto' });
  });

  it('uses the silent bash path by default', async () => {
    useSettingsStore.setState({ windowsShellProfile: 'powershell' });
    mockInvoke.mockResolvedValue({
      stdout: 'ok\n',
      stderr: '',
      exit_code: 0,
    });

    await expect(runSshExec({
      mode: 'local',
      command: 'echo ok',
      remoteWorkDir: '/tmp/work',
    })).resolves.toEqual({
      stdout: 'ok\n',
      stderr: '',
      exitCode: 0,
    });

    expect(mockInvoke).toHaveBeenCalledWith('execute_bash', expect.objectContaining({
      args: expect.objectContaining({
        command: 'echo ok',
        workDir: '/tmp/work',
        windowsShellProfile: 'powershell',
      }),
    }));
  });

  it('uploads inline content through a temporary local file and cleans it up', async () => {
    mockInvoke.mockImplementation(async (command: string, args: Record<string, unknown>) => {
      if (command === 'write_file') {
        return 'File written successfully';
      }
      if (command === 'execute_bash') {
        return { stdout: '', stderr: '', exit_code: 0, args };
      }
      throw new Error(`Unexpected command: ${command}`);
    });

    const result = await runSshUpload({
      mode: 'local',
      remotePath: '/tmp/work/hypothesis.md',
      content: '# hypothesis\n',
    });

    const tempPath = String(mockInvoke.mock.calls[0]?.[1]?.path ?? '');
    expect(tempPath).toContain('/tmp/pipi-shrimp-ssh-upload-');
    expect(mockInvoke).toHaveBeenNthCalledWith(1, 'write_file', expect.objectContaining({
      path: tempPath,
      content: '# hypothesis\n',
      workDir: null,
    }));
    expect(String(mockInvoke.mock.calls[1]?.[1]?.args?.command ?? '')).toContain(tempPath);
    expect(String(mockInvoke.mock.calls[2]?.[1]?.args?.command ?? '')).toContain(`rm -f '${tempPath}'`);
    expect(result).toEqual({
      success: true,
      message: 'Uploaded inline content → /tmp/work/hypothesis.md',
    });
  });
});