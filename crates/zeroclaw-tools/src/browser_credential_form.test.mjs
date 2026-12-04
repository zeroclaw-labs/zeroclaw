import { readFileSync } from "node:fs";
import vm from "node:vm";
import assert from "node:assert/strict";
import test from "node:test";

const source = readFileSync(new URL("./browser_credential_form.js", import.meta.url), "utf8");
const origin = "https://login.example.test";

function fixture({ action = origin + "/submit", method = "post", top = true, invalid = false, canceled = false, maskedOtp = false, duplicateOtp = false, frameOrigin = origin, submitOverride, windowOrigin = origin, target = "", buttonCount = 1, otpType, splitForms = false, segmentedOtp = false } = {}) {
  const sent = [];
  class Form {
    addEventListener(type, handler) { this.observeSubmit = handler; }
    removeEventListener() { this.observeSubmit = undefined; }
    requestSubmit() {
      if (invalid) return;
      this.observeSubmit?.({ target: this, defaultPrevented: canceled });
      if (!canceled) sent.push(fields.map(field => field.value));
    }
  }
  class Input {
    value = "";
    getClientRects() { return [1]; }
  }
  const button = {
    type: "submit", formAction: submitOverride, getClientRects: () => [1],
    hasAttribute: name => name === "formaction" && !!submitOverride,
  };
  const form = Object.assign(new Form(), { action, method, target, elements: Array.from({length:buttonCount}, () => button) });
  const fields = ["text", "password", maskedOtp ? "password" : "text"].map(type => Object.assign(new Input(), { form, type }));
  const segments = Array.from({length:6}, () => Object.assign(new Input(), { form, type:"text", maxLength:1 }));
  fields.push(...segments);
  fields.forEach((field, index) => { field.matches = () => index === 2; });
  if (segmentedOtp) segments.forEach(field => { field.matches = () => true; });
  if (otpType) fields[2].type = otpType;
  if (splitForms) fields[0].form = Object.assign(new Form(), {
    action, method, target, elements: [button],
  });
  const window = { location: { origin: windowOrigin } };
  window.top = top ? window : {};
  const document = {
    baseURI: origin,
    URL: frameOrigin+"/form",
    querySelectorAll(selector) {
      if (selector === "#embedded") return [{tagName:"IFRAME",getClientRects:()=>[1],contentDocument:document}];
      if (selector === ".segment") return segments;
      if (selector === "#otp") return [fields[2]];

      if (selector.startsWith('input[type="password"]')) {
        return maskedOtp && selector.includes(':not([name="otp"])') ? [] : [fields[1]];
      }
      if (selector.includes('one-time-code')) {
        if (segmentedOtp) return segments;
        const matches = !maskedOtp || selector.includes('input[name="otp"]') ? [fields[2]] : [];
        return duplicateOtp ? [...matches, Object.assign(new Input(), { form })] : matches;
      }
      return [fields[0]];
    },
  };
  const run = vm.runInNewContext(`(${source})`, { window, document, URL, HTMLInputElement: Input, HTMLFormElement: Form });
  return { run: (values, options) => run({ origin, values, ...options }), sent, fields };
}

test("submits synthetic login and clears input values", () => {
  const { run, sent, fields } = fixture();
  assert.equal(run({ username: "fixture", password: "sentinel" }), true);
  assert.deepEqual(sent, [["fixture", "sentinel", "", "", "", "", "", "", ""]]);
  assert.ok(fields.every(field => field.value === ""));
});

test("submits only the one-time code", () => {
  const { run, sent, fields } = fixture();
  assert.equal(run({ otp: "123456" }), true);
  assert.deepEqual(sent, [["", "", "123456", "", "", "", "", "", ""]]);
  assert.ok(fields.every(field => field.value === ""));
});

test("a password field changed to plain text is refused before filling", () => {
  const { run, sent, fields } = fixture();
  fields[1].type = "text";
  assert.equal(run({ username: "fixture", password: "sentinel" }), false);
  assert.deepEqual(sent, []);
  assert.ok(fields.every(field => field.value === ""));
});

test("semantic one-character OTP controls need no model selector", () => {
  const { run, sent, fields } = fixture({ segmentedOtp: true });
  assert.equal(run({ otp: "123456" }), true);
  assert.equal(sent[0].slice(3).join(""), "123456");
  assert.ok(fields.every(field => field.value === ""));
});

for (const options of [{ action: "https://elsewhere.example.test" }, { method: "get" }, { top: false }]) {
  test(`does not fill a rejected form ${JSON.stringify(options)}`, () => {
    const { run, sent, fields } = fixture(options);
    assert.equal(run({ username: "fixture", password: "sentinel" }), false);
    assert.deepEqual(sent, []);
    assert.ok(fields.every(field => field.value === ""));
  });
}


test("fills a masked field named otp only with a one-time code", () => {
  const { run, sent } = fixture({ maskedOtp: true });
  assert.equal(run({ username: "fixture", password: "sentinel" }), false);
  assert.deepEqual(sent, []);
  assert.equal(run({ otp: "123456" }), true);
  assert.deepEqual(sent, [["", "", "123456", "", "", "", "", "", ""]]);
});

test("rejects multiple eligible OTP fields", () => {
  const { run, sent } = fixture({ duplicateOtp: true });
  assert.equal(run({ otp: "123456" }), false);
  assert.deepEqual(sent, []);
});


test("submits username and password in independent stages", () => {
  const { run, sent } = fixture();
  assert.equal(run({ username: "fixture" }, {stage:"username"}), true);
  assert.equal(run({ password: "sentinel" }, {stage:"password"}), true);
  assert.deepEqual(sent.map(row=>row.slice(0,2)), [["fixture",""],["","sentinel"]]);
});

test("submits OTP into a same-origin iframe and refuses another origin", () => {
  const allowed=fixture();
  assert.equal(allowed.run({otp:"123456"},{frame:"#embedded"}), true);
  const denied=fixture({frameOrigin:"https://elsewhere.example.test"});
  assert.equal(denied.run({otp:"123456"},{frame:"#embedded"}), false);
  assert.deepEqual(denied.sent, []);
});

test("fills a selected six-segment OTP group", () => {
  const {run,sent,fields}=fixture();
  assert.equal(run({otp:"123456"},{stage:"otp",field:".segment"}),true);
  assert.deepEqual(sent[0].slice(3),["1","2","3","4","5","6"]);
  assert.ok(fields.every(field=>field.value===""));
});


test("refuses a submit button that overrides the destination", () => {
  const {run,sent,fields}=fixture({submitOverride:"https://elsewhere.example.test/submit"});
  assert.equal(run({otp:"123456"}),false);
  assert.deepEqual(sent,[]);
  assert.ok(fields.every(field=>field.value===""));
});

for (const options of [{ invalid: true }, { canceled: true }]) {
  test(`does not report an unsent form as submitted: ${JSON.stringify(options)}`, () => {
    const { run, sent, fields } = fixture(options);
    assert.equal(run({ username: "fixture", password: "sentinel" }), false);
    assert.deepEqual(sent, []);
    assert.ok(fields.every(field => field.value === ""));
  });
}

for (const options of [
  {windowOrigin: "https://elsewhere.example.test"},
  {target: "other-window"}, {buttonCount: 2}, {splitForms: true},
]) {
  test(`refuses before filling a mismatched login boundary: ${JSON.stringify(options)}`, () => {
    const {run, sent, fields} = fixture(options);
    assert.equal(run({username: "fixture", password: "sentinel"}), false);
    assert.deepEqual(sent, []);
    assert.ok(fields.every(field => field.value === ""));
  });
}
test("rejects a non-text-like OTP field", () => {
  const {run, sent, fields} = fixture({otpType: "hidden"});
  assert.equal(run({otp: "123456"}), false);
  assert.deepEqual(sent, []);
  assert.ok(fields.every(field => field.value === ""));
});
test("a caller selector cannot release an OTP into an ordinary text field", () => {
  const {run, sent, fields} = fixture();
  assert.equal(run({otp: "123456"}, {stage: "otp", field: "#search"}), false);
  assert.deepEqual(sent, []);
  assert.ok(fields.every(field => field.value === ""));
  assert.equal(run({otp: "123456"}, {stage: "otp", field: "#otp"}), true);
});
