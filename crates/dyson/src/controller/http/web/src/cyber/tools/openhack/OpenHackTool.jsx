import React from 'react';
import { PageHeader, SegmentedControl } from 'dyson-common-ui';
import { boundaryRun, targetHost } from '../strix/boundary.js';
import { BoundaryFields, engagementFor, useBoundaryDraft } from '../strix/BoundaryFields.jsx';
import { HandRunNote, RunWorkspace, startRun } from '../../runs/RunViews.jsx';
import { OpenHackMark } from './OpenHackMark.jsx';

const MODES = [['quick', 'Quick'], ['standard', 'Standard'], ['pentest', 'Pentest']];
const MODE_HINT = {
  quick: 'Faster AI source scan of a /workspace directory (4 workers, 12 steps per worker).',
  standard: 'Deeper AI source review of a /workspace directory (8 workers, 20 steps per worker).',
  pentest: 'Live web application pentest against an authorized public URL inside your declared engagement.',
};
const LOCAL = ['./', '../', '/'];
const PENTEST_ENFORCEMENT =
  "Dyson enforces the time limit and locks OpenHack's egress proxy to the approved engagement host. OpenHack's pentest engine applies the request rate (0.1 to 10 requests/second) and requires at least 10 minutes; supervise the run.";
const PENTEST_RATE_NOTE = '0.1 to 10 requests/second, passed to OpenHack’s pentest engine.';

function isUrlTarget(raw) {
  const value = String(raw || '').trim();
  return /^https?:\/\//i.test(value);
}

function validateTarget(raw, mode) {
  const value = String(raw || '').trim();
  if (mode === 'pentest') {
    if (!value) return 'Enter a full http:// or https:// URL inside the engagement.';
    if (!isUrlTarget(value)) return 'Pentest mode requires a full http:// or https:// URL.';
    if (!targetHost(value)) return 'Enter a valid http:// or https:// URL with a public host.';
    return '';
  }
  if (!value) return 'Enter a directory under /workspace (for example ./app).';
  if (value.includes('://') || /^(https?|file):/i.test(value)) {
    return 'Switch mode to Pentest to test a live URL, or enter a /workspace directory.';
  }
  if (!LOCAL.some(prefix => value.startsWith(prefix))) {
    return 'Use a path starting with ./ or /workspace/.';
  }
  return '';
}

function validateDuration(raw) {
  const n = Number(raw);
  if (!Number.isInteger(n) || n < 1 || n > 120) {
    return 'Duration must be a whole number between 1 and 120 minutes.';
  }
  return '';
}

function initialMode(paramMode, target) {
  if (paramMode === 'pentest' || paramMode === 'standard' || paramMode === 'quick') return paramMode;
  return isUrlTarget(target) ? 'pentest' : 'quick';
}

function OpenHackForm({ harness, runs, busy, draft, target: initialTarget, mode: paramMode, onStarted, onError, filing }) {
  const [mode, setMode] = React.useState(() => initialMode(paramMode, initialTarget));
  const [target, setTarget] = React.useState(initialTarget || '');
  const [instruction, setInstruction] = React.useState('');
  const [maxDuration, setMaxDuration] = React.useState('30');
  const [touched, setTouched] = React.useState({ target: false, duration: false });
  const [starting, setStarting] = React.useState(false);
  const targetRef = React.useRef(null);
  const durationRef = React.useRef(null);

  const isPentest = mode === 'pentest';
  const host = isPentest ? targetHost(target) : '';
  const forHost = run => (host && run?.params?.engagement?.in_scope_host === host ? run : null);
  const boundarySource = isPentest ? (forHost(draft) || boundaryRun(runs, host)) : null;
  const boundary = useBoundaryDraft(boundarySource);

  React.useEffect(() => {
    if (!draft) return;
    const nextMode = draft.mode === 'pentest' || draft.mode === 'standard' ? draft.mode : 'quick';
    setMode(nextMode);
    setTarget(draft.params?.target || draft.target || '');
    setInstruction(draft.instruction || '');
    setMaxDuration(String(draft.params?.max_duration_minutes || 30));
    setTouched({ target: false, duration: false });
    boundary.reset();
    targetRef.current?.focus();
  }, [draft]);

  React.useEffect(() => {
    boundary.setAllowed(false);
  }, [host]);

  function handleModeChange(nextMode) {
    setMode(nextMode);
    setTouched({ target: false, duration: false });
  }

  const targetError = touched.target ? validateTarget(target, mode) : '';
  const durationError = !isPentest && touched.duration ? validateDuration(maxDuration) : '';

  async function submit(event) {
    event.preventDefault();
    const nextTargetError = validateTarget(target, mode);
    const nextDurationError = isPentest ? '' : validateDuration(maxDuration);
    if (nextTargetError || nextDurationError) {
      setTouched({ target: true, duration: !isPentest });
      if (nextTargetError) targetRef.current?.focus();
      else durationRef.current?.focus();
      return;
    }
    if (isPentest) {
      const rate = Number(boundary.boundary.max_requests_per_second);
      const mins = Number(boundary.boundary.max_duration_minutes);
      if (!Number.isFinite(rate) || rate < 0.1 || rate > 10) {
        onError('OpenHack pentests require a request rate between 0.1 and 10 per second.');
        return;
      }
      if (!Number.isInteger(mins) || mins < 10 || mins > 120) {
        onError('OpenHack pentests require a time limit between 10 and 120 minutes.');
        return;
      }
    }
    if (busy || starting) return;
    setStarting(true);
    try {
      const payload = {
        target: target.trim(),
        mode,
        instruction,
      };
      if (isPentest) {
        payload.engagement = engagementFor(host, boundary);
      } else {
        payload.max_duration_minutes = Number(maxDuration);
      }
      const run = await startRun(harness, filing, payload);
      setInstruction('');
      if (isPentest) boundary.reset();
      onStarted(run.id);
    } catch (err) {
      onError(err.message);
    } finally {
      setStarting(false);
    }
  }

  return (
    <form className="glitch-form" noValidate onSubmit={submit}
      onKeyDown={e => {
        if (!e.nativeEvent?.isComposing && e.key === 'Enter' && (e.metaKey || e.ctrlKey)) submit(e);
      }}>
      <div className="glitch-field">
        <span>Mode</span>
        <SegmentedControl label="Mode" value={mode} onChange={handleModeChange} options={MODES} className="glitch-seg"/>
        <small>{MODE_HINT[mode]}</small>
      </div>
      <div className="glitch-field">
        <label htmlFor="openhack-target">{isPentest ? 'Target URL' : 'Workspace directory'}</label>
        <input id="openhack-target" name="target" ref={targetRef} type={isPentest ? 'url' : 'text'} autoFocus
          value={target} required maxLength={4096}
          onChange={e => {
            if (isPentest && targetHost(e.target.value) !== host) boundary.setAllowed(false);
            setTarget(e.target.value);
          }}
          onBlur={() => setTouched(prev => ({ ...prev, target: true }))}
          aria-invalid={targetError ? 'true' : 'false'}
          aria-describedby={targetError ? 'openhack-target-error openhack-target-hint' : 'openhack-target-hint'}
          placeholder={isPentest ? 'https://app.example.com' : './app or /workspace/services/api'}
          autoComplete="off" autoCorrect="off" autoCapitalize="none" spellCheck="false"/>
        {targetError ? <small id="openhack-target-error" className="glitch-check tone-danger" role="alert">{targetError}</small> : null}
        <small id="openhack-target-hint">
          {isPentest
            ? 'A public http:// or https:// URL inside your declared engagement. Traffic from the testing sandbox is locked to this host.'
            : 'A source directory inside /workspace. Hidden directories and run state are refused; no live host is contacted.'}
        </small>
      </div>
      {isPentest ? (
        <fieldset className="glitch-engagement">
          <legend>Engagement boundary</legend>
          <BoundaryFields host={host} draft={boundary} enforcement={PENTEST_ENFORCEMENT} rateNote={PENTEST_RATE_NOTE}/>
        </fieldset>
      ) : null}
      <div className="glitch-field">
        <label htmlFor="openhack-instruction">
          <span className="glitch-field-row">Focus notes <em>optional</em></span>
        </label>
        <textarea id="openhack-instruction" name="instruction" rows={3} maxLength={4000} value={instruction}
          onChange={e => setInstruction(e.target.value)}
          placeholder={isPentest
            ? 'Focus on authentication flows, tenant isolation, and session handling…'
            : 'Focus on tenant isolation, session cookies, and SQL query builders…'}/>
      </div>
      {isPentest ? null : (
        <div className="glitch-field">
          <label htmlFor="openhack-duration">Maximum scan duration (minutes)</label>
          <input id="openhack-duration" name="max_duration_minutes" ref={durationRef} type="number" inputMode="numeric"
            min="1" max="120" step="1" required value={maxDuration}
            onChange={e => setMaxDuration(e.target.value)}
            onBlur={() => setTouched(prev => ({ ...prev, duration: true }))}
            aria-invalid={durationError ? 'true' : 'false'}
            aria-describedby={durationError ? 'openhack-duration-error openhack-duration-hint' : 'openhack-duration-hint'}/>
          {durationError ? <small id="openhack-duration-error" className="glitch-check tone-danger" role="alert">{durationError}</small> : null}
          <small id="openhack-duration-hint">Dyson stops the scan when this time limit is reached (1 to 120 minutes).</small>
        </div>
      )}
      <button className="btn btn-primary glitch-start" type="submit" disabled={Boolean(busy) || starting} title="Ctrl/⌘ + Enter">
        {starting ? 'Starting…' : busy ? busy : isPentest ? 'Start pentest' : 'Start scan'}<kbd>⌘↵</kbd>
      </button>
      <small className="glitch-footnote">
        {isPentest
          ? 'Test only targets inside your authorized engagement; OpenHack verifies findings with proof-of-concept checks before recording them.'
          : 'Source-scan findings and proof-of-concept notes are AI-generated without running code; verify before reporting.'}
      </small>
    </form>
  );
}

export function OpenHackTool({ harness, runs, busy, refresh, params, actions, onError }) {
  const target = params?.get('target') || '';
  const mode = params?.get('mode') || '';
  return (
    <>
      <PageHeader eyebrow="AI security scanner"
        title={<span className="glitch-tool-title"><OpenHackMark size={30}/>{harness.label}</span>}
        description="OpenHack scans a source directory under /workspace (Quick or Standard) or pentests an authorized live web application (Pentest) inside your declared engagement, running on Swarm's cyber model.">
        <HandRunNote label={harness.label}/>
      </PageHeader>
      <RunWorkspace harness={harness} runs={runs} busy={busy} refresh={refresh} params={params} compose={target || mode} noun="Scan"
        onError={onError} actions={actions} empty="Scan a workspace directory or pentest an authorized URL with OpenHack"
        form={props => <OpenHackForm harness={harness} runs={runs} target={target} mode={mode} onError={onError} {...props}/>}/>
    </>
  );
}
