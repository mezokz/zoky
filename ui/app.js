const tauri = window.__TAURI__;
const core = tauri?.core;
const invoke = core ? core.invoke.bind(core) : null;
const dialogApi = tauri?.dialog;

const chat = document.getElementById("chat");
const setup = document.getElementById("setup");
const loading = document.getElementById("loading");
const errorState = document.getElementById("error-state");
const errorDetail = document.getElementById("error-detail");
const setupError = document.getElementById("setup-error");
const empty = document.getElementById("empty");

const llamaServerState = document.getElementById("llama-server-state");
const setupTitle = document.getElementById("setup-title");
const setupLead = document.getElementById("setup-lead");
const setupDetail = document.getElementById("setup-detail");
const setupInstallButton = document.getElementById("setup-install");
const setupCancelButton = document.getElementById("setup-cancel");
const loadingTitle = document.getElementById("loading-title");
const loadingDetail = document.getElementById("loading-detail");
const installCancelButton = document.getElementById("install-cancel");
const retryButton = document.getElementById("retry-llm");
const errorSettingsButton = document.getElementById("error-settings");

const composer = document.getElementById("composer");
const messageInput = document.getElementById("message");
const sendButton = document.getElementById("send");

const settingsDialog = document.getElementById("settings");
const settingsOpen = document.getElementById("settings-open");
const settingsForm = document.getElementById("settings-form");
const settingsCancel = document.getElementById("settings-cancel");
const settingsClose = document.getElementById("settings-close");
const settingsSave = document.getElementById("settings-save");
const formStatus = document.getElementById("form-status");
const settingsError = document.getElementById("settings-error");
const modelError = document.getElementById("model-error");
const modelErrorText = document.getElementById("model-error-text");
const bannerRetry = document.getElementById("banner-retry");
const modelPathInput = document.getElementById("model-path");
const modelBrowseButton = document.getElementById("model-browse");
const updateAppButton = document.getElementById("update-app");
const gpuLayersInput = document.getElementById("gpu-layers");
const contextSizeInput = document.getElementById("context-size");
const fileManagerInput = document.getElementById("file-manager");

const statusElement = document.getElementById("status");
const statusText = document.getElementById("status-text");
const statusRate = document.getElementById("status-rate");
const typingTemplate = document.getElementById("typing-template");
const actionsTemplate = document.getElementById("actions-template");

let statusKind = "not_configured";
let statusMessage = "Модель не установлена";
let statusDetail = "";
let setupDismissed = false;
let busy = false;
let statusPollTimer = null;
let typingIndicator = null;
let closeTimer = null;

const LIST_CLOSED = {
  height: "0px",
  opacity: 0,
  marginTop: "0px",
  paddingTop: "0px",
  paddingBottom: "0px",
  borderTopWidth: "0px",
  borderBottomWidth: "0px",
};

function listFrame(list) {
  const style = getComputedStyle(list);
  const frame = { height: `${list.getBoundingClientRect().height}px` };
  for (const key of Object.keys(LIST_CLOSED)) {
    if (key !== "height") {
      frame[key] = style[key];
    }
  }
  return frame;
}

// Плавное раскрытие и сворачивание, можно прервать повторным нажатием.
function toggleList(list, open) {
  if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
    list.hidden = !open;
    return;
  }
  const from = list.hidden ? LIST_CLOSED : listFrame(list);
  list.getAnimations().forEach((animation) => animation.cancel());
  list.hidden = false;
  const animation = list.animate([from, open ? listFrame(list) : LIST_CLOSED], {
    duration: open ? 420 : 320,
    easing: "cubic-bezier(0.22, 1, 0.36, 1)",
    fill: "forwards",
  });
  animation.onfinish = () => {
    list.hidden = !open;
    animation.cancel();
    if (open) {
      list.scrollIntoView({ block: "nearest", behavior: "smooth" });
    }
  };
}

function hasMessages() {
  return chat.querySelector(".message") !== null;
}

function updateChatState() {
  const messages = hasMessages();
  const needsModel = statusKind === "not_configured" || statusKind === "model_missing";
  const modelBusy = statusKind === "starting" || statusKind === "installing";
  const showSetup = needsModel && !messages && !setupDismissed;
  const showDismissed = needsModel && !messages && setupDismissed;
  const centered = !messages && statusKind !== "ready";

  chat.classList.toggle("chat--centered", centered);
  setup.hidden = !showSetup;
  loading.hidden = !(modelBusy && !messages);
  errorState.hidden = !(statusKind === "error" && !messages);
  empty.hidden = !((statusKind === "ready" || showDismissed) && !messages);
  modelError.hidden = !((statusKind === "error" || needsModel) && messages);
  modelErrorText.textContent = statusDetail
    ? `${statusMessage}: ${statusDetail}`
    : statusMessage;

  if (statusKind === "installing") {
    loadingTitle.textContent = "Установка модели";
    loadingDetail.textContent = statusDetail || "Скачиваю модель…";
  } else if (statusKind === "starting") {
    loadingTitle.textContent = "Запускаю модель";
    loadingDetail.textContent = "Это может занять немного времени.";
  }
  installCancelButton.hidden = statusKind !== "installing";

  if (showDismissed) {
    empty.querySelector(".empty__title").textContent = "Модель не настроена";
    empty.querySelector(".empty__hint").textContent =
      "Откройте настройки, чтобы выбрать файл модели.";
  } else if (statusKind === "ready") {
    empty.querySelector(".empty__title").textContent = "О чём поговорим?";
    empty.querySelector(".empty__hint").textContent =
      "Голосовой помощник на локальной модели";
  }
}

function updateSendButton() {
  sendButton.disabled = busy || messageInput.value.trim().length === 0;
}

function setBusy(value) {
  busy = value;
  messageInput.disabled = value;
  updateSendButton();
}

function applyStatus(status) {
  statusKind = status.kind;
  statusMessage = status.message;
  statusDetail = status.detail ?? "";
  statusElement.dataset.kind = status.kind;
  statusText.textContent = statusMessage;

  const rate = Number(status.tokens_per_second);
  if (Number.isFinite(rate)) {
    statusRate.hidden = false;
    statusRate.textContent = `${Math.round(rate)} ток/s`;
  } else {
    statusRate.hidden = true;
    statusRate.textContent = "";
  }
  errorDetail.textContent = statusDetail;

  if (statusKind === "model_missing") {
    setupTitle.textContent = "Файл модели не найден";
    setupLead.textContent =
      "Установите стандартную модель или отмените и выберите другой файл в настройках.";
    setupDetail.textContent = statusDetail;
    setupDetail.hidden = !statusDetail;
  } else if (statusKind === "not_configured") {
    setupTitle.textContent = "Модель не установлена";
    setupLead.textContent =
      "Установите стандартную модель или отмените и выберите свой файл в настройках.";
    setupDetail.textContent = statusDetail;
    setupDetail.hidden = !statusDetail;
  }
  if (statusKind === "ready") {
    setupDismissed = false;
  }

  updateSendButton();
  updateChatState();
  if (
    statusKind === "ready" &&
    !busy &&
    !settingsDialog.open &&
    document.activeElement === document.body
  ) {
    messageInput.focus();
  }
}

function scheduleStatusPoll() {
  if (statusPollTimer !== null) {
    return;
  }
  const delay = statusKind === "installing" ? 500 : 1000;
  statusPollTimer = window.setTimeout(async () => {
    statusPollTimer = null;
    await refreshStatus();
  }, delay);
}

async function refreshStatus() {
  try {
    const status = await invoke("llm_status");
    applyStatus(status);
    if (status.kind === "starting" || status.kind === "installing") {
      scheduleStatusPoll();
    }
  } catch (error) {
    applyStatus({
      kind: "error",
      message: "Модель не запустилась",
      detail: `Не удалось получить состояние модели: ${String(error)}`,
    });
  }
}

function renderSettingsError(message) {
  settingsError.hidden = !message;
  settingsError.textContent = message ?? "";
}

const HTML_ESCAPES = {
  "&": "&amp;",
  "<": "&lt;",
  ">": "&gt;",
  '"': "&quot;",
  "'": "&#39;",
};

function escapeHtml(text) {
  return String(text).replace(/[&<>"']/g, (char) => HTML_ESCAPES[char]);
}

function formatInline(html) {
  return html
    .replace(/`([^`]+)`/g, "<code>$1</code>")
    .replace(/\*\*([^*]+?)\*\*/g, "<strong>$1</strong>")
    .replace(/\*([^*]+?)\*/g, "<em>$1</em>");
}

function renderMarkdown(text) {
  const escaped = escapeHtml(text);
  const lines = escaped.split("\n");
  const parts = [];
  let paragraph = [];
  let list = null;

  function flushParagraph() {
    if (paragraph.length) {
      parts.push(`<p>${formatInline(paragraph.join("<br>"))}</p>`);
      paragraph = [];
    }
  }

  function flushList() {
    if (!list) {
      return;
    }
    parts.push(
      `<${list.type}>${list.items
        .map((item) => `<li>${formatInline(item)}</li>`)
        .join("")}</${list.type}>`
    );
    list = null;
  }

  for (let index = 0; index < lines.length; index += 1) {
    const line = lines[index];
    const trimmed = line.trim();
    if (trimmed === "") {
      flushParagraph();
      flushList();
      continue;
    }

    const heading = trimmed.match(/^(#{1,6})\s+(.*)$/);
    if (heading) {
      flushParagraph();
      flushList();
      const level = heading[1].length;
      parts.push(`<h${level}>${formatInline(heading[2])}</h${level}>`);
      continue;
    }

    if (trimmed.match(/^```(\w*)\s*$/)) {
      if (list || paragraph.length) {
        flushParagraph();
        flushList();
      }
      const codeLines = [];
      let close = index + 1;
      while (close < lines.length && !lines[close].trim().startsWith("```")) {
        codeLines.push(escapeHtml(lines[close]));
        close += 1;
      }
      parts.push(`<pre><code>${codeLines.join("\n")}</code></pre>`);
      index = close;
      continue;
    }

    let listType = null;
    let itemText = line;
    if (/^[*+-]\s/.test(trimmed)) {
      listType = "ul";
      itemText = trimmed.replace(/^[*+-]\s/, "");
    } else if (/^\d+\.\s/.test(trimmed)) {
      listType = "ol";
      itemText = trimmed.replace(/^\d+\.\s/, "");
    }

    if (listType) {
      if (!list || list.type !== listType) {
        flushList();
        list = { type: listType, items: [] };
      }
      list.items.push(itemText);
      continue;
    }

    flushList();
    paragraph.push(trimmed);
  }

  flushParagraph();
  flushList();

  return parts.join("");
}

function fillSettings(view) {
  const { settings } = view;
  modelPathInput.value = settings.local.model_path;
  gpuLayersInput.value = settings.local.gpu_layers;
  contextSizeInput.value = settings.local.context_size;
  fileManagerInput.value = settings.file_manager || "";
  renderSettingsError(view.settings_error);
}

async function loadSettings() {
  try {
    const view = await invoke("get_settings");
    fillSettings(view);
  } catch (error) {
    renderSettingsError(`Не удалось прочитать настройки: ${String(error)}`);
  }
}

async function openSettings() {
  if (settingsDialog.open || settingsDialog.classList.contains("is-closing")) {
    return;
  }
  formStatus.textContent = "";
  await loadSettings();
  if (!settingsDialog.open) {
    settingsDialog.showModal();
    settingsDialog.focus({ preventScroll: true });
  }
}

async function updateApp() {
  updateAppButton.disabled = true;
  try {
    formStatus.textContent = "Скачиваю обновление…";
    await invoke("update_from_github");
    formStatus.textContent = "Собираю и устанавливаю…";
    await invoke("install_binary");
    formStatus.textContent = "Готово: установлено в ~/.local/bin/zoky";
  } catch (error) {
    formStatus.textContent = String(error);
  } finally {
    updateAppButton.disabled = false;
  }
}

function closeSettings() {
  if (!settingsDialog.open || settingsDialog.classList.contains("is-closing")) {
    return;
  }
  if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
    settingsDialog.close();
    return;
  }
  settingsDialog.classList.add("is-closing");
  closeTimer = window.setTimeout(() => {
    closeTimer = null;
    settingsDialog.classList.remove("is-closing");
    if (settingsDialog.open) {
      settingsDialog.close();
    }
  }, 200);
}

function appendMessage(kind, text) {
  const article = document.createElement("article");
  article.className = `message message--${kind}`;

  const body = document.createElement("p");
  body.className = "message__text";
  if (kind === "assistant") {
    body.innerHTML = renderMarkdown(text);
  } else {
    body.textContent = text;
  }
  article.append(body);

  chat.append(article);
  updateChatState();
  chat.scrollTop = chat.scrollHeight;
}

function appendTyping() {
  if (typingIndicator) {
    return;
  }
  const fragment = typingTemplate.content.cloneNode(true);
  typingIndicator = fragment.querySelector(".message");
  chat.append(fragment);
  updateChatState();
  chat.scrollTop = chat.scrollHeight;
}

function removeTyping() {
  if (typingIndicator) {
    typingIndicator.remove();
    typingIndicator = null;
  }
}

const ACTION_META = {
  app: { label: "Запуск приложения", icon: "▶" },
  run_command: { label: "Запуск приложения", icon: "▶" },
  close_app: { label: "Закрытие приложения", icon: "■" },
  find_apps: { label: "Поиск приложения", icon: "⌕" },
  terminal: { label: "Терминал", icon: ">_" },
  open_path: { label: "Открыть путь", icon: "↗" },
  open_url: { label: "Открыть ссылку", icon: "↗" },
  list_apps: { label: "Приложения", icon: "☰" },
  search: { label: "Поиск в сети", icon: "⌕" },
  search_google: { label: "Google", icon: "⌕" },
  search_youtube: { label: "YouTube", icon: "⌕" },
  ask: { label: "Уточнение", icon: "?" },
  final: { label: "Ответ", icon: "✓" },
};

function actionMeta(action) {
  const type = action && typeof action === "object" ? String(action.type ?? "") : "";
  return ACTION_META[type] ?? { label: type || "Действие", icon: "•" };
}

function actionCategory(action) {
  return actionMeta(action).label;
}

function actionTitle(action) {
  if (action && typeof action === "object" && action.title) {
    return String(action.title);
  }
  return "";
}

function actionDetail(action) {
  if (!action || typeof action !== "object" || !action.detail) {
    return "";
  }
  let detail = String(action.detail);
  if (action.type === "terminal") {
    detail = detail
      .replace(/^stdout:\n/, "")
      .replace(/\nstderr:\n/g, "\n\nstderr:\n")
      .trim();
  }
  return detail;
}

function appendActionsSummary(actions) {
  const fragment = actionsTemplate.content.cloneNode(true);
  const section = fragment.querySelector(".actions-summary");
  const toggle = section.querySelector(".actions-summary__toggle");
  const count = section.querySelector(".actions-summary__count");
  const list = section.querySelector(".actions-summary__list");
  const templateItem = list.querySelector("[data-action-template]");

  count.textContent = String(actions.length);

  actions.forEach((action) => {
    const item = templateItem.cloneNode(true);
    item.removeAttribute("data-action-template");
    item.hidden = false;
    item.dataset.kind = action && action.type ? String(action.type) : "unknown";

    const icon = item.querySelector(".actions-summary__icon");
    const chip = item.querySelector(".actions-summary__chip");
    const status = item.querySelector(".actions-summary__status");
    const title = item.querySelector(".actions-summary__title");
    const detail = item.querySelector(".actions-summary__detail");
    const meta = actionMeta(action);

    icon.textContent = meta.icon;
    chip.textContent = meta.label;

    if (action && action.ok === false) {
      item.classList.add("is-error");
      status.textContent = "ошибка";
      status.hidden = false;
    } else if (action && action.needs_choice) {
      item.classList.add("needs-choice");
      status.textContent = "нужно уточнить";
      status.hidden = false;
    }

    const titleText = actionTitle(action) || actionDetail(action);
    title.textContent = titleText;
    if (action && (action.type === "terminal" || action.type === "run_command")) {
      title.classList.add("actions-summary__title--code");
    }

    const detailText = actionDetail(action);
    if (detailText && detailText !== titleText) {
      detail.textContent = detailText;
      detail.hidden = false;
    }

    list.append(item);
  });

  toggle.addEventListener("click", () => {
    const expanded = toggle.getAttribute("aria-expanded") === "true";
    toggle.setAttribute("aria-expanded", String(!expanded));
    toggleList(list, !expanded);
  });

  chat.append(section);
  updateChatState();
  chat.scrollTop = chat.scrollHeight;
}

async function sendMessage() {
  const text = messageInput.value.trim();
  if (!text || busy) {
    return;
  }

  messageInput.value = "";
  appendMessage("user", text);
  setBusy(true);
  appendTyping();

  try {
    const result = await invoke("send_message", { text });
    removeTyping();
    appendMessage("assistant", result.reply);
    if (Array.isArray(result.actions) && result.actions.length > 0) {
      appendActionsSummary(result.actions);
    }
    await refreshStatus();
  } catch (error) {
    removeTyping();
    appendMessage("error", `Ошибка: ${String(error)}`);
  } finally {
    setBusy(false);
    messageInput.focus();
  }
}

function toInteger(value) {
  const parsed = Number.parseInt(value, 10);
  return Number.isFinite(parsed) ? parsed : 0;
}

async function saveSettings(event) {
  event.preventDefault();

  settingsSave.disabled = true;
  formStatus.textContent = "Сохранение…";

  const settings = {
    file_manager: fileManagerInput.value.trim(),
    local: {
      model_path: modelPathInput.value.trim(),
      gpu_layers: toInteger(gpuLayersInput.value),
      context_size: toInteger(contextSizeInput.value),
    },
  };

  try {
    const view = await invoke("save_settings", { settings });
    fillSettings(view);
    setupDismissed = false;
    await refreshStatus();
    closeSettings();
  } catch (error) {
    formStatus.textContent = String(error);
  } finally {
    settingsSave.disabled = false;
  }
}

async function pickModelFile() {
  if (!dialogApi || typeof dialogApi.open !== "function") {
    throw new Error("Выбор файла недоступен. Укажите путь вручную в настройках.");
  }

  let defaultPath;
  if (invoke) {
    try {
      defaultPath = await invoke("default_models_dir");
    } catch {
      defaultPath = undefined;
    }
  }

  const selected = await dialogApi.open({
    title: "Модель .gguf",
    multiple: false,
    directory: false,
    defaultPath,
    filters: [{ name: "Модель GGUF", extensions: ["gguf"] }],
  });
  const path = Array.isArray(selected) ? selected[0] : selected;
  if (!path) {
    return null;
  }
  if (!path.toLowerCase().endsWith(".gguf")) {
    throw new Error("Выберите файл с расширением .gguf");
  }
  return path;
}

function showSetupError(message) {
  setupError.hidden = !message;
  setupError.textContent = message ?? "";
}

async function installDefaultModel() {
  showSetupError("");
  setupInstallButton.disabled = true;
  setupDismissed = false;

  try {
    await invoke("install_default_model");
    await refreshStatus();
  } catch (error) {
    showSetupError(String(error));
  } finally {
    setupInstallButton.disabled = false;
  }
}

function dismissSetup() {
  setupDismissed = true;
  updateChatState();
}

async function cancelModelInstall() {
  installCancelButton.disabled = true;
  try {
    await invoke("cancel_model_install");
    await refreshStatus();
  } catch (error) {
    showSetupError(String(error));
  } finally {
    installCancelButton.disabled = false;
  }
}

async function browseModel() {
  try {
    const path = await pickModelFile();
    if (path) {
      modelPathInput.value = path;
    }
  } catch (error) {
    formStatus.textContent = String(error);
  }
}

async function checkLlamaServer() {
  llamaServerState.textContent = "Проверяю llama-server…";

  try {
    const available = await invoke("check_llama_server");
    llamaServerState.textContent = available
      ? "llama-server найден"
      : "llama-server не найден — он будет установлен автоматически при запуске";
    llamaServerState.dataset.ok = String(available);
  } catch (error) {
    llamaServerState.textContent = `Не удалось проверить llama-server: ${String(error)}`;
    llamaServerState.dataset.ok = "false";
  }
}

async function retryLlm() {
  retryButton.disabled = true;
  bannerRetry.disabled = true;
  try {
    await invoke("restart_llm");
    await refreshStatus();
  } catch (error) {
    statusDetail = String(error);
    errorDetail.textContent = statusDetail;
    updateChatState();
  } finally {
    retryButton.disabled = false;
    bannerRetry.disabled = false;
  }
}

async function init() {
  if (!invoke) {
    statusText.textContent = "Интерфейс запущен вне приложения";
    setup.hidden = true;
    loading.hidden = true;
    errorState.hidden = true;
    empty.hidden = false;
    empty.querySelector(".empty__title").textContent =
      "Интерфейс запущен вне приложения";
    empty.querySelector(".empty__hint").textContent =
      "Запустите ZoKy командой cargo tauri dev";
    sendButton.disabled = true;
    settingsOpen.disabled = true;
    return;
  }

  settingsOpen.addEventListener("click", () => {
    void openSettings();
  });
  settingsCancel.addEventListener("click", closeSettings);
  settingsClose.addEventListener("click", closeSettings);
  settingsForm.addEventListener("submit", (event) => {
    void saveSettings(event);
  });
  settingsDialog.addEventListener("cancel", (event) => {
    event.preventDefault();
    closeSettings();
  });
  settingsDialog.addEventListener("click", (event) => {
    if (event.target === settingsDialog) {
      closeSettings();
    }
  });
  settingsDialog.addEventListener("close", () => {
    formStatus.textContent = "";
    settingsDialog.classList.remove("is-closing");
    if (closeTimer !== null) {
      window.clearTimeout(closeTimer);
      closeTimer = null;
    }
  });

  composer.addEventListener("submit", (event) => {
    event.preventDefault();
    void sendMessage();
  });
  messageInput.addEventListener("input", updateSendButton);

  setupInstallButton.addEventListener("click", () => {
    void installDefaultModel();
  });
  setupCancelButton.addEventListener("click", dismissSetup);
  installCancelButton.addEventListener("click", () => {
    void cancelModelInstall();
  });
  retryButton.addEventListener("click", () => {
    void retryLlm();
  });
  bannerRetry.addEventListener("click", () => {
    void retryLlm();
  });
  errorSettingsButton.addEventListener("click", () => {
    void openSettings();
  });
  modelBrowseButton.addEventListener("click", () => {
    void browseModel();
  });
  updateAppButton.addEventListener("click", () => {
    void updateApp();
  });

  updateChatState();
  void checkLlamaServer();
  await Promise.all([loadSettings(), refreshStatus()]);
}

void init();
