const tauri = window.__TAURI__;
const core = tauri?.core;
const invoke = core ? core.invoke.bind(core) : null;
const dialogApi = tauri?.dialog;
const eventApi = tauri?.event;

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
const browserInput = document.getElementById("browser");
const terminalInput = document.getElementById("terminal");
const microphoneInput = document.getElementById("microphone");
const micPicker = document.getElementById("mic-picker");
const micOptions = document.getElementById("mic-options");
let microphoneNames = [];
const sttModelPathInput = document.getElementById("stt-model-path");
const sttModelBrowseButton = document.getElementById("stt-model-browse");

const chatOpenButton = document.getElementById("chat-open");
const voiceOpenButton = document.getElementById("voice-open");
const scenariosOpenButton = document.getElementById("scenarios-open");
const scenariosSection = document.getElementById("scenarios");
const voiceSection = document.getElementById("voice");
const voiceStage = document.getElementById("voice-stage");
const voiceOrb = document.getElementById("voice-orb");
const voiceSetup = document.getElementById("voice-setup");
const voiceSetupTitle = document.getElementById("voice-setup-title");
const voiceSetupLead = document.getElementById("voice-setup-lead");
const voiceSetupError = document.getElementById("voice-setup-error");
const voiceInstallButton = document.getElementById("voice-install");
const voiceOpenSettingsButton = document.getElementById("voice-open-settings");
const voiceCancelInstallButton = document.getElementById("voice-cancel-install");
const voiceAnswer = document.getElementById("voice-answer");
const voiceReply = document.getElementById("voice-reply");
const voiceConfirm = document.getElementById("voice-confirm");
const voiceConfirmCommand = document.getElementById("voice-confirm-command");
const voiceConfirmRun = document.getElementById("voice-confirm-run");
const voiceConfirmCancel = document.getElementById("voice-confirm-cancel");
const voiceMicOffButton = document.getElementById("voice-mic-off");
const workspace = document.querySelector(".workspace");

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
let voiceOpen = false;
let voiceMuted = false;
let scenarioEditor;
let voiceLoopId = 0;
let voiceLoopRunning = false;
let voicePendingTerminal = false;
let voiceModelReady = false;
let voicePreflightId = 0;
let voiceInstallPollTimer = null;
let voiceRenderer = null;
let voiceLevelValue = 0;
let voiceLevelUnlisten = null;
let streamingBody = null;
let streamingActive = false;
let voiceCloseTimer = null;
let scenariosCloseTimer = null;
const WORKSPACE_EXIT_MS = 200;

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
  const showSetup = needsModel && !setupDismissed;
  const showDismissed = (needsModel && !messages && setupDismissed) || statusKind === "disabled";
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
    empty.querySelector(".empty__title").textContent = "Какую команду запустить?";
    empty.querySelector(".empty__hint").textContent =
      "Соберите свою команду в разделе «Команды». ИИ для запуска не нужен.";
  } else if (statusKind === "ready") {
    empty.querySelector(".empty__title").textContent = "О чём поговорим?";
    empty.querySelector(".empty__hint").textContent =
      "Голосовой помощник на локальной модели";
  }
}

const dictateButton = document.getElementById("dictate");
const dictationBar = document.getElementById("dictation");
const dictationWave = document.getElementById("dictation-wave");
const dictationStop = document.getElementById("dictation-stop");
const dictationStatus = document.getElementById("dictation-status");
let dictation = null;

function updateSendButton() {
  const empty = !messageInput.value.trim();
  const processing = Boolean(dictation?.processing);
  messageInput.inert = Boolean(dictation);
  dictateButton.inert = !empty || Boolean(dictation);
  dictateButton.disabled = busy || !invoke;
  dictationBar.inert = !dictation;
  dictationStatus.inert = !processing;
  dictationWave.inert = processing;
  dictationStop.inert = processing;
  sendButton.inert = dictation ? processing : empty;
  sendButton.disabled = busy || processing || (!dictation && empty);
}

function drawDictationLevel(level) {
  if (!dictation || dictation.processing) return;
  dictation.peak = Math.max(dictation.peak, level);
  if (++dictation.frames < 4) return;
  const bar = dictationWave.firstElementChild;
  bar.style.height = `${3 + 29 * dictation.peak}px`;
  bar.style.opacity = 0.45 + dictation.peak * 0.55;
  dictationWave.append(bar);
  dictation.frames = dictation.peak = 0;
}

async function startDictation() {
  if (busy || dictation || voiceOpen || messageInput.value.trim()) return;
  const session = { processing: false, send: false, frames: 0, peak: 0 };
  dictation = session;
  updateSendButton();
  const count = Math.ceil(dictationWave.clientWidth / 6) + 1;
  dictationWave.replaceChildren(...Array.from({ length: count }, () => document.createElement("i")));
  dictationStop.focus();
  try {
    const result = await invoke("voice_listen", { manual: true });
    if (dictation !== session || result.cancelled) return;
    const text = result.text?.trim();
    if (!text) {
      appendMessage("error", "Не удалось расслышать речь. Попробуйте ещё раз.");
      return;
    }
    messageInput.value = text;
  } catch (error) {
    if (dictation === session) appendMessage("error", String(error));
    return;
  } finally {
    if (dictation === session) {
      dictation = null;
      updateSendButton();
      messageInput.focus();
    }
  }
  if (session.send) await sendMessage(true);
}

async function finishDictation(send) {
  const session = dictation;
  if (!session || session.processing) return;
  session.processing = true;
  session.send = send;
  updateSendButton();
  try {
    await invoke("finish_dictation");
  } catch (error) {
    if (dictation !== session) return;
    session.processing = session.send = false;
    updateSendButton();
    appendMessage("error", String(error));
  }
}

function cancelDictation() {
  if (!dictation) return;
  dictation = null;
  updateSendButton();
  messageInput.focus();
  void invoke("stop_voice_recording").catch((error) => appendMessage("error", String(error)));
}

async function confirmDictatedActions(result) {
  let pending = result.actions?.find((action) => action.pending_confirmation);
  while (pending) {
    const approved = await dialogApi.ask(pending.title, {
      title: "Выполнить голосовую команду?",
      okLabel: "Выполнить",
      cancelLabel: "Отмена",
    });
    const next = await invoke(approved ? "confirm_voice_terminal" : "cancel_voice_terminal");
    if (next) appendAssistantResult(next);
    pending = next?.actions?.find((action) => action.pending_confirmation);
  }
}

function setBusy(value) {
  busy = value;
  messageInput.disabled = value;
  updateSendButton();
}

function applyStatus(status) {
  const previousKind = statusKind;
  statusKind = status.kind;
  statusMessage = status.message;
  statusDetail = status.detail ?? "";
  statusElement.dataset.kind = status.kind;
  statusText.textContent = statusMessage;

  const rate = status.tokens_per_second;
  if (Number.isFinite(rate)) {
    statusRate.hidden = false;
    statusRate.textContent = `${Math.round(rate)} ток/с`;
  } else {
    statusRate.hidden = true;
    statusRate.textContent = "— ток/с";
  }
  errorDetail.textContent = statusDetail;

  if (statusKind === "model_missing") {
    setupTitle.textContent = "Файл модели не найден";
    setupLead.textContent =
      "Команды доступны без ИИ. Для чата выберите другой файл в настройках.";
    setupDetail.textContent = statusDetail;
    setupDetail.hidden = !statusDetail;
  } else if (statusKind === "not_configured") {
    setupTitle.textContent = "Соберите первую команду";
    setupLead.textContent =
      "Команды уже работают без ИИ. Для свободного чата установите модель или выберите файл в настройках.";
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
    previousKind !== "ready" &&
    !busy &&
    !voiceOpen &&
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
    if (["starting", "installing", "ready"].includes(status.kind)) {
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
  document.getElementById("llm-disabled").checked = !!settings.local.disabled;
  document.getElementById("llm-thinking").checked = !!settings.local.thinking;
  modelPathInput.value = settings.local.model_path;
  gpuLayersInput.value = settings.local.gpu_layers;
  contextSizeInput.value = settings.local.context_size;
  fileManagerInput.value = settings.file_manager || "";
  browserInput.value = settings.browser || "";
  terminalInput.value = settings.terminal || "";
  selectMicrophone(settings.microphone || "");
  sttModelPathInput.value = settings.stt_model_path || "";
  renderSettingsError(view.settings_error);
}

async function loadMicrophones() {
  let microphones = [];
  try {
    const list = await invoke("list_microphones");
    if (Array.isArray(list)) {
      microphones = list.filter((name) => typeof name === "string" && name);
    }
  } catch (error) {
    console.warn("failed to list microphones", error);
  }
  microphoneNames = microphones;
}

function selectMicrophone(name) {
  microphoneInput.value = name;
  microphoneInput.textContent = name || "Системный";
  microphoneInput.title = microphoneInput.textContent;
}

function closeMicOptions() {
  micOptions.inert = true;
  microphoneInput.setAttribute("aria-expanded", "false");
}

function positionMicOptions() {
  if (micOptions.inert) return;
  const bounds = micPicker.closest(".settings__scroll").getBoundingClientRect();
  const field = microphoneInput.getBoundingClientRect();
  const above = field.top - bounds.top - 12;
  const below = bounds.bottom - field.bottom - 12;
  const upward = below < Math.min(200, micOptions.scrollHeight) && above > below;
  micOptions.classList.toggle("opens-up", upward);
  micOptions.style.maxHeight = `${Math.max(0, Math.min(200, upward ? above : below))}px`;
}

function openMicOptions() {
  const current = microphoneInput.value;
  const names = new Set(["", ...microphoneNames, current]);
  micOptions.replaceChildren();
  for (const name of names) {
    const option = document.createElement("button");
    option.type = "button";
    option.tabIndex = -1;
    option.setAttribute("role", "option");
    option.setAttribute("aria-selected", String(name === current));
    option.textContent = name || "Системный";
    option.addEventListener("click", () => {
      selectMicrophone(name);
      closeMicOptions();
      microphoneInput.focus();
    });
    micOptions.append(option);
  }
  micOptions.inert = false;
  microphoneInput.setAttribute("aria-expanded", "true");
  positionMicOptions();
  const selected = micOptions.querySelector('[aria-selected="true"]');
  selected.focus({ preventScroll: true });
  micOptions.scrollTop = selected.offsetTop - (micOptions.clientHeight - selected.offsetHeight) / 2;
}

function setupMicPicker() {
  window.addEventListener("resize", positionMicOptions);
  micPicker.closest(".settings__scroll").addEventListener("scroll", positionMicOptions);
  microphoneInput.addEventListener("click", () => {
    if (micOptions.inert) openMicOptions();
    else closeMicOptions();
  });
  micPicker.addEventListener("keydown", (event) => {
    const key = event.key;
    if (key === "Escape" && !micOptions.inert) {
      event.preventDefault();
      closeMicOptions();
      microphoneInput.focus();
    } else if (key === "ArrowDown" || key === "ArrowUp") {
      event.preventDefault();
      if (micOptions.inert) return openMicOptions();
      const next = key === "ArrowDown" ? event.target.nextElementSibling : event.target.previousElementSibling;
      if (next?.parentElement === micOptions) next.focus();
    } else if (!micOptions.inert && (key === "Home" || key === "End")) {
      event.preventDefault();
      (key === "Home" ? micOptions.firstElementChild : micOptions.lastElementChild).focus();
    }
  });
  settingsDialog.addEventListener("click", (event) => {
    if (!micPicker.contains(event.target)) closeMicOptions();
  });
  settingsDialog.addEventListener("focusin", (event) => {
    if (!micPicker.contains(event.target)) closeMicOptions();
  });
  settingsDialog.addEventListener("close", closeMicOptions);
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
  cancelDictation();
  if (settingsDialog.open || settingsDialog.classList.contains("is-closing")) {
    return;
  }
  formStatus.textContent = "";
  await loadMicrophones();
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
  return body;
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
  browser_tabs: { label: "Новые вкладки", icon: "↗" },
  scenario: { label: "Команда", icon: "↳" },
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

function appendAssistantResult(result) {
  appendMessage("assistant", result.reply);
  if (Array.isArray(result.actions) && result.actions.length > 0) {
    appendActionsSummary(result.actions);
  }
}

async function requestAssistant(text, voice) {
  appendMessage("user", text);
  appendTyping();
  streamingBody = null;
  streamingActive = true;
  try {
    const result = await invoke("send_message", { text, voice });
    removeTyping();
    streamingActive = false;
    if (streamingBody) {
      streamingBody.innerHTML = renderMarkdown(result.reply);
      streamingBody = null;
      if (Array.isArray(result.actions) && result.actions.length > 0) {
        appendActionsSummary(result.actions);
      }
    } else {
      appendAssistantResult(result);
    }
    await refreshStatus();
    return result;
  } catch (error) {
    removeTyping();
    streamingActive = false;
    streamingBody = null;
    appendMessage("error", `Ошибка: ${String(error)}`);
    throw error;
  }
}

async function sendMessage(dictated = false) {
  const text = messageInput.value.trim();
  if (!text || busy) {
    return;
  }

  messageInput.value = "";
  setBusy(true);

  try {
    const result = await requestAssistant(text, dictated);
    if (dictated) {
      await confirmDictatedActions(result).catch((error) => appendMessage("error", String(error)));
    }
  } catch {
    // Ошибка уже показана в чате.
  } finally {
    setBusy(false);
    if (voiceOpen) {
      startVoiceLoop();
    } else if (!workspace.classList.contains("workspace--scenarios")) {
      messageInput.focus();
    }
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
    browser: browserInput.value.trim(),
    terminal: terminalInput.value.trim(),
    microphone: microphoneInput.value,
    stt_model_path: sttModelPathInput.value.trim(),
    local: {
      disabled: document.getElementById("llm-disabled").checked,
      thinking: document.getElementById("llm-thinking").checked,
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
    if (voiceOpen) {
      await resetVoiceAfterSettings();
    }
    closeSettings();
  } catch (error) {
    formStatus.textContent = String(error);
  } finally {
    settingsSave.disabled = false;
  }
}

async function pickModelFile(title = "Модель .gguf") {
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
    title,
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

async function browseSttModel() {
  try {
    const path = await pickModelFile("Модель STT .gguf");
    if (path) {
      sttModelPathInput.value = path;
    }
  } catch (error) {
    formStatus.textContent = String(error);
  }
}

function formatBytes(bytes) {
  if (!Number.isFinite(bytes)) {
    return "";
  }
  const KB = 1024;
  const MB = KB * 1024;
  const GB = MB * 1024;
  if (bytes >= GB) {
    return `${(bytes / GB).toFixed(1)} ГБ`;
  }
  if (bytes >= MB) {
    return `${Math.round(bytes / MB)} МБ`;
  }
  if (bytes >= KB) {
    return `${Math.round(bytes / KB)} КБ`;
  }
  return `${Math.round(bytes)} Б`;
}

function readCssColor(variable, fallback) {
  const probe = document.createElement("span");
  probe.style.color = `var(${variable})`;
  probe.style.display = "none";
  document.body.append(probe);
  const value = getComputedStyle(probe).color;
  probe.remove();
  const match = value.match(/rgba?\(\s*([\d.]+)[,\s]+([\d.]+)[,\s]+([\d.]+)/i);
  if (!match) {
    return fallback;
  }
  return [Number(match[1]) / 255, Number(match[2]) / 255, Number(match[3]) / 255];
}

const VOICE_ORB_VERTEX = `
attribute vec2 a_position;
void main() {
  gl_Position = vec4(a_position, 0.0, 1.0);
}
`;

const VOICE_ORB_FRAGMENT = `
precision highp float;
uniform vec2 u_res;
uniform float u_time;
uniform float u_level;
uniform vec3 u_dark;
uniform vec3 u_light;

float hash(vec2 p) {
  return fract(sin(dot(p, vec2(127.1, 311.7))) * 43758.5453123);
}

float noise(vec2 p) {
  vec2 i = floor(p);
  vec2 f = fract(p);
  f = f * f * (3.0 - 2.0 * f);
  float a = hash(i);
  float b = hash(i + vec2(1.0, 0.0));
  float c = hash(i + vec2(0.0, 1.0));
  float d = hash(i + vec2(1.0, 1.0));
  return mix(mix(a, b, f.x), mix(c, d, f.x), f.y);
}

float fbm(vec2 p) {
  float value = 0.0;
  float amplitude = 0.5;
  mat2 rotate = mat2(1.6, 1.2, -1.2, 1.6);
  for (int index = 0; index < 4; index += 1) {
    value += amplitude * noise(p);
    p = rotate * p;
    amplitude *= 0.5;
  }
  return value;
}

void main() {
  vec2 point = (gl_FragCoord.xy - 0.5 * u_res) / min(u_res.x, u_res.y);
  float radius = 0.4 + 0.035 * u_level + 0.008 * sin(u_time * 0.7);
  float distanceToCenter = length(point);
  float mask = smoothstep(radius + 0.006, radius - 0.006, distanceToCenter);
  if (mask <= 0.0) {
    gl_FragColor = vec4(0.0);
    return;
  }
  vec2 uv = point / radius;
  float z = sqrt(max(0.0, 1.0 - dot(uv, uv)));
  vec3 normal = vec3(uv, z);
  float diffuse = max(dot(normal, normalize(vec3(-0.55, 0.6, 0.65))), 0.0);
  float time = u_time * 0.18;
  vec2 flow = point * 3.4 + vec2(
    u_level * 0.5 * sin(u_time * 0.9),
    u_level * 0.35 * cos(u_time * 0.8)
  );
  vec2 warp = vec2(
    fbm(flow + vec2(0.0, time)),
    fbm(flow + vec2(4.7, -time * 0.8))
  );
  float cloud = fbm(flow + 2.2 * warp + vec2(time * 0.5, 0.0));
  float smoke = smoothstep(0.38, 0.78, cloud);
  float fine = smoothstep(0.55, 0.95, fbm(flow * 1.7 - 2.0 * warp + vec2(-time, 0.3)));
  float body = 0.15 + diffuse * 0.35 + smoke * 0.5 + fine * 0.15;
  body *= 0.75 + 0.25 * z;
  body += pow(1.0 - z, 3.0) * 0.18;
  vec3 color = mix(u_dark, u_light, clamp(body, 0.0, 1.0));
  color *= 0.85 + 0.15 * smoothstep(0.0, 0.35, z);
  gl_FragColor = vec4(color, mask);
}
`;

function createVoiceRenderer(canvas, orb) {
  const noopRenderer = {
    start() {},
    stop() {},
  };
  const gl = canvas.getContext("webgl", {
    alpha: true,
    antialias: true,
    premultipliedAlpha: false,
  });
  if (!gl) {
    orb.classList.add("voice__orb--fallback");
    return noopRenderer;
  }

  function compile(type, source) {
    const shader = gl.createShader(type);
    if (!shader) {
      return null;
    }
    gl.shaderSource(shader, source);
    gl.compileShader(shader);
    if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
      gl.deleteShader(shader);
      return null;
    }
    return shader;
  }

  const vertexShader = compile(gl.VERTEX_SHADER, VOICE_ORB_VERTEX);
  const fragmentShader = compile(gl.FRAGMENT_SHADER, VOICE_ORB_FRAGMENT);
  const program = gl.createProgram();
  if (!vertexShader || !fragmentShader || !program) {
    orb.classList.add("voice__orb--fallback");
    return noopRenderer;
  }
  gl.attachShader(program, vertexShader);
  gl.attachShader(program, fragmentShader);
  gl.linkProgram(program);
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
    orb.classList.add("voice__orb--fallback");
    return noopRenderer;
  }
  gl.useProgram(program);

  const buffer = gl.createBuffer();
  gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
  gl.bufferData(
    gl.ARRAY_BUFFER,
    new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]),
    gl.STATIC_DRAW
  );
  const position = gl.getAttribLocation(program, "a_position");
  gl.enableVertexAttribArray(position);
  gl.vertexAttribPointer(position, 2, gl.FLOAT, false, 0, 0);
  gl.disable(gl.DEPTH_TEST);
  gl.enable(gl.BLEND);
  gl.blendFunc(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA);

  const uniforms = {
    resolution: gl.getUniformLocation(program, "u_res"),
    time: gl.getUniformLocation(program, "u_time"),
    level: gl.getUniformLocation(program, "u_level"),
    dark: gl.getUniformLocation(program, "u_dark"),
    light: gl.getUniformLocation(program, "u_light"),
  };
  const dark = readCssColor("--color-background", [0.125, 0.125, 0.125]);
  const light = readCssColor("--color-text", [0.9, 0.9, 0.9]);

  let frameId = null;
  let lastFrame = 0;
  let level = 0;
  let width = 0;
  let height = 0;

  function resize() {
    const scale = Math.min(window.devicePixelRatio || 1, 2);
    const nextWidth = Math.max(1, Math.round(orb.clientWidth * scale));
    const nextHeight = Math.max(1, Math.round(orb.clientHeight * scale));
    if (nextWidth === width && nextHeight === height) {
      return;
    }
    width = nextWidth;
    height = nextHeight;
    canvas.width = width;
    canvas.height = height;
    gl.viewport(0, 0, width, height);
  }

  function draw(now) {
    frameId = requestAnimationFrame(draw);
    if (!voiceOpen || !voiceModelReady || document.hidden) {
      return;
    }
    if (now - lastFrame < 1000 / 30) {
      return;
    }
    lastFrame = now;
    level += (voiceLevelValue - level) * 0.14;
    resize();
    gl.clearColor(0, 0, 0, 0);
    gl.clear(gl.COLOR_BUFFER_BIT);
    gl.useProgram(program);
    gl.uniform2f(uniforms.resolution, width, height);
    gl.uniform1f(uniforms.time, now / 1000);
    gl.uniform1f(uniforms.level, level);
    gl.uniform3f(uniforms.dark, dark[0], dark[1], dark[2]);
    gl.uniform3f(uniforms.light, light[0], light[1], light[2]);
    gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
  }

  function start() {
    if (frameId !== null) {
      return;
    }
    lastFrame = -1000;
    draw(performance.now());
  }

  function stop() {
    if (frameId !== null) {
      cancelAnimationFrame(frameId);
      frameId = null;
    }
  }

  const observer =
    typeof ResizeObserver === "function" ? new ResizeObserver(resize) : null;
  if (observer) {
    observer.observe(orb);
  }
  window.addEventListener("resize", resize);
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) {
      stop();
    } else if (voiceOpen && voiceModelReady) {
      start();
    }
  });

  return { start, stop };
}

function ensureVoiceRenderer() {
  if (!voiceRenderer) {
    const canvas = document.getElementById("voice-canvas");
    voiceRenderer = createVoiceRenderer(canvas, voiceOrb);
  }
  return voiceRenderer;
}

function startOrb() {
  if (!voiceModelReady) {
    return;
  }
  ensureVoiceRenderer().start();
}

function stopOrb() {
  if (voiceRenderer) {
    voiceRenderer.stop();
  }
}

async function listenVoiceLevel() {
  if (
    !eventApi ||
    typeof eventApi.listen !== "function" ||
    voiceLevelUnlisten
  ) {
    return;
  }
  try {
    voiceLevelUnlisten = await eventApi.listen("voice-level", (event) => {
      const value = Number(event.payload);
      if (Number.isFinite(value)) drawDictationLevel(Math.min(1, Math.max(0, value)));
      if (!voiceMuted && Number.isFinite(value)) {
        voiceLevelValue = Math.min(1, Math.max(0, value));
      }
    });
  } catch (error) {
    console.warn("failed to listen voice level", error);
  }
}

async function listenAssistantStream() {
  if (!eventApi || typeof eventApi.listen !== "function") {
    return;
  }
  try {
    await eventApi.listen("assistant-stream", (event) => {
      if (!streamingActive) {
        return;
      }
      const text = String(event.payload ?? "");
      if (voiceOpen) {
        voiceReply.textContent = text;
      }
      if (!streamingBody) {
        if (!text) {
          return;
        }
        removeTyping();
        streamingBody = appendMessage("assistant", text);
        return;
      }
      streamingBody.innerHTML = renderMarkdown(text);
      chat.scrollTop = chat.scrollHeight;
    });
    await eventApi.listen("voice-thinking", () => {
      if (dictation) {
        dictation.processing = true;
        updateSendButton();
      }
      if (voiceOpen) {
        voiceReply.textContent = "Думаю…";
      }
    });
  } catch (error) {
    console.warn("failed to listen assistant stream", error);
  }
}

function showVoiceSetupError(message) {
  voiceSetupError.hidden = !message;
  voiceSetupError.textContent = message ?? "";
}

function clearVoiceInstallPoll() {
  if (voiceInstallPollTimer !== null) {
    window.clearTimeout(voiceInstallPollTimer);
    voiceInstallPollTimer = null;
  }
}

function scheduleVoiceInstallPoll() {
  if (voiceInstallPollTimer !== null) {
    return;
  }
  voiceInstallPollTimer = window.setTimeout(() => {
    voiceInstallPollTimer = null;
    void refreshVoicePreflight();
  }, 500);
}

function voiceProgressText(status) {
  const downloaded = Number(status.downloaded) || 0;
  const total = Number(status.total);
  if (Number.isFinite(total) && total > 0) {
    const percent = Math.min(100, Math.round((downloaded / total) * 100));
    return `Скачиваю STT-модель: ${formatBytes(downloaded)} из ${formatBytes(total)} (${percent}%)`;
  }
  if (downloaded > 0) {
    return `Скачано ${formatBytes(downloaded)}`;
  }
  return "Подготовка загрузки…";
}

function showVoiceConfirm(action) {
  if (!action) {
    voiceConfirm.hidden = true;
    voiceConfirmCommand.textContent = "";
    return;
  }
  voiceConfirmCommand.textContent = String(action.title ?? "");
  voiceConfirm.hidden = false;
}

function applyVoiceModelStatus(status) {
  const installed = Boolean(status && status.installed);
  const installing = Boolean(status && status.installing);
  const error = status && status.error ? String(status.error) : "";
  clearVoiceInstallPoll();

  if (installed) {
    voiceModelReady = true;
    voiceSetup.hidden = true;
    voiceStage.hidden = false;
    voiceAnswer.hidden = false;
    showVoiceSetupError("");
    startOrb();
    if (!voiceLoopRunning && !voicePendingTerminal) {
      startVoiceLoop();
    }
    return;
  }

  const wasReady = voiceModelReady;
  voiceModelReady = false;
  if (wasReady || voiceLoopRunning || voicePendingTerminal) {
    voicePendingTerminal = false;
    showVoiceConfirm(null);
    void stopVoiceListening();
  }
  stopOrb();
  voiceStage.hidden = true;
  voiceAnswer.hidden = true;
  voiceSetup.hidden = false;
  voiceInstallButton.hidden = installing;
  voiceInstallButton.disabled = false;
  voiceCancelInstallButton.hidden = !installing;
  voiceCancelInstallButton.disabled = false;

  if (installing) {
    voiceSetupTitle.textContent = "Установка STT-модели";
    voiceSetupLead.textContent = voiceProgressText(status);
    showVoiceSetupError("");
    scheduleVoiceInstallPoll();
  } else {
    voiceSetupTitle.textContent = "STT-модель не установлена";
    voiceSetupLead.textContent =
      "Скачайте стандартную модель или укажите файл в настройках.";
    showVoiceSetupError(error);
  }
}

async function refreshVoicePreflight() {
  if (!voiceOpen) {
    return;
  }
  const id = ++voicePreflightId;
  let status;
  try {
    status = await invoke("stt_model_status");
  } catch (error) {
    if (voiceOpen && id === voicePreflightId) {
      applyVoiceModelStatus({
        installed: false,
        installing: false,
        error: String(error),
      });
    }
    return;
  }
  if (!voiceOpen || id !== voicePreflightId) {
    return;
  }
  applyVoiceModelStatus(status);
}

async function stopVoiceListening() {
  voiceLoopId += 1;
  voiceLoopRunning = false;
  if (invoke) {
    try {
      await invoke("voice_cancel");
    } catch {
      // Отмена записи не должна ломать переключение экрана.
    }
  }
}

async function resetVoiceAfterSettings() {
  if (!voiceOpen) {
    return;
  }
  voicePendingTerminal = false;
  showVoiceConfirm(null);
  clearVoiceInstallPoll();
  await stopVoiceListening();
  await refreshVoicePreflight();
}

function setVoiceMuted(muted) {
  voiceMuted = muted;
  voiceMicOffButton.classList.toggle("is-muted", muted);
  voiceMicOffButton.title = muted ? "Включить микрофон" : "Выключить микрофон";
  voiceMicOffButton.setAttribute("aria-label", voiceMicOffButton.title);
}

async function toggleVoiceMic() {
  if (!voiceOpen) return;
  setVoiceMuted(!voiceMuted);
  if (!voiceMuted) {
    startVoiceLoop();
    return;
  }
  voiceLevelValue = 0;
  const id = ++voiceLoopId;
  voiceLoopRunning = false;
  try {
    await invoke("stop_voice_recording");
  } catch (error) {
    if (voiceOpen && id === voiceLoopId) {
      setVoiceMuted(false);
      voiceReply.textContent = `Не удалось выключить микрофон: ${String(error)}`;
      startVoiceLoop();
    }
  }
}

function startVoiceLoop() {
  if (
    voiceMuted ||
    !voiceOpen ||
    busy ||
    !voiceModelReady ||
    voicePendingTerminal ||
    voiceLoopRunning ||
    settingsDialog.open
  ) {
    return;
  }
  const id = ++voiceLoopId;
  voiceLoopRunning = true;
  void (async () => {
    try {
      while (
        voiceOpen &&
        voiceModelReady &&
        !voicePendingTerminal &&
        id === voiceLoopId
      ) {
        let result;
        try {
          result = await invoke("voice_listen", { manual: false });
        } catch (error) {
          if (id === voiceLoopId && voiceOpen) {
            voiceReply.textContent = `Ошибка: ${String(error)}`;
          }
          break;
        }
        if (id !== voiceLoopId || !voiceOpen) {
          break;
        }
        if (result.cancelled) {
          break;
        }
        const text = String(result.text ?? "").trim();
        if (!text) {
          continue;
        }
        let response;
        try {
          response = await submitVoiceMessage(text);
        } catch {
          break;
        }
        if (id !== voiceLoopId || !voiceOpen) {
          break;
        }
        if (response.pendingConfirmation) {
          voicePendingTerminal = true;
          break;
        }
      }
    } finally {
      if (id === voiceLoopId) {
        voiceLoopRunning = false;
      }
    }
  })();
}

async function submitVoiceMessage(text) {
  setBusy(true);
  try {
    const result = await requestAssistant(text, true);
    if (voiceOpen) {
      return showVoiceResult(result);
    }
    return { pendingConfirmation: false };
  } catch (error) {
    if (voiceOpen) {
      voiceReply.textContent = `Ошибка: ${String(error)}`;
    }
    throw error;
  } finally {
    setBusy(false);
    startVoiceLoop();
  }
}

function showVoiceResult(result) {
  voiceReply.textContent = result.reply;
  const pending = result.actions?.find((action) => action?.pending_confirmation);
  voicePendingTerminal = Boolean(pending);
  showVoiceConfirm(pending);
  return { pendingConfirmation: voicePendingTerminal };
}

async function confirmVoiceTerminal() {
  if (!voicePendingTerminal || busy) {
    return;
  }
  setBusy(true);
  voiceConfirmRun.disabled = true;
  voiceConfirmCancel.disabled = true;
  appendTyping();
  try {
    const result = await invoke("confirm_voice_terminal");
    removeTyping();
    if (voiceOpen) {
      showVoiceResult(result);
    }
    appendAssistantResult(result);
  } catch (error) {
    removeTyping();
    appendMessage("error", `Ошибка: ${String(error)}`);
    if (voiceOpen) {
      voiceReply.textContent = `Ошибка: ${String(error)}`;
    }
    voicePendingTerminal = false;
    showVoiceConfirm(null);
  } finally {
    setBusy(false);
    voiceConfirmRun.disabled = false;
    voiceConfirmCancel.disabled = false;
    startVoiceLoop();
  }
}

async function cancelVoiceTerminal() {
  if (!voicePendingTerminal || busy) {
    return;
  }
  setBusy(true);
  voiceConfirmRun.disabled = true;
  voiceConfirmCancel.disabled = true;
  try {
    const result = await invoke("cancel_voice_terminal");
    if (result) {
      appendAssistantResult(result);
      if (voiceOpen) {
        voiceReply.textContent = result.reply;
      }
    }
  } catch {
    // Команда уже могла быть снята.
  } finally {
    setBusy(false);
    voicePendingTerminal = false;
    showVoiceConfirm(null);
    voiceConfirmRun.disabled = false;
    voiceConfirmCancel.disabled = false;
    startVoiceLoop();
  }
}

async function installSttModel() {
  voiceInstallButton.disabled = true;
  showVoiceSetupError("");
  try {
    await invoke("install_stt_model");
  } catch (error) {
    showVoiceSetupError(String(error));
    voiceInstallButton.disabled = false;
    return;
  }
  await refreshVoicePreflight();
}

async function cancelSttModelInstall() {
  voiceCancelInstallButton.disabled = true;
  try {
    await invoke("cancel_stt_model_install");
  } catch (error) {
    showVoiceSetupError(String(error));
    voiceCancelInstallButton.disabled = false;
    return;
  }
  await refreshVoicePreflight();
}

function leaveWorkspaceScreen(section, hide) {
  section.classList.add("workspace-screen--leaving");
  return window.setTimeout(() => {
    hide();
    section.classList.remove("workspace-screen--leaving");
  }, WORKSPACE_EXIT_MS);
}

function setNavigation(mode) {
  if (mode === "chat" && workspace.classList.contains("workspace--scenarios") && !scenarioEditor.confirmLeave()) return;
  const leavingScenarios = mode === "chat" && workspace.classList.contains("workspace--scenarios");
  const tabs = { chat: chatOpenButton, voice: voiceOpenButton, scenarios: scenariosOpenButton };
  for (const [name, button] of Object.entries(tabs)) {
    const active = name === mode;
    button.classList.toggle("nav-item--active", active);
    if (active) {
      button.setAttribute("aria-current", "page");
    } else {
      button.removeAttribute("aria-current");
    }
  }
  workspace.classList.toggle("workspace--scenarios", mode === "scenarios");
  if (mode !== "chat" && scenariosCloseTimer !== null) {
    window.clearTimeout(scenariosCloseTimer);
    scenariosCloseTimer = null;
    scenariosSection.classList.remove("workspace-screen--leaving");
  }
  if (mode === "scenarios") {
    void scenarioEditor.open();
  } else if (leavingScenarios) {
    scenariosCloseTimer = leaveWorkspaceScreen(scenariosSection, () => {
      scenariosCloseTimer = null;
      scenarioEditor.close();
    });
  } else if (scenariosCloseTimer === null) {
    scenarioEditor.close();
  }
}

function openChat() {
  if (voiceOpen) {
    closeVoice();
  } else {
    setNavigation("chat");
  }
}

function openScenarios() {
  cancelDictation();
  closeVoice();
  setNavigation("scenarios");
}

async function openVoice() {
  cancelDictation();
  if (!invoke || voiceOpen) {
    return;
  }
  if (workspace.classList.contains("workspace--scenarios") && !scenarioEditor.confirmLeave()) return;
  voiceOpen = true;
  setVoiceMuted(false);
  voicePendingTerminal = false;
  voiceLoopRunning = false;
  voiceModelReady = false;
  voiceReply.textContent = "";
  showVoiceConfirm(null);
  voiceSetup.hidden = true;
  voiceStage.hidden = true;
  voiceAnswer.hidden = true;
  if (voiceCloseTimer !== null) {
    window.clearTimeout(voiceCloseTimer);
    voiceCloseTimer = null;
  }
  voiceSection.classList.remove("workspace-screen--leaving");
  voiceSection.hidden = false;
  voiceMicOffButton.hidden = false;
  workspace.classList.add("workspace--voice");
  setNavigation("voice");
  void listenVoiceLevel();
  await refreshVoicePreflight();
  if (voiceOpen) {
    voiceMicOffButton.focus({ preventScroll: true });
  }
}

function closeVoice() {
  if (!voiceOpen) {
    return;
  }
  voiceOpen = false;
  voicePendingTerminal = false;
  voiceModelReady = false;
  voicePreflightId += 1;
  voiceLevelValue = 0;
  clearVoiceInstallPoll();
  showVoiceConfirm(null);
  void stopVoiceListening();
  stopOrb();
  voiceMicOffButton.hidden = true;
  if (voiceCloseTimer !== null) {
    window.clearTimeout(voiceCloseTimer);
  }
  voiceCloseTimer = leaveWorkspaceScreen(voiceSection, () => {
    voiceCloseTimer = null;
    voiceSection.hidden = true;
  });
  workspace.classList.remove("workspace--voice");
  voiceSetup.hidden = true;
  voiceStage.hidden = true;
  voiceAnswer.hidden = true;
  setNavigation("chat");
  if (statusKind === "ready" && document.activeElement === document.body) {
    messageInput.focus();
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
    voiceOpenButton.disabled = true;
    scenariosOpenButton.disabled = true;
    return;
  }

  settingsOpen.addEventListener("click", () => {
    void openSettings();
  });
  setupMicPicker();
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
    if (voiceOpen) {
      void refreshVoicePreflight();
    }
  });

  composer.addEventListener("submit", (event) => {
    event.preventDefault();
    if (dictation) void finishDictation(true);
    else void sendMessage();
  });
  dictateButton.addEventListener("click", startDictation);
  dictationStop.addEventListener("click", () => void finishDictation(false));
  document.getElementById("dictation-cancel").addEventListener("click", cancelDictation);
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape") cancelDictation();
  });
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) cancelDictation();
  });
  messageInput.addEventListener("input", updateSendButton);

  setupInstallButton.addEventListener("click", () => {
    void installDefaultModel();
  });
  setupCancelButton.addEventListener("click", dismissSetup);
  document.getElementById("setup-commands").addEventListener("click", () => {
    dismissSetup();
    openScenarios();
  });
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
  sttModelBrowseButton.addEventListener("click", () => {
    void browseSttModel();
  });
  scenarioEditor = createScenarioEditor(invoke);
  chatOpenButton.addEventListener("click", openChat);
  scenariosOpenButton.addEventListener("click", openScenarios);
  voiceOpenButton.addEventListener("click", () => {
    void openVoice();
  });
  voiceMicOffButton.addEventListener("click", toggleVoiceMic);
  voiceInstallButton.addEventListener("click", () => {
    void installSttModel();
  });
  voiceCancelInstallButton.addEventListener("click", () => {
    void cancelSttModelInstall();
  });
  voiceOpenSettingsButton.addEventListener("click", () => {
    void openSettings();
  });
  voiceConfirmRun.addEventListener("click", () => {
    void confirmVoiceTerminal();
  });
  voiceConfirmCancel.addEventListener("click", () => {
    void cancelVoiceTerminal();
  });
  updateAppButton.addEventListener("click", () => {
    void updateApp();
  });

  updateChatState();
  void listenVoiceLevel();
  void listenAssistantStream();
  void checkLlamaServer();
  await Promise.all([loadSettings(), refreshStatus()]);
}

void init();
