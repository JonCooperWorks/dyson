import { boundaryRun, targetHost } from '../strix/boundary.js';

const LOCAL = ['./', '../', '/'];

const sourceHref = target => `#/cyber/tools/openhack?target=${encodeURIComponent(target)}`;
const pentestHref = target => `#/cyber/tools/openhack?mode=pentest&target=${encodeURIComponent(target)}`;

export function openhackOffer(text, runs) {
  const value = String(text || '').trim();
  if (!value || /\s/.test(value)) return null;
  if (/^https?:\/\//i.test(value)) {
    const host = targetHost(value);
    if (!host) return null;
    const prior = boundaryRun(runs, host);
    return {
      title: 'Pentest with OpenHack',
      detail: prior
        ? `OpenHack runs a live web pentest against ${value} inside an isolated sandbox locked to ${host} (your boundary from a prior scan is ready to review).`
        : `OpenHack runs a live web pentest against ${value} inside an isolated sandbox locked to ${host}. Needs your engagement boundary first.`,
      href: pentestHref(value),
    };
  }
  if (value.includes('://')) return null;
  if (!LOCAL.some(prefix => value.startsWith(prefix))) return null;
  return {
    title: 'Scan with OpenHack',
    detail: `OpenHack runs an AI source code review on ${value} through Swarm and writes source-based proof-of-concept notes without touching a live host.`,
    href: sourceHref(value),
  };
}

export const openhackTagline = 'AI source code security review of a /workspace directory, or an authorized live web pentest locked to your engagement host.';

export function openhackVerb(source) {
  const target = String(source?.target || '').trim();
  if (source?.mode === 'pentest') {
    if (!target) return 'Preparing a pentest';
    return `Pentesting ${target}`;
  }
  if (!target) return 'Preparing a source scan';
  return `Scanning ${target}`;
}
