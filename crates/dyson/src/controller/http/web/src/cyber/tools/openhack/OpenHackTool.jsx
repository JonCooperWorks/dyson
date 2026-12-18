import React from 'react';
import { PageHeader, SegmentedControl } from 'dyson-common-ui';
import { HandRunNote, RunWorkspace, startRun } from '../../runs/RunViews.jsx';
import { OpenHackMark } from './OpenHackMark.jsx';

const MODES = [['quick', 'Quick'], ['standard', 'Standard']];
const MODE_HINT = {
  quick: 'Faster AI pass (4 workers, 12 steps per worker)',
  standard: 'Deeper AI review across more files and paths (8 workers, 20 steps per worker)',
};
const LOCAL = ['./', '../', '/'];

function validateTarget(raw) {
  const value = raw.trim();
  if (!value) return 'Enter a directory under /workspace (for example ./app).';
  if (value.includes('://') || /^(https?|file):/i.test(value)) {
    return 'URL pentests are disabled here; pass a /workspace directory (use Strix for authorized live URLs).';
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

function OpenHackForm({ harness, busy, draft, target: initialTarget, onStarted, onError, filing }) {
  const [target, setTarget] = React.useState(initialTarget || '');
  const [mode, setMode] = React.useState('quick');
  const [instruction, setInstruction] = React.useState('');
  const [maxDuration, setMaxDuration] = React.useState('30');
  const [touched, setTouched] = React.useState({ target: false, duration: false });
  const [starting, setStarting] = React.useState(false);
  const targetRef = React.useRef(null);
  const durationRef = React.useRef(null);

  React.useEffect(() => {
    if (!draft) return;
    setTarget(draft.params?.target || draft.target || '');
    setMode(draft.mode === 'standard' ? 'standard' : 'quick');
    setInstruction(draft.instruction || '');
    setMaxDuration(String(draft.params?.max_duration_minutes || 30));
    setTouched({ target: false, duration: false });
    targetRef.current?.focus();
  }, [draft]);

  const targetError = touched.target ? validateTarget(target) : '';
  const durationError = touched.duration ? validateDuration(maxDuration) : '';
  const ready = !validateTarget(target) && !validateDuration(maxDuration);

  async function submit(event) {
    event.preventDefault();
    const nextTargetError = validateTarget(target);
    const nextDurationError = validateDuration(maxDuration);
    if (nextTargetError || nextDurationError) {
      setTouched({ target: true, duration: true });
      if (nextTargetError) targetRef.current?.focus();
      else durationRef.current?.focus();
      return;
    }
    if (busy || starting) return;
    setStarting(true);
    try {
      const run = await startRun(harness, filing, {
        target: target.trim(),
        mode,
        instruction,
        max_duration_minutes: Number(maxDuration),
      });
      setInstruction('');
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
        <label htmlFor="openhack-target">Workspace directory</label>
        <input id="openhack-target" name="target" ref={targetRef} autoFocus value={target} required maxLength={4096}
          onChange={e => setTarget(e.target.value)}
          onBlur={() => setTouched(prev => ({ ...prev, target: true }))}
          aria-invalid={targetError ? 'true' : undefined}
          aria-describedby={targetError ? 'openhack-target-error openhack-target-hint' : 'openhack-target-hint'}
          placeholder="./app or /workspace/services/api"
          autoComplete="off" autoCorrect="off" autoCapitalize="none" spellCheck="false"/>
        {targetError ? <small id="openhack-target-error" className="glitch-check tone-danger" role="alert">{targetError}</small> : null}
        <small id="openhack-target-hint">A source directory inside /workspace. Hidden directories and run state are refused; no live host is contacted.</small>
      </div>
      <div className="glitch-field">
        <span>Depth</span>
        <SegmentedControl label="Depth" value={mode} onChange={setMode} options={MODES} className="glitch-seg"/>
        <small>{MODE_HINT[mode]}</small>
      </div>
      <div className="glitch-field">
        <label htmlFor="openhack-instruction">
          <span className="glitch-field-row">Focus notes <em>optional</em></span>
        </label>
        <textarea id="openhack-instruction" name="instruction" rows={3} maxLength={4000} value={instruction}
          onChange={e => setInstruction(e.target.value)}
          placeholder="Focus on tenant isolation, session cookies, and SQL query builders…"/>
      </div>
      <div className="glitch-field">
        <label htmlFor="openhack-duration">Maximum scan duration (minutes)</label>
        <input id="openhack-duration" name="max_duration_minutes" ref={durationRef} type="number" inputMode="numeric"
          min="1" max="120" step="1" required value={maxDuration}
          onChange={e => setMaxDuration(e.target.value)}
          onBlur={() => setTouched(prev => ({ ...prev, duration: true }))}
          aria-invalid={durationError ? 'true' : undefined}
          aria-describedby={durationError ? 'openhack-duration-error openhack-duration-hint' : 'openhack-duration-hint'}/>
        {durationError ? <small id="openhack-duration-error" className="glitch-check tone-danger" role="alert">{durationError}</small> : null}
        <small id="openhack-duration-hint">Dyson stops the scan when this time limit is reached (1 to 120 minutes).</small>
      </div>
      <button className="btn btn-primary glitch-start" type="submit" disabled={Boolean(busy) || starting || !ready} title="Ctrl/⌘ + Enter">
        {starting ? 'Starting…' : busy ? busy : 'Start scan'}<kbd>⌘↵</kbd>
      </button>
      <small className="glitch-footnote">Findings and proof-of-concept notes are AI-generated from source without running code; verify before reporting.</small>
    </form>
  );
}

export function OpenHackTool({ harness, runs, busy, refresh, params, actions, onError }) {
  const target = params?.get('target') || '';
  return (
    <>
      <PageHeader eyebrow="AI source scan"
        title={<span className="glitch-tool-title"><OpenHackMark size={30}/>{harness.label}</span>}
        description="OpenHack scans a source directory under /workspace for security flaws using Swarm's cyber model, checks candidate findings across independent review passes, and writes source-based proof-of-concept notes without executing code or contacting a live host.">
        <HandRunNote label={harness.label}/>
      </PageHeader>
      <RunWorkspace harness={harness} runs={runs} busy={busy} refresh={refresh} params={params} compose={target} noun="Scan"
        onError={onError} actions={actions} empty="Scan a workspace directory with OpenHack"
        form={props => <OpenHackForm harness={harness} target={target} onError={onError} {...props}/>}/>
    </>
  );
}
