import { describe, expect, it } from 'vitest';
import { strixOffer, strixVerb } from './strix/offer.js';
import { mantisOffer, mantisVerb } from './mantis/offer.js';
import { reportVerb, reportableRuns, defaultSelection } from './report/offer.js';
import { sourcescanOffer, sourcescanVerb, mantisFocus, mantisHandoff } from './sourcescan/offer.js';
import { openhackOffer, openhackVerb } from './openhack/offer.js';
import { apitestOffer, apitestVerb, boundaryRun as apitestBoundaryRun } from './apitest/offer.js';
import { imagescanOffer, imagescanVerb } from './imagescan/offer.js';
import { surfaceOffer, surfaceVerb } from './surface/offer.js';
import { boundaryRun as surfaceBoundaryRun, probeHost, readMap, strixHref } from './surface/surface.js';

const strix = target => `#/cyber/tools/strix?target=${encodeURIComponent(target)}`;
const mantis = repository => `#/cyber/tools/mantis?repository=${encodeURIComponent(repository)}`;

const CASES = [
  ['https://app.acme.test/login', strix('https://app.acme.test/login'), null],
  ['app.acme.test', strix('https://app.acme.test'), null],
  ['localhost:8080', strix('https://localhost:8080'), null],
  ['./webapp', strix('./webapp'), null],
  ['/etc', strix('/etc'), null],
  ['acme/webapp', null, mantis('acme/webapp')],
  ['https://github.com/acme/webapp', null, mantis('acme/webapp')],
  ['github.com/acme/webapp/tree/main/src', null, mantis('acme/webapp')],
  ['https://github.com/acme/webapp.git', null, mantis('acme/webapp')],
  ['https://github.com', strix('https://github.com'), null],
  ['foo.bar/baz', strix('https://foo.bar/baz'), null],
  ['ghcr.io/acme/app:1.0', null, null],
  [`ghcr.io/acme/app@sha256:${'a'.repeat(64)}`, null, null],
  ['ftp://x.test', null, null],
  ['hello', null, null],
  ['two words', null, null],
  ['acme/web/app', null, null],
  ['-bad/repo', null, null],
  ['', null, null],
];

describe('tool offers & handoffs', () => {
  it('routes typed targets to Strix or Mantis', () => {
    for (const [typed, wantStrix, wantMantis] of CASES) {
      expect(strixOffer(typed)?.href ?? null).toBe(wantStrix);
      expect(mantisOffer(typed)?.href ?? null).toBe(wantMantis);
    }
  });

  it('notes remembered boundary for a previously scanned host', () => {
    const runs = [{ id: 'a', harness: 'strix', params: { engagement: { in_scope_host: 'app.acme.test' } } }];
    expect(strixOffer('https://app.acme.test', runs).detail).toMatch(/from your last scan/);
    expect(strixOffer('https://other.acme.test', runs).detail).not.toMatch(/from your last scan/);
    expect(strixOffer('https://app.acme.test').detail).not.toMatch(/from your last scan/);
  });

  it('formats verbs for Strix and Mantis', () => {
    expect(strixVerb({ target: 'https://app.acme.test/login' })).toBe('Scanning https://app.acme.test/login');
    expect(strixVerb({ target: './webapp' })).toBe('Testing ./webapp');
    expect(strixVerb({})).toBe('Preparing a scan');
    expect(mantisVerb({ target: 'acme/api@main' })).toBe('Reviewing acme/api@main');
    expect(mantisVerb({ repository: 'https://github.com/acme/api.git', branch: 'dev' })).toBe('Reviewing acme/api@dev');
    expect(mantisVerb({ repository: 'acme/api' })).toBe('Reviewing acme/api@default branch');
    expect(mantisVerb(null)).toBe('Preparing a review');
  });

  it('handles Report tool verbs and reportable runs', () => {
    expect(reportVerb({ params: { runs: ['a', 'b'], title: '' } })).toBe('Writing the report from 2 runs');
    expect(reportVerb({ runs: ['a'], title: 'Acme Q4' })).toBe('Writing Acme Q4 from 1 run');
    expect(reportVerb({})).toBe('Writing the report from every finished run with findings');
    expect(reportVerb(null)).toBe('Writing the report from every finished run with findings');
    const runs = [
      { id: 'old', harness: 'strix', status: 'findings', started_at: 1 },
      { id: 'live', harness: 'mantis', status: 'running', started_at: 5 },
      { id: 'report', harness: 'report', status: 'completed', started_at: 6 },
      { id: 'new', harness: 'imagescan', status: 'failed', started_at: 3 },
    ];
    expect(reportableRuns(runs).map(r => r.id)).toEqual(['new', 'old']);
    expect(defaultSelection(reportableRuns(runs), null)).toEqual(['new', 'old']);
    expect(defaultSelection(reportableRuns(runs), ['old', 'gone'])).toEqual(['old']);
    expect(defaultSelection(reportableRuns(runs), [], 1)).toEqual(['new']);
  });

  it('offers Source scan and hands off findings to Mantis', () => {
    const scan = target => `#/cyber/tools/sourcescan?target=${encodeURIComponent(target)}`;
    for (const [typed, want] of [
      ['acme/webapp', scan('acme/webapp')],
      ['https://github.com/acme/webapp', scan('acme/webapp')],
      ['github.com/acme/webapp/tree/main/src', scan('acme/webapp')],
      ['./webapp', scan('./webapp')],
      ['/workspace/app', scan('/workspace/app')],
      ['https://app.acme.test/login', null],
      ['app.acme.test', null],
      ['https://github.com', null],
      ['acme/web/app', null],
      ['-bad/repo', null],
      ['two words', null],
      ['', null],
    ]) {
      expect(sourcescanOffer(typed)?.href ?? null).toBe(want);
    }
    expect(sourcescanVerb({ target: 'acme/api@main' })).toBe('Scanning acme/api@main');
    expect(sourcescanVerb({ target: './app' })).toBe('Scanning ./app');
    expect(sourcescanVerb({ target: 'https://github.com/acme/api', branch: 'dev' })).toBe('Scanning acme/api@dev');
    expect(sourcescanVerb({ target: 'acme/api' })).toBe('Scanning acme/api@default branch');
    expect(sourcescanVerb(null)).toBe('Preparing a scan');

    const findings = [
      { severity: 'critical', title: 'pyyaml 5.3: arbitrary code execution', category: 'vulnerable dependency (pip)', source: 'trivy', location: 'requirements.txt (pyyaml@5.3)' },
      { severity: 'high', title: 'Subprocess injection', category: 'Command Injection', source: 'semgrep', location: 'app.py:6' },
      { severity: 'high', title: 'Committed secret: aws access token', category: 'secret', source: 'gitleaks', location: 'conf/keys.ini:2 (commit abc)', evidence: 'The value is redacted.' },
      { severity: 'medium', title: "':latest' tag used", category: 'misconfiguration', source: 'trivy', location: 'Dockerfile:1' },
    ];
    const focus = mantisFocus(findings);
    expect(focus).toMatch(/- high: Subprocess injection at app\.py:6/);
    expect(focus).toMatch(/- medium: ':latest' tag used at Dockerfile:1/);
    expect(focus).toMatch(/Committed secrets in: conf\/keys\.ini\./);
    expect(focus).toMatch(/Vulnerable dependencies: pyyaml 5\.3\./);
    expect(mantisFocus(Array.from({ length: 500 }, (_, i) => ({ severity: 'low', title: 'x'.repeat(300), source: 'semgrep', location: `f${i}.py:1` }))).length).toBeLessThanOrEqual(4000);
    expect(mantisFocus([])).toMatch(/found nothing/);
    const href = mantisHandoff({ params: { target: 'acme/api', branch: 'release/1.0', repository: 'https://github.com/acme/api' } }, findings);
    const params = new URLSearchParams(href.split('?')[1]);
    expect(href.split('?')[0]).toBe('#/cyber/tools/mantis');
    expect(params.get('repository')).toBe('acme/api');
    expect(params.get('branch')).toBe('release/1.0');
    expect(params.get('focus')).toBe(focus);
  });

  it('offers API test for OpenAPI URLs and /api endpoints', () => {
    const apiHref = (target, schema) => `#/cyber/tools/apitest?${new URLSearchParams(schema ? { target, schema } : { target })}`;
    for (const [typed, want] of [
      ['https://api.acme.test/openapi.json', apiHref('https://api.acme.test', 'https://api.acme.test/openapi.json')],
      ['api.acme.test/v1/swagger.yaml', apiHref('https://api.acme.test', 'https://api.acme.test/v1/swagger.yaml')],
      ['http://localhost:8080/v3/api-docs', apiHref('http://localhost:8080', 'http://localhost:8080/v3/api-docs')],
      ['https://acme.test/docs/openapi-v2.yml?x=1', apiHref('https://acme.test', 'https://acme.test/docs/openapi-v2.yml?x=1')],
      ['https://acme.test/api/v2/users', apiHref('https://acme.test/api')],
      ['https://acme.test/v1/api', apiHref('https://acme.test/v1/api')],
      ['https://app.acme.test/login', null],
      ['app.acme.test', null],
      ['https://user:pw@acme.test/api', null],
      ['ftp://acme.test/openapi.json', null],
      ['https://github.com/acme/api', null],
      ['./openapi.json', null],
      ['acme/api', null],
      ['two words/api', null],
      ['', null],
    ]) {
      expect(apitestOffer(typed)?.href ?? null).toBe(want);
    }
    expect(apitestVerb({ target: 'https://acme.test/api' })).toBe('Testing the API at https://acme.test/api');
    expect(apitestVerb(null)).toBe('Preparing an API test');
    const runs = [
      { id: 'n', harness: 'apitest', params: { engagement: { in_scope_host: 'other.test' } } },
      { id: 's', harness: 'strix', params: { engagement: { in_scope_host: 'acme.test' } } },
    ];
    expect(apitestBoundaryRun(runs, 'acme.test')?.id).toBe('s');
    expect(apitestBoundaryRun(runs, '')).toBeNull();
    expect(apitestBoundaryRun(null, 'acme.test')).toBeNull();
  });

  it('offers Image scan for image references and IaC paths', () => {
    const image = target => `#/cyber/tools/imagescan?target=${encodeURIComponent(target)}`;
    const digest = `sha256:${'a'.repeat(64)}`;
    for (const [typed, want] of [
      ['alpine:3.12', image('alpine:3.12')],
      ['node:14-alpine', image('node:14-alpine')],
      ['redis:7', image('redis:7')],
      ['library/nginx:1.27', image('library/nginx:1.27')],
      ['acme/webapp:1.0', image('acme/webapp:1.0')],
      ['ghcr.io/acme/app', image('ghcr.io/acme/app')],
      ['ghcr.io/acme/app:v1.2', image('ghcr.io/acme/app:v1.2')],
      ['registry.example.com:5000/team/app:1', image('registry.example.com:5000/team/app:1')],
      [`nginx@${digest}`, image(`nginx@${digest}`)],
      ['./Dockerfile', image('./Dockerfile')],
      ['./k8s', image('./k8s')],
      ['./deploy/app.yaml', image('./deploy/app.yaml')],
      ['/workspace/infra/main.tf', image('/workspace/infra/main.tf')],
      ['./src/main.py', null],
      ['./webapp', null],
      ['acme/webapp', null],
      ['acme/web/app', null],
      ['app.acme.test', null],
      ['app.acme.test:8443', null],
      ['localhost:8080', null],
      ['foo.bar/baz', null],
      ['github.com/acme/webapp/tree/main/src', null],
      ['https://github.com/acme/webapp', null],
      ['https://ghcr.io/acme/app:1', null],
      ['docker://alpine:3.12', null],
      ['user:pw@ghcr.io/acme/app:1', null],
      ['localhost:5000/app:1', null],
      ['10.0.0.5:5000/app:1', null],
      ['registry.local/app:1', null],
      ['-alpine:3', null],
      ['Alpine:3.12', null],
      ['nginx@sha256:short', null],
      ['two words', null],
      ['', null],
    ]) {
      expect(imagescanOffer(typed)?.href ?? null).toBe(want);
    }
    expect(imagescanOffer('./k8s').title).toBe('Check the configuration');
    expect(imagescanOffer('alpine:3.12').title).toBe('Scan the image');
    expect(imagescanVerb({ target: 'alpine:3.12' })).toBe('Scanning image alpine:3.12');
    expect(imagescanVerb({ target: './k8s' })).toBe('Checking ./k8s');
    expect(imagescanVerb(null)).toBe('Preparing an image scan');
  });

  it('offers Surface map and enforces single-host probe/Strix handoff', () => {
    const passive = domain => `#/cyber/tools/surface?mode=passive&target=${encodeURIComponent(domain)}`;
    for (const [typed, want] of [
      ['example.com', passive('example.com')], [' App.Acme.TEST ', passive('app.acme.test')],
      ['https://example.com', null], ['example.com/x', null], ['example.com:443', null], ['localhost', null],
      ['1.2.3.4', null], ['acme/webapp', null], ['./webapp', null], ['-x.com', null], ['a_b.example.com', null],
      ['two words.com', null], ['', null],
    ]) expect(surfaceOffer(typed)?.href ?? null).toBe(want);
    expect(surfaceVerb({ target: 'example.com', mode: 'passive' })).toBe('Mapping example.com');
    expect(surfaceVerb({ target: 'app.example.com', mode: 'probe' })).toBe('Probing app.example.com');
    expect(surfaceVerb({ target: 'example.com' })).toBe('Mapping example.com');
    expect(surfaceVerb(null)).toBe('Preparing a surface map');
    expect(probeHost('https://App.example.com:8443/x')).toBe('app.example.com');
    expect(probeHost('10.0.0.5')).toBe('10.0.0.5');
    for (const bad of ['https://u:p@a.example.com/', 'a.example.com:80', 'https://a.example.com/#x', 'ftp://a.example.com', 'a.example.com/x'])
      expect(probeHost(bad)).toBe('');
    expect(strixHref('app.example.com')).toBe('#/cyber/tools/strix?target=https%3A%2F%2Fapp.example.com');
    expect(strixHref('http://app.example.com:8080/x')).toBe('#/cyber/tools/strix?target=http%3A%2F%2Fapp.example.com%3A8080%2Fx');
    expect(strixHref('javascript:alert(1)')).toBeNull();
    expect(strixHref('evil.com"><x')).toBeNull();
    const runs = [{ harness: 'strix', params: { engagement: { in_scope_host: 'app.example.com' } } }];
    expect(surfaceBoundaryRun(runs, 'app.example.com')).toBe(runs[0]);
    expect(surfaceBoundaryRun(runs, 'other.example.com')).toBeNull();
    const map = readMap({ mode: 'probe', ports: [443, '22', null], services: [{ url: 'https://a.example.com', tech: 'x' }], endpoints: 'x' });
    expect(map.ports).toEqual([443]);
    expect(map.services[0].tech).toEqual([]);
    expect(map.endpoints).toEqual([]);
    expect(readMap(null).mode).toBe('passive');
  });

  it('offers OpenHack for local workspace paths and http(s) URLs and formats its verb', () => {
    const oh = target => `#/cyber/tools/openhack?target=${encodeURIComponent(target)}`;
    const pentest = target => `#/cyber/tools/openhack?mode=pentest&target=${encodeURIComponent(target)}`;
    for (const [typed, want] of [
      ['./webapp', oh('./webapp')],
      ['/workspace/services/api', oh('/workspace/services/api')],
      ['../repo', oh('../repo')],
      ['https://app.acme.test/login', pentest('https://app.acme.test/login')],
      ['http://127.0.0.1:8080/', pentest('http://127.0.0.1:8080/')],
      ['ftp://app.acme.test/', null],
      ['acme/webapp', null],
      ['app.acme.test', null],
      ['two words', null],
      ['', null],
    ]) {
      expect(openhackOffer(typed)?.href ?? null).toBe(want);
    }
    expect(openhackOffer('./webapp').title).toBe('Scan with OpenHack');
    expect(openhackOffer('https://app.acme.test/login').title).toBe('Pentest with OpenHack');
    expect(openhackVerb({ target: './webapp' })).toBe('Scanning ./webapp');
    expect(openhackVerb({ target: 'https://app.acme.test/login', mode: 'pentest' })).toBe('Pentesting https://app.acme.test/login');
    expect(openhackVerb({ mode: 'pentest' })).toBe('Preparing a pentest');
    expect(openhackVerb(null)).toBe('Preparing a source scan');
  });
});
