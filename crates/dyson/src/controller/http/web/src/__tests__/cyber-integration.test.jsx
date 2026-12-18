import React from 'react';
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { App } from '../components/app.jsx';
import { ElicitationModal } from '../components/ElicitationModal.jsx';
import { buildCommandItems } from '../components/command-palette.jsx';
import { ApiProvider } from '../hooks/useApi.js';
import { setCyberClient } from '../cyber/api.js';
import { __resetLedgerHooksForTests } from '../cyber/ledger/hooks.js';
import {
  setAgentInfo,
  setConversations,
  __resetAppStoreForTests,
} from '../store/app.js';
import {
  ensureSession,
  updateSession,
  __resetSessionsForTests,
} from '../store/sessions.js';

const INV = '0123456789abcdef0123456789abcdef';

function jsonResponse(data, status = 200) {
  return new Response(JSON.stringify(data), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

function makeStubClient(cyberResponses = {}) {
  return {
    loadFeedback: vi.fn(async () => []),
    load: vi.fn(async () => ({ turns: [], live: false })),
    createChat: vi.fn(async () => ({ id: 'c-new', title: 'New conversation' })),
    exportConversation: vi.fn(async () => new Blob(['{}'], { type: 'application/json' })),
    postModel: vi.fn(async () => ({})),
    send: vi.fn(() => ({ close: vi.fn() })),
    cancel: vi.fn(async () => ({})),
    feedback: vi.fn(async () => ({})),
    bindConversationInvestigation: vi.fn(async () => ({ investigation: INV })),
    listElicitations: vi.fn(async () => ({ pending: [] })),
    respondElicitation: vi.fn(async () => ({ ok: true })),
    cyberFetch: vi.fn(async (url) => {
      for (const [prefix, reply] of Object.entries(cyberResponses)) {
        if (url === prefix || url.startsWith(`${prefix}?`)) {
          return typeof reply === 'function' ? reply(url) : jsonResponse(reply);
        }
      }
      if (url === '/api/cyber/harnesses') {
        return jsonResponse([
          { id: 'strix', ui: 'strix', label: 'Strix', max_concurrent: 1 },
          { id: 'mantis', ui: 'mantis', label: 'Mantis', max_concurrent: 1 },
          { id: 'sourcescan', ui: 'sourcescan', label: 'Source scan', max_concurrent: 3 },
          { id: 'openhack', ui: 'openhack', label: 'OpenHack', max_concurrent: 1 },
          { id: 'surface', ui: 'surface', label: 'Surface map', max_concurrent: 2 },
          { id: 'apitest', ui: 'apitest', label: 'API test', max_concurrent: 1 },
          { id: 'imagescan', ui: 'imagescan', label: 'Image scan', max_concurrent: 3 },
          { id: 'report', ui: 'report', label: 'Report', max_concurrent: 1 },
        ]);
      }
      if (url === '/api/cyber/runs') return jsonResponse([]);
      if (url === '/api/cyber/investigations') {
        return jsonResponse([{ id: INV, title: 'Acme Q4', program: 'HackerOne', open_findings: 0, event_count: 1, updated_at: '2026-12-01T00:00:00Z' }]);
      }
      if (url === '/api/cyber/ledger/status') {
        return jsonResponse({ gate: { state: 'writable', epoch: 1 } });
      }
      if (url === '/_swarm/companion/v1') {
        return jsonResponse({ companions: [], manage_url: 'https://swarm.example.com/#/companion?glitch=box-1' });
      }
      return jsonResponse({});
    }),
  };
}

function renderApp(client) {
  return render(
    <ApiProvider client={client}>
      <App />
    </ApiProvider>,
  );
}

// The app loads these lazily.  Load them once up front so a cold module
// load never eats into a waitFor timeout in any test below.
beforeAll(async () => {
  await Promise.all([
    import('../cyber/CyberWorkspace.jsx'),
    import('../cyber/ConversationFiling.jsx'),
  ]);
});

beforeEach(() => {
  window.location.hash = '#/c/c1';
  __resetAppStoreForTests();
  __resetSessionsForTests();
  __resetLedgerHooksForTests();
  setCyberClient(null);
  setConversations([{ id: 'c1', title: 'Chat one', live: false, source: 'http' }]);
  ensureSession('c1');
  updateSession('c1', s => ({ ...s, loaded: true }));
});

afterEach(() => {
  cleanup();
  setCyberClient(null);
  __resetLedgerHooksForTests();
  window.location.hash = '';
  __resetAppStoreForTests();
  __resetSessionsForTests();
  vi.restoreAllMocks();
});

describe('ordinary Dyson navigation when cyber is disabled', () => {
  it('keeps the exact 5 tabs, ignores Cmd+6, omits Cyber from command palette, and hides filing', async () => {
    setAgentInfo({ name: 'Dyson', cyber: { enabled: false } });
    const client = makeStubClient();
    renderApp(client);

    const nav = screen.getByRole('navigation', { name: 'Workspace' });
    const tabs = within(nav).getAllByRole('button').map(b => b.getAttribute('aria-label'));
    expect(tabs).toEqual(['Conversations', 'Mind', 'Artifacts', 'Activity', 'Audit']);
    expect(screen.queryByRole('button', { name: /Cyber/ })).toBeNull();
    expect(screen.queryByLabelText(/Investigation/)).toBeNull();

    // Cmd+6 must not switch views when cyber is disabled.
    fireEvent.keyDown(window, { key: '6', metaKey: true });
    expect(window.location.hash).toBe('#/c/c1');

    // Command palette omits Cyber.
    const items = buildCommandItems({ conversations: [], providers: [], mindFiles: [], slashCommands: [], cyberEnabled: false });
    expect(items.filter(i => i.kind === 'View').map(i => i.label)).toEqual([
      'Conversations', 'Mind', 'Artifacts', 'Activity', 'Audit',
    ]);
  });

  it('falls back cleanly from #/cyber to conversations when cyber is disabled', async () => {
    window.location.hash = '#/cyber/tools/strix';
    setAgentInfo({ name: 'Dyson', cyber: { enabled: false } });
    const client = makeStubClient();
    renderApp(client);

    await waitFor(() => {
      expect(window.location.hash).toBe('#/c/c1');
    });
    expect(client.cyberFetch).not.toHaveBeenCalled();
  });
});

describe('cyber views when cyber.enabled is true', () => {
  it('exposes Cyber tab, Cmd+6, CommandPalette entry, tool pages, Runs, Board, and Companion', async () => {
    setAgentInfo({ name: 'Dyson Cyber', cyber: { enabled: true } });
    const client = makeStubClient();
    renderApp(client);

    const nav = screen.getByRole('navigation', { name: 'Workspace' });
    const cyberTab = within(nav).getByRole('button', { name: /Cyber/ });
    expect(cyberTab).toBeTruthy();

    // Command palette includes Cyber.
    const items = buildCommandItems({ conversations: [], providers: [], mindFiles: [], slashCommands: [], cyberEnabled: true });
    expect(items.filter(i => i.kind === 'View').map(i => i.label)).toContain('Cyber');

    // Cmd+6 switches into Cyber workspace and renders Strix + sidebar.
    let browserError;
    const onError = event => { browserError = event.message; };
    const onRejection = event => { browserError = String(event.reason); };
    window.addEventListener('error', onError);
    window.addEventListener('unhandledrejection', onRejection);
    const started = performance.now();
    try {
      fireEvent.keyDown(window, { key: '6', metaKey: true });
      await waitFor(() => {
        expect(screen.getByRole('navigation', { name: 'Cyber' })).toBeTruthy();
      }, {
        onTimeout(error) {
          const state = {
            hash: window.location.hash,
            selectedTab: nav.querySelector('[aria-current="page"]')?.getAttribute('aria-label'),
            loading: Boolean(screen.queryByTestId('cyber-workspace-loading')),
            elapsedMs: Math.round(performance.now() - started),
            browserError: browserError?.slice(0, 300) ?? null,
          };
          error.message = 'Cyber navigation timeout: ' + JSON.stringify(state) + '\n' + error.message;
          return error;
        },
      });
    } finally {
      window.removeEventListener('error', onError);
      window.removeEventListener('unhandledrejection', onRejection);
    }
    await waitFor(() => {
      expect(screen.getByRole('link', { name: /Strix/ })).toBeTruthy();
      expect(screen.getByRole('link', { name: /Mantis/ })).toBeTruthy();
      expect(screen.getByRole('link', { name: /Source scan/ })).toBeTruthy();
      expect(screen.getByRole('link', { name: /OpenHack/ })).toBeTruthy();
      expect(screen.getByRole('link', { name: /Surface map/ })).toBeTruthy();
      expect(screen.getByRole('link', { name: /API test/ })).toBeTruthy();
      expect(screen.getByRole('link', { name: /Image scan/ })).toBeTruthy();
      expect(screen.getByRole('link', { name: /Report/ })).toBeTruthy();
      expect(screen.getByRole('link', { name: /Board/ })).toBeTruthy();
      expect(screen.getByRole('link', { name: /Runs/ })).toBeTruthy();
      expect(screen.getByRole('link', { name: /Terminal/ })).toBeTruthy();
      expect(screen.getByRole('link', { name: /Companion/ })).toBeTruthy();
    });

    // Navigate to OpenHack via hash change and verify source scan and pentest modes (cyber model only, no model picker).
    window.location.hash = '#/cyber/tools/openhack';
    fireEvent(window, new HashChangeEvent('hashchange'));
    await waitFor(() => {
      expect(screen.getByLabelText('Workspace directory')).toBeTruthy();
      expect(screen.queryByLabelText(/Model/)).toBeNull();
    });
    fireEvent.click(screen.getByRole('button', { name: 'Pentest' }));
    await waitFor(() => {
      expect(screen.getByLabelText('Target URL')).toBeTruthy();
      expect(screen.getByText('Engagement boundary')).toBeTruthy();
      expect(screen.queryByLabelText(/Model/)).toBeNull();
    });

    // Navigate to Board via hash change.
    window.location.hash = '#/cyber/board';
    fireEvent(window, new HashChangeEvent('hashchange'));
    await waitFor(() => {
      expect(screen.getByText('Acme Q4')).toBeTruthy();
    });

    // Navigate to Runs via hash change.
    window.location.hash = '#/cyber/runs';
    fireEvent(window, new HashChangeEvent('hashchange'));
    await waitFor(() => {
      expect(screen.getByRole('heading', { name: 'Runs' })).toBeTruthy();
    });
  });

  it('files a conversation into an investigation and includes investigation on turn send', async () => {
    setAgentInfo({ name: 'Dyson Cyber', cyber: { enabled: true } });
    const client = makeStubClient();
    renderApp(client);

    const select = await waitFor(() => screen.getByLabelText('Investigation'));
    fireEvent.change(select, { target: { value: INV } });

    await waitFor(() => {
      expect(client.bindConversationInvestigation).toHaveBeenCalledWith('c1', INV);
    });

    const textarea = screen.getByRole('textbox', { name: /^Message / });
    fireEvent.change(textarea, { target: { value: 'Check auth flow' } });
    fireEvent.keyDown(textarea, { key: 'Enter' });

    await waitFor(() => {
      expect(client.send).toHaveBeenCalled();
    });
    const sendArgs = client.send.mock.calls[0];
    expect(sendArgs[0]).toBe('c1');
    expect(sendArgs[1]).toBe('Check auth flow');
    expect(sendArgs[4]).toMatchObject({ investigation: INV });
  });
});

describe('live-target cyber_approval inside ElicitationModal', () => {
  it('renders BoundaryFields and submits the exact flat boundary shape Rust expects', async () => {
    const client = makeStubClient();
    client.listElicitations = vi.fn(async () => ({
      pending: [{
        id: 'elicit-cyber-1',
        server: 'dyson-cyber',
        message: 'Approve live scan of staging.',
        conversation_id: 'c1',
        cyber_approval: {
          harness: 'strix',
          host: 'app.example.com',
          target: 'https://app.example.com/login',
        },
        requestedSchema: { type: 'object', properties: {} },
      }],
    }));

    render(
      <ApiProvider client={client}>
        <ElicitationModal />
      </ApiProvider>,
    );

    await waitFor(() => {
      expect(screen.getByText(/Authorize live testing of/)).toBeTruthy();
    });
    expect(screen.getByText('https://app.example.com/login')).toBeTruthy();

    fireEvent.change(screen.getByLabelText('Authorization'), { target: { value: 'Acme Bug Bounty #42' } });
    fireEvent.change(screen.getByLabelText('Allowed techniques and program rules'), { target: { value: 'Standard web testing, test account only' } });
    fireEvent.change(screen.getByLabelText('Exclusions'), { target: { value: 'No DoS or social engineering' } });
    fireEvent.change(screen.getByLabelText('Stop conditions'), { target: { value: 'Any 5xx spike' } });
    fireEvent.change(screen.getByLabelText(/Requests per second/), { target: { value: '2' } });
    fireEvent.change(screen.getByLabelText(/Time limit \(minutes\)/), { target: { value: '45' } });
    fireEvent.click(screen.getByRole('checkbox', { name: /program permits automated testing/i }));

    fireEvent.click(screen.getByRole('button', { name: 'Authorize this host' }));

    await waitFor(() => {
      expect(client.respondElicitation).toHaveBeenCalledTimes(1);
    });
    expect(client.respondElicitation).toHaveBeenCalledWith('elicit-cyber-1', {
      action: 'accept',
      content: {
        in_scope_host: 'app.example.com',
        authorization: 'Acme Bug Bounty #42',
        rules_of_engagement: 'Standard web testing, test account only',
        exclusions: 'No DoS or social engineering',
        stop_conditions: 'Any 5xx spike',
        max_requests_per_second: 2,
        max_duration_minutes: 45,
        automated_testing_allowed: true,
      },
    });
  });

  it('submits { action: "decline" } when the operator declines', async () => {
    const client = makeStubClient();
    client.listElicitations = vi.fn(async () => ({
      pending: [{
        id: 'elicit-cyber-2',
        server: 'dyson-cyber',
        message: 'Approve live scan.',
        conversation_id: 'c1',
        cyber_approval: {
          harness: 'apitest',
          host: 'api.example.com',
          target: 'https://api.example.com',
        },
        requestedSchema: { type: 'object', properties: {} },
      }],
    }));

    render(
      <ApiProvider client={client}>
        <ElicitationModal />
      </ApiProvider>,
    );

    const declineBtn = await waitFor(() => screen.getByRole('button', { name: 'Decline' }));
    fireEvent.click(declineBtn);

    await waitFor(() => {
      expect(client.respondElicitation).toHaveBeenCalledWith('elicit-cyber-2', { action: 'decline' });
    });
  });
});
