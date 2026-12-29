const isDev = document.documentElement.dataset.channel === "dev";
const preference = (key) => (isDev ? "seika_admin_dev_" : "seika_admin_") + key;

const state = {
  token: sessionStorage.getItem(preference("token")) || "",
  challengeToken: "",
  activeTab: "overview",
  revision: 0,
  logs: null,
  en: {},
  current: {},
};

function parseIni(raw) {
  const text = raw.replace(/^\uFEFF/, "");
  const out = {};
  for (const line of text.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith(";")) continue;
    const eq = trimmed.indexOf("=");
    if (eq === -1) continue;
    const id = Number(trimmed.slice(0, eq).trim());
    if (!Number.isInteger(id)) continue;
    const rest = trimmed.slice(eq + 1);
    const second = rest.indexOf("=");
    const val = (second === -1 ? rest : rest.slice(second + 1)).trim();
    if (val) out[id] = val;
  }
  return out;
}

function placeholders(str) {
  return [...str.matchAll(/\{([^}]+)\}/g)].map((m) => m[1]).sort().join(",");
}

function t(id, vars = {}) {
  const en = state.en[id] || "";
  const cand = state.current[id];
  let text = cand && (!en || placeholders(en) === placeholders(cand)) ? cand : en;
  for (const [k, v] of Object.entries(vars)) {
    text = text.replaceAll(`{${k}}`, String(v));
  }
  return text;
}

function labelControl(el) {
  const text = t(el.dataset.label || el.dataset.placeholder);
  if (!text) return;
  el.setAttribute("aria-label", text);
  if (el.dataset.placeholder) el.placeholder = text;
  else if (el.tagName === "IMG") el.alt = text;
  else if (el.tagName !== "NAV") el.title = text;
}

function applyTranslations() {
  for (const el of document.querySelectorAll("[data-label],[data-placeholder]")) labelControl(el);
  document.title = (t(1) || "Seika Admin") + (isDev ? " dev" : "");
  byId("menu-title").textContent = document.title;
  byId("invite-hours").placeholder = t(42);
  for (const el of document.querySelectorAll("[data-i18n]")) {
    const id = Number(el.dataset.i18n);
    const val = t(id);
    if (val) el.textContent = val;
  }
}

let languageRevision = 0;

async function readCatalog(name) {
  const response = await fetch("/admin/languages/" + name + ".ini");
  if (!response.ok) throw new RequestError();
  return parseIni(await response.text());
}

async function loadLanguage(choice) {
  const revision = ++languageRevision;
  localStorage.setItem(preference("lang"), choice);
  const russian = choice === "ru" || (choice === "auto" && /^ru(?:-|_|$)/i.test(navigator.language));
  let current;
  try {
    if (!state.en[1]) state.en = await readCatalog("English");
    current = russian ? await readCatalog("Russian") : state.en;
  } catch {
    if (revision !== languageRevision) return;
    current = state.en;
    showAlert("[SEIKA-ADMIN-1003] " + (state.en[153] || "Could not load the language file."));
    if (!state.en[1]) return;
  }
  if (revision !== languageRevision) return;
  state.current = current;
  document.documentElement.lang = current === state.en ? "en" : "ru";
  applyTranslations();
  if (state.token) {
    setSignedIn(true);
    await refreshActiveTab();
  }
}

const systemDark = matchMedia("(prefers-color-scheme: dark)");

function updateThemeIcon() {
  const scheme = document.documentElement.dataset.theme;
  const dark = scheme === "dark" || scheme === "rose-black" || (scheme === "system" && systemDark.matches);
  byId("theme-picker").querySelector("svg").replaceWith(icon(dark ? "sun" : "moon"));
}

function applyTheme(theme) {
  themeSelect.value = theme;
  if (!themeSelect.value) themeSelect.value = "system";
  document.documentElement.dataset.theme = themeSelect.value;
  updateThemeIcon();
  localStorage.setItem(preference("theme"), themeSelect.value);
}

function showAlert(msg) {
  const box = document.getElementById("alert-box");
  if (!msg) {
    box.classList.add("hidden");
    box.textContent = "";
    return;
  }
  box.textContent = msg;
  box.classList.remove("hidden");
}

class RequestError extends Error {}

function handle(action) {
  return async (event) => {
    try {
      await action(event);
    } catch (error) {
      if (!(error instanceof RequestError)) throw error;
    }
  };
}

function apiMessage(data, statusText) {
  if (document.documentElement.lang === "en") return data.message || statusText;
  const code = {
    "SEIKA-SRV-1001": 154, "SEIKA-SRV-1002": 155, "SEIKA-SRV-1005": 156,
    "SEIKA-SRV-1006": 157, "SEIKA-SRV-1007": 158, "SEIKA-SRV-1008": 159,
    "SEIKA-SRV-1009": 100, "SEIKA-SRV-1010": 160, "SEIKA-SRV-1011": 61,
    "SEIKA-SRV-2001": 161, "SEIKA-SRV-2002": 162, "SEIKA-SRV-2003": 163,
    "SEIKA-SRV-9001": 164, "SEIKA-SRV-9002": 165,
  }[data.code];
  if (code === 164 && data.message?.startsWith("Username ")) return t(166);
  if (code === 164 && data.message?.startsWith("Password ")) return t(167);
  return t(code || 168) || data.message || statusText;
}

async function api(path, options = {}) {
  const headers = { "Content-Type": "application/json", ...(options.headers || {}) };
  if (state.token) headers["Authorization"] = `Bearer ${state.token}`;
  const token = state.token;
  let res;
  try {
    res = await fetch(path, { ...options, headers });
  } catch (error) {
    if (token === state.token && !options.signal?.aborted) showAlert("[SEIKA-ADMIN-1001] " + t(90));
    throw new RequestError(t(90), { cause: error });
  }
  const data = await res.json().catch(() => ({}));
  if (token !== state.token || options.signal?.aborted) throw new RequestError();
  if (!res.ok) {
    if (res.status === 401 && state.token) {
      logout();
    }
    const errText = t(56, { code: data.code || res.status, message: apiMessage(data, res.statusText) });
    showAlert(errText);
    throw new RequestError(errText);
  }
  return data;
}

function setSignedIn(signedIn) {
  document.body.classList.toggle("signed-in", signedIn);
  document.getElementById("login-view").classList.toggle("hidden", signedIn);
  document.getElementById("dashboard-view").classList.toggle("hidden", !signedIn);
  document.querySelector(".brand").disabled = !signedIn;
  byId("btn-profile").classList.toggle("hidden", !signedIn);
  if (signedIn && !byId("btn-profile").childElementCount) updateAccount();
  const host = byId(signedIn ? "preferences" : "controls");
  if (byId("language-picker").parentElement !== host) host.prepend(byId("language-picker"));
}

function clearCredentials() {
  state.challengeToken = "";
  for (const id of ["login-password", "totp-code", "new-password"]) document.getElementById(id).value = "";
  document.getElementById("totp-secret-text").textContent = "";
  document.getElementById("totp-qr-img").removeAttribute("src");
  document.getElementById("totp-setup-box").classList.add("hidden");
}

function logout() {
  closeDialog(document.querySelector("dialog[open]"));
  byId("admin-account").replaceChildren();
  byId("btn-profile").replaceChildren();
  byId("create-user-form").reset();
  byId("create-invite-form").reset();
  state.token = "";
  state.revision++;
  state.logs = null;
  showAlert("");
  showTab("overview");
  byId("server-domain").classList.add("hidden");
  byId("new-invite-box").classList.add("hidden");
  for (const id of ["new-invite-code", "server-domain", "overview-grid", "server-info", "calls", "accounts", "events", "activity"]) {
    byId(id).replaceChildren();
  }
  for (const tbody of document.querySelectorAll("tbody")) tbody.replaceChildren();
  clearCredentials();
  sessionStorage.removeItem(preference("token"));
  document.getElementById("login-form").classList.remove("hidden");
  document.getElementById("totp-form").classList.add("hidden");
  setSignedIn(false);
}

const byId = (id) => document.getElementById(id);

function node(tag, name = "", text) {
  const el = document.createElement(tag);
  if (name) el.className = name;
  if (text != null) el.textContent = text;
  return el;
}

function svg(tag, attrs) {
  const el = document.createElementNS("http://www.w3.org/2000/svg", tag);
  for (const [k, v] of Object.entries(attrs)) el.setAttribute(k, v);
  return el;
}

function icon(name) {
  const el = svg("svg", { viewBox: "0 0 24 24", class: "icon", "aria-hidden": true });
  el.append(svg("use", { href: "#icon-" + name }));
  return el;
}

function initials(user) {
  const label = user.display_name || user.username;
  const chars = label.trim().split(/\s+/).slice(0, 2).map((w) => Array.from(w)[0]).join("");
  return node("span", "avatar", chars.toLocaleUpperCase());
}

function stat(section, label, value) {
  const card = node("button", "stat " + section);
  card.dataset.go = section;
  const caption = node("span", "stat-label");
  caption.textContent = t(section === "invites" ? 13 : label);
  if (section === "invites") {
    card.title = t(label);
    card.setAttribute("aria-label", t(label) + " · " + value);
  }
  const figure = node("span", "figure");
  figure.append(node("strong", "", value), icon("arrow"));
  card.append(caption, figure);
  return card;
}

function renderServer(data) {
  byId("server-domain").textContent = data.domain;
  byId("server-domain").classList.remove("hidden");
  const mode = { open: 80, invite: 81, disabled: 82 }[data.registration_mode];
  const days = new Intl.PluralRules(document.documentElement.lang).select(data.file_ttl_days);
  const info = [
    [58, data.version],
    [105, mode ? t(mode) : data.registration_mode],
    [107, `${data.max_file_size_mb} ${t(96)}`],
    [104, data.file_ttl_days ? `${data.file_ttl_days} ${t({ one: 145, few: 146 }[days] || 109)}` : t(42)],
    [106, data.push_modes?.join(", ") || "—"],
  ];
  byId("server-info").replaceChildren(...info.map(([label, value]) => {
    const line = node("div");
    line.append(node("dt", "", t(label)), node("dd", "", value));
    return line;
  }));
  byId("calls").textContent = data.counts.active_calls;
}

function eventInfo(event) {
  const action = {
    "admin.user.create": [83, "user-plus"], "admin.user.update": [84, "users"],
    "admin.user.delete": [85, "remove"], "admin.invite.create": [86, "invites"],
    "admin.invite.delete": [87, "invites"], "admin.chat.delete": [88, "chats"],
    "admin.bot.delete": [89, "bots"],
  };
  if (event.action === "admin.user.update") {
    if (event.details?.reset_totp) return [t(131), "reset"];
    if (typeof event.details?.is_disabled === "boolean") {
      return event.details.is_disabled ? [t(132), "lock"] : [t(133), "unlock"];
    }
  }
  const [id, glyph] = action[event.action] || [null, "audit"];
  return [t(id) || event.action, glyph];
}

function formatDate(raw, options) {
  return new Date(raw).toLocaleString(document.documentElement.lang, options);
}

function day(raw) {
  const today = new Date();
  const stamp = new Date(raw).toDateString();
  if (stamp === today.toDateString()) return t(129);
  today.setDate(today.getDate() - 1);
  if (stamp === today.toDateString()) return t(130);
  return formatDate(raw, { day: "numeric", month: "short" });
}

function clock(raw) {
  return formatDate(raw, { hour: "2-digit", minute: "2-digit", hourCycle: "h23" });
}

function summary(title, subtitle) {
  const label = node("span", "summary");
  label.append(node("b", "", title), node("small", "", subtitle));
  return label;
}

function updateAccount(user) {
  const admin = user?.username ? user : { username: "", display_name: t(93) };
  byId("btn-profile").replaceChildren(initials(admin));
  byId("admin-account").replaceChildren(initials(admin),
    summary(admin.display_name || admin.username, admin.username ? "@" + admin.username : ""), icon("shield"));
}

function recent(target, entries, draw) {
  const el = byId(target);
  el.replaceChildren();
  if (!entries?.length) {
    el.append(node("p", "empty", t(entries ? 75 : 101)));
    return;
  }
  for (const entry of entries.slice(0, 4)) {
    const row = node("button", "entry");
    row.setAttribute("aria-haspopup", "dialog");
    draw(entry, row);
    el.append(row);
  }
}

function eventRow(event, row) {
  const [title, glyph] = eventInfo(event);
  const mark = node("span", "avatar");
  mark.append(icon(glyph));
  const time = node("time", "", clock(event.created_at));
  time.dateTime = event.created_at;
  time.title = formatDate(event.created_at);
  row.append(mark, summary(title, event.target_id || event.target_type), time);
  row.onclick = () => auditDetails(event);
}

function userRow(user, row) {
  row.append(initials(user), summary(user.display_name || user.username, "@" + user.username), icon("next"));
  row.onclick = () => userDetails(user);
}

// The audit endpoint provides the latest 100 events. Earlier dates may be incomplete.
function drawActivity() {
  const panel = byId("activity");
  const logs = state.logs;
  if (!logs) {
    panel.replaceChildren(node("p", "empty", t(101)));
    return;
  }
  const days = Number(byId("period").value);
  const today = new Date();
  const dates = Array.from({ length: days }, (_, i) =>
    new Date(today.getFullYear(), today.getMonth(), today.getDate() - days + 1 + i));
  const hits = new Map(dates.map((date) => [date.toDateString(), 0]));
  for (const log of logs) {
    const key = new Date(log.created_at).toDateString();
    if (hits.has(key)) hits.set(key, hits.get(key) + 1);
  }
  const count = Array.from(hits.values());
  const cap = Math.max(4, Math.ceil(Math.max(...count) / 4) * 4);
  const total = node("p", "total");
  const sum = count.reduce((a, b) => a + b, 0);
  const form = new Intl.PluralRules(document.documentElement.lang).select(sum);
  const range = new Intl.DateTimeFormat(document.documentElement.lang, { day: "numeric", month: "short" });
  total.append(node("strong", "", sum), t({ one: 98, few: 108 }[form] || 73),
    node("span", "date-range", range.format(dates[0]) + " – " + range.format(today)));
  const chart = node("div", "chart");
  chart.style.setProperty("--step", (100 / (days - 1)) + "%");
  const axis = node("div", "ticks");
  for (let i = 4; i >= 0; i--) {
    axis.append(node("span", "", i * cap / 4));
  }
  const points = count.map((x, i) => [i * 600 / (days - 1), 150 - (150 * x / cap)]);
  const graph = svg("svg", { viewBox: "0 0 600 150", preserveAspectRatio: "none", "aria-hidden": true });
  const fade = svg("linearGradient", { id: "fade", x2: "0%", y2: "100%" });
  fade.append(svg("stop", { offset: 0, "stop-color": "currentColor", "stop-opacity": .21 }),
    svg("stop", { offset: 1, "stop-color": "currentColor", "stop-opacity": 0 }));
  const path = "M" + points.map((point) => point.join(" ")).join(" L");
  graph.append(fade, svg("path", { d: path + " V150 H0 Z", fill: "url(#fade)" }),
    svg("path", { d: path, fill: "none", stroke: "currentColor", "stroke-width": 2, "vector-effect": "non-scaling-stroke" }));
  chart.append(axis, graph);
  dates.forEach((date, i) => {
    const label = formatDate(date, { day: "numeric", month: "short" });
    const text = label + " · " + count[i];
    const mark = node("span", "point");
    mark.style.left = (i * 100 / (days - 1)) + "%";
    mark.style.setProperty("--y", (100 * count[i] / cap) + "%");
    mark.tabIndex = 0;
    mark.setAttribute("role", "img");
    mark.setAttribute("aria-label", text);
    const tick = days === 7 ? formatDate(date, { weekday: "short" }) : date.getDate();
    mark.append(node("span", "date", tick), node("span", "tip", text));
    chart.append(mark);
  });
  panel.replaceChildren(total, chart);
  if (logs.length === 100) panel.append(node("small", "hint", t(74)));
}

async function renderOverview() {
  const token = state.token;
  const revision = ++state.revision;
  const data = await api("/admin/api/v1/overview");
  if (revision !== state.revision || token !== state.token) return;
  const { users, chats, bots, open_invites } = data.counts;
  renderServer(data);
  byId("overview-grid").replaceChildren(stat("users", 12, users), stat("chats", 14, chats),
    stat("bots", 15, bots), stat("invites", 27, open_invites));
  const [audit, people] = await Promise.allSettled([
    api("/admin/api/v1/audit"), api("/admin/api/v1/users"),
  ]);
  if (revision !== state.revision || token !== state.token) return;
  state.logs = audit.value;
  drawActivity();
  recent("events", state.logs, eventRow);
  recent("accounts", people.value, userRow);
  updateAccount(people.value?.find(user => user.is_root));
}

function openDialog(id) {
  const panel = byId(id + "-dialog");
  showAlert("");
  panel.querySelector(".card-head").after(byId("alert-box"));
  panel.showModal();
  panel.scrollTop = 0;
  panel.querySelector("input:not([readonly])")?.focus({ preventScroll: true });
}

function closeDialog(panel) {
  if (!panel?.open) return;
  panel.close();
  document.querySelector("main").prepend(byId("alert-box"));
  if (panel.id === "menu-dialog") {
    byId("controls").before(byId("tabs-nav"));
    byId("btn-menu").setAttribute("aria-expanded", "false");
  } else if (panel.id === "user-dialog") {
    byId("new-password").value = "";
  } else if (panel.id === "detail-dialog") {
    for (const id of ["detail-title", "detail-fields", "detail-actions"]) byId(id).replaceChildren();
  }
}

function detail(title, fields, actions = []) {
  byId("detail-title").textContent = title;
  const list = byId("detail-fields");
  list.replaceChildren(...fields.map(([id, value]) => {
    const row = node("div");
    const field = node("dd");
    field.append(value);
    row.append(node("dt", "", t(id)), field);
    return row;
  }));
  const buttons = byId("detail-actions");
  buttons.replaceChildren(...actions.map(([label, glyph, action]) => {
    const btn = node("button", glyph === "remove" ? "option danger" : "option");
    btn.append(icon(glyph), t(label));
    btn.onclick = () => {
      byId("detail-title").textContent = t(label) + "?";
      list.replaceChildren(node("p", "", title));
      const cancel = node("button", "btn secondary", t(143));
      const confirm = node("button", "btn primary", t(label));
      const controls = node("div", "confirm");
      controls.append(cancel, confirm);
      buttons.replaceChildren(controls);
      cancel.onclick = () => closeDialog(byId("detail-dialog"));
      confirm.onclick = handle(async () => {
        confirm.disabled = true;
        try {
          await action();
          if (confirm.isConnected) closeDialog(byId("detail-dialog"));
          await refreshActiveTab();
        } finally {
          confirm.disabled = false;
        }
      });
      cancel.focus();
    };
    return btn;
  }));
  openDialog("detail");
}

function deletion(section, id) {
  return [section === "invites" ? 37 : 36, "remove", () =>
    api("/admin/api/v1/" + section + "/" + id, { method: "DELETE" })];
}

function userDetails(user) {
  const patch = (change) => api("/admin/api/v1/users/" + user.id, {
    method: "PATCH", body: JSON.stringify(change),
  });
  const actions = user.is_root ? [] : [
    [user.is_disabled ? 34 : 33, user.is_disabled ? "unlock" : "lock", () => patch({ is_disabled: !user.is_disabled })],
    [35, "reset", () => patch({ reset_totp: true })],
    deletion("users", user.id),
  ];
  detail(user.display_name || user.username, [
    [45, t(user.is_root ? 93 : 78)], [43, badge(user.is_disabled ? 53 : 52, !user.is_disabled)], [48, "@" + user.username],
  ], actions);
}

function auditDetails(entry) {
  detail(eventInfo(entry)[0], [
    [139, entry.target_type + ":" + entry.target_id], [49, formatDate(entry.created_at)], [142, entry.action],
  ]);
}

function badge(id, enabled) {
  return node("span", enabled ? "enabled" : "disabled", t(id));
}

function renderTable(section, entries, draw, append = false) {
  const body = byId(section + "-table").tBodies[0];
  if (!append) body.replaceChildren();
  if (!append && !entries.length) {
    const cell = node("td", "empty", t(75));
    cell.colSpan = 4;
    body.insertRow().append(cell);
  }
  for (const entry of entries) {
    const { name, glyph, fields, open } = draw(entry);
    const row = body.insertRow();
    const label = node("div", "identity");
    if (section === "users") {
      label.append(initials(entry), summary(name, "@" + entry.username));
    } else {
      label.append(icon(glyph), node("b", "", name));
    }
    row.insertCell().append(label);
    for (const value of fields) row.insertCell().append(value);
    const btn = node("button", "row-actions");
    btn.setAttribute("aria-label", t(44) + " · " + name);
    btn.setAttribute("aria-haspopup", "dialog");
    btn.append(icon(section === "audit" ? "next" : "more"));
    row.insertCell().append(btn);
    row.onclick = open;
  }
}

async function renderUsers() {
  const users = await api("/admin/api/v1/users");
  updateAccount(users.find(user => user.is_root));
  renderTable("users", users, user => ({
    name: user.display_name || user.username,
    fields: [t(user.is_root ? 93 : 78), badge(user.is_disabled ? 53 : 52, !user.is_disabled)],
    open: () => userDetails(user),
  }));
}

const listRows = {
  invites(item) {
    const expired = item.expires_at && new Date(item.expires_at) <= new Date();
    const status = item.used_at ? 140 : expired ? 79 : 141;
    return {
      name: item.code_preview, glyph: "invites",
      fields: [day(item.created_at), badge(status, status === 141)],
      open: () => detail(item.code_preview,
        [[122, formatDate(item.created_at)], [43, badge(status, status === 141)]], [deletion("invites", item.id)]),
    };
  },
  chats(item) {
    const name = item.name || item.id;
    const mode = { owner: t(94), communist: t(95) }[item.governance_mode] || item.governance_mode;
    const members = node("span", "members", item.member_count);
    members.dataset.heading = t(47);
    return {
      name, glyph: "chats", fields: [mode, members],
      open: () => detail(name, [[46, mode], [47, item.member_count]], [deletion("chats", item.id)]),
    };
  },
  bots(item) {
    const username = item.username ? "@" + item.username : "—";
    return {
      name: item.name, glyph: "bots", fields: [username, day(item.created_at)],
      open: () => detail(item.name, [[136, username], [137, formatDate(item.created_at)]], [deletion("bots", item.id)]),
    };
  },
};

const search = byId("list-search");
const more = byId("btn-more");
let listRequest;
let searchTimer;
let cursor;

function resetList() {
  clearTimeout(searchTimer);
  listRequest?.abort();
  cursor = null;
  more.classList.add("hidden");
  byId("list-count").textContent = "";
  if (listRows[state.activeTab]) byId(state.activeTab + "-table").tBodies[0].replaceChildren();
}

async function loadList(append = false) {
  const section = state.activeTab;
  if (!listRows[section] || (append && !cursor)) return;
  clearTimeout(searchTimer);
  listRequest?.abort();
  const request = listRequest = new AbortController();
  const size = 50;
  const params = new URLSearchParams({ q: search.value.trim(), limit: size + 1 });
  if (append) {
    // Keep the original timestamp, including the server's sub-millisecond precision.
    params.set("before", cursor.created_at);
    params.set("before_id", cursor.id);
  }
  showAlert("");
  more.disabled = true;
  try {
    const rows = await api("/admin/api/v1/" + section + "?" + params, { signal: request.signal });
    if (request.signal.aborted) return;
    const page = rows.slice(0, size);
    const shown = (append ? cursor.shown : 0) + page.length;
    renderTable(section, page, listRows[section], append);
    byId("list-count").textContent = t(148, { count: shown });
    const last = page.at(-1);
    cursor = rows.length > size ? { id: last.id, created_at: last.created_at, shown } : null;
    more.classList.toggle("hidden", !cursor);
  } finally {
    if (request === listRequest) more.disabled = false;
  }
}

search.oninput = () => {
  resetList();
  searchTimer = setTimeout(handle(() => loadList()), 220);
};
more.onclick = handle(() => loadList(true));

async function renderAudit() {
  const logs = await api("/admin/api/v1/audit");
  renderTable("audit", logs, entry => {
    const [name, glyph] = eventInfo(entry);
    return {
      name, glyph, fields: [entry.target_id || entry.target_type, day(entry.created_at) + " · " + clock(entry.created_at)],
      open: () => auditDetails(entry),
    };
  });
}

async function refreshActiveTab() {
  if (listRows[state.activeTab]) return loadList();
  const loaders = {
    overview: renderOverview,
    users: renderUsers,
    audit: renderAudit,
  };
  showAlert("");
  await loaders[state.activeTab]();
}

document.getElementById("login-form").addEventListener("submit", handle(async (e) => {
  e.preventDefault();
  showAlert("");
  const username = document.getElementById("login-username").value.trim();
  const password = document.getElementById("login-password").value;
  const data = await api("/admin/api/v1/auth/login", {
    method: "POST",
    body: JSON.stringify({ username, password }),
  });
  clearCredentials();
  state.challengeToken = data.challenge_token;
  document.getElementById("login-form").classList.add("hidden");
  document.getElementById("totp-form").classList.remove("hidden");
  byId("totp-code").focus();
  const setupBox = document.getElementById("totp-setup-box");
  const qrWrap = document.getElementById("totp-qr-wrap");
  const qrImg = document.getElementById("totp-qr-img");
  if (data.totp_secret) {
    setupBox.classList.remove("hidden");
    document.getElementById("totp-secret-text").textContent = data.totp_secret;
    if (data.totp_qr_svg) {
      qrImg.src = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(data.totp_qr_svg)}`;
      qrWrap.classList.remove("hidden");
    } else {
      qrImg.removeAttribute("src");
      qrWrap.classList.add("hidden");
    }
  } else {
    setupBox.classList.add("hidden");
    qrImg.removeAttribute("src");
    qrWrap.classList.add("hidden");
  }
}));

document.getElementById("totp-form").addEventListener("submit", handle(async (e) => {
  e.preventDefault();
  showAlert("");
  const code = document.getElementById("totp-code").value.trim();
  const data = await api("/admin/api/v1/auth/totp/verify", {
    method: "POST",
    body: JSON.stringify({ challenge_token: state.challengeToken, code }),
  });
  if (!data.user || !data.user.is_root) {
    showAlert(t(56, { code: "SEIKA-SRV-1009", message: t(100) }));
    return;
  }
  clearCredentials();
  state.token = data.access_token;
  sessionStorage.setItem(preference("token"), state.token);
  updateAccount(data.user);
  setSignedIn(true);
  await refreshActiveTab();
}));

document.getElementById("create-user-form").addEventListener("submit", handle(async (e) => {
  e.preventDefault();
  showAlert("");
  const username = document.getElementById("new-username").value.trim();
  const display_name = document.getElementById("new-display-name").value.trim() || undefined;
  const gender = document.getElementById("new-gender").value;
  const password = document.getElementById("new-password").value;
  await api("/admin/api/v1/users", {
    method: "POST",
    body: JSON.stringify({ username, display_name, gender, password }),
  });
  e.target.reset();
  closeDialog(byId("user-dialog"));
  await renderUsers();
}));

document.getElementById("create-invite-form").addEventListener("submit", handle(async (e) => {
  e.preventDefault();
  showAlert("");
  const rawHours = document.getElementById("invite-hours").value.trim();
  const expires_hours = rawHours ? Number(rawHours) : undefined;
  const data = await api("/admin/api/v1/invites", {
    method: "POST",
    body: JSON.stringify({ expires_hours }),
  });
  if (!byId("invite-dialog").open) openDialog("invite");
  byId("invite-title").textContent = t(134);
  byId("create-invite-form").classList.add("hidden");
  document.getElementById("new-invite-code").textContent = data.code;
  document.getElementById("new-invite-box").classList.remove("hidden");
  byId("btn-copy-invite").focus();
  await refreshActiveTab();
}));

function copyCode(button, source) {
  const btn = byId(button);
  btn.onclick = handle(async () => {
    const code = byId(source).textContent;
    if (!code) return;
    try {
      await navigator.clipboard.writeText(code);
      btn.textContent = t(41);
      setTimeout(() => { btn.textContent = t(40); }, 1500);
    } catch {
      showAlert("[SEIKA-ADMIN-1002] " + t(113));
    }
  });
}

copyCode("btn-copy-invite", "new-invite-code");
copyCode("btn-copy-totp", "totp-secret-text");

function showTab(name) {
  closeDialog(byId("menu-dialog"));
  state.activeTab = name;
  resetList();
  search.value = "";
  byId("list-tools").classList.toggle("hidden", !listRows[name]);
  search.dataset.placeholder = { invites: 150, bots: 151 }[name] || 147;
  labelControl(search);
  for (const tab of document.querySelectorAll(".tab")) {
    const active = tab.dataset.tab === name;
    tab.classList.toggle("active", active);
    if (active) {
      tab.setAttribute("aria-current", "page");
      const key = { overview: 65, audit: 135 }[name] || tab.querySelector("span").dataset.i18n;
      byId("page-title").dataset.i18n = key;
      byId("page-title").textContent = t(key);
    } else tab.removeAttribute("aria-current");
  }
  for (const panel of document.querySelectorAll(".tab-panel")) {
    panel.classList.toggle("hidden", panel.id !== "tab-" + name);
  }
  byId("btn-invite").classList.toggle("hidden", name !== "overview" && name !== "invites");
  byId("btn-user").classList.toggle("hidden", name !== "users");
  window.scrollTo(0, 0);
}

function setupNavigation() {
  const grip = byId("resize");
  const widthKey = preference("width");
  const menu = byId("btn-menu");
  let preferredWidth = Number(localStorage.getItem(widthKey)) || 300;
  const maxWidth = () => Math.max(212, Math.min(332, Math.floor(document.documentElement.clientWidth * .92)));
  function resize(value) {
    const width = Math.round(Math.min(maxWidth(), Math.max(212, value)));
    document.documentElement.style.setProperty("--rail", width + "px");
    grip.setAttribute("aria-valuemax", maxWidth());
    grip.setAttribute("aria-valuenow", width);
  }
  function rememberWidth() {
    preferredWidth = Number(grip.getAttribute("aria-valuenow"));
    localStorage.setItem(widthKey, preferredWidth);
  }
  resize(preferredWidth);
  grip.setAttribute("aria-valuemin", 212);
  window.addEventListener("resize", () => {
    resize(preferredWidth);
    if (!menu.offsetWidth) closeDialog(byId("menu-dialog"));
  });
  grip.onpointerdown = (event) => {
    if (event.button === 0) grip.setPointerCapture(event.pointerId);
  };
  grip.onpointermove = (event) => {
    if (grip.hasPointerCapture(event.pointerId)) resize(event.clientX);
  };
  grip.onlostpointercapture = rememberWidth;
  grip.onkeydown = (event) => {
    const delta = { ArrowLeft: -12, ArrowRight: 12 }[event.key];
    if (!delta) return;
    event.preventDefault();
    resize(Number(grip.getAttribute("aria-valuenow")) + delta);
    rememberWidth();
  };
  menu.onclick = () => {
    grip.before(byId("tabs-nav"));
    menu.setAttribute("aria-expanded", "true");
    openDialog("menu");
  };
  document.addEventListener("click", handle(async (e) => {
    const btn = e.target.closest("[data-tab], [data-go]");
    if (!btn || !state.token) return;
    const drawer = byId("menu-dialog").open;
    showTab(btn.dataset.go || btn.dataset.tab);
    if (drawer) byId("page-title").focus();
    await refreshActiveTab();
  }));
}

for (const el of document.querySelectorAll("[data-icon]")) el.prepend(icon(el.dataset.icon));
for (const dialog of document.querySelectorAll("dialog")) {
  dialog.querySelector(".close").onclick = () => closeDialog(dialog);
  dialog.oncancel = (event) => {
    event.preventDefault();
    closeDialog(dialog);
  };
  dialog.onclick = (event) => {
    if (event.target !== dialog) return;
    const rect = dialog.getBoundingClientRect();
    if (event.clientX < rect.left || event.clientX > rect.right ||
        event.clientY < rect.top || event.clientY > rect.bottom) closeDialog(dialog);
  };
}
byId("btn-profile").onclick = () => openDialog("profile");
byId("btn-user").onclick = () => openDialog("user");
byId("btn-invite").onclick = () => {
  byId("invite-title").textContent = t(128);
  byId("create-invite-form").classList.remove("hidden");
  byId("new-invite-box").classList.add("hidden");
  byId("new-invite-code").textContent = "";
  openDialog("invite");
};
systemDark.addEventListener("change", updateThemeIcon);
setupNavigation();
byId("period").onchange = drawActivity;

document.getElementById("btn-refresh").addEventListener("click", handle(refreshActiveTab));
document.getElementById("btn-logout").addEventListener("click", logout);

const langSelect = document.getElementById("lang-select");
const themeSelect = document.getElementById("theme-select");
langSelect.addEventListener("change", handle(() => loadLanguage(langSelect.value)));
themeSelect.addEventListener("change", () => applyTheme(themeSelect.value));
window.addEventListener("languagechange", handle(() => {
  if (langSelect.value === "auto") return loadLanguage("auto");
}));

applyTheme(localStorage.getItem(preference("theme")) || "system");

const savedLang = localStorage.getItem(preference("lang")) || "auto";
langSelect.value = savedLang;
handle(() => loadLanguage(savedLang))();
