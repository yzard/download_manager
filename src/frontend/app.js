import { translate } from "./locale.js";

const baseUrl = new URL(".", import.meta.url);

const dialog = document.querySelector("#settings");
const providers = {
  baidu: document.querySelector("#settings-form"),
  xunlei: document.querySelector("#xunlei-form"),
};
for (const [provider, form] of Object.entries(providers)) {
  const login = document.querySelector("#cloud-login").content.cloneNode(true);
  if (provider === "xunlei") login.querySelector('[data-text="login"]').remove();
  form.querySelector("legend").after(login);
  const fields = document.querySelector("#provider-options").content.cloneNode(true);
  for (const node of fields.querySelectorAll("[id]")) node.id = node.id.replace("provider-", provider + "-");
  for (const node of fields.querySelectorAll("[aria-describedby]")) {
    node.setAttribute("aria-describedby", node.getAttribute("aria-describedby").replace("provider-", provider + "-"));
  }
  form.querySelector(".provider-options").replaceWith(fields);
}
const generalForm = document.querySelector("#general-settings-form");
const settingsButton = document.querySelector("#open-settings");
const rows = document.querySelector("#downloads");
const queueError = document.querySelector("#queue-error");
const pendingActions = new Set();
const empty = document.querySelector("#empty");
const emptyState = document.querySelector("#empty-state");
const status = document.querySelector("#service-status");
const providerList = document.querySelector("#provider-list");
const settingsTabs = [...dialog.querySelectorAll(".settings-tabs [role=tab]")];
const settingsBody = dialog.querySelector(".dialog-body");
const settingsScroll = new Map();
const loginTabs = [...providers.xunlei.querySelectorAll('[role="tab"]')];
const manualPanel = document.querySelector("#xunlei-advanced");
const downloadFilter = document.querySelector("#download-filter");
const loginPanel = document.querySelector("#login-panel");
const loginForm = document.querySelector("#login-form");
const loginTitle = document.querySelector("#login-title");
const accountSetupForm = document.querySelector("#account-setup-form");
const loginMessage = document.querySelector("#login-message");
const passwordDialog = document.querySelector("#password-dialog");
const passwordForm = document.querySelector("#password-form");
const xunleiSmsPhone = document.querySelector("#xunlei-sms-phone");
const xunleiSmsCode = document.querySelector("#xunlei-sms-code");
const xunleiSmsSend = document.querySelector("#xunlei-sms-send");
const xunleiSmsVerify = document.querySelector("#xunlei-sms-verify");
const xunleiSmsStatus = document.querySelector("#xunlei-sms-status");
let language = document.documentElement.lang;
let general;
let current;
let downloadStatus;
let setupShown = false;
let session;
let sessionGeneration = 0;
let renewAt = Infinity;
let renewal;
let smsBusy = false;
let smsActive = false;
let smsCooldownUntil = 0;
let smsTimer;

const themeStorageKey = "download-manager-theme";
const themeChoices = ["system", "light", "dark"];
const themeButton = document.querySelector("#theme-toggle");

function readThemeChoice() {
  try {
    const saved = localStorage.getItem(themeStorageKey);
    return themeChoices.includes(saved) ? saved : "system";
  } catch {
    return "system";
  }
}

function applyTheme(choice) {
  const root = document.documentElement;
  root.dataset.themeChoice = choice;
  if (choice === "system") delete root.dataset.theme;
  else root.dataset.theme = choice;
  themeButton.dataset.label = "theme_" + choice;
  const label = text(themeButton.dataset.label);
  themeButton.setAttribute("aria-label", label);
  themeButton.title = label;
}

themeButton.addEventListener("click", () => {
  const index = themeChoices.indexOf(document.documentElement.dataset.themeChoice);
  const next = themeChoices[(index + 1) % themeChoices.length];
  try {
    localStorage.setItem(themeStorageKey, next);
  } catch {
    // The choice still applies for this page when storage is unavailable.
  }
  applyTheme(next);
});

applyTheme(readThemeChoice());

function filterValue() {
  return downloadFilter.querySelector("input:checked")?.value ?? "active";
}

function text(key) {
  return translate(language, key);
}

function showMessage(element, key) {
  element.dataset.message = key;
  element.textContent = text(key) || "";
}

function showPhase(key, phase) {
  status.hidden = false;
  status.dataset.phase = phase;
  showMessage(status, key);
  providerList.hidden = true;
}

function monitorPaths(value) {
  return (value || "").split("\n").map((line) => line.trim()).filter(Boolean);
}

function renderProviders() {
  status.hidden = true;
  providerList.hidden = false;
  for (const [provider, config] of Object.entries(current)) {
    const queue = downloadStatus.queues.find((entry) => entry.provider === provider);
    let card = providerList.querySelector('[data-provider="' + provider + '"]');
    if (!card) {
      card = document.querySelector("#provider-status").content.firstElementChild.cloneNode(true);
      card.dataset.provider = provider;
      providerList.append(card);
    }
    card.querySelector("h3").textContent = text(provider);
    const state = config.has_tokens ? queue?.login_state || "unknown" : "signed_out";
    const login = card.querySelector(".cloud-state");
    login.dataset.state = state;
    login.textContent = text("cloud_" + state);
    const phase = config.setup_required ? "setup" : queue?.phase || "connecting";
    const pill = card.querySelector(".status-pill");
    pill.dataset.phase = phase;
    const label = text("phase_" + phase) || text("connecting");
    if (pill.textContent !== label) pill.textContent = label;
    const interval = card.querySelector(".drive-interval");
    interval.hidden = config.setup_required;
    interval.textContent = text("scanInterval").replace("{seconds}", config.check_interval_seconds);
    const next = card.querySelector(".next-check");
    next.hidden = config.setup_required || phase === "checking" || !Number.isFinite(queue?.next_check_at);
    next.textContent = next.hidden ? "" : text("nextCheck").replace("{time}", formatCheckTime(queue.next_check_at));
    const paths = card.querySelector(".drive-paths");
    if (paths.dataset.value !== config.monitor_directory) {
      paths.dataset.value = config.monitor_directory;
      paths.replaceChildren(...monitorPaths(config.monitor_directory).map((path) => {
        const node = document.createElement("code");
        node.textContent = path;
        return node;
      }));
      paths.hidden = !paths.childElementCount;
    }
    paths.setAttribute("aria-label", text("monitorDirectory"));
  }
}

function applyLanguage(next) {
  if (next === language) return;
  language = next;
  document.documentElement.lang = language;
  for (const element of document.querySelectorAll("[data-text]")) {
    element.textContent = text(element.dataset.text);
  }
  for (const element of document.querySelectorAll("[data-label]")) {
    const label = text(element.dataset.label);
    element.setAttribute("aria-label", label);
    element.title = label;
  }
  for (const handle of document.querySelectorAll(".column-resize")) {
    labelResizeHandle(handle);
  }
  for (const element of document.querySelectorAll("[data-message]")) {
    showMessage(element, element.dataset.message);
  }
  if (current) renderDownloads();
  if (dialog.open && current) renderCloudLogin();
  renderSmsControls();
}

function showSession(next, message) {
  session = next;
  renewAt = next.refresh_in === null ? Infinity : performance.now() + next.refresh_in * 1000;
  general = next.general;
  applyLanguage(next.language);
  sessionGeneration++;
  const signedIn = Boolean(session.username);
  loginPanel.hidden = signedIn;
  accountSetupForm.hidden = !session.account_setup;
  if (!session.account_setup) accountSetupForm.reset();
  loginForm.hidden = Boolean(session.account_setup);
  showMessage(loginTitle, {create: "createAccount", reset: "resetAccount"}[session.account_setup] || "login");
  document.querySelector("#downloads-panel").hidden = !signedIn;
  document.querySelector("#account-actions").hidden = !signedIn;
  document.querySelector("#signed-in-user").textContent = session.username || "";
  showMessage(loginMessage, message || (session.account_setup ? "passwordMinimum" : "loginPrompt"));
  if (!signedIn) {
    passwordDialog.close();
    dialog.close();
    document.querySelector("#settings-username").textContent = "";
    current = undefined;
    downloadStatus = undefined;
    downloadFilter.querySelector('input[value="active"]').checked = true;
    settingsButton.disabled = true;
    setupShown = false;
    rows.replaceChildren();
    queueError.hidden = true;
    emptyState.hidden = false;
    showMessage(empty, "connectingDownloads");
    showPhase("connecting", "connecting");
    providerList.replaceChildren();
    renderSummary([], 0, false);
  }
}

async function readSession() {
  const response = await postJson("/api/v1/auth/session", {});
  if (!response.ok) throw new Error("sessionUnavailable");
  return response.json();
}

function renewAccess() {
  renewal ??= postJson("/api/v1/auth/refresh", {}).then((response) => {
    if (!response.ok && response.status !== 401) throw new Error("sessionUnavailable");
    return response.ok;
  }).finally(() => { renewal = undefined; });
  return renewal;
}

async function refreshSession(message, renew = false) {
  const generation = sessionGeneration;
  if (renew) await renewAccess();
  let next = await readSession();
  if (generation !== sessionGeneration) return;
  if (!renew && !next.username && next.can_refresh && await renewAccess()) {
    next = await readSession();
  }
  if (generation === sessionGeneration) showSession(next, message);
}

function postJson(path, payload) {
  return fetch(new URL(path.slice(1), baseUrl), {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
}

async function submitJson(path, payload) {
  let response;
  try {
    response = await postJson(path, payload);
    if (response.status === 401 && session?.username) {
      await refreshSession("sessionExpired", true);
      if (session?.username && !payload?.refresh_token?.trim()) response = await postJson(path, payload);
    }
  } catch {
    throw new Error("requestFailed");
  }
  if (!response.ok) {
    const details = await response.json().catch(() => ({}));
    throw new Error(text(details.error) ? details.error : "requestFailed");
  }
  return response;
}

function bindForm(form, onSubmit) {
  form.addEventListener("submit", async (event) => {
    event.preventDefault();
    const buttons = form.querySelectorAll('button[type="submit"]:enabled, .cloud-login button, [role="tab"]');
    const message = form.querySelector(".error");
    for (const button of buttons) button.disabled = true;
    if (form === providers.xunlei) renderSmsControls();
    showMessage(message, "");
    const saved = form.querySelector('[data-text="settingsSaved"]');
    if (saved) saved.hidden = true;
    try {
      if (await onSubmit(Object.fromEntries(new FormData(form)), event.submitter) === false) return;
      if (saved) saved.hidden = false;
    } catch (failure) {
      showMessage(message, text(failure.message) ? failure.message : "requestFailed");
    } finally {
      for (const button of buttons) button.disabled = false;
      if (form === providers.xunlei) renderSmsControls();
      if (dialog.open && current) renderCloudLogin();
    }
  });
}

bindForm(loginForm, async (payload) => {
  await submitJson("/api/v1/auth/login", payload);
  loginForm.reset();
  await refreshSession();
});

bindForm(accountSetupForm, async ({ username, password, confirm_password, setup_code }) => {
  if (password !== confirm_password) throw new Error("passwordMismatch");
  await submitJson("/api/v1/auth/setup-account", { username, password, setup_code });
  loginForm.elements.username.value = username;
  await refreshSession("accountSaved");
  loginForm.elements.password.focus();
});

document.querySelector("#logout").addEventListener("click", async () => {
  try {
    await submitJson("/api/v1/auth/logout", {});
    await refreshSession();
  } catch (failure) {
    showPhase(text(failure.message) ? failure.message : "requestFailed", "error");
  }
});

function clearSmsCooldown() {
  if (smsTimer) {
    clearInterval(smsTimer);
    smsTimer = undefined;
  }
  smsCooldownUntil = 0;
}

function setSmsStatus(key, kind = "") {
  xunleiSmsStatus.dataset.kind = kind;
  xunleiSmsStatus.setAttribute("role", kind === "error" ? "alert" : "status");
  showMessage(xunleiSmsStatus, key);
}

function renderSmsControls() {
  const remaining = Math.max(0, Math.ceil((smsCooldownUntil - Date.now()) / 1000));
  if (remaining > 0) {
    xunleiSmsSend.textContent = text("xunleiSmsResend").replace("{seconds}", String(remaining));
  } else {
    clearSmsCooldown();
    xunleiSmsSend.textContent = text("xunleiSmsSend");
  }
  const saving = providers.xunlei.querySelector(".primary").disabled;
  for (const tab of loginTabs) tab.disabled = smsBusy || saving;
  xunleiSmsPhone.disabled = smsBusy;
  xunleiSmsCode.disabled = smsBusy;
  xunleiSmsSend.disabled = saving || smsBusy || remaining > 0;
  xunleiSmsVerify.disabled = saving || smsBusy || !smsActive;
}

function startSmsCooldown(seconds) {
  clearSmsCooldown();
  const duration = Math.max(1, Math.min(300, Number(seconds) || 60));
  smsCooldownUntil = Date.now() + duration * 1000;
  renderSmsControls();
  smsTimer = setInterval(renderSmsControls, 500);
}

function resetSmsLogin(cancelServer = false) {
  const wasActive = smsActive;
  smsActive = false;
  smsBusy = false;
  clearSmsCooldown();
  xunleiSmsPhone.value = "";
  xunleiSmsCode.value = "";
  setSmsStatus("", "");
  renderSmsControls();
  if (cancelServer && wasActive && session?.username) {
    postJson("/api/v1/xunlei/sms-login/cancel", {}).catch(() => {});
  }
}

function selectTab(tabs, selected) {
  for (const tab of tabs) {
    const active = selected === tab;
    tab.setAttribute("aria-selected", String(active));
    tab.tabIndex = active ? 0 : -1;
    document.getElementById(tab.getAttribute("aria-controls")).hidden = !active;
  }
}

function bindTabs(tabs, select) {
  tabs.forEach((tab, index) => {
    tab.addEventListener("click", () => select(tab));
    tab.addEventListener("keydown", (event) => {
      const count = tabs.length;
      const target = {
        ArrowLeft: (index + count - 1) % count,
        ArrowRight: (index + 1) % count,
        Home: 0,
        End: count - 1,
      }[event.key];
      if (target === undefined) return;
      event.preventDefault();
      tabs[target].click();
      tabs[target].focus();
    });
  });
}

function selectLoginTab(selected) {
  selectTab(loginTabs, selected);
  for (const field of manualPanel.querySelectorAll("input, button")) field.disabled = manualPanel.hidden;
}

bindTabs(settingsTabs, (selected) => {
  const previous = settingsTabs.find((tab) => tab.getAttribute("aria-selected") === "true");
  if (previous === selected) return;
  settingsScroll.set(previous, settingsBody.scrollTop);
  selectTab(settingsTabs, selected);
  settingsBody.scrollTop = settingsScroll.get(selected) ?? 0;
});
bindTabs(loginTabs, selectLoginTab);
selectLoginTab(loginTabs[0]);

function resetSettingsForms(cancelServer = false) {
  selectLoginTab(loginTabs[0]);
  resetSmsLogin(cancelServer);
  for (const settingsForm of [generalForm, ...Object.values(providers)]) {
    settingsForm.reset();
    const result = settingsForm.querySelector(".refresh-result");
    if (result) { result.classList.remove("refresh-error"); showMessage(result, ""); }
    showMessage(settingsForm.querySelector(".error"), "");
    settingsForm.querySelector('[data-text="settingsSaved"]').hidden = true;
  }
}

function updateBaseUrlField() {
  const field = generalForm.elements.base_url;
  field.disabled = session.base_url_from_env;
  field.value = field.disabled ? session.active_base_url : general.base_url;
  const message = field.disabled ? "baseUrlFromEnvironment"
    : general.base_url === session.active_base_url ? "baseUrlHelp" : "baseUrlPending";
  showMessage(document.querySelector("#base-url-help"), message);
}

function updateCredentialFields(provider, config) {
  const form = providers[provider];
  if (provider === "baidu") {
    for (const field of form.querySelectorAll('input[type="password"]')) field.required = !config.has_tokens;
    showMessage(form.querySelector("#settings-description"), config.has_tokens ? "keepTokens" : "enterTokens");
  } else {
    showMessage(form.querySelector("#xunlei-description"), config.auto_refresh ? "xunleiSaved" : "xunleiSimple");
  }
}

function renderCloudLogin() {
  for (const [provider, form] of Object.entries(providers)) {
    const queue = downloadStatus.queues.find((q) => q.provider === provider);
    const configured = current[provider].has_tokens;
    const state = configured ? queue?.login_state || "checking" : "signed_out";
    const label = form.querySelector(".cloud-state");
    const checked = configured && queue?.checked_at;
    label.dataset.state = state;
    label.textContent = text("cloud_" + state) + (checked
      ? " · " + text("cloudChecked").replace("{time}", new Date(checked * 1000).toLocaleTimeString(language)) : "");
    const logout = form.querySelector(".cloud-login [data-text=logout]");
    logout.hidden = !configured;
    logout.disabled = !configured || form.querySelector(".primary").disabled;
  }
  const config = current.xunlei;
  const member = config.membership;
  const membership = document.querySelector("#xunlei-membership");
  membership.hidden = !config.has_tokens || !member?.expires_at;
  membership.textContent = member?.active
    ? text("xunleiMember").replace("{time}", new Date(member.expires_at * 1000).toLocaleString(language))
    : text(member?.expires_at ? "xunleiExpired" : "xunleiStandard");
  const status = document.querySelector("#xunlei-renew-status");
  const xunleiQueue = downloadStatus.queues.find((q) => q.provider === "xunlei");
  const failed = Boolean(
    config.has_tokens && (xunleiQueue?.phase === "login_failed" || xunleiQueue?.login_state === "rejected")
  );
  if (!smsActive && xunleiSmsStatus.dataset.kind === "success" && (!config.has_tokens || failed)) {
    setSmsStatus("", "");
  }
  const refreshResult = providers.xunlei.querySelector(".refresh-result");
  if (refreshResult && failed && !refreshResult.classList.contains("refresh-error")) {
    showMessage(refreshResult, "");
  }
  status.hidden = !config.has_tokens;
  const renewalState = !config.auto_refresh ? "xunleiManual"
    : config.renewal_error?.kind === "login_required" ? "xunleiRejected"
    : config.renewal_error ? "xunleiRetry"
    : config.expires_at ? "xunleiAutomatic" : "xunleiPending";
  const details = [];
  if (failed) {
    details.push(text("xunleiReauth"));
    if (config.renewal_error) {
      details.push(text(config.renewal_error.kind === "login_required" ? "xunleiRejected" : "xunleiRetry"));
    }
  } else {
    details.push(text(renewalState));
    if (Number.isFinite(config.expires_at)) {
      const time = new Date(config.expires_at * 1000).toLocaleString(language);
      details.push(text("xunleiExpiry").replace("{time}", time));
    }
  }
  status.textContent = details.join(" · ");
  document.querySelector("#xunlei-clear").hidden = !config.auto_refresh;
}

function openSettings() {
  if (dialog.open || !general || !current) return;
  resetSettingsForms();
  settingsScroll.clear();
  selectTab(settingsTabs, settingsTabs[0]);
  document.querySelector("#settings-username").textContent = session.username;
  generalForm.elements.download_directory.value = general.download_directory;
  generalForm.elements.language.value = general.language;
  updateBaseUrlField();
  for (const [provider, form] of Object.entries(providers)) {
    const config = current[provider];
    if (provider === "xunlei") form.elements.workers.value = config.workers;
    form.elements.monitor_directory.value = config.monitor_directory;
    form.elements.check_interval_seconds.value = config.check_interval_seconds;
    form.elements.delete_after_download.checked = config.delete_after_download;
    form.elements.delete_on_remove.checked = config.delete_on_remove;
    updateCredentialFields(provider, config);
  }
  renderCloudLogin();
  dialog.showModal();
  settingsBody.scrollTop = 0;
  settingsTabs[0].focus({preventScroll: true});
}

settingsButton.addEventListener("click", openSettings);
document.querySelector("#close-settings").addEventListener("click", () => dialog.close());

bindForm(generalForm, async (payload) => {
  const response = await submitJson("/api/v1/settings/save-general", payload);
  general = await response.json();
  generalForm.elements.download_directory.value = general.download_directory;
  generalForm.elements.language.value = general.language;
  updateBaseUrlField();
  applyLanguage(general.language);
});

for (const [provider, form] of Object.entries(providers)) {
  form.querySelector(".cloud-login [data-text=logout]").addEventListener("click", async () => {
    if (!confirm(text("cloudLogout").replace("{provider}", text(provider)))) return;
    const message = form.querySelector(".error");
    showMessage(message, "");
    form.querySelector(".form-status").hidden = true;
    const buttons = form.querySelectorAll("button");
    for (const button of buttons) button.disabled = true;
    try {
      await submitJson(`/api/v1/${provider}/logout`, null);
      Object.assign(current[provider], {has_tokens: false, setup_required: true, auto_refresh: false, expires_at: null, membership: null});
      for (const token of form.querySelectorAll('input[type="password"]')) {
        token.value = "";
      }
      if (provider === "xunlei") {
        form.elements.clear_refresh.checked = false;
        showMessage(form.querySelector(".refresh-result"), "");
        resetSmsLogin(false);
      }
      updateCredentialFields(provider, current[provider]);
      downloadStatus.files = downloadStatus.files.filter((row) => row.provider !== provider);
      renderDownloads();
    } catch (failure) {
      showMessage(message, text(failure.message) ? failure.message : "requestFailed");
    } finally {
      for (const button of buttons) button.disabled = false;
      if (form === providers.xunlei) { selectLoginTab(loginTabs[0]); renderSmsControls(); }
      if (current) renderCloudLogin();
    }
  });
  bindForm(form, async (payload, submitter) => {
    const options = {
      monitor_directory: monitorPaths(payload.monitor_directory).join("\n"),
      check_interval_seconds: Number(payload.check_interval_seconds),
      delete_after_download: form.elements.delete_after_download.checked,
      delete_on_remove: form.elements.delete_on_remove.checked,
    };
    let verifying = false;
    if (provider === "xunlei") {
      if (smsBusy) return false;
      payload.workers = Number(payload.workers);
      if (manualPanel.hidden) {
        if (!current.xunlei.has_tokens) throw new Error("loginFirst");
      } else {
        payload.clear_refresh = form.elements.clear_refresh.checked;
        const refresh = Boolean(payload.refresh_token.trim());
        const temporary = Boolean(payload.access_token.trim());
        verifying = refresh || temporary;
        if (!verifying && (submitter?.id === "manual-login" || payload.client_id.trim() || !current.xunlei.has_tokens)) {
          throw new Error("invalidXunleiTokens");
        }
        if (!current.xunlei.has_client && !payload.client_id.trim()) throw new Error("missingXunleiClient");
        if (refresh && (temporary || payload.clear_refresh)) throw new Error("xunleiRefreshOnly");
        if (temporary && current.xunlei.auto_refresh && !confirm(text("xunleiReplace"))) return false;
      }
    }
    const result = form.querySelector(".refresh-result");
    let response;
    if (result) { result.classList.remove("refresh-error"); showMessage(result, ""); }
    if (verifying) {
      showMessage(result, "xunleiValidating");
    }
    try {
      response = await submitJson(`/api/v1/${provider}/save-settings`, {...payload, ...options});
    } catch (failure) {
      if (!verifying) throw failure;
      showMessage(result, text(failure.message) ? failure.message : "requestFailed");
      result.classList.add("refresh-error");
      return false;
    }
    if (provider === "xunlei") {
      current.xunlei = await response.json();
      if (verifying) {
        resetSmsLogin(true);
        showMessage(result, "xunleiVerified");
      }
      form.elements.clear_refresh.checked = false;
      renderCloudLogin();
    }
    Object.assign(current[provider], options, {has_tokens: true, setup_required: false});
    const queue = downloadStatus?.queues.find((entry) => entry.provider === provider);
    if (queue) Object.assign(queue, {delete_on_remove: options.delete_on_remove, login_state: "checking", checked_at: null, phase: "checking"});
    for (const token of form.querySelectorAll('input[type="password"]:enabled')) {
      token.value = "";
      token.required = false;
    }
    updateCredentialFields(provider, current[provider]);
    renderDownloads();
  });
}

xunleiSmsPhone.addEventListener("keydown", (event) => {
  if (event.key !== "Enter") return;
  event.preventDefault();
  xunleiSmsSend.click();
});

xunleiSmsCode.addEventListener("keydown", (event) => {
  if (event.key !== "Enter") return;
  event.preventDefault();
  xunleiSmsVerify.click();
});

xunleiSmsSend.addEventListener("click", async () => {
  if (smsBusy) return;
  const phone = xunleiSmsPhone.value.trim();
  if (!phone) {
    setSmsStatus("xunleiSmsInvalidPhone", "error");
    xunleiSmsPhone.focus();
    return;
  }
  smsBusy = true;
  setSmsStatus("xunleiSmsSending", "");
  renderSmsControls();
  try {
    const response = await submitJson("/api/v1/xunlei/sms-login/send", { phone });
    const data = await response.json();
    smsActive = true;
    startSmsCooldown(data.cooldown_seconds);
    setSmsStatus("xunleiSmsSent", "success");
    xunleiSmsCode.focus();
  } catch (failure) {
    setSmsStatus(text(failure.message) ? failure.message : "requestFailed", "error");
  } finally {
    smsBusy = false;
    renderSmsControls();
  }
});

xunleiSmsVerify.addEventListener("click", async () => {
  if (smsBusy || !smsActive) return;
  const code = xunleiSmsCode.value.trim();
  if (!code) {
    setSmsStatus("xunleiSmsInvalidCode", "error");
    xunleiSmsCode.focus();
    return;
  }
  smsBusy = true;
  setSmsStatus("xunleiSmsVerifying", "");
  renderSmsControls();
  try {
    const response = await submitJson("/api/v1/xunlei/sms-login/verify", { code });
    current.xunlei = await response.json();
    smsActive = false;
    clearSmsCooldown();
    xunleiSmsPhone.value = "";
    xunleiSmsCode.value = "";
    const queue = downloadStatus?.queues.find((entry) => entry.provider === "xunlei");
    if (queue && !current.xunlei.setup_required) {
      Object.assign(queue, { login_state: "checking", checked_at: null, phase: "checking" });
    }
    updateCredentialFields("xunlei", current.xunlei);
    renderCloudLogin();
    renderDownloads();
    setSmsStatus("xunleiSmsVerified", "success");
  } catch (failure) {
    const key = text(failure.message) ? failure.message : "requestFailed";
    if (!["xunleiSmsInvalidCode", "xunleiSmsCodeRejected"].includes(key)) {
      smsActive = false;
    }
    setSmsStatus(key, "error");
  } finally {
    smsBusy = false;
    renderSmsControls();
  }
});

function setupRequired() {
  return Object.values(current).every((config) => config.setup_required);
}

dialog.addEventListener("close", () => resetSettingsForms(true));

document.querySelector("#open-password").addEventListener("click", () => {
  passwordForm.reset();
  showMessage(passwordForm.querySelector(".error"), "");
  passwordDialog.showModal();
});
document.querySelector("#close-password").addEventListener("click", () => passwordDialog.close());
passwordDialog.addEventListener("close", () => passwordForm.reset());
bindForm(passwordForm, async ({ current_password, new_password, confirm_password }) => {
  if (new_password !== confirm_password) throw new Error("passwordMismatch");
  await submitJson("/api/v1/auth/change-password", { current_password, new_password });
  passwordDialog.close();
  await refreshSession("passwordChanged");
});

function formatBytes(value) {
  if (!Number.isFinite(value)) return "—";
  const units = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit++;
  }
  return new Intl.NumberFormat(language, { maximumFractionDigits: unit ? 1 : 0 })
    .format(value) + " " + units[unit];
}

function actionButton(symbol, action) {
  const button = document.createElement("button");
  button.type = "button";
  button.textContent = symbol;
  button.dataset.action = action;
  return button;
}

function labelAction(button, label) {
  button.title = text(label);
  button.setAttribute("aria-label", button.title);
}

function showStatusDetail(cell, message, kind) {
  const detail = document.createElement("small");
  detail.className = kind ? "status-detail " + kind : "status-detail";
  detail.textContent = message;
  cell.append(detail);
}

function formatCheckTime(seconds) {
  const deadline = new Date(seconds * 1000);
  return deadline.toDateString() === new Date().toDateString()
    ? deadline.toLocaleTimeString(language)
    : deadline.toLocaleString(language);
}

function renderRetryDetails(cell, file, queue) {
  if (file.status === "failed") {
    if (queue?.phase === "checking") {
      showStatusDetail(cell, text("retryChecking"));
    } else if (Number.isFinite(queue?.next_check_at)) {
      const label = queue.phase === "downloading" ? "retryAfterRound" : "retryAt";
      showStatusDetail(cell, text(label).replace("{time}", () => formatCheckTime(queue.next_check_at)));
    }
  }
  if (file.last_failure) {
    const failure = file.last_failure;
    const label = text("failure_" + failure.kind) || text("failure_unexpected");
    const reason = label.replace("{code}", () => String(failure.code));
    showStatusDetail(cell, text("lastFailure").replace("{reason}", () => reason), "failure");
  }
}

function renderFile(file, row = document.createElement("tr")) {
  if (!row.cells.length) {
    for (let index = 0; index < 7; index++) row.insertCell();
    row.cells[6].className = "task-actions";
    row.cells[6].append(actionButton("", "pause"), actionButton("×", "remove"));
  }
  row.dataset.id = file.id;
  row.dataset.provider = file.provider;
  const [source, name, size, progress, speed, badge, actions] = row.cells;
  source.className = "source-cell";
  source.textContent = text(file.provider) || file.provider;
  source.title = source.textContent;
  const fileName = file.path.split("/").pop() || file.path;
  const folder = file.path.slice(0, file.path.length - fileName.length).replace(/\/+$/, "") || "/";
  const nameText = document.createElement("span");
  nameText.className = "file-name";
  nameText.textContent = fileName;
  const folderText = document.createElement("small");
  folderText.className = "file-path";
  folderText.textContent = folder;
  name.replaceChildren(nameText, folderText);
  name.title = file.path;
  name.className = "filename";
  size.className = "num";
  size.textContent = file.total === null ? "—" : formatBytes(file.total);
  size.title = size.textContent;

  const active = file.status === "active" || file.status === "retrying";
  const paused = file.status === "paused";
  const archived = Boolean(file.completion);
  const remoteGone = archived && ["remote_deleted", "remote_moved", "remote_replaced"].includes(file.completion.reason);
  const complete = (file.status === "complete" || file.status === "existing") && !remoteGone;
  row.dataset.state = archived && !remoteGone ? "downloaded" : file.status;
  row.classList.toggle("archived", archived);
  const local = !active && !complete ? file.local_progress : null;
  const useLocal = local && (local.kind === "checkpoint"
    ? local.bytes >= file.downloaded
    : file.downloaded === 0);
  const total = useLocal ? local.total : file.total;
  const downloaded = useLocal ? local.bytes : file.downloaded;
  progress.replaceChildren();
  if (active || complete || Number.isFinite(total)) {
    const percent = complete ? 100 : total > 0 ? Math.min(100, 100 * downloaded / total) : total === 0 ? 0 : null;
    const bar = document.createElement("progress");
    bar.max = 100;
    bar.setAttribute("aria-label", text("fileProgress").replace("{file}", () => fileName));
    if (percent !== null) bar.value = percent;
    const line = document.createElement("div");
    line.className = "progress-line";
    const value = document.createElement("span");
    value.className = "percent";
    value.textContent = percent === null ? text("preparing") : (percent === 0 ? "0" : percent.toFixed(1)) + "%";
    line.append(bar, value);
    progress.append(line);
    if (!complete && Number.isFinite(total)) {
      const bytes = document.createElement("small");
      bytes.className = "progress-bytes";
      bytes.textContent = formatBytes(downloaded) + " / " + formatBytes(total);
      if (useLocal && local.kind === "local_file") {
        bytes.title = text("unverifiedLocalProgress");
        bytes.setAttribute("aria-label", bytes.textContent + " · " + bytes.title);
        const note = document.createElement("small");
        note.className = "unverified-note";
        note.textContent = bytes.title;
        progress.append(bytes, note);
      } else {
        progress.append(bytes);
      }
    }
  } else {
    progress.textContent = "—";
  }

  speed.textContent = active ? formatBytes(file.speed) + "/s" : "—";
  speed.className = active ? "num" : "num num-empty";
  speed.title = speed.textContent;
  badge.className = "download-status";
  const pill = document.createElement("span");
  pill.className = "state-badge";
  pill.dataset.state = row.dataset.state;
  pill.textContent = archived && !remoteGone
    ? text("state_downloaded")
    : text("state_" + file.status) || file.status;
  badge.replaceChildren(pill);
  if (archived && !remoteGone && file.local_missing === true) {
    showStatusDetail(badge, text("downloadMissingLocal"), "failure");
  }
  if (remoteGone) {
    showStatusDetail(badge, text("completion_" + file.completion.reason), "remote");
  }
  const queue = downloadStatus.queues.find((entry) => entry.provider === file.provider);
  const mode = current[file.provider]?.membership?.mode;
  if (active && mode) showStatusDetail(badge, text("xunleiMode_" + mode));
  renderRetryDetails(badge, file, queue);
  row.classList.toggle("active", active);

  const [pause, remove] = actions.children;
  pause.hidden = complete || archived;
  remove.hidden = archived;
  pause.dataset.action = paused ? "resume" : "pause";
  labelAction(pause, paused ? "resumeDownload" : "pauseDownload");
  labelAction(remove, queue?.delete_on_remove ? "removeAndRecycle" : "removeDownload");
  for (const button of actions.children) button.disabled = pendingActions.has(file.id);
  return row;
}

rows.addEventListener("click", async (event) => {
  const button = event.target.closest("button[data-action]");
  const row = button?.closest("tr");
  if (!row || !downloadStatus || pendingActions.has(row.dataset.id)) return;
  const {id, provider} = row.dataset;
  const {action} = button.dataset;
  const queue = downloadStatus.queues.find((entry) => entry.provider === provider);
  const recycle = action === "remove" && Boolean(queue?.delete_on_remove);
  pendingActions.add(id);
  for (const control of button.parentElement.children) control.disabled = true;
  queueError.hidden = true;
  try {
    await submitJson("/api/v1/downloads/update-download", {provider, id, action, recycle});
    if (downloadStatus && action === "remove") {
      downloadStatus.files = downloadStatus.files.filter((file) => file.id !== id);
    }
  } catch (failure) {
    showMessage(queueError, failure.message);
    queueError.hidden = false;
  } finally {
    pendingActions.delete(id);
    if (current) renderDownloads();
  }
});

function labelResizeHandle(handle) {
  const column = text(handle.parentElement.dataset.column);
  handle.setAttribute("aria-label", text("resizeColumn").replace("{column}", column));
}

function enableColumnResizing() {
  const table = rows.closest("table");
  const defaults = getComputedStyle(table);
  const storageKey = "download-manager-column-widths";
  const minimums = {source: 80, file: 120, size: 80, progress: 150, speed: 90, status: 90};
  const maximum = 1600;
  let storedWidths;
  try {
    storedWidths = JSON.parse(localStorage.getItem(storageKey));
  } catch {
    // Resizing still works when browser storage is unavailable.
  }

  const widths = {};
  const resizeColumns = [];
  const fit = new ResizeObserver(() => {
    const available = table.parentElement.clientWidth;
    if (!available) return;
    const fixed = Number.parseInt(defaults.getPropertyValue("--task-actions-width"), 10);
    const preferred = resizeColumns.reduce((sum, col) => sum + col.preferred, fixed);
    const compact = resizeColumns.reduce((sum, col) => sum + col.compact, fixed);
    const ratio = Math.max(0, Math.min(1, (available - compact) / (preferred - compact)));
    for (const col of resizeColumns) col.setWidth(Math.floor(col.compact + ratio * (col.preferred - col.compact)));
  });
  function persistWidths() {
    try {
      localStorage.setItem(storageKey, JSON.stringify(widths));
    } catch {
      // Keep the current widths for this page when persistence is unavailable.
    }
  }

  for (const header of table.querySelectorAll("th[data-column]")) {
    const column = header.dataset.column;
    const minimum = minimums[column];
    const property = "--" + column + "-width";
    const handle = document.createElement("span");
    handle.className = "column-resize";
    handle.tabIndex = 0;
    handle.setAttribute("role", "separator");
    handle.setAttribute("aria-orientation", "vertical");
    handle.setAttribute("aria-valuemin", minimum);
    handle.setAttribute("aria-valuemax", maximum);
    header.append(handle);
    labelResizeHandle(handle);

    function setWidth(requested) {
      const width = Math.max(minimum, Math.min(maximum, Math.round(requested)));
      widths[column] = width;
      table.style.setProperty(property, width + "px");
      handle.setAttribute("aria-valuenow", width);
    }

    const savedWidth = storedWidths?.[column];
    const preferred = Number.parseInt(defaults.getPropertyValue(property), 10);
    const compact = {source: 110, file: 164, size: 96, progress: 164, speed: 112, status: 120}[column];
    resizeColumns.push({setWidth, preferred, compact});
    setWidth(Number.isFinite(savedWidth) ? savedWidth : preferred);

    let drag;
    handle.addEventListener("pointerdown", (event) => {
      if (event.button !== 0 || drag) return;
      event.preventDefault();
      fit.disconnect();
      handle.setPointerCapture(event.pointerId);
      drag = {pointer: event.pointerId, x: event.clientX, width: widths[column]};
    });
    handle.addEventListener("pointermove", (event) => {
      if (drag?.pointer === event.pointerId) setWidth(drag.width + event.clientX - drag.x);
    });
    handle.addEventListener("lostpointercapture", (event) => {
      if (drag?.pointer !== event.pointerId) return;
      drag = undefined;
      persistWidths();
    });
    handle.addEventListener("keydown", (event) => {
      if (event.key !== "ArrowLeft" && event.key !== "ArrowRight") return;
      event.preventDefault();
      fit.disconnect();
      setWidth(widths[column] + (event.key === "ArrowRight" ? 10 : -10));
      persistWidths();
    });
  }
  if (!storedWidths) fit.observe(table.parentElement);
}

function renderSummary(pending, downloaded, showCompleted) {
  const counts = {
    total: pending.length,
    active: pending.filter((file) => file.status === "active" || file.status === "retrying").length,
    queued: pending.filter((file) => file.status === "queued").length,
    paused: pending.filter((file) => file.status === "paused").length,
    failed: pending.filter((file) => file.status === "failed").length,
    downloaded,
  };
  const number = new Intl.NumberFormat(language);
  for (const [kind, total] of Object.entries(counts)) {
    const count = document.querySelector("#summary-" + kind);
    count.textContent = number.format(total);
    count.parentElement.classList.toggle("is-zero", total === 0);
  }
  document.querySelector("#summary-downloaded").parentElement.hidden = !showCompleted;
}

function renderDownloads() {
  if (!current || !downloadStatus) return;
  renderProviders();
  const pending = downloadStatus.files.filter((file) => !file.completion);
  const showCompleted = filterValue() === "all";
  renderSummary(pending, downloadStatus.files.length - pending.length, showCompleted);
  const previous = new Map(Array.from(rows.rows, (row) => [row.dataset.id, row]));
  let position = rows.firstElementChild;
  const files = showCompleted ? downloadStatus.files : pending;
  for (const file of files) {
    const row = renderFile(file, previous.get(file.id));
    previous.delete(file.id);
    if (row !== position) rows.insertBefore(row, position);
    position = row.nextElementSibling;
  }
  for (const row of previous.values()) row.remove();
  emptyState.hidden = files.length > 0;
  showMessage(empty, setupRequired() ? "saveToStart" : "noDownloads");
}

let refreshTimer;
let refreshGeneration = 0;

async function refresh() {
  clearTimeout(refreshTimer);
  const request = ++refreshGeneration;
  try {
    if (document.hidden) return;
    if (performance.now() >= renewAt) await refreshSession("sessionExpired", true);
    if (passwordDialog.open) return;
    if (!session || session.account_setup) {
      await refreshSession();
    }
    if (!session?.username) return;
    const generation = sessionGeneration;
    const [response, xunleiResponse, downloadsResponse] = await Promise.all([
      postJson("/api/v1/baidu/settings", {}),
      postJson("/api/v1/xunlei/settings", {}),
      postJson("/api/v1/downloads/status", {include_completed: filterValue() === "all"}),
    ]);
    if (request !== refreshGeneration || generation !== sessionGeneration) return;
    if (response.status === 401 || xunleiResponse.status === 401 || downloadsResponse.status === 401) {
      await refreshSession("sessionExpired", true);
      return;
    }
    if (!response.ok || !xunleiResponse.ok || !downloadsResponse.ok) throw new Error();
    const [baidu, xunlei, nextDownloads] = await Promise.all([response.json(), xunleiResponse.json(), downloadsResponse.json()]);
    if (request !== refreshGeneration || generation !== sessionGeneration || passwordDialog.open) return;
    if (dialog.open) {
      if (smsBusy || Object.values(providers).some((form) => form.querySelector(".primary").disabled)) return;
      downloadStatus = nextDownloads;
      for (const config of [baidu, xunlei]) {
        if (current[config.provider].has_tokens !== config.has_tokens) {
          current[config.provider].has_tokens = config.has_tokens;
          current[config.provider].setup_required = config.setup_required;
          updateCredentialFields(config.provider, config);
        }
      }
      for (const key of ["membership", "auto_refresh", "expires_at", "renewal_error", "has_client"]) current.xunlei[key] = xunlei[key];
      renderCloudLogin();
      return;
    }
    current = {baidu, xunlei};
    downloadStatus = nextDownloads;
    settingsButton.disabled = false;
    renderDownloads();
    if (setupRequired() && !setupShown) {
      setupShown = true;
      openSettings();
    }
  } catch {
    if (request !== refreshGeneration) return;
    if (dialog.open && current) {
      for (const queue of downloadStatus.queues) Object.assign(queue, {login_state: "unknown", checked_at: null});
      renderCloudLogin();
    }
    if (session?.username) showPhase("reconnecting", "reconnecting");
    else showMessage(loginMessage, "reconnecting");
  } finally {
    if (request === refreshGeneration) refreshTimer = setTimeout(refresh, 1000);
  }
}

downloadFilter.addEventListener("change", () => {
  renderDownloads();
  refresh();
});
enableColumnResizing();
refresh();
