// Compare the Rust media peer with the pinned, unmodified official call client.
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {randomBytes} from 'node:crypto';
import {homedir} from 'node:os';
import {join} from 'node:path';
import {createInterface} from 'node:readline';
import {setTimeout as delay} from 'node:timers/promises';
import {test} from 'node:test';
import {openRtc} from './rtc.mjs';

for (const wrongKey of [false, true]) test(wrongKey ? 'Rust rejects the wrong media key' : 'Rust and SimpleX exchange audio through TURN/TLS', {
  skip: !process.env.SIMPLEX_RTC_PROBE, timeout: 60000,
}, async () => {
  let received = 0;
  let rustAudible = false;
  let connected = false;
  const waitingIce = [];
  let answerSent = false;
  const key = randomBytes(32).toString('base64').replaceAll('+', '-').replaceAll('/', '_');
  const rust = spawn(process.env.SIMPLEX_RTC_PROBE, [], {stdio: ['pipe', 'pipe', 'inherit']});
  let exited;
  const exit = new Promise(resolve => rust.once('exit', (code, signal) => {
    exited = {code, signal};
    resolve(exited);
  }));
  const commands = createInterface({input: rust.stdout});
  const send = message => rust.stdin.write(JSON.stringify(message) + '\n');
  // A deliberately mismatched key can make Rust close while Chromium still has ICE to send.
  rust.stdin.on('error', () => {});
  let browser;
  try {
    browser = await openRtc({
      assets: process.env.SIMPLEX_CALL_ASSETS ?? join(homedir(), '.local/share/zeroclaw-simplex'),
      executablePath: process.env.CHROMIUM_PATH,
      onPcm: encoded => {
        const pcm = Buffer.from(encoded, 'base64');
        for (let i = 0; i < pcm.length; i += 2) if (Math.abs(pcm.readInt16LE(i)) > 200) received++;
      },
      onSignal: ({resp, command}) => {
        if (command || resp.type !== 'ice') return;
        const wire = {type: 'ice', iceCandidates: resp.iceCandidates};
        if (answerSent) send(wire);
        else waitingIce.push(wire);
      },
    });
    assert.equal((await browser.command({type: 'capabilities', media: 'audio'})).resp.capabilities.encryption, true);
    const messages = commands[Symbol.asyncIterator]();
    send({type: 'start', key});
    const initial = await messages.next();
    assert.ok(!initial.done, 'Rust stopped before sending an offer');
    const offer = JSON.parse(initial.value);
    assert.equal(offer.type, 'offer');
    const answer = (await browser.command({
      type: 'offer', media: 'audio', relay: true, offer: offer.offer, iceCandidates: offer.iceCandidates,
      aesKey: wrongKey ? randomBytes(32).toString('base64').replaceAll('+', '-').replaceAll('/', '_') : key,
    })).resp;
    assert.equal(answer.type, 'answer', answer.message);
    send({type: 'answer', answer: answer.answer, iceCandidates: answer.iceCandidates});
    answerSent = true;
    for (const candidate of waitingIce) send(candidate);
    const drain = (async () => {
      for (let next = await messages.next(); !next.done; next = await messages.next()) {
        const event = JSON.parse(next.value);
        connected ||= event.type === 'connected';
        rustAudible ||= event.type === 'audible';
      }
    })();
    const deadline = Date.now() + 20000;
    while (!connected && !exited && Date.now() < deadline) await delay(50);
    assert.ok(connected, 'Rust never established DTLS/SRTP');

    const rate = 16000;
    const wav = Buffer.alloc(44 + rate * 2);
    wav.write('RIFF'); wav.writeUInt32LE(wav.length - 8, 4); wav.write('WAVEfmt ', 8);
    wav.writeUInt32LE(16, 16); wav.writeUInt16LE(1, 20); wav.writeUInt16LE(1, 22);
    wav.writeUInt32LE(rate, 24); wav.writeUInt32LE(rate * 2, 28);
    wav.writeUInt16LE(2, 32); wav.writeUInt16LE(16, 34);
    wav.write('data', 36); wav.writeUInt32LE(rate * 2, 40);
    for (let i = 0; i < rate; i++) wav.writeInt16LE(Math.round(8000 * Math.sin(i * Math.PI * 2 * 440 / rate)), 44 + i * 2);
    await browser.play(wav.toString('base64'));
    const audioDeadline = Date.now() + 6000;
    while (!exited && (!rustAudible || received < 1000) && Date.now() < audioDeadline) await delay(50);
    if (wrongKey) {
      // Some client versions close their encoded streams after the
      // first failed decrypt, before Rust receives a remote media frame.
      if (exited) assert.notEqual(exited.code, 0);
      else {
        send({type: 'stop'});
        await exit;
      }
      assert.equal(rustAudible, false);
      assert.equal(received, 0);
    } else {
      assert.ok(rustAudible, 'Rust received no audible audio');
      assert.ok(received >= 1000, 'the SimpleX client received no audible audio');
      send({type: 'stop'});
      assert.equal((await exit).code, 0);
    }
    await drain;
  } finally {
    if (!exited) rust.kill();
    await browser?.close();
  }
});
