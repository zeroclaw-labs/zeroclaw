import { markdownParser } from '@/lib/speechText';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import test from 'node:test';
import { Window } from 'happy-dom';
import React, { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import type { ChatMessage } from '@/contexts/AgentContext';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';

const values = new Map<string, string>([['zeroclaw_token', 'synthetic-paired-device']]);
const storage = { getItem: (k: string) => values.get(k) ?? null, setItem: (k: string, v: string) => values.set(k, v), removeItem: (k: string) => values.delete(k) };
let spoken: string[] = [];
let spokenUtterance: FakeUtterance | undefined;
let aborted = 0;
let capture: FakeRecognition;
let localStatus = 'available';
class FakeRecognition {
  static available = async () => localStatus;
  static install = async (options: { langs: string[]; processLocally?: boolean }) => {
    assert.deepEqual(options, { langs: ['en-US'], processLocally: true });
    localStatus = 'available';
    return true;
  };
  lang = ''; continuous = false; interimResults = false; processLocally = false;
  onresult: Function | null = null; onerror: Function | null = null; onend: Function | null = null;
  onspeechstart: Function | null = null; onspeechend: Function | null = null;
  constructor() { capture = this; }
  start() {}
  stop() {
    this.onresult?.({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Final after stop' } }] });
    this.onend?.();
  }
  abort() { aborted++; }
}
class FakeUtterance {
  onerror: (() => void) | null = null;
  onend: (() => void) | null = null;
  constructor(public text: string) {}
}
const speech = Object.assign(new EventTarget(), {
  getVoices: () => [{ voiceURI: 'synthetic-local-voice', name: 'Test local voice', lang: 'en-US', localService: true },
    { voiceURI: 'synthetic-pt-voice', name: 'Test Portuguese voice', lang: 'pt-BR', localService: true }],
  cancel: () => {}, speak: (u: FakeUtterance) => { spokenUtterance = u; spoken.push(u.text); },
});
const fakeWindow = Object.assign(new EventTarget(), {
  location: { protocol: 'https:', host: 'zc.example', hostname: 'zc.example', port: '', pathname: '/', search: '' },
  isSecureContext: true, SpeechRecognition: FakeRecognition, speechSynthesis: speech,
  setTimeout, clearTimeout,
});
const fakeDocument = Object.assign(new EventTarget(), { visibilityState: 'visible' });
Object.assign(globalThis, { React, window: fakeWindow, document: fakeDocument, localStorage: storage,
  SpeechSynthesisUtterance: FakeUtterance, DOMParser: new Window().DOMParser,
  MutationObserver: class { observe() {} disconnect() {} },
  IS_REACT_ACT_ENVIRONMENT: true,
});
const preferences = { dictation: true, reading: true, automatic: false, language: 'en-US', recognition: 'local', voice: 'synthetic-local-voice', rate: 1 };
const otherPreferences = { ...preferences, dictation: false, reading: false, voice: 'other-device-voice', language: 'pt-BR', rate: 1.3 };
const silentPreferences = { ...preferences, dictation: false, reading: false, voice: '' };
const perDevice = new Map([['synthetic-device', preferences], ['other-device', otherPreferences], ['silent-device', silentPreferences]]);
let globalSilenceSeconds = 15;
const requests: { path: string; method: string; body: string | null }[] = [];
globalThis.fetch = async (input, init) => {
  const path = String(input);
  requests.push({ path, method: init?.method ?? 'GET', body: typeof init?.body === 'string' ? init.body : null });
  if (path.startsWith('/api/config/prop')) {
    if (init?.method === 'PUT') { const body = JSON.parse(String(init.body)); assert.equal(body.path, 'gateway.voice_silence_timeout_secs'); globalSilenceSeconds = body.value; }
    return new Response(JSON.stringify({ path: 'gateway.voice_silence_timeout_secs', value: String(globalSilenceSeconds) }), { headers: { 'Content-Type': 'application/json' } });
  }
  if (path === '/api/devices') return new Response(JSON.stringify({
    current_device_id: 'synthetic-device',
    devices: [
      { id: 'synthetic-device', name: 'Example browser A', device_type: 'browser' },
      { id: 'other-device', name: 'Example browser B', device_type: 'browser' },
      { id: 'silent-device', name: 'Example silent browser', device_type: 'browser' },
    ],
  }), { headers: { 'Content-Type': 'application/json' } });
  const deviceId = path === '/api/devices/me/voice' ? 'synthetic-device' : decodeURIComponent(path.split('/')[3] ?? '');
  const selected = perDevice.get(deviceId);
  if (!selected) return new Response('', { status: 404 });
  if (init?.method === 'PUT') {
    // As the gateway does: fields left out of the body keep their saved value.
    const incoming = JSON.parse(String(init.body)) as Partial<typeof preferences>;
    for (const key of Object.keys(selected) as (keyof typeof preferences)[]) {
      if (key in incoming) Object.assign(selected, { [key]: incoming[key] });
    }
  }
  return new Response(JSON.stringify({ device_id: deviceId, preferences: selected }), { headers: { 'Content-Type': 'application/json' } });
};
const { default: Controls } = await import('./BrowserVoiceControls.tsx');
const { saveVoicePreferences, useVoicePreferences } = await import('../lib/browserVoice.ts');
const { mapServerMessagesToPersisted, persistedToUiMessages } = await import('../lib/chatHistoryStorage.ts');
const reply = (id: string, content: string) => ({ id, content, role: 'agent' as const, timestamp: new Date(0) });
const options = { createNodeMock: () => ({ getClientRects: () => [1], parentElement: null }) };

async function mount(onTranscript = (_text: string) => {}) {
  spoken = []; aborted = 0; localStatus = 'available'; fakeDocument.visibilityState = 'visible';
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Controls, { messages: [reply('old', 'Historical reply')], hydrated: true, typing: false, onTranscript }), options); });
  return renderer;
}

test('voice preferences use the paired-device API without writing browser preferences', async () => {
  const before = new Map(values);
  await saveVoicePreferences(preferences as Parameters<typeof saveVoicePreferences>[0]);
  assert.deepEqual(values, before);
  const sent = requests[requests.length - 1]!;
  assert.equal(sent.path, '/api/devices/me/voice'); assert.equal(sent.method, 'PUT');
  assert.equal(JSON.parse(sent.body!).device_id, undefined);
});

test('short press reads once; hold enables continuous; click disables without persisting', async () => {
  const renderer = await mount();
  assert.deepEqual(spoken, []);
  const speaker = () => renderer.root.findAllByType('button')[1]!;
  assert.match(speaker().findByType('svg').props.className, /lucide-volume-x/);
  await act(async () => { speaker().props.onClick(); });
  assert.deepEqual(spoken, ['Historical reply']);
  await act(async () => { speaker().props.onClick(); });
  const writes = requests.filter(r => r.method === 'PUT').length;
  await act(async () => {
    speaker().props.onPointerDown({ button: 0, pointerId: 1, currentTarget: { setPointerCapture() {} } });
    await new Promise(resolve => setTimeout(resolve, 650));
  });
  await act(async () => { speaker().props.onPointerUp(); speaker().props.onClick(); });
  assert.equal(speaker().props['aria-pressed'], true);
  await act(async () => {
    renderer.update(createElement(Controls, { messages: [reply('old', 'Historical reply'), reply('new', 'New reply')], hydrated: true, typing: false, onTranscript() {} }));
  });
  assert.equal(spoken[spoken.length - 1], 'New reply');
  await act(async () => { speaker().props.onClick(); });
  assert.equal(speaker().props['aria-pressed'], false);
  assert.equal(requests.filter(r => r.method === 'PUT').length, writes);
  await act(async () => { renderer.unmount(); });
});

test('clicking the active microphone keeps the final transcript emitted on stop', async () => {
  const transcripts: string[] = [];
  const renderer = await mount(text => transcripts.push(text));
  const mic = () => renderer.root.findAllByType('button')[0]!;
  const icon = () => mic().findByType('svg').props.className;
  assert.match(icon(), /lucide-mic-off/);
  await act(async () => { await mic().props.onClick(); });
  assert.match(icon(), /lucide-mic(?: |$)/);
  await act(async () => { await mic().props.onClick(); });
  assert.match(icon(), /lucide-mic-off/);
  assert.deepEqual(transcripts, ['Final after stop']);
  assert.equal(aborted, 0);
  assert.equal(mic().props['aria-pressed'], false);
  await act(async () => { renderer.unmount(); });
});

test('sending cancels capture and discards late text for the submitted draft', async () => {
  const captureRef = React.createRef<() => void>();
  const transcripts: string[] = [];
  let renderer!: ReactTestRenderer;
  await act(async () => {
    renderer = create(createElement(Controls, { messages: [], hydrated: true, typing: false,
      onTranscript: text => transcripts.push(text), captureRef }), options);
  });
  const mic = () => renderer.root.findAllByType('button')[0]!;
  await act(async () => { await mic().props.onClick(); });
  assert.equal(mic().props['aria-pressed'], true);
  const late = capture.onresult!;
  await act(async () => { captureRef.current?.(); });
  late({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Late text' } }] });
  assert.deepEqual(transcripts, []);
  assert.equal(mic().props['aria-pressed'], false);
  await act(async () => { renderer.unmount(); });
});

test('local dictation appends final text; hiding prevents stale results; unavailable local never starts capture', async () => {
  const transcripts: string[] = [];
  const renderer = await mount(text => transcripts.push(text));
  const mic = () => renderer.root.findAllByType('button')[0]!;
  await act(async () => { await mic().props.onClick(); });
  // The click handler starts asynchronously after capability detection.
  await act(async () => { await Promise.resolve(); });
  assert.equal(capture.processLocally, true);
  const stale = capture.onresult!;
  await act(async () => { stale({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Draft only' } }] }); });
  assert.deepEqual(transcripts, ['Draft only']);
  await act(async () => { fakeDocument.visibilityState = 'hidden'; fakeDocument.dispatchEvent(new Event('visibilitychange')); });
  assert.equal(aborted, 1);
  stale({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Discard this' } }] });
  assert.deepEqual(transcripts, ['Draft only']);
  fakeDocument.visibilityState = 'visible'; localStatus = 'unavailable';
  const prior = capture;
  await act(async () => { await mic().props.onClick(); await Promise.resolve(); });
  assert.equal(capture, prior);
  assert.equal(renderer.root.findAllByProps({ role: 'alert' }).length, 1);
  await act(async () => { renderer.unmount(); });
});

test('keyboard continuous mode reads only completed new assistant replies', async () => {
  const renderer = await mount();
  const speaker = () => renderer.root.findAllByType('button')[1]!;
  await act(async () => { speaker().props.onKeyDown({ key: 'Enter', shiftKey: true, preventDefault() {} }); });
  assert.equal(speaker().props['aria-pressed'], true);
  const messages: ChatMessage[] = [reply('old', 'Historical reply'),
    { ...reply('notice', 'Lifecycle notice'), notice: true },
    { ...reply('command', 'Local command output'), ephemeral: true },
    { ...reply('user', 'User message'), role: 'user' as const },
    { ...reply('tool', 'Tool output'), toolCall: { name: 'test', args: {}, output: 'Tool output' } },
    reply('final', 'Completed answer')];
  await act(async () => { renderer.update(createElement(Controls, { messages, hydrated: true, typing: true, onTranscript() {} })); });
  assert.deepEqual(spoken, []);
  await act(async () => { renderer.update(createElement(Controls, { messages, hydrated: true, typing: false, onTranscript() {} })); });
  assert.deepEqual(spoken, ['Completed answer']);
  await act(async () => { renderer.unmount(); });
});

test('an unknown browser speech availability never renders a translation key', async () => {
  localStatus = 'unrecognized-browser-status';
  const { default: Settings } = await import('./BrowserVoiceSettings.tsx');
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Settings), options); });
  try {
    const rendered = JSON.stringify(renderer.toJSON());
    assert.ok(rendered.includes('unavailable'));
    assert.ok(!rendered.includes('voice.status_'));
  } finally {
    await act(async () => { renderer.unmount(); });
    localStatus = 'available';
  }
});

test('the language download explicitly requests local recognition', async () => {
  localStatus = 'downloadable';
  const { default: Settings } = await import('./BrowserVoiceSettings.tsx');
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Settings), options); });
  const install = renderer.root.findAllByType('button')
    .find(button => button.props.children === 'Download local language pack');
  assert.ok(install);
  await act(async () => { await install.props.onClick(); });
  assert.equal(localStatus, 'available');
  await act(async () => { renderer.unmount(); });
});

test('configuration includes the usage guide and server-side device persistence explanation', async () => {
  const { default: Settings } = await import('./BrowserVoiceSettings.tsx');
  const html = renderToStaticMarkup(createElement(Settings));
  for (const text of ['How to use dictation and reading', 'Click the microphone', '15 seconds of silence', 'automatically', '0 for manual-only sending', 'press and hold', 'Shift+Enter', 'paired-device ID', 'never switches to an online service']) {
    assert.ok(html.includes(text), `missing help: ${text}`);
  }
});

test('a trim notice is silent and the reply waits for an active microphone to stop', async () => {
  const renderer = await mount();
  const button = (index: number) => renderer.root.findAllByType('button')[index]!;
  await act(async () => {
    button(1).props.onKeyDown({ key: 'Enter', shiftKey: true, preventDefault() {} });
    await button(0).props.onClick();
  });
  const messages = [
    reply('old', 'Historical reply'),
    { ...reply('trim', 'Earlier conversation history was trimmed'), notice: true, ephemeral: true },
    reply('answer', 'Two plus two is four.'),
  ];
  await act(async () => {
    renderer.update(createElement(Controls, { messages, hydrated: true, typing: false, onTranscript() {} }));
  });
  assert.deepEqual(spoken, []);
  await act(async () => { await button(0).props.onClick(); });
  assert.deepEqual(spoken, ['Two plus two is four.']);
  await act(async () => { renderer.unmount(); });
});

test('continuous reading plays every waiting reply in order without replaying history or notices', async () => {
  const renderer = await mount();
  const speaker = () => renderer.root.findAllByType('button')[1]!;
  await act(async () => {
    speaker().props.onKeyDown({ key: 'Enter', shiftKey: true, preventDefault() {} });
  });
  const old = reply('old', 'Historical reply');
  await act(async () => {
    renderer.update(createElement(Controls, { messages: [old, reply('a', 'First reply')],
      hydrated: true, typing: false, onTranscript() {} }));
  });
  assert.deepEqual(spoken, ['First reply']);
  const messages = [old, reply('a', 'First reply'),
    { ...reply('notice', 'History was trimmed'), ephemeral: true, notice: true },
    reply('b', 'Second reply'), reply('c', 'Third reply')];
  await act(async () => {
    renderer.update(createElement(Controls, { messages, hydrated: true, typing: false, onTranscript() {} }));
  });
  assert.deepEqual(spoken, ['First reply']);
  await act(async () => { spokenUtterance?.onend?.(); });
  assert.deepEqual(spoken, ['First reply', 'Second reply']);
  await act(async () => { spokenUtterance?.onend?.(); });
  assert.deepEqual(spoken, ['First reply', 'Second reply', 'Third reply']);
  await act(async () => { spokenUtterance?.onend?.(); });
  assert.deepEqual(spoken, ['First reply', 'Second reply', 'Third reply']);
  await act(async () => { renderer.unmount(); });
});

test('waiting replies are not converted again while playback is busy', async (context) => {
  const parse = context.mock.method(markdownParser, 'parse');
  const renderer = await mount();
  try {
    const speaker = () => renderer.root.findAllByType('button')[1]!;
    await act(async () => { speaker().props.onKeyDown({ key: 'Enter', shiftKey: true, preventDefault() {} }); });
    const messages = [reply('old', 'Historical reply'), reply('first', 'First reply')];
    await act(async () => { renderer.update(createElement(Controls, { messages, hydrated: true, typing: false, onTranscript() {} })); });
    assert.deepEqual(spoken, ['First reply']);
    const before = parse.mock.callCount();
    const waiting = [...messages, reply('waiting', '**Waiting** reply\n\n' + 'Long paragraph.\n'.repeat(1000))];
    for (let n = 0; n < 5; n++) {
      await act(async () => { renderer.update(createElement(Controls, { messages: waiting, hydrated: true, typing: false, onTranscript() {} })); });
    }
    assert.equal(parse.mock.callCount(), before, 'composer rerenders must not repeatedly render/parse waiting Markdown');
    await act(async () => { spokenUtterance?.onend?.(); });
    assert.equal(spoken.length, 2);
    assert.match(spoken[1]!, /^Waiting reply/);
    assert.ok(parse.mock.callCount() > before, 'the queued reply is prepared when playback becomes available');
  } finally {
    await act(async () => { renderer.unmount(); });
  }
});

test('reloaded history with regenerated IDs is never treated as a live reply', async () => {
  const renderer = await mount();
  const speaker = () => renderer.root.findAllByType('button')[1]!;
  await act(async () => { speaker().props.onKeyDown({ key: 'Enter', shiftKey: true, preventDefault() {} }); });
  const rows = [{ role: 'assistant' as const, content: 'Historical reply', created_at: null }];
  const restored = persistedToUiMessages(mapServerMessagesToPersisted(rows));
  await act(async () => { renderer.update(createElement(Controls, { messages: restored, hydrated: true, typing: false, onTranscript() {} })); });
  assert.deepEqual(spoken, []);
  await act(async () => { renderer.update(createElement(Controls, { messages: [...restored, reply('live', 'New completed reply')], hydrated: true, typing: false, onTranscript() {} })); });
  assert.deepEqual(spoken, ['New completed reply']);
  const again = persistedToUiMessages(mapServerMessagesToPersisted([...rows, { role: 'assistant', content: 'New completed reply', created_at: null }]));
  await act(async () => { renderer.update(createElement(Controls, { messages: again, hydrated: true, typing: false, onTranscript() {} })); });
  assert.deepEqual(spoken, ['New completed reply']);
  await act(async () => { renderer.unmount(); });
});

test('returning to a tab refetches server preferences and disables stale reading choices', async () => {
  const original = { ...preferences };
  const renderer = await mount();
  try {
    preferences.reading = false;
    preferences.recognition = 'browser';
    fakeDocument.visibilityState = 'hidden';
    await act(async () => { fakeDocument.dispatchEvent(new Event('visibilitychange')); });
    fakeDocument.visibilityState = 'visible';
    await act(async () => { fakeDocument.dispatchEvent(new Event('visibilitychange')); });
    assert.equal(renderer.root.findAllByType('button').length, 1);
    await act(async () => { renderer.root.findByType('button').props.onClick(); });
    assert.equal(capture.processLocally, false);
    preferences.dictation = false;
    await act(async () => { fakeWindow.dispatchEvent(new Event('focus')); });
    assert.equal(renderer.root.findAllByType('button').length, 0);
  } finally {
    await act(async () => { renderer.unmount(); });
    Object.assign(preferences, original);
  }
});

test('an old resume fetch cannot overwrite a newer saved preference', async () => {
  const original = { ...preferences };
  const originalFetch = globalThis.fetch;
  function Probe() { return createElement('output', null, JSON.stringify(useVoicePreferences())); }
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Probe)); });
  let resolve!: (response: Response) => void;
  const pending = new Promise<Response>(done => { resolve = done; });
  let delay = true;
  globalThis.fetch = async (input, init) => {
    if (delay && (!init?.method || init.method === 'GET')) { delay = false; return pending; }
    return originalFetch(input, init);
  };
  try {
    await act(async () => { fakeWindow.dispatchEvent(new Event('focus')); });
    await act(async () => { await saveVoicePreferences({ ...preferences, recognition: 'local', reading: false }); });
    await act(async () => { resolve(new Response(JSON.stringify({ device_id: 'synthetic-device', preferences: original }), { headers: { 'Content-Type': 'application/json' } })); });
    const state = JSON.parse(String(renderer.root.findByType('output').children[0]));
    assert.equal(state.preferences.reading, false);
    assert.equal(state.ready, true);
  } finally {
    globalThis.fetch = originalFetch;
    await act(async () => { renderer.unmount(); });
    Object.assign(preferences, original);
  }
});

test('cross-tab messages invalidate server state without carrying preference authority', async () => {
  const original = { ...preferences };
  const stored = new Map(values);
  const sent: unknown[] = [];
  const channels: Notifications[] = [];
  class Notifications {
    onmessage: ((event: { data: unknown }) => void) | null = null;
    closed = false;
    constructor(_topic: string) { channels.push(this); }
    postMessage(data: unknown) { sent.push(data); }
    close() { this.closed = true; }
  }
  Object.assign(fakeWindow, { BroadcastChannel: Notifications });
  function Probe() { return createElement('output', null, JSON.stringify(useVoicePreferences())); }
  let renderer!: ReactTestRenderer;
  try {
    await act(async () => { renderer = create(createElement(Probe)); });
    preferences.reading = false;
    await act(async () => { channels[0]!.onmessage!({ data: { device_id: 'synthetic-device', preferences: { reading: true } } }); });
    assert.equal(JSON.parse(String(renderer.root.findByType('output').children[0])).preferences.reading, false);
    await act(async () => { await saveVoicePreferences({ ...preferences, recognition: 'local', reading: true }); });
    assert.deepEqual(sent, [{ device_id: 'synthetic-device' }]);
    assert.deepEqual(values, stored);
  } finally {
    if (renderer) await act(async () => { renderer.unmount(); });
    Reflect.deleteProperty(fakeWindow, 'BroadcastChannel');
    Object.assign(preferences, original);
  }
  assert.ok(channels.every(channel => channel.closed));
});

test('device list loads and edits the selected record without changing this browser', async () => {
  const ownBefore = { ...preferences };
  const otherBefore = { ...otherPreferences };
  const { default: Settings } = await import('./BrowserVoiceSettings.tsx');
  let renderer!: ReactTestRenderer;
  const reading = () => renderer.root.findAllByType('label').find(label => label.children.some(child => typeof child === 'string' && child.includes('Show speaker / enable reading')))!.findByType('input');
  try {
    await act(async () => { renderer = create(createElement(Settings)); });
    const list = () => renderer.root.findByProps({ 'aria-label': 'Paired device' });
    assert.equal(list().props.value, 'synthetic-device');
    assert.equal(list().findAllByType('option').length, 3);
    await act(async () => { list().props.onChange({ target: { value: 'other-device' } }); });
    assert.equal(reading().props.checked, false);
    assert.ok(JSON.stringify(renderer.toJSON()).includes('other-device-voice'));
    await act(async () => { reading().props.onChange({ target: { checked: true } }); });
    assert.equal(otherPreferences.reading, true);
    assert.deepEqual(preferences, ownBefore);
    const write = requests.filter(request => request.method === 'PUT').slice(-1)[0]!;
    assert.equal(write.path, '/api/devices/other-device/voice');
    await act(async () => { list().props.onChange({ target: { value: 'silent-device' } }); });
    assert.equal(reading().props.checked, false);
    await act(async () => { list().props.onChange({ target: { value: 'synthetic-device' } }); });
    assert.equal(reading().props.checked, ownBefore.reading);
  } finally {
    if (renderer) await act(async () => { renderer.unmount(); });
    Object.assign(preferences, ownBefore); Object.assign(otherPreferences, otherBefore);
  }
});

test('a settings screen that has not reloaded saves only the changed field', async () => {
  const before = { ...preferences };
  const { default: Settings } = await import('./BrowserVoiceSettings.tsx');
  let renderer!: ReactTestRenderer;
  try {
    preferences.recognition = 'browser';
    await act(async () => { renderer = create(createElement(Settings)); });
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 20)); });
    // Another computer switches this device to on-device recognition. This screen
    // gets no focus, visibility or same-browser notice, so it keeps its old copy.
    preferences.recognition = 'local';
    const rate = renderer.root.find(node => node.type === 'input' && node.props.type === 'range');
    await act(async () => { rate.props.onPointerUp({ currentTarget: { valueAsNumber: 1.5 } }); });
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 20)); });
    const write = requests.filter(request => request.method === 'PUT').slice(-1)[0]!;
    assert.equal(write.path, '/api/devices/synthetic-device/voice');
    assert.deepEqual(JSON.parse(write.body!), { rate: 1.5 });
    assert.equal(preferences.rate, 1.5);
    assert.equal(preferences.recognition, 'local', 'the rate change kept the recognition change made elsewhere');
  } finally {
    if (renderer) await act(async () => { renderer.unmount(); });
    Object.assign(preferences, before);
  }
});

test('a late selected-device response cannot repaint a different device configuration', async () => {
  const originalFetch = globalThis.fetch;
  let resolve!: (response: Response) => void;
  const pending = new Promise<Response>(done => { resolve = done; });
  globalThis.fetch = async (input, init) => String(input) === '/api/devices/other-device/voice' ? pending : originalFetch(input, init);
  function Probe({ id }: { id: string }) { return createElement('output', null, JSON.stringify(useVoicePreferences(id))); }
  let renderer!: ReactTestRenderer;
  try {
    await act(async () => { renderer = create(createElement(Probe, { id: 'synthetic-device' })); });
    await act(async () => { renderer.update(createElement(Probe, { id: 'other-device' })); });
    await act(async () => { renderer.update(createElement(Probe, { id: 'silent-device' })); });
    await act(async () => { resolve(new Response(JSON.stringify({ device_id: 'other-device', preferences: otherPreferences }), { headers: { 'Content-Type': 'application/json' } })); });
    const state = JSON.parse(String(renderer.root.findByType('output').children[0]));
    assert.equal(state.deviceId, 'silent-device');
    assert.equal(state.preferences.voice, '');
    assert.equal(state.preferences.reading, false);
  } finally {
    if (renderer) await act(async () => { renderer.unmount(); });
    globalThis.fetch = originalFetch;
  }
});


test('stopping one pane does not cancel playback owned by another pane', async () => {
  const owner = await mount();
  const other = await mount();
  const speaker = (pane: ReactTestRenderer) => pane.root.findAllByType('button')[1]!;
  const cancelled: string[] = [];
  const cancel = speech.cancel;
  speech.cancel = () => { cancelled.push('cancel'); };
  try {
    await act(async () => { speaker(owner).props.onClick(); });
    assert.equal(speaker(owner).props['aria-busy'], true);
    await act(async () => {
      speaker(other).props.onKeyDown({ key: 'Enter', shiftKey: true, preventDefault() {} });
      speaker(other).props.onKeyDown({ key: 'Enter', shiftKey: true, preventDefault() {} });
    });
    assert.deepEqual(cancelled, []);
    assert.equal(speaker(owner).props['aria-busy'], true);
    await act(async () => { speaker(owner).props.onClick(); });
    assert.deepEqual(cancelled, ['cancel']);
  } finally {
    await act(async () => { other.unmount(); owner.unmount(); });
    speech.cancel = cancel;
  }
});

test('manual playback in a second pane shows the playback busy message', async () => {
  const owner = await mount();
  const other = await mount();
  const speaker = (pane: ReactTestRenderer) => pane.root.findAllByType('button')[1]!;
  try {
    await act(async () => { speaker(owner).props.onClick(); });
    await act(async () => { speaker(other).props.onClick(); });
    assert.deepEqual(spoken, ['Historical reply']);
    const alert = other.root.findByProps({ role: 'alert' });
    assert.match(alert.children.join(''), /audio is busy/);
  } finally {
    await act(async () => { other.unmount(); owner.unmount(); });
  }
});

test('speaker reads rendered Markdown while preserving literal shell punctuation', async () => {
  const renderer = await mount();
  const markdown = '## **Status**\n\n- *Atualizado*\n- [Painel](https://example.com/private)\n\n---\n\n`apt-get --yes` e `a*b`.';
  await act(async () => { renderer.update(createElement(Controls, { messages: [reply('markdown', markdown)], hydrated: true, typing: false, onTranscript() {} })); });
  await act(async () => { renderer.root.findAllByType('button')[1]!.props.onClick(); });
  assert.equal(spoken.length, 1);
  assert.match(spoken[0]!, /Status/);
  assert.match(spoken[0]!, /Atualizado/);
  assert.match(spoken[0]!, /Painel/);
  assert.doesNotMatch(spoken[0]!, /https:|\*\*|---|##/);
  assert.match(spoken[0]!, /apt-get --yes/);
  assert.match(spoken[0]!, /a\*b/);
  await act(async () => { renderer.unmount(); });
});


test('narration omits only the trailing crab signature', async () => {
  const { speechText } = await import('../lib/speechText.ts');
  assert.equal(speechText('**Concluído.** 🦀'), 'Concluído.');
  assert.equal(speechText('Concluído.\n\n🦀 🦀'), 'Concluído.');
  assert.equal(speechText('🦀'), '');
  assert.equal(speechText('O 🦀 continua no texto.'), 'O 🦀 continua no texto.');
});


test('silence waits for speech activity, stops capture and submits once after final results', async (context) => {
  let submitted = 0;
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Controls, { messages: [], hydrated: true, typing: false, onTranscript() {}, onSilence() { submitted++; } }), options); });
  context.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Ready to send' } }] });
    capture.onspeechstart?.();
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: false, 0: { transcript: 'Still speaking' } }] });
    await act(async () => { context.mock.timers.tick(30000); });
    assert.equal(submitted, 0, 'ongoing speech is not silence');
    capture.onspeechend?.();
    await act(async () => { context.mock.timers.tick(14999); });
    assert.equal(submitted, 0);
    await act(async () => { context.mock.timers.tick(1); });
    assert.equal(submitted, 1);
    await act(async () => { context.mock.timers.tick(30000); });
    assert.equal(submitted, 1);
  } finally { context.mock.timers.reset(); await act(async () => { renderer.unmount(); }); }
});

test('empty capture and a cancelled capture never auto-submit', async (context) => {
  let submitted = 0;
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Controls, { messages: [], hydrated: true, typing: false, onTranscript() {}, onSilence() { submitted++; } }), options); });
  context.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    capture.stop = () => { capture.onend?.(); };
    await act(async () => { context.mock.timers.tick(15000); });
    assert.equal(submitted, 0);
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Unsent draft' } }] });
    await act(async () => { renderer.unmount(); });
    await act(async () => { context.mock.timers.tick(15000); });
    assert.equal(submitted, 0);
  } finally { context.mock.timers.reset(); }
});

test('formatting-only and signature-only replies do not block continuous narration', async () => {
  const previous = preferences.automatic; preferences.automatic = true;
  const renderer = await mount();
  try {
    await act(async () => { renderer.update(createElement(Controls, { messages: [reply('old', 'Historical reply'), reply('empty', '---'), reply('signature', '🦀'), reply('next', '**Done** 🦀')], hydrated: true, typing: false, onTranscript() {} })); });
    assert.deepEqual(spoken, ['Done']);
  } finally { preferences.automatic = previous; await act(async () => { renderer.unmount(); }); }
});


test('the voice screen edits the global silence property rather than a device record', async () => {
  const { default: Settings } = await import('./BrowserVoiceSettings.tsx');
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Settings)); });
  try {
    const field = renderer.root.findByProps({ 'aria-label': 'Silence before sending (seconds)' });
    assert.equal(field.props.value, '15');
    await act(async () => { field.props.onChange({ target: { value: '35' } }); });
    const before = requests.length;
    await act(async () => { renderer.root.findAllByType('button').find(button => button.children.includes('Save global voice settings'))!.props.onClick(); });
    assert.equal(globalSilenceSeconds, 35);
    const writes = requests.slice(before).filter(request => request.method === 'PUT');
    assert.equal(writes.length, 1);
    assert.equal(writes[0]!.path, '/api/config/prop');
    assert.deepEqual(JSON.parse(writes[0]!.body!), { path: 'gateway.voice_silence_timeout_secs', value: 35 });
  } finally { globalSilenceSeconds = 15; await act(async () => { renderer.unmount(); }); }
});

test('global zero disables automatic sending and hidden chats cancel pending sends', async (context) => {
  globalSilenceSeconds = 0;
  let submitted = 0;
  let renderer!: ReactTestRenderer;
  const mountControl = async () => { await act(async () => { renderer = create(createElement(Controls, { messages: [], hydrated: true, typing: false, onTranscript() {}, onSilence() { submitted++; } }), options); }); };
  await mountControl();
  context.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Manual only' } }] });
    await act(async () => { context.mock.timers.tick(60000); });
    assert.equal(submitted, 0);
    await act(async () => { renderer.unmount(); });
    globalSilenceSeconds = 15;
    await mountControl();
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Cancel on hiding' } }] });
    await act(async () => { fakeDocument.visibilityState = 'hidden'; fakeDocument.dispatchEvent(new Event('visibilitychange')); });
    await act(async () => { context.mock.timers.tick(15000); });
    assert.equal(submitted, 0);
  } finally { globalSilenceSeconds = 15; fakeDocument.visibilityState = 'visible'; context.mock.timers.reset(); await act(async () => { renderer.unmount(); }); }
});


test('a browser ending recognition early still waits out the configured silence', async (context) => {
  let submitted = 0;
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Controls, { messages: [], hydrated: true, typing: false, onTranscript() {}, onSilence() { submitted++; } }), options); });
  context.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Completed dictation' } }] });
    await act(async () => { context.mock.timers.tick(5000); capture.onend?.(); });
    await act(async () => { context.mock.timers.tick(9999); });
    assert.equal(submitted, 0);
    await act(async () => { context.mock.timers.tick(1); });
    assert.equal(submitted, 1);
  } finally { context.mock.timers.reset(); await act(async () => { renderer.unmount(); }); }
});

test('an edit after the browser ends recognition cancels the pending send', async (context) => {
  let submitted = 0;
  const autoSendCancelRef = React.createRef<() => void>();
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Controls, { messages: [], hydrated: true, typing: false, onTranscript() {}, onSilence() { submitted++; }, autoSendCancelRef }), options); });
  context.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Completed dictation' } }] });
    await act(async () => { context.mock.timers.tick(5000); capture.onend?.(); });
    await act(async () => { autoSendCancelRef.current?.(); });
    await act(async () => { context.mock.timers.tick(30000); });
    assert.equal(submitted, 0);
  } finally { context.mock.timers.reset(); await act(async () => { renderer.unmount(); }); }
});

test('an edit while the microphone is still starting cancels that dictation\'s automatic send', async (context) => {
  let submitted = 0;
  const autoSendCancelRef = React.createRef<() => void>();
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Controls, { messages: [], hydrated: true, typing: false, onTranscript() {}, onSilence() { submitted++; }, autoSendCancelRef }), options); });
  const available = FakeRecognition.available;
  let languagePackReady!: (status: string) => void;
  FakeRecognition.available = () => new Promise<string>(resolve => { languagePackReady = resolve; });
  const previous = capture;
  context.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    // The microphone lights up, then waits for the on-device language check.
    await act(async () => { renderer.root.findAllByType('button')[0]!.props.onClick(); });
    assert.equal(renderer.root.findAllByType('button')[0]!.props['aria-pressed'], true);
    await act(async () => { autoSendCancelRef.current?.(); });
    await act(async () => { languagePackReady('available'); });
    assert.notEqual(capture, previous, 'capture started after the check');
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Dictated after the edit' } }] });
    await act(async () => { context.mock.timers.tick(15000); });
    assert.equal(submitted, 0);
  } finally {
    FakeRecognition.available = available;
    context.mock.timers.reset(); await act(async () => { renderer.unmount(); });
  }
});

test('an edit during capture keeps listening, ends on silence without sending, and the next dictation sends', async (context) => {
  let submitted = 0;
  const autoSendCancelRef = React.createRef<() => void>();
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Controls, { messages: [], hydrated: true, typing: false, onTranscript() {}, onSilence() { submitted++; }, autoSendCancelRef }), options); });
  const mic = () => renderer.root.findAllByType('button')[0]!;
  context.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    await act(async () => { await mic().props.onClick(); });
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Dictated text' } }] });
    await act(async () => { autoSendCancelRef.current?.(); });
    assert.equal(mic().props['aria-pressed'], true, 'an edit does not stop the microphone');
    await act(async () => { context.mock.timers.tick(15000); });
    assert.equal(mic().props['aria-pressed'], false, 'silence still ends the capture');
    assert.equal(submitted, 0);
    await act(async () => { await mic().props.onClick(); });
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Second dictation' } }] });
    await act(async () => { context.mock.timers.tick(15000); });
    assert.equal(submitted, 1, 'a later dictation with no edit still sends on its own');
  } finally { context.mock.timers.reset(); await act(async () => { renderer.unmount(); }); }
});


test('manual stop cancels an imminent send and late results cannot rearm it', async (context) => {
  let submitted = 0;
  const transcripts: string[] = [];
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Controls, { messages: [], hydrated: true, typing: false, onTranscript(text) { transcripts.push(text); }, onSilence() { submitted++; } }), options); });
  context.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    capture.stop = () => {};
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Draft' } }] });
    await act(async () => { context.mock.timers.tick(14999); });
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Late final words' } }] });
    capture.onspeechend?.();
    await act(async () => { context.mock.timers.tick(30000); });
    assert.equal(submitted, 0);
    await act(async () => { capture.onend?.(); context.mock.timers.tick(30000); });
    assert.equal(submitted, 0);
    assert.deepEqual(transcripts, ['Draft', 'Late final words']);
  } finally { context.mock.timers.reset(); await act(async () => { renderer.unmount(); }); }
});

test('narration shares displayed timestamp cleanup and preserves literal timestamps', async () => {
  const renderer = await mount();
  const text = '[2026-11-09 12:00:00 UTC] Reply. [2025-01-01 08:00:00 UTC] is a log entry.';
  try {
    await act(async () => { renderer.update(createElement(Controls, { messages: [reply('server-prefix', text)], hydrated: true, typing: false, onTranscript() {} })); });
    await act(async () => { renderer.root.findAllByType('button')[1]!.props.onClick(); });
    assert.doesNotMatch(spoken[spoken.length - 1]!, /2026-11-09/);
    assert.match(spoken[spoken.length - 1]!, /2025-01-01/);
    await act(async () => { spokenUtterance?.onend?.(); });
    await act(async () => { renderer.update(createElement(Controls, { messages: [{...reply('literal-prefix', text), local:true}], hydrated: true, typing: false, onTranscript() {} })); });
    await act(async () => { renderer.root.findAllByType('button')[1]!.props.onClick(); });
    assert.match(spoken[spoken.length - 1]!, /2026-11-09/);
  } finally { await act(async () => { renderer.unmount(); }); }
});


test('manual stop cancels an automatic stop still awaiting final recognition', async (context) => {
  let submitted = 0;
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Controls, { messages: [], hydrated: true, typing: false, onTranscript() {}, onSilence() { submitted++; } }), options); });
  context.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    capture.stop = () => {};
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Unsent final draft' } }] });
    await act(async () => { context.mock.timers.tick(15000); });
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    await act(async () => { capture.onend?.(); context.mock.timers.tick(30000); });
    assert.equal(submitted, 0);
  } finally { context.mock.timers.reset(); await act(async () => { renderer.unmount(); }); }
});


test('a remote global disable prevents a pending automatic send without focus events', async (context) => {
  let submitted = 0;
  const previous = globalSilenceSeconds;
  globalSilenceSeconds = 15;
  let renderer!: ReactTestRenderer;
  await act(async () => { renderer = create(createElement(Controls, { messages: [], hydrated: true, typing: false, onTranscript() {}, onSilence() { submitted++; } }), options); });
  context.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    capture.onresult!({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Keep this draft' } }] });
    globalSilenceSeconds = 0;
    await act(async () => { context.mock.timers.tick(15000); });
    assert.equal(submitted, 0);
  } finally {
    await act(async () => { renderer.unmount(); });
    context.mock.timers.reset(); globalSilenceSeconds = previous;
  }
});


test('visible clients refresh the global timeout without a focus event', async (context) => {
  const { useGlobalVoiceTimeout } = await import('../lib/browserVoice.ts');
  const previous = globalSilenceSeconds;
  globalSilenceSeconds = 15;
  context.mock.timers.enable({ apis: ['setInterval'] });
  function Probe() { return createElement('output', null, useGlobalVoiceTimeout().seconds); }
  let renderer!: ReactTestRenderer;
  try {
    await act(async () => { renderer = create(createElement(Probe)); });
    assert.equal(renderer.root.findByType('output').children[0], '15');
    globalSilenceSeconds = 0;
    await act(async () => { context.mock.timers.tick(30_000); });
    assert.equal(renderer.root.findByType('output').children[0], '0');
  } finally {
    await act(async () => { renderer.unmount(); });
    context.mock.timers.reset(); globalSilenceSeconds = previous;
  }
});


test('global voice refresh is shared and disabled subscribers do not poll', async (context) => {
  const { useGlobalVoiceTimeout } = await import('../lib/browserVoice.ts');
  context.mock.timers.enable({ apis: ['setInterval'] });
  function Probe({ enabled }: { enabled: boolean }) { useGlobalVoiceTimeout(enabled); return null; }
  let renderer!: ReactTestRenderer;
  const reads = () => requests.filter(request => request.path.includes('/api/config/') && request.method === 'GET').length;
  try {
    await act(async () => { renderer = create(createElement(Probe, { enabled: false })); });
    const initial = reads();
    await act(async () => { context.mock.timers.tick(6000); });
    assert.equal(reads(), initial);
    await act(async () => { renderer.update(createElement('div', null, createElement(Probe, { enabled: true }), createElement(Probe, { enabled: true }))); });
    const before = reads();
    await act(async () => { context.mock.timers.tick(30_000); });
    assert.equal(reads(), before + 1);
    await act(async () => { renderer.unmount(); });
    const stopped = reads();
    await act(async () => { context.mock.timers.tick(6000); });
    assert.equal(reads(), stopped);
  } finally { if (renderer) await act(async () => { renderer.unmount(); }); context.mock.timers.reset(); }
});


test('microphone waits for the initial global timeout before capture can start', async () => {
  const originalFetch = globalThis.fetch;
  let resolve!: (response: Response) => void;
  const pending = new Promise<Response>(done => { resolve = done; });
  globalThis.fetch = async (input, init) => String(input).startsWith('/api/config/prop') ? pending : originalFetch(input, init);
  let renderer!: ReactTestRenderer;
  try {
    renderer = await mount();
    const mic = () => renderer.root.findAllByType('button')[0]!;
    assert.equal(mic().props.disabled, true);
    await act(async () => { await mic().props.onClick(); });
    assert.equal(mic().props['aria-pressed'], false);
    await act(async () => { resolve(new Response(JSON.stringify({value:'15'}), {headers:{'Content-Type':'application/json'}})); });
    assert.equal(mic().props.disabled, false);
    await act(async () => { await mic().props.onClick(); });
    assert.equal(mic().props['aria-pressed'], true);
  } finally {
    if (renderer) await act(async () => { renderer.unmount(); });
    globalThis.fetch = originalFetch;
  }
});

test('OIDC voice settings enable chat controls without pairing and isolate accounts', async (context) => {
  context.mock.method(crypto.subtle, 'digest', async (_algorithm: string, input: Uint8Array) =>
    Uint8Array.from(createHash('sha256').update(input).digest()).buffer);
  const { setOidcSession } = await import('../lib/auth.ts');
  const { default: Settings } = await import('./BrowserVoiceSettings.tsx');
  const aliceKey = 'zeroclaw-oidc-voice:v2:' + createHash('sha256').update('alice').digest('hex');
  const principal = (id: string, config = true) => ({
    kind: 'oidc' as const, provider: 'oidc.test', principal_id: id,
    display_name: id, admin: true, expires_at: 2_000_000_000,
    csrf_token: 'test-csrf', features: { chat: true, config, operator_pages: true },
  });
  const pairedToken = values.get('zeroclaw_token')!;
  values.delete('zeroclaw_token');
  const before = requests.length;
  let settings: ReactTestRenderer | undefined;
  let chat: ReactTestRenderer | undefined;
  try {
    setOidcSession(principal('alice'));
    await act(async () => { settings = create(createElement(Settings), options); });
    const mic = settings!.root.findAllByType('input').find(input => input.props.type === 'checkbox')!;
    await act(async () => { mic.props.onChange({ target: { checked: true } }); });
    const spokenSettings = settings!.root.findAllByType('input').filter(input => input.props.type === 'checkbox');
    await act(async () => { spokenSettings[1]!.props.onChange({ target: { checked: true } }); });
    await act(async () => {
      await saveVoicePreferences({ voice: 'synthetic-local-voice' });
    });
    const transcripts: string[] = [];
    await act(async () => {
      await saveVoicePreferences({ voice: 'synthetic-pt-voice', automatic: true });
    });
    const preview = settings!.root.findAllByType('button').find(button => button.props.children === 'Test voice')!;
    await act(async () => { preview.props.onClick(); });
    assert.equal(spokenUtterance?.text, 'Olá. Esta é uma amostra da voz selecionada.');
    assert.equal((spokenUtterance as unknown as SpeechSynthesisUtterance).lang, 'pt-BR');
    const sample = spokenUtterance;
    await act(async () => { preview.props.onClick(); });
    assert.equal(spokenUtterance, sample, 'repeated clicks do not queue previews');
    await act(async () => {
      await saveVoicePreferences({ automatic: false });
    });
    chat = await mount(text => transcripts.push(text));
    assert.equal(chat.root.findAllByType('button').length, 2);
    const speaker = chat.root.findAllByType('button')[1]!;
    await act(async () => { speaker.props.onClick(); });
    assert.equal(chat.root.findByProps({ role: 'alert' }).props.children,
      'Browser audio is busy. Stop dictation or reading and try again.');
    await act(async () => { sample?.onend?.(); });
    await act(async () => { speaker.props.onClick(); });
    assert.deepEqual(spoken, ['Historical reply']);
    const micButton = chat.root.findAllByType('button')[0]!;
    await act(async () => { await micButton.props.onClick(); });
    const captured = capture.onresult!;
    await act(async () => { captured({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'OIDC dictation' } }] }); });
    assert.deepEqual(transcripts, ['OIDC dictation']);
    await act(async () => {
      localStorage.setItem(aliceKey, JSON.stringify({ ...JSON.parse(values.get(aliceKey)!), automatic: true }));
      setOidcSession(principal('bob'));
    });
    assert.equal(aborted, 1);
    captured({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Stale account' } }] });
    assert.deepEqual(transcripts, ['OIDC dictation']);
    assert.equal(chat.root.findAllByType('button').length, 0);
    await act(async () => { setOidcSession(principal('alice', false)); });
    assert.equal(chat.root.findAllByType('button').length, 0);
    await assert.rejects(saveVoicePreferences(preferences as Parameters<typeof saveVoicePreferences>[0]));
    await act(async () => { setOidcSession(principal('alice')); });
    assert.equal(chat.root.findAllByType('button').length, 2);
    assert.ok(![...values.keys()].some(key => key.includes('alice')));
    assert.equal(chat.root.findAllByType('button')[1]!.props['aria-pressed'], true);
    assert.ok(requests.slice(before).every(r => !r.path.startsWith('/api/devices/') ));
    const selector = settings!.root.findAllByType('select').find(select => select.props.size)!;
    assert.equal(selector.props.value, '');
    await act(async () => { selector.props.onChange({ target: { value: 'other-device' } }); });
    const remoteMic = settings!.root.findAllByType('input').find(input => input.props.type === 'checkbox')!;
    const original = otherPreferences.dictation;
    await act(async () => { await remoteMic.props.onChange({ target: { checked: !original } }); });
    assert.equal(otherPreferences.dictation, !original);
    assert.ok(requests.some(r => r.path === '/api/devices/other-device/voice' && r.method === 'PUT'));
    await act(async () => { selector.props.onChange({ target: { value: '' } }); });
    assert.equal(settings!.root.findAllByType('select').find(select => select.props.size)!.props.value, '');
    Object.assign(otherPreferences, { dictation: original });
    await act(async () => { setOidcSession({ ...principal('alice'), admin: false }); });
    assert.equal(settings!.root.findAllByType('select').filter(select => select.props.size).length, 0);
    await assert.rejects(saveVoicePreferences({ dictation: true }, 'other-device'));
    assert.ok(!JSON.stringify([...values]).includes('test-csrf'));
  } finally {
    await act(async () => { settings?.unmount(); chat?.unmount(); });
    setOidcSession(null);
    values.set('zeroclaw_token', pairedToken);
    values.delete(aliceKey);
  }
});


test('held OIDC account stops audio and pending saves until same-account sign-in', async (context) => {
  const { setOidcSession, getOidcSession, markReauthPending } = await import('../lib/auth.ts');
  const { default: Settings } = await import('./BrowserVoiceSettings.tsx');
  const key = 'zeroclaw-oidc-voice:v2:' + createHash('sha256').update('voice-lifecycle-fixture').digest('hex');
  const session = {
    kind: 'oidc' as const, provider: 'oidc.test', principal_id: 'voice-lifecycle-fixture',
    display_name: 'Voice fixture', admin: true, expires_at: 2_000_000_000,
    csrf_token: 'test-csrf', features: { chat: true, config: true, operator_pages: true },
  };
  let completeDigest: (() => void) | undefined;
  let delayDigest = false;
  context.mock.method(crypto.subtle, 'digest', async (_algorithm: string, input: Uint8Array) => {
    if (delayDigest) await new Promise<void>(resolve => { completeDigest = resolve; });
    return Uint8Array.from(createHash('sha256').update(input).digest()).buffer;
  });
  let cancelled = 0;
  context.mock.method(speech, 'cancel', () => { cancelled++; });
  const token = values.get('zeroclaw_token');
  values.delete('zeroclaw_token');
  values.set(key, JSON.stringify(preferences));
  const saved = values.get(key);
  const transcripts = ['Existing draft'];
  let chat: ReactTestRenderer | undefined;
  let settings: ReactTestRenderer | undefined;
  try {
    setOidcSession(session);
    chat = await mount(text => transcripts.push(text));
    await act(async () => { await chat!.root.findAllByType('button')[0]!.props.onClick(); });
    const lateTranscript = capture.onresult!;
    await act(async () => { markReauthPending(true); });
    assert.equal(getOidcSession(), session, 'expiry preserves the held account');
    assert.equal(aborted, 1);
    lateTranscript({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: 'Expired capture' } }] });
    assert.deepEqual(transcripts, ['Existing draft']);
    assert.equal(chat.root.findAllByType('button').length, 0);
    await assert.rejects(saveVoicePreferences({ reading: false }));

    await act(async () => { setOidcSession({ ...session }); });
    assert.equal(chat.root.findAllByType('button').length, 2);
    assert.deepEqual(spoken, [], 're-authentication does not resume old replies');
    await act(async () => { chat!.root.findAllByType('button')[1]!.props.onClick(); });
    assert.deepEqual(spoken, ['Historical reply']);
    await act(async () => { markReauthPending(true); });
    assert.equal(cancelled, 1, 'expiry stops narration');
    await act(async () => { setOidcSession({ ...session }); });
    assert.equal(spoken.length, 1, 'same-account sign-in leaves narration stopped');

    await act(async () => { settings = create(createElement(Settings), options); });
    const preview = settings!.root.findAllByType('button').find(button => button.props.children === 'Test voice')!;
    await act(async () => { preview.props.onClick(); });
    const sample = spokenUtterance!;
    delayDigest = true;
    const pendingSave = assert.rejects(saveVoicePreferences({ reading: false }), /session changed/);
    delayDigest = false;
    await act(async () => { markReauthPending(true); });
    assert.equal(cancelled, 2, 'expiry stops settings preview');
    assert.equal(sample.onend, null, 'expired preview callbacks are detached');
    await act(async () => { setOidcSession({ ...session }); });
    delayDigest = false;
    await act(async () => { completeDigest!(); await pendingSave; });
    assert.equal(values.get(key), saved, 'pending save cannot survive expiry and re-authentication');
    assert.equal(spoken.length, 2, 'preview does not restart after sign-in');
    assert.equal(settings!.root.findAllByType('input').filter(input => input.props.type === 'checkbox')[1]!.props.checked, true);
  } finally {
    await act(async () => { settings?.unmount(); chat?.unmount(); });
    setOidcSession(null);
    values.delete(key);
    if (token) values.set('zeroclaw_token', token);
  }
});

test('dictation waits for another pane playback instead of capturing its reply', async () => {
  const owner = await mount(); const other = await mount();
  try {
    await act(async () => { owner.root.findAllByType('button')[1]!.props.onClick(); });
    await act(async () => { await other.root.findAllByType('button')[0]!.props.onClick(); });
    assert.equal(other.root.findAllByType('button')[0]!.props['aria-pressed'], false);
    assert.match(other.root.findByProps({role:'alert'}).children.join(''), /audio is busy/);
  } finally { await act(async () => { other.unmount(); owner.unmount(); }); }
});

test('one pane dictation blocks narration and releases audio on capture end', async () => {
  const recording = await mount(); const reading = await mount();
  try {
    await act(async () => { await recording.root.findAllByType('button')[0]!.props.onClick(); });
    await act(async () => { reading.root.findAllByType('button')[1]!.props.onClick(); });
    assert.deepEqual(spoken, []);
    assert.match(reading.root.findByProps({role:'alert'}).children.join(''), /audio is busy/);
    await act(async () => { await recording.root.findAllByType('button')[0]!.props.onClick(); });
    await act(async () => { reading.root.findAllByType('button')[1]!.props.onClick(); });
    assert.deepEqual(spoken, ['Historical reply']);
  } finally { await act(async () => { reading.unmount(); recording.unmount(); }); }
});


test('switching own narration to dictation tolerates stale browser speaking flags', async () => {
  const renderer = await mount();
  try {
    await act(async () => { renderer.root.findAllByType('button')[1]!.props.onClick(); });
    Object.assign(speech, { speaking: true, pending: true });
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    assert.equal(renderer.root.findAllByType('button')[0]!.props['aria-pressed'], true);
  } finally {
    Object.assign(speech, { speaking: false, pending: false });
    await act(async () => { renderer.unmount(); });
  }
});


test('a late completion from cancelled narration cannot clear replacement playback', async () => {
  const renderer = await mount();
  try {
    const speaker = () => renderer.root.findAllByType('button')[1]!;
    await act(async () => { speaker().props.onClick(); });
    const cancelled = spokenUtterance!;
    const lateEnd = cancelled.onend;
    const lateError = cancelled.onerror;
    assert.equal(typeof lateEnd, 'function');
    assert.equal(typeof lateError, 'function');
    await act(async () => { speaker().props.onClick(); });
    await act(async () => { speaker().props.onClick(); });
    assert.notEqual(spokenUtterance, cancelled);
    await act(async () => { lateEnd!(); lateError!(); });
    assert.equal(speaker().props['aria-busy'], true);
    await act(async () => { await renderer.root.findAllByType('button')[0]!.props.onClick(); });
    assert.equal(renderer.root.findAllByType('button')[0]!.props['aria-pressed'], true);
  } finally { await act(async () => { renderer.unmount(); }); }
});

test('releasing a stale utterance leaves its replacement active', async () => {
  const { playVoice, releaseVoice, voicePlaybackBusy } = await import('../lib/browserVoice.ts');
  const stale = new SpeechSynthesisUtterance('stale');
  const current = new SpeechSynthesisUtterance('current');
  assert.equal(playVoice(stale), true);
  releaseVoice(stale);
  assert.equal(playVoice(current), true);
  try {
    releaseVoice(stale, true);
    assert.equal(voicePlaybackBusy(), true);
  } finally {
    releaseVoice(current);
  }
});

test('narration speaks HTML text and referenced footnotes without formatting', async () => {
  const { speechText } = await import('../lib/speechText.ts');
  const text = speechText('### Answer[^a] and again[^a].\n\n- **First item**\n\n---\n\n<div>Important warning</div>\n\n[^a]: Check the qualifications.\n\n[^unused]: Unreferenced.');
  assert.match(text, /First item/);
  assert.doesNotMatch(text, /[#*<>]|---|^- /m);
  assert.match(text, /Important warning/);
  assert.equal(text.match(/Check the qualifications/g)?.length, 1);
  assert.doesNotMatch(text, /Unreferenced|\[\^a\]/);
});


test('narration separates HTML lines and table cells without splitting inline words', async () => {
  const { speechText } = await import('../lib/speechText.ts');
  assert.equal(speechText('First<br>Second'), 'First Second');
  assert.equal(speechText('<table><tr><td>Alpha</td><td>Beta</td></tr></table>'), 'Alpha Beta');
  assert.equal(speechText('inter<em>operable</em>'), 'interoperable');
});


test('narration removes the answer signature before appending referenced footnotes', async () => {
  const { speechText } = await import('../lib/speechText.ts');
  assert.equal(speechText('Answer[^a]. 🦀\n\n[^a]: Details.'), 'Answer.\n\nDetails.');
  assert.equal(speechText('Answer[^a]. 🦀️ 🦀\n\n[^a]: Details.'), 'Answer.\n\nDetails.');
  assert.match(speechText('The 🦀 is content[^a].\n\n[^a]: Details.'), /The 🦀 is content/);
  const renderer = await mount();
  try {
    await act(async () => { renderer.update(createElement(Controls, { messages: [reply('footnote-signature', 'Answer[^a]. 🦀\n\n[^a]: Details.')], hydrated: true, typing: false, onTranscript() {} })); });
    await act(async () => { renderer.root.findAllByType('button')[1]!.props.onClick(); });
    assert.equal(spoken.length, 1);
    assert.equal(spoken[0], 'Answer.\n\nDetails.');
  } finally {
    await act(async () => { renderer.unmount(); });
  }

});
