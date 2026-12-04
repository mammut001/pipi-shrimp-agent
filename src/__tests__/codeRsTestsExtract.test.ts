/**
 * AG-23 (steps 1–3): source guards for the mechanical extract of the inline
 * `#[cfg(test)] mod tests { .. }` block (mid-file, before the LSP section) out
 * of `src-tauri/src/commands/code.rs` into the file module
 * `src-tauri/src/commands/code/tests.rs`.
 *
 * code.rs is now below 500 LOC, so AG-23 is fixed. These guards pin the test-module
 * move, the helper modules (now in pipishrimp-engine's code_exec) and all 6 command wrappers
 * staying in code.rs.
 */
import fs from 'fs';
import path from 'path';

const ROOT = process.cwd();
const read = (rel: string) => fs.readFileSync(path.join(ROOT, rel), 'utf8');
const loc = (rel: string) => {
  const src = read(rel);
  return src.split('\n').length - (src.endsWith('\n') ? 1 : 0);
};

const CODE_RS = 'src-tauri/src/commands/code.rs';
const TESTS_RS = 'src-tauri/src/commands/code/tests.rs';
const CWD_RS = 'src-tauri/crates/pipishrimp-engine/src/code_exec/cwd.rs';
const PYTHON_SESSION_RS = 'src-tauri/src/commands/code/python_session.rs';
const PROCESS_RS = 'src-tauri/crates/pipishrimp-engine/src/code_exec/process.rs';
const RESPONSES_RS = 'src-tauri/crates/pipishrimp-engine/src/code_exec/responses.rs';

const TESTS = [
  'execute_bash_for_tool_returns_structured_timeout_result',
  'execute_bash_for_tool_returns_sanitized_structured_response',
  'execute_bash_for_tool_rejects_dangerous_commands',
  'execute_python_session_times_out_on_no_sentinel',
  'python_session_persists_state_between_calls',
  'python_session_second_call_succeeds',
  'python_session_stderr_heavy_does_not_hang',
  'python_session_absolute_timeout_despite_continuous_stdout',
  'python_session_stderr_is_per_call_not_stale',
  'execute_python_infinite_loop_returns_timed_out',
  'execute_node_long_running_returns_timed_out',
];
const HELPERS = ['canonical_path_string', 'assert_cwd_matches', 'temp_work_dir'];
const COMMANDS = [
  'execute_bash',
  'execute_python',
  'execute_python_session',
  'close_python_session',
  'execute_node',
  'lsp_operation',
];

describe('AG-23 code.rs test-module extract guards', () => {
  it('code.rs and the test/helper modules are under 500 LOC', () => {
    expect(loc(CODE_RS)).toBeLessThan(500);
    for (const file of [TESTS_RS, CWD_RS, PYTHON_SESSION_RS, PROCESS_RS, RESPONSES_RS]) {
      expect(loc(file)).toBeLessThan(500);
    }
  });

  it('code.rs declares the test module as a file module in place and has no test bodies', () => {
    const code = read(CODE_RS);
    expect(code).toMatch(/\n#\[cfg\(test\)\]\nmod tests;\n\n\/\/ =+ LSP \(Language Server Protocol\) Commands =+\n/);
    expect(code).not.toMatch(/#\[(tokio::)?test\]/);
    expect(code).not.toMatch(/mod tests \{/);
    for (const helper of HELPERS) {
      expect(code).not.toMatch(new RegExp(`fn ${helper}\\b`));
    }
  });

  it('tests.rs keeps the original imports, helpers and all 11 tests in order', () => {
    const tests = read(TESTS_RS);
    expect(tests).toMatch(/^use super::\*;$/m);
    expect(tests).toMatch(/^use std::path::\{Path, PathBuf\};$/m);
    expect(tests).toMatch(/^use uuid::Uuid;$/m);
    for (const helper of HELPERS) {
      expect(tests.match(new RegExp(`^fn ${helper}\\(`, 'gm'))).toHaveLength(1);
    }
    const names = [...tests.matchAll(/#\[(?:tokio::)?test[^\]]*\]\s*(?:#\[[^\]]*\]\s*)*(?:async\s+)?fn (\w+)\(/g)].map(
      (m) => m[1],
    );
    expect(names).toEqual(TESTS);
  });

  // The engine extraction (pipishrimp-engine) moved the Tauri-free command helpers out of code.rs
  // into `code_exec`: cwd/WSL resolution, process helpers, response builders, the command-safety
  // check and execute_bash_for_tool. code.rs keeps only the Tauri command wrappers and the Python
  // session child module, importing the helpers from the engine crate.
  it('Python session management stays a child module while cwd/WSL helpers live in the engine crate', () => {
    const code = read(CODE_RS);
    const cwd = read(CWD_RS);
    const session = read(PYTHON_SESSION_RS);
    expect(code).toContain('mod python_session;');
    expect(code).toMatch(/^use pipishrimp_engine::code_exec::cwd::resolve_command_cwd;$/m);
    expect(cwd).toContain('pub fn resolve_command_cwd(');
    expect(cwd).toContain('fn resolve_windows_command_cwd(');
    expect(cwd).toContain('fn normalize_wsl_style_path(');
    expect(cwd).toContain('fn join_wsl_paths(');
    expect(code).not.toContain('fn resolve_windows_command_cwd(');
    expect(code).not.toContain('fn normalize_wsl_style_path(');
    expect(code).not.toContain('fn join_wsl_paths(');
    expect(session).toContain('static PYTHON_SESSIONS');
    expect(session).toContain('struct PythonSession');
    expect(session).toContain('fn create_python_session(');
    expect(session).toContain('pub(super) fn execute_python_session(');
    expect(session).toContain('pub(super) fn close_python_session(');
    expect(session).not.toContain('#[tauri::command]');
    expect(code).toContain('pub async fn execute_python_session(');
    expect(code).toContain('self::python_session::execute_python_session(');
    expect(code).toContain('pub async fn close_python_session(');
    expect(code).toContain('self::python_session::close_python_session(');
    const awaitCount = [code, cwd, session].reduce(
      (count, source) => count + (source.match(/\bawait\b/g) ?? []).length,
      0,
    );
    expect(awaitCount).toBe(3);
  });

  it('process and response helpers live in the engine crate without moving command wrappers', () => {
    const code = read(CODE_RS);
    const process = read(PROCESS_RS);
    const responses = read(RESPONSES_RS);
    const session = read(PYTHON_SESSION_RS);
    expect(code).not.toContain('mod process;');
    expect(code).not.toContain('mod responses;');
    expect(code).toMatch(/^use pipishrimp_engine::code_exec::process::\{command_exists, run_with_timeout\};$/m);
    expect(code).toMatch(/^use pipishrimp_engine::code_exec::responses::build_execute_code_response;$/m);
    expect(process).toContain('pub fn command_exists(');
    expect(process).toContain('pub fn run_with_timeout(');
    expect(process).not.toContain('#[tauri::command]');
    expect(responses).toContain('pub fn build_execute_code_response(');
    expect(responses).toContain('pub fn build_failed_command_response(');
    expect(responses).toContain('pub fn append_warning(');
    expect(code).not.toContain('fn run_with_timeout(');
    expect(code).not.toContain('fn build_execute_code_response(');
    expect(session).toMatch(/^use pipishrimp_engine::code_exec::process::command_exists;$/m);
    expect(session).toMatch(/^use pipishrimp_engine::code_exec::responses::build_execute_code_response;$/m);
  });

  it('all 6 tauri commands stay in code.rs while command execution lives in the engine crate', () => {
    const code = read(CODE_RS);
    const engineCodeExec = read('src-tauri/crates/pipishrimp-engine/src/code_exec.rs');
    for (const name of COMMANDS) {
      expect(code).toMatch(new RegExp(`#\\[tauri::command\\]\\s*pub async fn ${name}\\(`));
    }
    expect(engineCodeExec).not.toMatch(/check_command_safety/); // the command sandbox is gone
    expect(engineCodeExec).toMatch(/^pub fn execute_bash_for_tool\(/m);
    expect(code).toMatch(/^pub use pipishrimp_engine::code_exec::execute_bash_for_tool;$/m);
    expect(code).not.toMatch(/^fn check_command_safety\(/m);
    expect(read(TESTS_RS)).not.toContain('#[tauri::command]');
  });
});
