import { describe, expect, it } from 'vitest';
import { canRetest, parseVerdict, retestHref, retestId, retestTarget } from './retest.js';

describe('strix retest helpers', () => {
  it('retestId is the id a finding is keyed by, or its positional key', () => {
    expect(retestId({ id: 'vuln-0001', key: 'vuln-0001' })).toBe('vuln-0001');
    expect(retestId({ id: '', key: 'm3' })).toBe('m3');
    expect(retestId({ id: '', key: 'g12' })).toBe('g12');
    expect(retestId({ id: '', key: 'SQL injection' })).toBe('');
    for (const id of ['-n', '--target=x', '../run.json', 'a/b', 'a b', '$(id)', 'x'.repeat(129)]) {
      expect(retestId({ id, key: id })).toBe('');
    }
  });

  it('retestTarget is what Strix can test of the source run', () => {
    expect(retestTarget({ harness: 'strix', target: 'https://app.acme.test/x' })).toBe('https://app.acme.test/x');
    expect(retestTarget({ harness: 'sourcescan', target: './repo' })).toBe('./repo');
    expect(retestTarget({ harness: 'openhack', target: './app' })).toBe('./app');
    expect(retestTarget({ harness: 'mantis', target: 'acme/api@main', params: { repository: 'https://github.com/acme/api' } })).toBe('https://github.com/acme/api');
    for (const run of [
      { harness: 'mantis', target: 'acme/api@main' },
      { harness: 'surface', target: 'app.acme.test' },
      { harness: 'imagescan', target: 'nginx:latest' },
      { harness: 'apitest', target: 'https://user:pw@app.acme.test' },
      { harness: 'strix', target: 'ftp://app.acme.test' },
      null,
    ]) expect(retestTarget(run)).toBe('');
  });

  it('canRetest needs a finished run, a testable target and a nameable finding', () => {
    const finding = { id: 'vuln-0001', key: 'vuln-0001' };
    const run = { id: 'a'.repeat(32), harness: 'strix', target: 'https://app.acme.test', status: 'findings' };
    expect(canRetest(run, finding)).toBe(true);
    expect(canRetest({ ...run, status: 'completed' }, finding)).toBe(true);
    for (const status of ['running', 'cancelling', 'failed', 'cancelled', 'interrupted', 'paused']) {
      expect(canRetest({ ...run, status }, finding)).toBe(false);
    }
    expect(canRetest({ ...run, target: 'nginx:latest' }, finding)).toBe(false);
    expect(canRetest(run, { id: '', key: 'Title' })).toBe(false);
    expect(retestHref(run.id, 'a+b')).toBe(`#/cyber/tools/strix?retest=${run.id}&finding=a%2Bb`);
  });

  it('parseVerdict accepts only a known verdict and keeps text as text', () => {
    expect(parseVerdict('{"verdict":"fixed","summary":"ok","title":"<b>x</b>","finding":"vuln-0001","source_run":"r"}')).toEqual({
      verdict: 'fixed', summary: 'ok', title: '<b>x</b>', finding: 'vuln-0001', source_run: 'r',
    });
    expect(parseVerdict('{"verdict":"maybe"}')).toBeNull();
    expect(parseVerdict('not json')).toBeNull();
    expect(parseVerdict('null')).toBeNull();
    expect(parseVerdict('{"verdict":"still_open","summary":7}').summary).toBe('');
  });
});
