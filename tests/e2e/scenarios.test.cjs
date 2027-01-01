const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const fs = require("node:fs/promises");
const http = require("node:http");
const os = require("node:os");
const path = require("node:path");
const { test } = require("node:test");

async function scenarioFlow() {
  const check = (condition, message) => { if (!condition) throw new Error(message); };
  const id = name => document.getElementById(name);
  const card = block => document.querySelector('[data-block="' + block + '"]');
  const until = async predicate => {
    for (let attempt = 0; attempt < 160; attempt++) {
      if (predicate()) return;
      await new Promise(resolve => setTimeout(resolve, 25));
    }
    throw new Error("Timed out waiting for editor state");
  };
  const command = (key, name) => ({
    id: key, name, phrases: [name], inputs: [], outputs: {}, root: 1,
    blocks: [
      {id: 1, x: 32, y: 26, text: "", action: "trigger", fields: {}, command: ""},
      {id: 2, x: 96, y: 140, text: "", action: "wait", fields: {seconds: {source: "literal", value: "1"}}, command: ""},
    ],
    connections: [{from: 1, to: 2, when: ""}],
  });
  const catalog = [{id: "wait", title: "Подождать", fields: [
    {name: "seconds", label: "Секунды", kind: "number", optional: false},
  ], outputs: [], available: "", requires: ""}];
  let book = {version: 1, commands: [command("a", "Первый"), command("b", "Второй")], projects: {}};
  let journal = {status: "", lines: [], question: "", processes: [], blocks: [], debugging: false};
  let launch, closeRequest, shutdown = false, prompts = 0;
  window.confirm = () => { prompts++; return false; };
  window.__TAURI__ = {window: {getCurrentWindow: () => ({
    async onCloseRequested(handler) { closeRequest = handler; },
  })}};
  const editor = createScenarioEditor(async (method, args) => {
    switch (method) {
      case "command_data": return {book: structuredClone(book), catalog, apps: []};
      case "save_commands_partial":
        book = structuredClone(args.book);
        return {book, errors: {}};
      case "command_log": return journal;
      case "command_history": return [];
      case "debug_command": launch = args; return "Выполнено";
      case "finish_command_shutdown": shutdown = true; return;
      default: throw new Error("Unexpected invocation " + method);
    }
  });
  await editor.open();
  const rename = name => {
    const field = id("cmd-fields").querySelector("input");
    field.value = name;
    field.dispatchEvent(new Event("input", {bubbles: true}));
  };
  const shortcut = key => document.dispatchEvent(new KeyboardEvent("keydown", {key, ctrlKey: true, bubbles: true}));

  if (!sessionStorage.getItem("reloaded")) {
    rename("Черновик");
    check(card(1).querySelector("input").value === "Черновик", "name did not change");
    shortcut("z");
    check(card(1).querySelector("input").value === "Первый", "undo did not restore name");
    shortcut("y");
    check(card(1).querySelector("input").value === "Черновик", "redo did not restore the edit");
    id("scenario-add-action").click();
    check(card(3), "new block was not added");
    shortcut("z");
    check(!card(3), "undo did not remove the added block");
    shortcut("y");
    check(card(3), "redo did not restore the added block");
    shortcut("z");
    const handle = card(2).querySelector("button");
    const initial = card(2).style.transform;
    handle.dispatchEvent(new KeyboardEvent("keydown", {key: "ArrowRight", bubbles: true}));
    check(card(2).style.transform !== initial, "keyboard move failed");
    shortcut("z");
    check(card(2).style.transform === initial, "undo did not restore block coordinates");

    id("cmd-list").click();
    [...id("command-options").children].find(item => item.textContent === "Второй").click();
    check(prompts === 1 && card(1).querySelector("input").value === "Черновик", "switch warning did not preserve the current command");
    check(localStorage.getItem("zoky.command-draft.v1") === null, "draft was written before debounce elapsed");
    await until(() => localStorage.getItem("zoky.command-draft.v1")?.includes("Черновик"));
    check(editor.confirmLeave() === false && prompts === 2, "exit warning did not reject navigation");
    let prevented = false;
    await closeRequest({preventDefault: () => { prevented = true; }});
    check(prevented && !shutdown && prompts === 3, "native close did not respect the warning");

    sessionStorage.setItem("reloaded", "1");
    location.reload();
    return;
  }

  check(card(1).querySelector("input").value === "Черновик", "draft did not survive reload");
  id("scenario-save").click();
  await until(() => id("scenario-status").textContent === "Команды сохранены.");
  check(!localStorage.getItem("zoky.command-draft.v1"), "saved draft remains in storage");
  card(2).querySelector("button").click();
  [...id("cmd-fields").querySelectorAll("button")].find(b => b.textContent === "Поставить точку останова").click();
  check(card(2).classList.contains("has-breakpoint"), "breakpoint is not visible");

  journal = {...journal, status: "Пауза", debugging: true, blocks: [{task: 1, command: "a", block: 2, state: "paused"}]};
  id("cmd-debug").click();
  await until(() => card(2).dataset.execution === "paused");
  check(launch?.breakpoints[0]?.block === 2, "debug command lost its breakpoint");
  check(!id("cmd-step").disabled, "step is disabled at a breakpoint");
  journal = {...journal, status: "Ошибка", debugging: false, blocks: [
    {task: 1, command: "a", block: 2, state: "error", error: "Проверьте время"},
  ]};
  await until(() => card(2).querySelector(".scenario-block__status")?.textContent === "Проверьте время");
  check(card(2).dataset.execution === "error", "block did not retain the error state");

  await closeRequest({preventDefault: () => { throw new Error("saved document blocked shutdown"); }});
  check(shutdown, "native close did not await shutdown");
  await fetch("/result", {method: "POST", body: "ok"});
}

test("scenario editor in Firefox restores a draft and renders debug and error states", {timeout: 30000}, async t => {
  const ui = path.join(__dirname, "../../ui");
  const index = (await fs.readFile(path.join(ui, "index.html"), "utf8"))
    .replace(/<script\b[^>]*>[\s\S]*?<\/script>/g, "")
    .replace("</body>", '<script src="/scenarios.js"></script><script src="/flow.js"></script></body>');
  const script = await fs.readFile(path.join(ui, "scenarios.js"));
  const css = await fs.readFile(path.join(ui, "styles.css"));
  const flow = `(${scenarioFlow})().catch(error => fetch("/result", {method: "POST", body: error.stack}));`;
  let complete;
  const result = new Promise(resolve => { complete = resolve; });
  const requests = [];
  const server = http.createServer((req, res) => {
    requests.push(req.url);
    if (req.url === "/result" && req.method === "POST") {
      let body = "";
      req.on("data", chunk => { body += chunk; });
      req.on("end", () => { res.end(); complete(body); });
      return;
    }
    const assets = {
      "/": ["text/html; charset=utf-8", index],
      "/scenarios.js": ["text/javascript; charset=utf-8", script],
      "/styles.css": ["text/css; charset=utf-8", css],
      "/flow.js": ["text/javascript; charset=utf-8", flow],
    };
    const asset = assets[req.url];
    if (!asset) { res.writeHead(404).end(); return; }
    res.writeHead(200, {"Content-Type": asset[0]}).end(asset[1]);
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const profile = await fs.mkdtemp(path.join(os.tmpdir(), "zoky-firefox-"));
  const browser = spawn(process.env.ZOKY_TEST_BROWSER || "firefox", [
    "--headless", "--no-remote", "--profile", profile, `http://127.0.0.1:${server.address().port}/`,
  ], {stdio: ["ignore", "ignore", "pipe"]});
  let stderr = "";
  browser.stderr.setEncoding("utf8").on("data", chunk => { stderr = (stderr + chunk).slice(-4096); });
  const closed = new Promise(resolve => browser.once("close", resolve));
  t.after(async () => {
    server.closeAllConnections();
    server.close();
    browser.kill();
    await closed;
    await fs.rm(profile, {recursive: true, force: true});
  });
  const terminated = new Promise((_, reject) => {
    browser.once("error", reject);
    browser.once("exit", code => reject(new Error(`Firefox exited with ${code}\n${stderr}`)));
  });
  const deadline = AbortSignal.timeout(20000);
  const timeout = new Promise((_, reject) => deadline.addEventListener("abort", () =>
    reject(new Error(`Browser did not report a result. Requests: ${requests.join(", ")}\n${stderr}`))));
  assert.equal(await Promise.race([result, terminated, timeout]), "ok");
});
