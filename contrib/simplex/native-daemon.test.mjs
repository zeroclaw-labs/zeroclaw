// Manual end-to-end fixture for the native SimpleX call path.
// The simulated caller models the official `/_call invite`, accepts the
// answerer's `/_call offer` with the pinned browser client, then supplies the
// browser answer as the official `/_call answer` callAnswer event.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {randomBytes} from 'node:crypto';
import {constants as fsConstants} from 'node:fs';
import {access, mkdtemp, rm, writeFile} from 'node:fs/promises';
import {createServer} from 'node:http';
import {homedir, tmpdir} from 'node:os';
import {join} from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';
import {once} from 'node:events';
import {test} from 'node:test';
import {WebSocketServer} from 'ws';
import {wav} from './audio.mjs';
import {openRtc} from './rtc.mjs';

const MANUAL = process.env.SIMPLEX_NATIVE_DAEMON_TEST === '1';
const CONTACT = '17';
const FIRST_TRANSCRIPT = 'What is the fixture status?';
const SECOND_TRANSCRIPT = 'Please explain the interruption.';
const FIRST_REPLY = 'The first fixture answer is being spoken now and should stop before its ending.';
const STALE_TAIL = ' This stale tail must never be spoken or displayed.';
const SECOND_REPLY = 'The interrupted answer stopped, and this replacement fixture reply is complete.';
const OPEN = 1;

function deferred() {
  let resolve;
  const promise = new Promise(yes => {resolve = yes;});
  return {promise, resolve};
}

function pcmTone(seconds, frequency, amplitude = 6000) {
  const rate = 16000;
  const pcm = Buffer.alloc(Math.round(seconds * rate) * 2);
  for (let i = 0; i < pcm.length / 2; i++) {
    pcm.writeInt16LE(Math.round(amplitude * Math.sin(i * Math.PI * 2 * frequency / rate)), i * 2);
  }
  return pcm;
}

function utterance(frequency) {
  // Native batch VAD closes after 11,200 quiet samples (700 ms). Keep 1.5 s
  // of trailing silence so codec jitter and packetization cannot consume the
  // endpoint window before the daemon sees it.
  return wav(Buffer.concat([pcmTone(1.2, frequency, 9000), Buffer.alloc(48000)]));
}

async function body(request, maximum = 8 * 1024 * 1024) {
  const chunks = [];
  let size = 0;
  for await (const chunk of request) {
    size += chunk.length;
    if (size > maximum) throw Error('fixture_http_body_limit');
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

function json(response, value, status = 200) {
  response.writeHead(status, {'Content-Type': 'application/json'});
  response.end(JSON.stringify(value));
}

function delta(response, value, finish = null) {
  if (!response.destroyed && !response.writableEnded) {
    response.write(`data: ${JSON.stringify({choices: [{index: 0, delta: value, finish_reason: finish}]})}\n\n`);
  }
}

function liveText(cmd) {
  const index = cmd.indexOf(' json ');
  if (index < 0) return null;
  try {
    const parsed = JSON.parse(cmd.slice(index + 6));
    const content = (Array.isArray(parsed) ? parsed[0] : parsed)?.msgContent;
    return content?.type === 'text' && typeof content.text === 'string' ? content.text : null;
  } catch {
    return null;
  }
}

function updatedText(cmd) {
  const match = /^\/_update item @\d+ (\d+)( live=on)? json (.+)$/.exec(cmd);
  if (!match) return null;
  try {
    const content = JSON.parse(match[3])?.msgContent;
    return content?.type === 'text' && typeof content.text === 'string'
      ? {id: Number(match[1]), live: Boolean(match[2]), text: content.text}
      : null;
  } catch {
    return null;
  }
}

async function until(predicate, label, timeout = 30000, detail = () => '') {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    if (await predicate()) return;
    await delay(40);
  }
  assert.fail(`${label} timed out${detail() ? `; ${detail()}` : ''}`);
}

async function quiet(audio, duration = 800, timeout = 7000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    const count = audio.count;
    const changed = audio.changed;
    await delay(duration);
    if (audio.count === count && Date.now() - changed >= duration) return true;
  }
  return false;
}

for (const streaming of [false, true]) test(`real daemon carries ${streaming ? 'streaming' : 'batch'} call audio through transcript, reply, interruption, and hangup`, {
  skip: MANUAL ? false : 'set SIMPLEX_NATIVE_DAEMON_TEST=1 to run this network/browser fixture',
  timeout: 180000,
}, async t => {
  const binary = process.env.ZEROCLAW_TEST_BINARY;
  assert.ok(binary, 'ZEROCLAW_TEST_BINARY must name a binary built with simplex-native-call');
  await access(binary, fsConstants.X_OK);
  assert.ok(process.env.SIMPLEX_TURN_USERNAME, 'SIMPLEX_TURN_USERNAME is required');
  assert.ok(process.env.SIMPLEX_TURN_PASSWORD, 'SIMPLEX_TURN_PASSWORD is required');
  const assets = process.env.SIMPLEX_CALL_ASSETS ?? join(homedir(), '.local/share/zeroclaw-simplex');
  await access(join(assets, 'call.js'), fsConstants.R_OK);
  await access(join(assets, 'lz-string.min.js'), fsConstants.R_OK);

  const root = await mkdtemp(join(tmpdir(), 'zeroclaw-simplex-native-daemon-'));
  const oldUmask = process.umask(0o077);
  const commands = [];
  const sockets = new Set();
  const items = new Map();
  const observed = [];
  const stt = [];
  const speechStarts = [];
  const tts = [];
  const model = [];
  const audio = {count: 0, changed: Date.now()};
  const pendingIce = [];
  const releaseFirst = deferred();
  const releaseSecond = deferred();
  let daemon;
  let browser;
  let error;
  let logs = '';
  let sequence = 100;
  let callKey;
  let answerInstalled = false;
  let firstDeltaReady = false;
  let secondRequest;
  let lastBrowser;

  const fail = value => {error ??= value;};
  const detail = () => {
    const state = [...items.values()].map(({id, text, live}) => ({id, text, live}));
    const rtp = lastBrowser?.stats?.map(({type, packetsSent, packetsReceived, audioLevel}) =>
      ({type, packetsSent, packetsReceived, audioLevel}));
    return `model=${model.length} stt=${stt.length} starts=${speechStarts.join(",")} tts=${tts.length} audio=${audio.count} ` +
      `browser=${JSON.stringify(lastBrowser?.state)} rtp=${JSON.stringify(rtp)} ` +
      `items=${JSON.stringify(state)} callCommands=${JSON.stringify(commands.filter(cmd => /\/_call (end|reject|status) /.test(cmd)))} logs=${logs.slice(-4000)}`;
  };
  const check = async (predicate, label, timeout = 30000) => until(
    predicate,
    label,
    timeout,
    () => error?.stack ?? (daemon?.exitCode != null ? `daemon exited ${daemon.exitCode}; ${detail()}` : detail()),
  );
  const browserSnapshot = async () => {
    lastBrowser = await browser.diagnostics();
    return lastBrowser;
  };
  const sentPackets = diagnostic => (diagnostic.stats ?? [])
    .filter(stat => stat.type === 'outbound-rtp')
    .reduce((total, stat) => total + (stat.packetsSent ?? 0), 0);

  const provider = createServer((request, response) => {
    (async () => {
      const raw = await body(request);
      if (request.method === 'GET') return json(response, {models: []});
      if (request.url === '/v1/transcribe') {
        assert.ok(!streaming, 'streaming must not fall back to batch STT');
        stt.push(raw);
        assert.ok(raw.includes(Buffer.from('RIFF')), 'batch STT must receive WAV');
        assert.ok(raw.includes(Buffer.from('call.wav')), 'batch STT must receive call.wav');
        return json(response, {text: stt.length === 1 ? FIRST_TRANSCRIPT : SECOND_TRANSCRIPT});
      }
      if (request.url === '/v1/audio/speech') {
        const input = JSON.parse(raw);
        assert.equal(input.response_format, 'wav');
        assert.equal(input.model, 'fixture-tts');
        tts.push(input);
        const bytes = wav(pcmTone(input.input === FIRST_REPLY ? 14 : 10, input.input === FIRST_REPLY ? 440 : 660));
        response.writeHead(200, {'Content-Type': 'audio/wav', 'Content-Length': bytes.length});
        return response.end(bytes);
      }

      const requestBody = JSON.parse(raw);
      model.push(requestBody);
      const serialized = JSON.stringify(requestBody.messages ?? []);
      assert.equal(requestBody.stream, true);
      if (model.length === 1) {
        assert.ok(serialized.includes(FIRST_TRANSCRIPT), serialized);
        response.writeHead(200, {'Content-Type': 'text/event-stream'});
        delta(response, {role: 'assistant'});
        delta(response, {content: `${FIRST_REPLY} `});
        firstDeltaReady = true;
        await Promise.race([releaseFirst.promise, delay(20000)]);
        delta(response, {content: STALE_TAIL});
        delta(response, {}, 'stop');
        if (!response.destroyed) response.end('data: [DONE]\n\n');
        return;
      }
      if (model.length === 2) {
        assert.ok(serialized.includes(SECOND_TRANSCRIPT), serialized);
        assert.ok(serialized.includes('[Live audio delivery report]'), serialized);
        assert.ok(serialized.includes(FIRST_REPLY), serialized);
        assert.ok(serialized.includes('only partly played'), serialized);
        secondRequest = requestBody;
        await Promise.race([releaseSecond.promise, delay(20000)]);
        response.writeHead(200, {'Content-Type': 'text/event-stream'});
        delta(response, {role: 'assistant'});
        delta(response, {content: 'The interrupted answer stopped, '});
        await delay(80);
        delta(response, {content: 'and this replacement fixture reply is complete.'});
        delta(response, {}, 'stop');
        if (!response.destroyed) response.end('data: [DONE]\n\n');
        return;
      }
      assert.fail('unexpected third model request');
    })().catch(failure => {
      fail(failure);
      if (!response.headersSent) json(response, {error: 'fixture failure'}, 500);
      else if (!response.destroyed) response.destroy(failure);
    });
  });
  provider.listen(0, '127.0.0.1');
  await once(provider, 'listening');
  const providerPort = provider.address().port;

  const cli = new WebSocketServer({host: '127.0.0.1', port: 0});
  await once(cli, 'listening');
  const cliPort = cli.address().port;

  const recognizer = streaming ? new WebSocketServer({host: '127.0.0.1', port: 0}) : null;
  if (recognizer) {
    await once(recognizer, 'listening');
    recognizer.on('connection', socket => {
      socket.send(JSON.stringify({type: 'ready', sampleRate: 16000, streaming: true}));
      let voiced = 0, silence = 0, active = false;
      socket.on('message', (pcm, binary) => {
        if (!binary) return;
        let energy = 0;
        for (let i = 0; i < pcm.length; i += 2) energy += pcm.readInt16LE(i) ** 2;
        const samples = pcm.length / 2;
        const speech = energy >= 160000 * samples;
        if (!active) {
          voiced = speech ? voiced + samples : 0;
          if (voiced >= 1600) {
            active = true;
            speechStarts.push(stt.length + 1);
            socket.send(JSON.stringify({type: 'speech_start', utteranceId: `fixture-${stt.length + 1}`}));
          }
        } else {
          silence = speech ? 0 : silence + samples;
          if (silence >= 8000) {
            active = false;
            silence = voiced = 0;
            stt.push(null);
            socket.send(JSON.stringify({
              type: 'final', utteranceId: `fixture-${stt.length}`,
              text: stt.length === 1 ? FIRST_TRANSCRIPT : SECOND_TRANSCRIPT,
            }));
          }
        }
      });
    });
  }

  function respond(socket, corrId, value) {
    if (socket.readyState === OPEN) socket.send(JSON.stringify({corrId, resp: value}));
  }

  function broadcast(value) {
    for (const socket of sockets) {
      if (socket.readyState === OPEN) socket.send(JSON.stringify({resp: value}));
    }
  }

  function ice(candidates) {
    if (!answerInstalled) return pendingIce.push(candidates);
    broadcast({
      type: 'callExtraInfo',
      contact: {contactId: Number(CONTACT)},
      extraInfo: {rtcIceCandidates: candidates},
    });
  }

  async function answer(payload) {
    const offer = JSON.parse(payload);
    assert.equal(offer.callType?.media, 'audio');
    assert.equal(offer.callType?.capabilities?.encryption, true);
    assert.ok(offer.rtcSession?.rtcSession);
    assert.ok(offer.rtcSession?.rtcIceCandidates);
    const result = await browser.command({
      type: 'offer',
      media: 'audio',
      relay: true,
      offer: offer.rtcSession.rtcSession,
      iceCandidates: offer.rtcSession.rtcIceCandidates,
      aesKey: callKey,
    });
    assert.equal(result.resp.type, 'answer', result.resp.message);
    broadcast({
      type: 'callAnswer',
      contact: {contactId: Number(CONTACT)},
      answer: {rtcSession: result.resp.answer, rtcIceCandidates: result.resp.iceCandidates},
    });
    answerInstalled = true;
    for (const candidates of pendingIce.splice(0)) ice(candidates);
  }

  async function command(socket, frame) {
    const {corrId, cmd} = frame;
    assert.equal(typeof corrId, 'string');
    assert.equal(typeof cmd, 'string');
    commands.push(cmd);
    if (cmd === '/u') return respond(socket, corrId, {type: 'activeUser', user: {userId: 1}});
    if (cmd === '/p') return respond(socket, corrId, {
      type: 'userProfile', profile: {peerType: 'bot', preferences: {commands: []}},
    });
    if (cmd.startsWith('/_get chats ')) return respond(socket, corrId, {type: 'apiChats', chats: []});
    if (cmd.startsWith('/_get chat ')) return respond(socket, corrId, {type: 'apiChat', chatItems: []});

    const offer = /^\/_call offer @(\d+) (.+)$/.exec(cmd);
    if (offer) {
      assert.equal(offer[1], CONTACT);
      respond(socket, corrId, {type: 'cmdOk'});
      answer(offer[2]).catch(fail);
      return;
    }
    if (/^\/_call (invite|answer) @/.test(cmd)) {
      respond(socket, corrId, {type: 'cmdOk'});
      fail(Error(`answerer emitted caller-side command: ${cmd}`));
      return;
    }
    if (cmd.startsWith('/_call ') || cmd.startsWith('/set bot commands '))
      return respond(socket, corrId, {type: 'cmdOk'});

    if (/^\/_send @\d+( live=on)? json /.test(cmd)) {
      const text = liveText(cmd);
      if (text === null) return respond(socket, corrId, {type: 'chatCmdError'});
      const itemId = ++sequence;
      const item = {id: itemId, text, live: cmd.includes(' live=on')};
      items.set(itemId, item);
      observed.push({...item});
      return respond(socket, corrId, {
        type: 'newChatItems',
        chatItems: [{
          chatInfo: {type: 'direct', contact: {contactId: Number(CONTACT)}},
          chatItem: {
            meta: {itemId}, chatDir: {type: 'directSnd'},
            content: {type: 'sndMsgContent', msgContent: {type: 'text', text}},
          },
        }],
      });
    }
    if (cmd.startsWith('/_update item @')) {
      const update = updatedText(cmd);
      const item = update && items.get(update.id);
      if (!item) return respond(socket, corrId, {type: 'chatCmdError'});
      Object.assign(item, update);
      observed.push({...item});
      return respond(socket, corrId, {type: 'chatItemUpdated'});
    }
    if (cmd.startsWith('/_delete item @')) {
      const match = /^\/_delete item @\d+ (\d+)/.exec(cmd);
      if (match) items.delete(Number(match[1]));
      return respond(socket, corrId, {type: 'chatItemsDeleted'});
    }
    respond(socket, corrId, {type: 'cmdOk'});
  }

  cli.on('connection', socket => {
    sockets.add(socket);
    socket.on('close', () => sockets.delete(socket));
    socket.on('error', fail);
    socket.on('message', data => {
      try {
        command(socket, JSON.parse(data)).catch(fail);
      } catch (failure) {
        fail(failure);
      }
    });
  });

  callKey = randomBytes(32).toString('base64').replaceAll('+', '-').replaceAll('/', '_');

  try {
    browser = await openRtc({
      assets,
      executablePath: process.env.CHROMIUM_PATH,
      onPcm: encoded => {
        try {
          const pcm = Buffer.from(encoded, 'base64');
          let heard = false;
          for (let i = 0; i < pcm.length; i += 2) {
            if (Math.abs(pcm.readInt16LE(i)) > 100) {
              audio.count++;
              heard = true;
            }
          }
          if (heard) audio.changed = Date.now();
        } catch (failure) {
          fail(failure);
        }
      },
      onSignal: async ({resp, command: reply}) => {
        if (reply) return;
        if (resp.type === 'ice') ice(resp.iceCandidates);
        else if (resp.type === 'audio_error') fail(Error('browser_audio_error'));
      },
    });

    const capability = await browser.command({type: 'capabilities', media: 'audio'});
    assert.equal(capability.resp.capabilities.encryption, true);

    const reservation = createServer();
    reservation.listen(0, '127.0.0.1');
    await once(reservation, 'listening');
    const gatewayPort = reservation.address().port;
    await new Promise(resolve => reservation.close(resolve));

    await writeFile(join(root, 'config.toml'), `schema_version = 4
[gateway]
host = "127.0.0.1"
port = ${gatewayPort}
require_pairing = true
session_persistence = true
check_updates = false

[channels]
session_persistence = true
session_backend = "sqlite"
show_tool_calls = false

[channels.simplex.fixture]
enabled = true
websocket_url = "ws://127.0.0.1:${cliPort}"
calls_enabled = true
interrupt_on_new_message = false

[peer_groups.fixture]
channel = "simplex.fixture"
external_peers = ["${CONTACT}"]
output_modality = "voice"

[memory]
backend = "none"
auto_save = false

[transcription]
enabled = true
max_duration_secs = 120

[tts]
enabled = true
default_voice = "fixture"
default_format = "wav"
max_text_length = 4096

[providers.models.ollama.fixture]
model = "fixture-model"
uri = "http://127.0.0.1:${providerPort}"
timeout_secs = 60
context_window = 128000

[providers.transcription.local_whisper.fixture]
uri = "http://127.0.0.1:${providerPort}/v1/transcribe"
${recognizer ? `stream_uri = "ws://127.0.0.1:${recognizer.address().port}"` : ''}
max_audio_bytes = 4000000
timeout_secs = 30

[providers.tts.openai.fixture]
api_key = "fixture-key"
model = "fixture-tts"
voice = "fixture"
uri = "http://127.0.0.1:${providerPort}/v1/audio/speech"
response_format = "wav"

[risk_profiles.fixture]
level = "supervised"

[runtime_profiles.fixture]
max_context_tokens = 64000
max_history_messages = 200

[agents.fixture]
model_provider = "ollama.fixture"
risk_profile = "fixture"
runtime_profile = "fixture"
channels = ["simplex.fixture"]
transcription_provider = "local_whisper.fixture"
tts_provider = "openai.fixture"
`, {mode: 0o600});

    daemon = spawn(binary, ['--config-dir', root, 'daemon'], {
      env: {...process.env, ZEROCLAW_CONFIG_DIR: root, RUST_LOG: 'info,turn_client_proto=warn'},
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    daemon.once('error', fail);
    for (const output of [daemon.stdout, daemon.stderr]) {
      output.on('data', chunk => {logs = (logs + chunk).slice(-30000);});
    }

    await check(() => sockets.size > 0 && commands.includes('/u'), 'native CLI subscriber');

    // `/_call invite @17 <callType JSON>` is seen by the answerer as this
    // unsolicited event. The mock broadcasts it to every API socket.
    broadcast({
      type: 'callInvitation',
      callInvitation: {
        contact: {contactId: Number(CONTACT)},
        sharedKey: callKey,
        callType: {media: 'audio', capabilities: {encryption: true}},
      },
    });
    await check(() => commands.some(cmd => cmd.startsWith(`/_call offer @${CONTACT} `)), 'native offer', 45000);
    await check(() => answerInstalled, 'browser answer');
    await check(() => commands.includes(`/_call status @${CONTACT} connected`), 'relay connection', 45000);
    // The daemon reports its peer connected as soon as str0m completes its
    // side. Chromium can still be gathering or applying candidates, so wait
    // for the browser's own peer connection before sending virtual microphone
    // audio. Treating the daemon status as browser readiness drops the first
    // utterance while the caller is still `connecting`.
    await check(async () => (await browser.diagnostics()).state === 'connected', 'browser WebRTC connection');
    const connected = await browser.diagnostics();
    assert.equal(connected.state, 'connected');
    assert.ok(connected.codecs.some(codec => codec.mimeType === 'audio/opus'));
    t.diagnostic('browser WebRTC connected with Opus');

    const sentBefore = sentPackets(await browserSnapshot());
    await browser.play(utterance(330).toString('base64'));
    await check(async () => sentPackets(await browserSnapshot()) > sentBefore + 20, 'caller audio RTP');
    t.diagnostic(`caller sent ${sentPackets(await browserSnapshot()) - sentBefore} audio RTP packets`);
    await check(() => stt.length === 1, 'first transcription');
    await check(() => model.length === 1, 'first Ollama turn');
    await check(() => firstDeltaReady, 'first model delta');
    await check(() => tts.some(entry => entry.input === FIRST_REPLY), 'first TTS WAV');
    await check(async () => { await browserSnapshot(); return audio.count > 2000; }, 'first reply audio');
    const firstAudible = audio.count;

    const interruptSentBefore = sentPackets(await browserSnapshot());
    await browser.play(utterance(550).toString('base64'));
    await check(async () => sentPackets(await browserSnapshot()) > interruptSentBefore + 20, 'interrupting RTP audio');
    await check(() => stt.length === 2, 'interrupting STT');
    await check(() => secondRequest, 'interruption-aware model turn');
    assert.ok(audio.count > firstAudible);

    releaseFirst.resolve();
    assert.ok(await quiet(audio), `old playback did not stop; ${detail()}`);
    await delay(300);
    assert.ok(!observed.some(item => item.text.includes(STALE_TAIL.trim())));
    assert.ok(!tts.some(entry => entry.input.includes(STALE_TAIL.trim())));

    releaseSecond.resolve();
    await check(() => [...items.values()].some(item => item.text === SECOND_REPLY && !item.live), 'final reply');
    await check(() => tts.some(entry => entry.input === SECOND_REPLY), 'replacement TTS');
    const beforeSecond = audio.count;
    await check(() => audio.count > beforeSecond + 1000, 'replacement reply audio');

    broadcast({type: 'callEnded', contact: {contactId: Number(CONTACT)}});
    assert.ok(await quiet(audio, 900, 8000), `hangup did not stop audio; ${detail()}`);
    assert.equal(daemon.exitCode, null);
    const count = items.size;
    await delay(500);
    assert.equal(items.size, count, 'hangup created another item');
    assert.equal(model.length, 2);
    assert.equal(stt.length, 2);
    // A new invitation from the same contact must acquire the slot after hangup.
    const offers = () => commands.filter(cmd => cmd.startsWith(`/_call offer @${CONTACT} `)).length;
    const previousOffers = offers();
    await browser.command({type: 'end'});
    await browser.command({type: 'capabilities', media: 'audio'});
    answerInstalled = false;
    callKey = randomBytes(32).toString('base64').replaceAll('+', '-').replaceAll('/', '_');
    broadcast({
      type: 'callInvitation',
      callInvitation: {
        contact: {contactId: Number(CONTACT)},
        sharedKey: callKey,
        callType: {media: 'audio', capabilities: {encryption: true}},
      },
    });
    await check(() => offers() === previousOffers + 1 && answerInstalled, 'same-contact redial');
    await check(async () => (await browser.diagnostics()).state === 'connected', 'redial media');
    broadcast({type: 'callEnded', contact: {contactId: Number(CONTACT)}});
    if (error) throw error;
  } finally {
    releaseFirst.resolve();
    releaseSecond.resolve();
    if (daemon) {
      const exited = once(daemon, 'exit');
      daemon.kill('SIGTERM');
      await Promise.race([exited, delay(5000)]);
      if (daemon.exitCode === null && daemon.signalCode === null) daemon.kill('SIGKILL');
    }
    if (browser) await browser.close().catch(failure => {error ??= failure;});
    for (const socket of sockets) socket.terminate();
    await new Promise(resolve => cli.close(resolve));
    if (recognizer) {
      for (const socket of recognizer.clients) socket.terminate();
      await new Promise(resolve => recognizer.close(resolve));
    }
    provider.closeAllConnections();
    await new Promise(resolve => provider.close(resolve));
    await rm(root, {recursive: true, force: true});
    process.umask(oldUmask);
  }
});
