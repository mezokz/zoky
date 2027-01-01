function createScenarioEditor(invoke) {
  const section = document.getElementById("scenarios");
  const blockTools = [

    { type: "action", button: document.getElementById("scenario-add-action") },
  ];
  const linkButton = document.getElementById("scenario-link");
  const removeButton = document.getElementById("scenario-remove");
  const saveButton = document.getElementById("scenario-save");
  const status = document.getElementById("scenario-status");
  const viewport = document.getElementById("scenario-viewport");
  const canvas = document.getElementById("scenario-canvas");
  const blockLayer = document.getElementById("scenario-blocks");
  const wireLayer = document.getElementById("scenario-connections");
  const empty = document.getElementById("scenario-empty");
  const blockWidth = 184;
  const blockHeight = 72;
  const svgNS = "http://www.w3.org/2000/svg";
  let scenario = null;
  let selectedBlock = null;
  let selectedWire = null;
  let linking = false;
  let source = null;
  let saving = false;
  let loading = false;
  let zoom = 1;
  let panX = 0;
  let panY = 0;
  let pan = null;
  let loaded = false;

  function showStatus(message, error = false) {
    status.textContent = message;
    status.dataset.error = String(error);
  }

  function updateControls() {
    const unavailable = !scenario || saving;
    el("scenario-add-trigger").disabled = saving || !book;
    el("cmd-run").disabled = unavailable || runtimeBusy;
    el("cmd-debug").disabled = unavailable || runtimeBusy;
    el("cmd-list").disabled = unavailable;
    el("scenario-save").setAttribute("aria-label", dirty() ? "Сохранить изменения" : "Сохранить команды");
    saveButton.disabled = !book || saving;
    for (const { button } of blockTools) {
      button.disabled = unavailable;
      button.draggable = !button.disabled;
    }
    linkButton.disabled = unavailable || scenario.blocks.length < 2;
    removeButton.disabled = unavailable || (selectedBlock === null && selectedWire === null);

    linkButton.setAttribute("aria-pressed", String(linking));
    canvas.classList.toggle("is-linking", linking);
  }

  function renderSelection() {
    for (const card of blockLayer.children) {
      card.classList.toggle("is-selected", Number(card.dataset.block) === selectedBlock);

    }
    for (const wire of wireLayer.children) {
      wire.classList.toggle("is-selected", wire.dataset.edge === selectedWire);
    }
    updateControls();
    properties();
  }

  function anchor(block, other, end) {
    const dx = other.x - block.x;
    const dy = other.y - block.y;
    const outward = Math.sign(Math.abs(dx) / blockWidth >= Math.abs(dy) / blockHeight ? dx : dy) || 1;
    const horizontal = Math.abs(dx) / blockWidth >= Math.abs(dy) / blockHeight;
    const vx = horizontal ? outward : 0;
    const vy = horizontal ? 0 : outward;
    const gap = end ? 5 : 2;
    return {
      x: block.x + blockWidth / 2 + vx * (blockWidth / 2 + gap),
      y: block.y + blockHeight / 2 + vy * (blockHeight / 2 + gap),
      vx,
      vy,
    };
  }

  function pathBetween(from, to) {
    const start = anchor(from, to, false);
    const end = anchor(to, from, true);
    const bend = Math.max(12, Math.min(110, Math.hypot(end.x - start.x, end.y - start.y) / 2));
    return `M ${start.x} ${start.y} C ${start.x + start.vx * bend} ${start.y + start.vy * bend}, ${end.x + end.vx * bend} ${end.y + end.vy * bend}, ${end.x} ${end.y}`;
  }

  const wiresByBlock = new Map();

  function renderWires() {
    wiresByBlock.clear();
    const blocks = new Map(scenario.blocks.map((block) => [block.id, block]));
    wireLayer.replaceChildren();
    for (const { from, to, when } of scenario.connections) {
      if (!blocks.has(from) || !blocks.has(to)) {
        continue;
      }
      const wire = document.createElementNS(svgNS, "g");
      wire.classList.add("scenario-wire");
      wire.dataset.when = when;
      wire.dataset.edge = `${from}:${to}`;
      wire.setAttribute("tabindex", "0");
      wire.setAttribute("role", "button");
      wire.setAttribute("aria-label", `Связь от «${blocks.get(from).text || "Блок"}» к «${blocks.get(to).text || "Блок"}»`);
      const path = pathBetween(blocks.get(from), blocks.get(to));
      for (const style of ["hit", "line"]) {
        const element = document.createElementNS(svgNS, "path");
        element.classList.add(`scenario-wire__${style}`);
        element.setAttribute("d", path);
        wire.append(element);
      }
      const select = () => {
        if (saving) {
          return;
        }
        linking = false;
        source = null;
        selectedBlock = null;
        pane = "edit";
        selectedWire = wire.dataset.edge;
        showStatus("Связь выбрана. Её можно удалить и провести заново.");
        renderSelection();
      };
      wire.addEventListener("click", select);
      wire.addEventListener("keydown", (event) => {
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          select();
        }
      });
      wireLayer.append(wire);
      const connection = { wire, start: blocks.get(from), end: blocks.get(to) };
      for (const id of [from, to]) {
        if (!wiresByBlock.has(id)) wiresByBlock.set(id, []);
        wiresByBlock.get(id).push(connection);
      }
    }
  }

  function positionCanvas(x, y) {
    panX = x;
    panY = y;
    const gridSize = 20 * zoom;
    canvas.style.transform = `translate(${x}px, ${y}px) scale(${zoom})`;
    viewport.style.setProperty("--scenario-zoom", zoom);
    viewport.style.backgroundPosition = `${x % gridSize}px ${y % gridSize}px`;
  }

  function canvasPoint(event) {
    const bounds = canvas.getBoundingClientRect();
    return { x: (event.clientX - bounds.left) / zoom, y: (event.clientY - bounds.top) / zoom };
  }

  viewport.addEventListener("wheel", (event) => {
    if (event.ctrlKey || event.metaKey) {
      return;
    }
    event.preventDefault();
    if (pan) {
      return;
    }
    const units = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? viewport.clientHeight : 1;
    const nextZoom = Math.min(2.5, Math.max(0.35, zoom * Math.exp(-event.deltaY * units * 0.002)));
    if (nextZoom !== zoom) {
      const cursor = canvasPoint(event);
      const shift = zoom - nextZoom;
      zoom = nextZoom;
      positionCanvas(panX + cursor.x * shift, panY + cursor.y * shift);
    }
  }, { passive: false });

  viewport.addEventListener("pointerdown", (event) => {
    if (event.button !== 1 || pan) {
      return;
    }
    event.preventDefault();
    pan = { id: event.pointerId, x: event.clientX - panX, y: event.clientY - panY };
    viewport.setPointerCapture(event.pointerId);
    viewport.classList.add("is-panning");
  });
  viewport.addEventListener("pointermove", (event) => {
    if (pan?.id === event.pointerId) {
      positionCanvas(event.clientX - pan.x, event.clientY - pan.y);
    }
  });
  for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) {
    viewport.addEventListener(type, (event) => {
      if (pan?.id === event.pointerId && (type !== "pointerup" || event.button === 1)) {
        pan = null;
        viewport.classList.remove("is-panning");
      }
    });
  }
  viewport.addEventListener("auxclick", (event) => {
    if (event.button === 1) {
      event.preventDefault();
    }
  });

  function selectBlock(id) {
    pane = "edit";
    selectedWire = null;
    if (!linking) {
      selectedBlock = id;
      renderSelection();
      return;
    }
    if (source === null) {
      source = id;
      selectedBlock = id;
      showStatus("Выберите один или несколько целевых блоков. Нажмите на начало ещё раз, чтобы сменить его.");
      renderSelection();
      return;
    }
    if (id === source) {
      source = null;
      selectedBlock = null;
      showStatus("Выберите новое начало связи.");
      renderSelection();
      return;
    }
    if (id === scenario.root) {
      showStatus("Связь не может вести к фразе запуска.", true);
      return;
    }
    if (scenario.connections.some(({ from, to }) => from === source && to === id)) {
      showStatus("Такая связь уже есть.", true);
      return;
    }
    const visited = new Set();
    const pending = [id];
    while (pending.length) {
      const current = pending.pop();
      if (current === source) {
        showStatus("Эта связь создаст цикл. Выберите другой блок.", true);
        return;
      }
      if (!visited.has(current)) {
        visited.add(current);
        for (const edge of scenario.connections) {
          if (edge.from === current) {
            pending.push(edge.to);
          }
        }
      }
    }
    scenario.connections.push({ from: source, to: id, when: node(source).action === "branch" ? "yes" : "" });
    clearInvalidConditions();
    bindCondition(node(id));
    checkpoint();
    showStatus("Связь добавлена. Выберите ещё один целевой блок или нажмите на начало, чтобы сменить его.");
    renderWires();
    renderSelection();
  }

  function positionBlock(card, block) {
    card.style.transform = `translate(${block.x}px, ${block.y}px)`;
  }

  function moveBlock(block, card, x, y) {
    x = Math.round(x);
    y = Math.round(y);
    if (block.x === x && block.y === y) return;
    block.x = x;
    block.y = y;
    positionBlock(card, block);
    for (const { wire, start, end } of wiresByBlock.get(block.id) ?? []) {
      const path = pathBetween(start, end);
      for (const element of wire.children) element.setAttribute("d", path);
    }
  }

  function addHandleEvents(handle, card, block) {
    let drag = null;
    let moved = false;
    let frame = null;
    let latest = null;

    function applyDrag() {
      frame = null;
      const point = canvasPoint(latest);
      moveBlock(block, card, point.x - drag.x, point.y - drag.y);
      checkpoint(drag);
      latest = null;
    }

    handle.addEventListener("pointerdown", (event) => {
      if (event.button !== 0 || linking || saving) {
        return;
      }
      const point = canvasPoint(event);
      drag = {
        id: event.pointerId, x: point.x - block.x, y: point.y - block.y,
        startX: event.clientX, startY: event.clientY,
      };
      moved = false;
      handle.setPointerCapture(event.pointerId);
      selectBlock(block.id);
    });
    handle.addEventListener("pointermove", (event) => {
      if (drag?.id !== event.pointerId) return;
      if (!moved) {
        if (Math.hypot(event.clientX - drag.startX, event.clientY - drag.startY) <= 3) return;
        moved = true;
        showStatus("Сохраните изменения.");
      }
      latest = event;
      if (frame === null) frame = requestAnimationFrame(applyDrag);
    });
    for (const type of ["pointerup", "pointercancel", "lostpointercapture"]) {
      handle.addEventListener(type, (event) => {
        if (drag?.id !== event.pointerId) return;
        if (frame !== null) {
          cancelAnimationFrame(frame);
          applyDrag();
        }
        drag = null;
      });
    }
    handle.addEventListener("click", (event) => {
      if (!saving && (!moved || event.detail === 0)) {
        selectBlock(block.id);
      }
      moved = false;
    });
    handle.addEventListener("keydown", (event) => {
      const offsets = { ArrowUp: [0, -20], ArrowRight: [20, 0], ArrowDown: [0, 20], ArrowLeft: [-20, 0] };
      if (offsets[event.key] && !linking && !saving) {
        event.preventDefault();
        const [dx, dy] = offsets[event.key];
        moveBlock(block, card, block.x + dx, block.y + dy);
        checkpoint(handle);
        showStatus("Сохраните изменения.");
      }
    });
  }

  function renderGraph() {
    blockLayer.replaceChildren();
    empty.hidden = !!scenario;
    if (!scenario) { wireLayer.replaceChildren(); renderSelection(); return; }
    for (const block of scenario.blocks) {
      const card = document.createElement("div");
      const handle = document.createElement("button");
      const input = document.createElement("input");
      const trigger = scenario.root === block.id;
      const label = trigger ? "Фразы запуска" : "№" + block.id + " · " + (block.action === "unresolved" ? "Нужно настроить" : "Действие");
      card.className = trigger ? "scenario-block scenario-block--trigger" : "scenario-block";
      card.dataset.block = block.id;
      positionBlock(card, block);

      handle.className = "scenario-block__handle";
      handle.type = "button";
      handle.textContent = label;
      addHandleEvents(handle, card, block);

      input.className = "scenario-block__text";
      input.type = "text";
      input.readOnly = true;
      input.value = trigger ? scenario.name : action(block)?.title || block.text || "Выберите действие";
      input.title = input.value;
      input.setAttribute("aria-label", input.value);
      card.classList.toggle("needs-edit", block.action === "unresolved");
      input.onclick = () => selectBlock(block.id);
      input.onkeydown = event => { if (event.key === "Enter") selectBlock(block.id); };
      card.append(handle, input);
      blockLayer.append(card);
    }
    renderWires();
    renderSelection();
    paintExecution();
  }

  function revealBlock(block) {
    const visibleOffset = (position, size, length, offset) =>
      position + offset >= 0 && position + size + offset <= length ? offset : 24 - position;
    positionCanvas(visibleOffset(block.x * zoom, blockWidth * zoom, viewport.clientWidth, panX),
      visibleOffset(block.y * zoom, blockHeight * zoom, viewport.clientHeight, panY));
  }

  function addBlock(type, x, y) {
    if (!scenario || saving) {
      return;
    }
    const id = Math.max(0, ...scenario.blocks.map((block) => block.id)) + 1;
    const block = { id, text: "", action: "", fields: {}, command: "", x, y };
    const previous = node(selectedBlock);
    while(scenario.blocks.some(b=>Math.abs(b.x-block.x)<blockWidth && Math.abs(b.y-block.y)<blockHeight)) {
      block.y+=112;
    }
    if (previous && !scenario.connections.some(e => e.from === previous.id)) {
      scenario.connections.push({from: previous.id, to: id, when: previous.action === "branch" ? "yes" : ""});
    }
    scenario.blocks.push(block);
    pane = "edit";
    linking = false;
    source = null;
    selectedWire = null;
    selectedBlock = id;
    checkpoint();
    showStatus("Выберите действие.");
    renderGraph();
    revealBlock(block);
    blockLayer.lastElementChild.querySelector("input").focus();
  }

  for (const { type, button } of blockTools) {
    button.addEventListener("click", () => {
      const { clientWidth, clientHeight } = viewport;
      const columns = Math.max(1, Math.floor((clientWidth - 24) / (220 * zoom)));
      const index = scenario.blocks.length;
      const rowOffset = (Math.floor(index / columns) * 112 * zoom) %
        Math.max(112 * zoom, clientHeight - blockHeight * zoom - 24);
      addBlock(type, Math.round((24 - panX) / zoom + index % columns * 220),
        Math.round((24 + rowOffset - panY) / zoom));
    });
    button.addEventListener("dragstart", (event) => {
      event.dataTransfer.setData("application/x-zoky-block", type);
      event.dataTransfer.effectAllowed = "copy";
    });
  }

  const dragHasBlock = (event) => event.dataTransfer.types.includes("application/x-zoky-block");
  viewport.addEventListener("dragover", (event) => {
    if (dragHasBlock(event) && !saving) {
      event.preventDefault();
      event.dataTransfer.dropEffect = "copy";
    }
  });
  viewport.addEventListener("drop", (event) => {
    if (!dragHasBlock(event) || saving) {
      return;
    }
    event.preventDefault();
    const type = event.dataTransfer.getData("application/x-zoky-block");
    if (type === "trigger" || type === "action") {
      const point = canvasPoint(event);
      addBlock(type, Math.round(point.x - 24), Math.round(point.y - 14));
    }
  });

  linkButton.addEventListener("click", () => {
    linking = !linking;
    source = null;
    selectedBlock = null;
    selectedWire = null;
    showStatus(linking ? "Выберите блок, из которого должна выходить связь." : "");
    renderSelection();
  });

  function removeSelection() {
    if (!scenario || saving || (selectedBlock === null && selectedWire === null)) {
      return;
    }
    if (selectedBlock === scenario.root) {
      if(removeButton.dataset.confirm!==scenario.id){
        removeButton.dataset.confirm=scenario.id;
        removeButton.textContent="Подтвердить удаление";
        showStatus("Удалить всю команду «"+scenario.name+"»? Повторите нажатие.");
        return;
      }
      book.commands = book.commands.filter(c => c !== scenario);
      selectCommand(book.commands[0]);
      checkpoint();
      return;
    }
    if (selectedBlock !== null) {
      scenario.blocks = scenario.blocks.filter((block) => block.id !== selectedBlock);
      scenario.connections = scenario.connections.filter(({ from, to }) => from !== selectedBlock && to !== selectedBlock);

    } else {
      scenario.connections = scenario.connections.filter(({ from, to }) => `${from}:${to}` !== selectedWire);
    }
    clearInvalidConditions();
    selectedBlock = null;
    selectedWire = null;
    source = null;
    linking = false;
    checkpoint();
    showStatus("Сохраните изменения.");
    renderGraph();
  }

  removeButton.addEventListener("click", removeSelection);
  document.addEventListener("keydown", event => {
    if (section.hidden) return;
    const key = event.key.toLowerCase();
    if ((event.ctrlKey || event.metaKey) && !event.altKey && ["z", "y"].includes(key)) {
      event.preventDefault();
      if (key === "y" || event.shiftKey) restoreEdit(redo, undo);
      else restoreEdit(undo, redo);
      return;
    }
    if (event.key === "Delete" && section.contains(event.target) &&
        !event.target.matches("input, .command-picker, textarea")) {
      removeSelection();
    }
  });

  const el = id => document.getElementById(id);
  const fields = el("cmd-fields");
  const list = el("cmd-list");
  const node = id => scenario?.blocks.find(b => b.id === id);
  const action = b => catalog.find(a => a.id === b?.action);
  let book, catalog, apps, poll, savedBook;
  const draftKey = "zoky.command-draft.v1";
  let draftTimer, current, previousGroup, lastEdit, closing, deferredDraft;
  let runtimeBusy = false;
  let debugging = false;
  let runtimeBlocks = [];
  let polling = false;
  const breakpoints = new Map();
  const encode = value => JSON.stringify(value, (_, item) => item && typeof item === "object" && !Array.isArray(item)
    ? Object.fromEntries(Object.keys(item).sort().map(key => [key, item[key]])) : item);
  const undo = [], redo = [];
  const snapshot = () => ({book: encode(book), id: scenario?.id});
  const dirty = () => !!book && encode(book) !== savedBook;

  function mergeBook(base, draft, latest) {
    const pick = (before, edited, saved) => encode(before) === encode(edited) ? saved : edited;
    const commands = new Map(), projects = new Map();
    const ids = new Set([...draft.commands, ...latest.commands, ...base.commands].map(c => c.id));
    const find = (data, id) => data.commands.find(c => c.id === id);
    for (const id of ids) {
      const command = pick(find(base, id), find(draft, id), find(latest, id));
      if (command) commands.set(id, command);
    }
    const names = new Set([base, draft, latest].flatMap(data => Object.keys(data.projects)));
    const read = (data, name) => Object.hasOwn(data.projects, name) ? data.projects[name] : undefined;
    for (const name of names) {
      const value = pick(read(base, name), read(draft, name), read(latest, name));
      if (value !== undefined) projects.set(name, value);
    }
    return {version: latest.version, commands: [...commands.values()], projects: Object.fromEntries(projects)};
  }

  function flushDraft() {
    clearTimeout(draftTimer);
    if (!book) return;
    try {
      if (dirty()) localStorage.setItem(draftKey, JSON.stringify({
        book, base: savedBook, id: scenario?.id,
      }));
      else if (!deferredDraft) localStorage.removeItem(draftKey);
    } catch (error) {
      showStatus("Не удалось сохранить черновик. " + error, true);
    }
  }

  function scheduleDraft() {
    clearTimeout(draftTimer);
    draftTimer = setTimeout(flushDraft, 350);
  }

  function checkpoint(group) {
    if (!book) return;
    const next = snapshot();
    if (current && next.book !== current.book) {
      const now = Date.now();
      if (!group || group !== previousGroup || now - lastEdit > 600) {
        undo.push(current);
        if (undo.length > 100) undo.shift();
      }
      previousGroup = group;
      lastEdit = now;
      redo.length = 0;
      deferredDraft = false;
      scheduleDraft();
    }
    current = next;
  }

  function restoreEdit(from, to) {
    if (!from.length || saving) return false;
    to.push(snapshot());
    const next = from.pop();
    book = JSON.parse(next.book);
    selectCommand(book.commands.find(c => c.id === next.id) || book.commands[0]);
    current = snapshot();
    previousGroup = null;
    scheduleDraft();
    return true;
  }

  function confirmLeave() {
    flushDraft();
    return !dirty() || window.confirm("Есть несохранённые изменения. Выйти из редактора?");
  }

  window.addEventListener("pagehide", flushDraft);
  window.addEventListener("beforeunload", event => {
    if (closing || !dirty()) return;
    flushDraft();
    event.preventDefault();
    event.returnValue = "";
  });
  const appWindow = window.__TAURI__?.window?.getCurrentWindow?.();
  appWindow?.onCloseRequested(async event => {
    if (closing || !confirmLeave()) {
      event.preventDefault();
      return;
    }
    closing = true;
    try {
      await invoke("finish_command_shutdown");
    } catch (error) {
      closing = false;
      event.preventDefault();
      showStatus(String(error), true);
    }
  }).catch(error => showStatus(String(error), true));

  let pane = "edit";
  const kinds = {text:"Текст",name:"Новое имя",dir:"Существующая папка",project:"Проект",path:"Файл или папка",file:"Файл",app:"Приложение",url:"Адрес",number:"Число",bool:"Да или нет",choice:"Выбор",list:"Список"};
  const literal = value => ({source:"literal", value});
  const param = value => ({source:"input", value});
  const result = value => ({source:"output", value});
  const inputDef = (name, label, kind, def = "") => ({name,label,kind,optional:!!def,default:def,choices:[]});
  const lines = s => s.split("\n").map(v => v.trim()).filter(Boolean);
  function add(tag, text, parent = fields) {
    const item = document.createElement(tag);
    item.textContent = text;
    parent.append(item);
    return item;
  }
  function button(text, fn) {
    const b = add("button", text);
    b.className = "button button--quiet";
    b.onclick = async () => {
      try { await fn(); } finally { checkpoint(); }
    };
  }
  function edit(title, value, fn, multi = false, hint = "") {
    const label = add("label", title);
    const input = add(multi ? "textarea" : "input", "", label);
    input.value = value || "";
    input.placeholder = hint;
    input.oninput = () => { fn(input.value); checkpoint(input); };
    return input;
  }
  // One popup outside the scrolling inspector, styled like the microphone picker.
  const menu = add("div", "", document.body);
  menu.id = "command-options";
  menu.className = "mic-picker__list";
  menu.setAttribute("role", "listbox");
  menu.inert = true;
  let owner = null;
  function closeMenu(restore = false) {
    if (!owner) return;
    owner.setAttribute("aria-expanded", "false");
    menu.inert = true;
    menu.classList.remove("is-open");
    const previous = owner;
    owner = null;
    if (restore) previous.focus({preventScroll:true});
  }
  function showMenu(input, title, value, options, choose) {
    if (owner === input) return closeMenu(true);
    closeMenu();
    owner = input;
    input.setAttribute("aria-expanded", "true");
    menu.setAttribute("aria-label", title);
    menu.replaceChildren();
    for (const [key, label] of options) {
      const row = add("button", label, menu);
      row.type = "button";
      row.tabIndex = -1;
      row.setAttribute("role", "option");
      row.setAttribute("aria-selected", String(key === value));
      row.onclick = () => {
        closeMenu(true);
        if (key !== value) choose(key);
      };
    }
    const rect = input.getBoundingClientRect();
    const above = rect.top - 14;
    const below = innerHeight - rect.bottom - 14;
    menu.style.width = rect.width + "px";
    menu.style.left = rect.left + "px";
    const up = below < Math.min(256, menu.scrollHeight) && above > below;
    menu.classList.toggle("opens-up", up);
    menu.style.maxHeight = Math.max(0, Math.min(256, up ? above : below)) + "px";
    menu.style.top = up ? "auto" : rect.bottom + 6 + "px";
    menu.style.bottom = up ? innerHeight - rect.top + 6 + "px" : "auto";
    menu.inert = false;
    menu.classList.add("is-open");
    const selected = menu.querySelector('[aria-selected="true"]') || menu.firstElementChild;
    selected.focus({preventScroll:true});
    menu.scrollTop = selected.offsetTop - (menu.clientHeight - selected.offsetHeight) / 2;
  }
  menu.onkeydown = event => {
    const row = event.target;
    const target = {ArrowDown:row.nextElementSibling, ArrowUp:row.previousElementSibling,
      Home:menu.firstElementChild, End:menu.lastElementChild}[event.key];
    if (event.key === "Tab") return closeMenu(true);
    if (event.key === "Escape") closeMenu(true);
    else if (target) target.focus();
    else if (!["ArrowDown","ArrowUp"].includes(event.key)) return;
    event.preventDefault();
  };
  function dismissOutside(event) {
    if (owner && !menu.contains(event.target) && !owner.contains(event.target)) closeMenu();
  }
  document.addEventListener("pointerdown", dismissOutside, true);
  document.addEventListener("focusin", dismissOutside);
  window.addEventListener("resize", () => closeMenu());
  fields.closest(".scenarios__toolbar").addEventListener("scroll", () => closeMenu());
  function picker(input, title, value, options, fn) {
    input.type = "button";
    input.className = "mic-picker__button command-picker";
    input.setAttribute("aria-haspopup", "listbox");
    input.setAttribute("aria-controls", menu.id);
    input.setAttribute("aria-expanded", "false");
    input.textContent = options.find(([key]) => key === value)?.[1] || "Выберите";
    input.title = input.textContent;
    input.disabled = !options.length;
    input.onclick = () => showMenu(input, title, value, options, key => {
      picker(input, title, key, options, fn);
      fn(key);
      checkpoint();
    });
    input.onkeydown = event => {
      if (["ArrowDown","ArrowUp"].includes(event.key)) {
        event.preventDefault();
        input.click();
      }
    };
  }
  function select(title, value, options, fn) {
    const input = add("button", "", add("label",title));
    picker(input, title, value, options, fn);
    return input;
  }
  function confirmSwitch() {
    const saved = JSON.parse(savedBook).commands.find(c => c.id === scenario?.id);
    return !scenario || encode(saved) === encode(scenario) ||
      window.confirm("В этой команде есть несохранённые изменения. Переключиться?");
  }
  function commandPicker() {
    picker(list, "Выбор команды", scenario?.id, book.commands.map(c => [c.id,c.name]),
      id => {
        if (id === scenario?.id) return;
        if (!confirmSwitch()) {
          commandPicker();
          return;
        }
        selectCommand(book.commands.find(c => c.id === id));
        checkpoint();
        flushDraft();
      });
    if (!scenario) list.textContent = "Нет команд";
  }
  function selectCommand(c) {
    scenario = c;
    commandPicker();
    selectedBlock = c?.root ?? null;
    selectedWire = source = null;
    linking = false;
    pane = c ? "edit" : "library";
    zoom = 1;
    positionCanvas(0,0);
    showStatus("");
    renderGraph();
    if (c) {
      const start=node(c.root);
      if(start)revealBlock(start);
      if(c.blocks.some(b=>b.action==="unresolved"))showStatus("Нужно настроить действие. Выберите выделенный блок.",true);
    }
  }

  function create(name, phrases, inputs, steps) {
    const blocks = [{id:1,x:32,y:26,text:"",action:"trigger",fields:{},command:""}];
    const connections = [];
    for (const [action, fields] of steps) {
      const n = blocks.length;
      blocks.push({id:n+1,x:32+226*(n%2),y:26+112*n,text:"",action,fields,command:""});
      connections.push({from:n,to:n+1,when:""});
    }
    if (saving || !confirmSwitch()) return;
    const c = {id:crypto.randomUUID(),name,phrases,inputs,blocks,connections,outputs:{},root:1};
    book.commands.push(c);
    selectCommand(c);
    checkpoint();
    showStatus("Черновик. Проверьте блоки и сохраните команду.");
  }
  el("scenario-add-trigger").onclick = () => create("Новая команда",[],[],[]);
  function library() {
    add("strong","Начните с примера");
    button("Создай папку", () => create("Создать папку",
      ["создай папку {NAME} [в {PARENT}]","сделай папку {NAME} [в {PARENT}]"],
      [inputDef("NAME","Имя папки","name"),inputDef("PARENT","Где создать","dir","Домашняя папка")],
      [["mkdir",{name:param("NAME"),dir:param("PARENT")}],["open",{path:result("2.path")}]]));
    button("Подготовь проект", () => create("Подготовить проект",["подготовь проект {PROJECT}"],
      [inputDef("PROJECT","Проект","project")],[
        ["editor",{path:param("PROJECT"),app:{source:"catalog",value:""}}],
        ["program",{exe:literal(""),args:literal(""),dir:param("PROJECT"),background:literal("true")}],
        ["ready",{url:literal("http://localhost:3000"),timeout:literal("30")}],
        ["url",{url:result("4.url")}]]));
    add("small","Для проекта сохраните путь ниже. В блоках выберите редактор, исполняемый файл и адрес сервиса.");
    edit("Проекты · имя = полный путь",Object.entries(book.projects).map(([k,v])=>k+" = "+v).join("\n"),s=>{
      book.projects=Object.fromEntries(lines(s).map(line=>{
        const i=line.indexOf("=");
        return i<0?[line,""]:[line.slice(0,i).trim(),line.slice(i+1).trim()];
      }));
    },true,"Сайт = /home/user/site");
    const prompt=edit("Черновик с локальным ИИ","Собери команду «Рабочий режим»",()=>{},true);
    button("Собрать черновик",async()=>{
      try {
        showStatus("Готовлю черновик…");
        const draft=await invoke("draft_command",{text:prompt.value});
        create(draft.name,[draft.name],[],draft.steps.map(s=>[s.action,Object.fromEntries(Object.entries(s.fields).map(([k,v])=>[k,literal(v)]))]));
      } catch(e){showStatus(String(e),true);}
    });
  }
  // Match Rust validation: only successful steps common to every incoming path.
  function predecessors(target) {
    const memo = new Map();
    function visit(id) {
      if (memo.has(id)) return memo.get(id);
      const common = new Set();
      memo.set(id, common);
      const incoming = scenario.connections.filter(edge => edge.to === id);
      incoming.forEach((edge, index) => {
        const path = new Set(visit(edge.from));
        if (edge.when !== "error") path.add(edge.from);
        if (!index) path.forEach(key => common.add(key));
        else for (const key of common) if (!path.has(key)) common.delete(key);
      });
      return common;
    }
    return visit(target.id);
  }
  function compatible(from, to) {
    return !to || from === to || to === "text" ||
      (to === "path" && ["file","dir","project"].includes(from)) ||
      (to === "dir" && from === "project");
  }
  function outputFields(block, seen = new Set()) {
    if (!block) return [];
    if (block.action === "call") {
      const sub = book.commands.find(c => c.id === block.command);
      if (!sub || seen.has(sub.id)) return [];
      seen.add(sub.id);
      return Object.entries(sub.outputs).flatMap(([name, key]) => {
        const [id, field] = key.split(".");
        const origin = sub.blocks.find(b => b.id === Number(id));
        const def = outputFields(origin, new Set(seen)).find(f => f.name === field);
        return def ? [{name,label:name,kind:def.kind}] : [];
      });
    }
    const defs = action(block)?.outputs || [];
    return defs.filter(f => block.fields.background?.value !== "true" || f.name === "pid");
  }
  function outputs(target, kind) {
    const available = target && predecessors(target);
    return scenario.blocks.filter(b => !available || available.has(b.id)).flatMap(b =>
      outputFields(b).filter(f => compatible(f.kind, kind))
        .map(f => [b.id+"."+f.name,"№"+b.id+" · "+f.label]));
  }
  function triggerFields() {
    edit("Название",scenario.name,s=>{
      scenario.name=s;
      commandPicker();
      blockLayer.querySelector('[data-block="'+scenario.root+'"] input').value=s;
    });
    edit("Фразы запуска",scenario.phrases.join("\n"),s=>scenario.phrases=lines(s),true,"По одной на строке");
    add("strong","Входные параметры");
    for (const f of scenario.inputs) {
      edit("Имя в фигурных скобках",f.name,s=>f.name=s,false,"NAME");
      edit("Подсказка",f.label,s=>f.label=s);
      select("Тип",f.kind,Object.entries(kinds),s=>{f.kind=s;properties();});
      select("Обязательный",String(!f.optional),[["true","Да"],["false","Нет"]],s=>f.optional=s==="false");
      if(f.kind==="choice") edit("Варианты",f.choices.join("\n"),s=>f.choices=lines(s),true);
      edit("По умолчанию",f.default,s=>f.default=s,f.kind==="list");
      button("Убрать параметр",()=>{scenario.inputs=scenario.inputs.filter(i=>i!==f);properties();});
    }
    button("Добавить параметр",()=>{scenario.inputs.push(inputDef("ARG"+(scenario.inputs.length+1),"Значение","text"));properties();});
    edit("Результаты · имя = номер.поле",Object.entries(scenario.outputs).map(([k,v])=>k+" = "+v).join("\n"),s=>{
      scenario.outputs=Object.fromEntries(lines(s).map(line=>line.split("=").map(t=>t.trim())).map(([k,v])=>[k,v||""]));
    },true,"folder = 2.path");
    if(outputs().length) add("small",outputs().map(([key,title])=>key+" · "+title).join("\n"));
  }
  function valueControl(f,value,set) {
    const title=f.label||f.name;
    if(f.kind==="bool") select(title,value,[["","Выберите"],["true","Да"],["false","Нет"]],set);
    else if(f.kind==="choice") select(title,value,[["","Выберите"],...f.choices.map(s=>[s,s])],set);
    else if (f.kind === "project") {
      select(title,value,[["","Выберите проект"],...Object.keys(book.projects).map(k=>[k,k])],set);
    } else {
      const control = edit(title, value, set, ["list","text"].includes(f.kind),
        f.kind==="list" ? "По одному на строке" : f.default||kinds[f.kind]);
      if (["file","path","dir"].includes(f.kind) && window.__TAURI__?.dialog?.open) {
        const pick = (label,directory) => button(label, async () => {
          try {
            const path = await window.__TAURI__.dialog.open({directory, multiple:false, title});
            if (path && control.isConnected) { control.value=path; set(path); }
          } catch (error) { showStatus(String(error),true); }
        });
        if(f.kind!=="dir")pick("Выбрать файл",false);
        if(f.kind!=="file")pick("Выбрать папку",true);
      }
    }
  }
  function clearInvalidConditions() {
    for (const block of scenario.blocks) {
      const field = block.fields.condition;
      if (block.action !== "branch" || field?.source !== "output") continue;
      if (!outputs(block, "bool").some(([key]) => key === field.value)) {
        delete block.fields.condition;
      }
    }
  }
  function bindCondition(block) {
    if (block.action !== "branch" || block.fields.condition) return;
    const incoming = scenario.connections.filter(edge => edge.to === block.id);
    if (incoming.length !== 1 || incoming[0].when) return;
    const previous = node(incoming[0].from);
    const checks = outputFields(previous).filter(field => field.kind === "bool");
    if (checks?.length === 1) {
      block.fields.condition = result(previous.id + "." + checks[0].name);
    }
  }
  function actionFields(b) {
    if(b.action==="unresolved") add("strong","Нужно настроить действие\n"+b.text);
    else if(b.text) add("small","Исходный шаг · "+b.text);
    select("Действие №"+b.id,b.action,[["","Выберите действие"],...catalog.map(a=>[a.id,a.title+(a.unavailable?" · недоступно":"")])],s=>{
      b.action=s;b.fields={};b.command="";
      clearInvalidConditions();
      bindCondition(b);
      for (const edge of scenario.connections.filter(e => e.from === b.id)) {
        edge.when = s === "branch" ? "yes" : "";
        bindCondition(node(edge.to));
      }
      renderGraph();
    });
    const a=action(b);
    if(!a)return;
    if (a.id === "branch") {
      add("small","Зелёная ветка означает «Да», оранжевая — «Нет», красный пунктир — ошибку.");
      if (b.fields.condition?.source === "literal" && b.fields.condition.value) {
        const fixed = b.fields.condition.value === "true" ? "Да" : "Нет";
        add("strong","Условие всегда даёт «" + fixed + "». Для проверки выберите «Результат блока».");
      }
    }
    if(a.id==="script")add("small","Укажите полный путь. Скрипт без права запуска выполнится через /bin/sh.");
    if(a.unavailable) add("small",a.unavailable);
    else if(a.requires) add("small","Требуется · "+a.requires);
    let params=a.fields;
    if(["call","repeat"].includes(a.id)) {
      select("Команда",b.command,[["","Выберите"],...book.commands.filter(c=>c!==scenario).map(c=>[c.id,c.name])],s=>{b.command=s;b.fields={};properties();});
      if(a.id==="call")params=book.commands.find(c=>c.id===b.command)?.inputs||[];
      else add("small","Выберите команду с одним текстовым параметром.");
    }
    for(const f of params) {
      const current=b.fields[f.name]||literal("");
      const set=value=>{b.fields[f.name]={source:current.source,value};if(f.name==="background" || a.id==="branch")properties();};
      const sources=[["literal","Значение"],["input","Параметр команды"],["output","Результат блока"]];
      if(["app","project","dir","path"].includes(f.kind)) sources.push(["catalog","Каталог"]);
      if(!["exe","background"].includes(f.name)||a.id==="call")
        select(f.label+(f.optional?" · необязательно":""),current.source,sources,s=>{b.fields[f.name]={source:s,value:""};properties();});
      const options={input:scenario.inputs.filter(i=>compatible(i.kind,f.kind)).map(i=>[i.name,i.name]),output:outputs(b,f.kind),catalog:f.kind==="app"?apps:Object.keys(book.projects).map(k=>[f.kind==="project"?k:book.projects[k],k])};
      if(current.source==="literal") valueControl(f,current.value,set);
      else if (current.source === "output" && !options.output.length) {
        add("small","Нет подходящих результатов. Соедините блок с предыдущим действием.");
      } else {
        if (current.source === "output" && current.value && !options.output.some(([k])=>k===current.value))
          add("small","Прежний результат недоступен. Выберите другой.");
        select(kinds[f.kind],current.value,[["","Выберите"],...options[current.source]],set);
      }
    }
    if(a.outputs.length)add("small",a.outputs.filter(f=>b.fields.background?.value!=="true"||f.name==="pid").map(f=>f.name+" · "+f.label).join("\n"));
  }
  const manual = new Map();
  function testFields() {
    const phrase=edit("Проверить фразу","",()=>{},false,"Введите фразу");
    button("Проверить фразу",async()=>{
      try {
        const hits=await invoke("test_phrase",{text:phrase.value,book});
        showStatus(hits.map(h=>[h.name,...Object.entries(h.values).map(([k,v])=>k+" = "+v)].join("\n")).join("\n")||"Совпадений нет.");
      }catch(e){showStatus(String(e),true);}
    });
    const values=manual.get(scenario.id)||{};
    manual.set(scenario.id,values);
    if (scenario.inputs.length) button("Подобрать параметры с ИИ",async()=>{
      try {
        const id=scenario.id;
        const suggested=await invoke("suggest_inputs",{id,text:phrase.value});
        manual.set(id,suggested);
        properties();
        showStatus("Проверьте значения перед запуском.");
      }catch(e){showStatus(String(e),true);}
    });
    add("strong","Запуск вручную");
    for(const f of scenario.inputs) valueControl(f,values[f.name],s=>{if(s)values[f.name]=s;else delete values[f.name];});
    add("small","Кнопка «Запустить» использует сохранённую версию. Недостающие значения можно указать во время запуска.");
  }
  function properties() {
    closeMenu();
    fields.replaceChildren();
    delete removeButton.dataset.confirm;
    removeButton.textContent="Удалить выбранное";
    removeButton.hidden=pane!=="edit"||!scenario;
    for(const tab of el("cmd-tabs").children)tab.setAttribute("aria-pressed",String(tab.dataset.pane===pane));
    if(!book)return;
    if(pane==="library"||!scenario)return library();
    if(pane==="test")return testFields();
    if(selectedWire) {
      const edge=scenario.connections.find(e=>e.from+":"+e.to===selectedWire);
      const start=node(edge.from);
      const options=start.action==="branch"?[["yes","Если да"],["no","Если нет"]]:[["","После успеха"]];
      if(edge.from!==scenario.root)options.push(["error","При ошибке"]);
      return select("Связь №"+edge.from+" → №"+edge.to,edge.when,options,s=>{edge.when=s;clearInvalidConditions();bindCondition(node(edge.to));renderWires();renderSelection();});
    }
    const b=node(selectedBlock);
    if(!b)return add("small","Выберите блок или связь на холсте.");
    removeButton.textContent=b.id===scenario.root?"Удалить команду":"Удалить выбранное";
    if(b.id===scenario.root)triggerFields();
    else {
      const key = breakpointKey(scenario.id, b.id);
      button(breakpoints.has(key) ? "Убрать точку останова" : "Поставить точку останова", () => {
        if (breakpoints.has(key)) breakpoints.delete(key);
        else breakpoints.set(key, {command: scenario.id, block: b.id});
        properties();
        paintExecution();
        if (debugging) void control("command_debug_control", {action: "breakpoints", breakpoints: [...breakpoints.values()]});
      });
      actionFields(b);
    }
  }
  for(const tab of el("cmd-tabs").children)tab.onclick=()=>{pane=tab.dataset.pane;properties();};
  saveButton.onclick=async()=>{
    saving=true;updateControls();blockLayer.inert=fields.inert=true;
    try {
      const base = JSON.parse(savedBook);
      const report = await invoke("save_commands_partial",{book, base});
      const errors = Object.values(report.errors);
      const selected = scenario?.id;
      const updated = errors.length ? mergeBook(base, book, report.book) : report.book;
      if (encode(updated) !== encode(book)) {
        for (const edit of [...undo, ...redo]) {
          edit.book = encode(mergeBook(book, JSON.parse(edit.book), updated));
        }
        book = updated;
        selectCommand(book.commands.find(c => c.id === selected) || book.commands[0]);
        current = snapshot();
      }
      savedBook = encode(report.book);
      flushDraft();
      showStatus(errors.length ? errors.join("\n") : "Команды сохранены.", !!errors.length);
    }
    catch(e){showStatus(String(e),true);}
    finally{saving=false;blockLayer.inert=fields.inert=false;updateControls();}
  };
  const resultsPanel = el("cmd-results");
  resultsPanel.ontoggle = async () => {
    if (!resultsPanel.open) return;
    const values = await invoke("command_results");
    resultsPanel.querySelector("pre").textContent = Object.entries(values).map(([key,v])=>{
      const [id,number,name]=key.split(".");
      const command=book.commands.find(c=>c.id===id);
      return (command?.name||"Система")+" · №"+number+" · "+name+"\n"+v;
    }).join("\n\n") || "Пока нет результатов.";
  };
  const breakpointKey = (command, block) => JSON.stringify([command, block]);
  const blockLabels = {
    running: "Выполняется", done: "Выполнено", error: "Ошибка", paused: "Пауза",
    cancelled: "Остановлено", skipped: "Пропущено",
  };
  function paintExecution() {
    const active = new Map(runtimeBlocks.filter(b => b.command === scenario?.id &&
      (!b.action || b.action === node(b.block)?.action)).map(b => [b.block, b]));
    for (const card of blockLayer.children) {
      const id = Number(card.dataset.block);
      const block = active.get(id);
      const state = block?.state || "";
      const text = block?.error || blockLabels[state] || "";
      card.dataset.execution = state;
      card.classList.toggle("has-breakpoint", breakpoints.has(breakpointKey(scenario.id, id)));
      let label = card.querySelector(".scenario-block__status");
      if (text && !label) {
        label = add("span", "", card);
        label.className = "scenario-block__status";
      }
      if (label) {
        label.hidden = !text;
        if (label.textContent !== text) label.textContent = text;
        label.title = text;
      }
    }
  }

  const pastRuns = el("cmd-past-runs");
  async function refreshHistory() {
    if (!pastRuns.open) return;
    const pre = pastRuns.querySelector("pre");
    try {
      const records = await invoke("command_history");
      const labels = {...blockLabels, interrupted: "Прервано при закрытии приложения"};
      pre.textContent = records.map(record => {
        const name = book.commands.find(c => c.id === record.command)?.name;
        const steps = record.blocks.map(block => [
          "№" + block.block, catalog.find(a => a.id === block.action)?.title,
          labels[block.status], block.error || "", block.outputs.map(key =>
            Object.hasOwn(block.results || {}, key) ? key + " = " + block.results[key] : key).join(", "),
        ].filter(Boolean).join(" · "));
        const end = record.finished === null ? "" : " · " + ((record.finished - record.started) / 1000) + " с";
        return [new Date(record.started).toLocaleString() + end, name, labels[record.status], record.error, ...steps]
          .filter(Boolean).join("\n");
      }).join("\n\n") || "Пока нет запусков.";
    } catch (error) {
      pre.textContent = String(error);
    }
  }
  pastRuns.ontoggle = refreshHistory;

  async function control(method, args) {
    try { await invoke(method, args); await journal(); }
    catch (error) { showStatus(String(error), true); }
  }
  async function journal() {
    if (polling) return;
    polling = true;
    try {
      const j = await invoke("command_log");
      const log = el("cmd-log");
      const content = [j.status,...j.lines].join("\n");
      if (content !== log.textContent) {
        log.textContent = content;
        resultsPanel.open = false;
        log.scrollTop = log.scrollHeight;
        if (!["Выполняется", "Ожидает ввода", "Пауза"].includes(j.status)) void refreshHistory();
      }
      runtimeBlocks = j.blocks || [];
      runtimeBusy = ["Выполняется", "Ожидает ввода", "Пауза"].includes(j.status);
      paintExecution();
      updateControls();
      el("cmd-stop").disabled = !runtimeBusy;
      debugging = j.debugging;
      el("cmd-debug-controls").hidden = !debugging;
      el("cmd-pause").disabled = j.status !== "Выполняется";
      el("cmd-step").disabled = el("cmd-continue").disabled = j.status !== "Пауза";
      el("cmd-question").hidden = !j.question;
      if (j.question !== el("cmd-prompt").textContent) {
        el("cmd-prompt").textContent = j.question;
        if (j.question && !section.hidden) {
          el("cmd-answer").focus();
          el("cmd-answer").scrollIntoView({block:"nearest"});
        }
      }
      const jobs = el("cmd-jobs");
      const tasks = runtimeBlocks.filter(b => ["running", "paused"].includes(b.state));
      const ids = JSON.stringify([j.processes, tasks.map(b => b.task)]);
      if (jobs.dataset.ids !== ids) {
        jobs.dataset.ids = ids;
        jobs.replaceChildren();
        for (const b of tasks) {
          const label = book.commands.find(c => c.id === b.command)?.name || b.command;
          add("button", "Остановить " + label + " · №" + b.block, jobs).onclick =
            () => control("stop_command_block", {task: b.task});
        }
        for (const pid of j.processes) {
          add("button", "Остановить процесс " + pid, jobs).onclick = () => control("stop_command", {pid});
        }
      }
    } catch (error) {
      showStatus(String(error), true);
    } finally { polling = false; }
  }
  async function run(method,args) {
    el("cmd-history").open=true;
    el("cmd-history").scrollIntoView({block:"nearest"});
    showStatus("Выполняется…");
    try{showStatus(await invoke(method,args));await journal();}
    catch(e){showStatus(String(e),true);}
  }
  el("cmd-question").onsubmit=e=>{
    e.preventDefault();
    const text=el("cmd-answer").value;el("cmd-answer").value="";
    run("command_answer",{text});
  };
  function launch(debug) {
    const saved = JSON.parse(savedBook);
    const savedCommand = saved.commands.find(c => c.id === scenario.id);
    // Compare the selected command and its callees, including a changed project mapping.
    const pending = [scenario.id];
    const seen = new Set();
    let changed = encode(book.projects) !== encode(saved.projects);
    while (!changed && pending.length) {
      const id = pending.pop();
      if (seen.has(id)) continue;
      seen.add(id);
      const command = book.commands.find(c => c.id === id);
      changed = !command || encode(command) !== encode(saved.commands.find(c => c.id === id));
      if (!changed) pending.push(...command.blocks.filter(b => ["call", "repeat"].includes(b.action)).map(b => b.command));
    }
    if (!savedCommand || changed) {
      showStatus("Сохраните изменения перед запуском.", true);
      status.scrollIntoView({block:"nearest"});
      return;
    }
    const args = {id: scenario.id, values: manual.get(scenario.id) || {}};
    if (debug) args.breakpoints = [...breakpoints.values()];
    run(debug ? "debug_command" : "run_command", args);
  }
  el("cmd-run").onclick = () => launch(false);
  el("cmd-debug").onclick = () => launch(true);
  el("cmd-stop").onclick = () => control("stop_command", {pid:null});
  for (const action of ["pause", "step", "continue"]) {
    el("cmd-" + action).onclick = () => control("command_debug_control", {action});
  }
  return {
    async open(){
      section.hidden=false;
      if(loading)return;
      loading=true;
      try{
        if(!loaded){
          updateControls();
          ({book,catalog,apps}=await invoke("command_data"));
          savedBook = encode(book);
          let recovered, recoveryError;
          try {
            const draft = JSON.parse(localStorage.getItem(draftKey));
            if (draft?.book?.version === book.version && Array.isArray(draft.book.commands) &&
                (draft.base === savedBook || window.confirm("Сохранённые команды изменились. Восстановить черновик?"))) {
              recovered = draft;
              current = {book: savedBook, id: book.commands[0]?.id};
              book = draft.base === savedBook ? draft.book : mergeBook(JSON.parse(draft.base), draft.book, book);
            } else if (draft) {
              deferredDraft = true;
            }
          } catch (error) {
            recoveryError = "Не удалось восстановить черновик. " + error;
          }
          selectCommand(book.commands.find(c => c.id === recovered?.id) || book.commands[0]);
          checkpoint();
          loaded = true;
          if (recoveryError) showStatus(recoveryError, true);
          else if (recovered) showStatus("Черновик восстановлен.");
        }
        await journal();
        clearInterval(poll);
        if(!section.hidden)poll=setInterval(journal,600);
      }catch(e){showStatus(String(e),true);}
      finally{loading=false;updateControls();}
    },
    confirmLeave,
    close(){flushDraft();closeMenu();section.hidden=true;clearInterval(poll);}
  };
}
