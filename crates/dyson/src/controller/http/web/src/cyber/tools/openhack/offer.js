const LOCAL = ['./', '../', '/'];

const href = target => `#/cyber/tools/openhack?target=${encodeURIComponent(target)}`;

export function openhackOffer(text) {
  const value = String(text || '').trim();
  if (!value || /\s/.test(value) || value.includes('://')) return null;
  if (!LOCAL.some(prefix => value.startsWith(prefix))) return null;
  return {
    title: 'Scan with OpenHack',
    detail: `OpenHack runs an AI source code review on ${value} using Swarm's cyber model and writes source-based proof-of-concept notes without touching a live host.`,
    href: href(value),
  };
}

export const openhackTagline = 'AI source code security review of a directory in /workspace, with multi-pass validation and source-based PoC notes.';

export function openhackVerb(source) {
  const target = String(source?.target || '').trim();
  if (!target) return 'Preparing a source scan';
  return `Scanning ${target}`;
}
