import { it, expect } from 'vitest';
import { failedRunError } from '../components/run-controls.jsx';

const failed = { run_id: 'r1', state: { state: 'finished', status: 'failed' }, error: 'LLM error: no credits' };
const userOnly = { running: false, liveTurns: [{ role: 'user', blocks: [{ type: 'text', text: 'hi' }] }] };

it('reports the error of a failed run whose transcript holds no reply', () => {
  expect(failedRunError(failed, userOnly)).toBe('LLM error: no credits');
  expect(failedRunError(failed, { running: false, liveTurns: [] })).toBe('LLM error: no credits');
});

it('stays quiet while the live stream still shows the error', () => {
  const live = { running: false, liveTurns: [...userOnly.liveTurns,
    { role: 'agent', blocks: [{ type: 'error', message: 'LLM error: no credits' }] }] };
  expect(failedRunError(failed, live)).toBeNull();
});

it('stays quiet for runs that did not fail, are running, or carry no error', () => {
  expect(failedRunError(null, userOnly)).toBeNull();
  expect(failedRunError(failed, { ...userOnly, running: true })).toBeNull();
  expect(failedRunError({ ...failed, error: null }, userOnly)).toBeNull();
  expect(failedRunError({ ...failed, state: { state: 'finished', status: 'completed' } }, userOnly)).toBeNull();
  expect(failedRunError({ ...failed, state: { state: 'running' } }, userOnly)).toBeNull();
});
