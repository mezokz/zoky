const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

function setup() {
  const elements = new Map();
  function element(id) {
    if (!elements.has(id)) {
      elements.set(id, {
        value: "", clientWidth: 120, focus() {}, replaceChildren() {},
        classList: { contains: () => false },
      });
    }
    return elements.get(id);
  }

  const calls = [];
  let resolve;
  const recording = new Promise((done) => { resolve = done; });
  const context = vm.createContext({
    document: { getElementById: element, querySelector: element, createElement: element },
    window: { __TAURI__: { core: {
      async invoke(command, args) {
        calls.push(command);
        if (command === "voice_listen") {
          assert.equal(args.manual, true);
          return recording;
        }
      },
    } } },
    calls,
  });
  const run = (code) => vm.runInContext(code, context);
  const source = fs.readFileSync(path.join(__dirname, "../ui/app.js"), "utf8");
  run(source.replace(/\bvoid init\(\);\s*$/, ""));
  run("requestAssistant = async (text, voice) => { calls.push([text, voice].join('/')); return {}; }");
  const done = run("startDictation()");
  return { run, calls, element, resolve, done };
}

test("stop keeps a draft without sending", async () => {
  const { run, calls, element, resolve, done } = setup();
  assert.equal(element("message").inert, true);
  await run("finishDictation(false)");
  assert.equal(element("dictation-status").inert, false);
  assert.equal(element("send").inert, true);
  assert.equal(element("dictation-stop").inert, true);
  resolve({ text: " Привет " });
  await done;
  assert.equal(element("message").value, "Привет");
  assert.equal(element("send").inert, false);
  assert.deepEqual(calls, ["voice_listen", "finish_dictation"]);
});

test("arrow sends once with voice confirmations enabled", async () => {
  const { run, calls, element, resolve, done } = setup();
  await run("finishDictation(true)");
  await run("finishDictation(true)");
  resolve({ text: "Привет" });
  await done;
  assert.deepEqual(calls, ["voice_listen", "finish_dictation", "Привет/true"]);
  assert.equal(element("dictate").inert, false);
});

test("cancel discards a late transcription even after pressing send", async () => {
  const { run, calls, element, resolve, done } = setup();
  await run("finishDictation(true)");
  run("cancelDictation()");
  resolve({ text: "Привет" });
  await done;
  assert.equal(element("message").value, "");
  assert.deepEqual(calls, ["voice_listen", "finish_dictation", "stop_voice_recording"]);
});

test("rapid edits only activate the current action", async () => {
  const { run, resolve, done, element } = setup();
  run("cancelDictation()");
  resolve({ cancelled: true });
  await done;
  for (const text of ["а", "", "б", " ", "Привет"]) {
    element("message").value = text;
    run("updateSendButton()");
    assert.equal(element("dictate").inert, Boolean(text.trim()));
    assert.equal(element("send").inert, !text.trim());
    assert.equal(element("send").disabled, !text.trim());
  }
});
