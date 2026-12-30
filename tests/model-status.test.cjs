const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

test("idle status polling replaces ready after llama-server exits", async () => {
  const elements = new Map();
  function element(id) {
    if (!elements.has(id)) {
      elements.set(id, {
        value: "",
        dataset: {},
        classList: { toggle() {} },
        focus() {},
        querySelector(selector) {
          return selector === ".message" ? null : element(`${id} ${selector}`);
        },
      });
    }
    return elements.get(id);
  }

  const timers = [];
  const statuses = [
    { kind: "ready", message: "Модель готова", tokens_per_second: 12 },
    { kind: "error", message: "Модель не запустилась", detail: "llama-server завершился" },
  ];
  const context = vm.createContext({
    document: { getElementById: element, querySelector: element },
    window: {
      __TAURI__: {
        core: {
          async invoke(command) {
            assert.equal(command, "llm_status");
            return statuses.shift();
          },
        },
      },
      setTimeout(callback) {
        return timers.push(callback);
      },
    },
  });
  const source = fs.readFileSync(path.join(__dirname, "../ui/app.js"), "utf8");
  vm.runInContext(source.replace(/\bvoid init\(\);\s*$/, ""), context);

  await vm.runInContext("refreshStatus()", context);
  assert.equal(element("status").dataset.kind, "ready");
  assert.equal(element("status-text").textContent, "Модель готова");
  assert.equal(timers.length, 1);

  await timers.shift()();
  assert.equal(element("status").dataset.kind, "error");
  assert.equal(element("error-detail").textContent, "llama-server завершился");
  assert.equal(element("status-rate").hidden, true);
  assert.equal(timers.length, 0);
});
