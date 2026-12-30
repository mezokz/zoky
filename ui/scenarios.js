function createScenarioEditor(invoke) {
  const section = document.getElementById("scenarios");
  const blockTools = [
    { type: "trigger", button: document.getElementById("scenario-add-trigger") },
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
    for (const { button } of blockTools) {
      button.disabled = unavailable;
      button.draggable = !button.disabled;
    }
    linkButton.disabled = unavailable || scenario.blocks.length < 2;
    removeButton.disabled = unavailable || (selectedBlock === null && selectedWire === null);
    saveButton.disabled = unavailable;
    linkButton.setAttribute("aria-pressed", String(linking));
    canvas.classList.toggle("is-linking", linking);
  }

  function renderSelection() {
    for (const card of blockLayer.children) {
      card.classList.toggle("is-selected", Number(card.dataset.block) === selectedBlock);
      card.querySelector("input").readOnly = linking;
    }
    for (const wire of wireLayer.children) {
      wire.classList.toggle("is-selected", wire.dataset.edge === selectedWire);
    }
    updateControls();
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
    for (const { from, to } of scenario.connections) {
      if (!blocks.has(from) || !blocks.has(to)) {
        continue;
      }
      const wire = document.createElementNS(svgNS, "g");
      wire.classList.add("scenario-wire");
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
    if (scenario.trigger_block_ids.includes(id)) {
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
    const outgoing = new Map();
    for (const edge of [...scenario.connections, { from: source, to: id }]) {
      if (!outgoing.has(edge.from)) {
        outgoing.set(edge.from, []);
      }
      outgoing.get(edge.from).push(edge.to);
    }
    const owners = new Map();
    for (const trigger of scenario.trigger_block_ids) {
      const remaining = [trigger];
      while (remaining.length) {
        const block = remaining.pop();
        if (owners.has(block)) {
          if (owners.get(block) !== trigger) {
            showStatus("Связь объединяет независимые группы.", true);
            return;
          }
          continue;
        }
        owners.set(block, trigger);
        remaining.push(...(outgoing.get(block) ?? []));
      }
    }
    scenario.connections.push({ from: source, to: id });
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
        showStatus("Сохраните изменения.");
      }
    });
  }

  function renderGraph() {
    blockLayer.replaceChildren();
    empty.hidden = scenario.blocks.length > 0;
    for (const block of scenario.blocks) {
      const card = document.createElement("div");
      const handle = document.createElement("button");
      const input = document.createElement("input");
      const trigger = scenario.trigger_block_ids.includes(block.id);
      const label = trigger ? "Блок запуска" : "Блок действия";
      card.className = trigger ? "scenario-block scenario-block--trigger" : "scenario-block";
      card.dataset.block = block.id;
      positionBlock(card, block);

      handle.className = "scenario-block__handle";
      handle.type = "button";
      handle.textContent = label;
      addHandleEvents(handle, card, block);

      input.className = "scenario-block__text";
      input.type = "text";
      input.value = block.text;
      input.placeholder = trigger ? "Игровой режим" : "Открой Discord";
      input.setAttribute("aria-label", label);
      input.addEventListener("focus", () => {
        if (!linking && !saving) {
          selectBlock(block.id);
        }
      });
      input.addEventListener("input", () => {
        block.text = input.value;
        renderWires();
        renderSelection();
        showStatus("Сохраните изменения.");
      });
      card.addEventListener("click", (event) => {
        if (linking && !saving && event.target !== handle) {
          selectBlock(block.id);
        }
      });
      card.append(handle, input);
      blockLayer.append(card);
    }
    renderWires();
    renderSelection();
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
    const block = { id, text: "", x, y };
    scenario.blocks.push(block);
    if (type === "trigger") {
      scenario.trigger_block_ids.push(id);
    }
    linking = false;
    source = null;
    selectedWire = null;
    selectedBlock = id;
    showStatus("Введите текст блока.");
    renderGraph();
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
    if (saving || (selectedBlock === null && selectedWire === null)) {
      return;
    }
    if (selectedBlock !== null) {
      scenario.blocks = scenario.blocks.filter((block) => block.id !== selectedBlock);
      scenario.connections = scenario.connections.filter(({ from, to }) => from !== selectedBlock && to !== selectedBlock);
      scenario.trigger_block_ids = scenario.trigger_block_ids.filter((id) => id !== selectedBlock);
      delete scenario.names[selectedBlock];
    } else {
      scenario.connections = scenario.connections.filter(({ from, to }) => `${from}:${to}` !== selectedWire);
    }
    selectedBlock = null;
    selectedWire = null;
    source = null;
    linking = false;
    showStatus("Сохраните изменения.");
    renderGraph();
  }

  removeButton.addEventListener("click", removeSelection);
  section.addEventListener("keydown", (event) => {
    if (event.key === "Delete" && !event.target.matches("input, select")) {
      removeSelection();
    }
  });

  saveButton.addEventListener("click", async () => {
    saving = true;
    updateControls();
    blockLayer.inert = true;
    showStatus("Сохраняю сценарий…");
    try {
      const saved = await invoke("save_scenario", { scenario });
      scenario = saved;
      renderGraph();
      showStatus("Сценарий сохранён.");
    } catch (error) {
      showStatus(String(error), true);
    } finally {
      saving = false;
      blockLayer.inert = false;
      updateControls();
    }
  });

  return {
    async open() {
      section.hidden = false;
      if (loaded || loading) {
        return;
      }
      loading = true;
      updateControls();
      try {
        scenario = await invoke("list_scenarios");
        loaded = true;
        renderGraph();
        const first = scenario.blocks.find((block) => scenario.trigger_block_ids.includes(block.id));
        if (first) {
          revealBlock(first);
        }
      } catch (error) {
        showStatus(String(error), true);
      } finally {
        loading = false;
        updateControls();
      }
    },
    close() {
      section.hidden = true;
    },
  };
}
