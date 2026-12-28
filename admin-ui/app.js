const state = {
  token: sessionStorage.getItem("seika_admin_token") || "",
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
  document.title = t(1) || "Seika Admin";
  for (const el of document.querySelectorAll("[data-i18n]")) {
    const id = Number(el.dataset.i18n);
    const val = t(id);
    if (val) el.textContent = val;
  }
}

async function loadLanguage(choice) {
  localStorage.setItem("seika_admin_lang", choice);
  const enRes = await fetch("/admin/languages/English.ini");
  state.en = enRes.ok ? parseIni(await enRes.text()) : {};
  let resolved = choice;
  if (choice === "auto") {
    resolved = (navigator.language || "en").toLowerCase().startsWith("ru") ? "ru" : "en";
  }
  if (resolved === "ru") {
    const ruRes = await fetch("/admin/languages/Russian.ini");
    state.current = ruRes.ok ? parseIni(await ruRes.text()) : state.en;
    document.documentElement.lang = "ru";
  } else {
    state.current = state.en;
    document.documentElement.lang = "en";
  }
  applyTranslations();
  if (state.token) {
    setSignedIn(true);
    await refreshActiveTab();
  }
}

function applyTheme(theme) {
  themeSelect.value = theme;
  if (!themeSelect.value) themeSelect.value = "system";
  document.documentElement.dataset.theme = themeSelect.value;
  localStorage.setItem("seika_admin_theme", themeSelect.value);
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

async function api(path, options = {}) {
  const headers = { "Content-Type": "application/json", ...(options.headers || {}) };
  if (state.token) headers["Authorization"] = `Bearer ${state.token}`;
  const token = state.token;
  let res;
  try {
    res = await fetch(path, { ...options, headers });
  } catch (error) {
    if (token === state.token) showAlert(t(90));
    throw new RequestError(t(90), { cause: error });
  }
  const data = await res.json().catch(() => ({}));
  if (token !== state.token) throw new RequestError();
  if (!res.ok) {
    if (res.status === 401 && state.token) {
      logout();
    }
    const errText = t(56, { code: data.code || res.status, message: data.message || res.statusText });
    showAlert(errText);
    throw new RequestError(errText);
  }
  return data;
}

function setSignedIn(signedIn) {
  document.body.classList.toggle("signed-in", signedIn);
  document.getElementById("login-view").classList.toggle("hidden", signedIn);
  document.getElementById("dashboard-view").classList.toggle("hidden", !signedIn);
  document.getElementById("btn-logout").classList.toggle("hidden", !signedIn);
}

function clearCredentials() {
  state.challengeToken = "";
  for (const id of ["login-password", "totp-code", "new-password"]) document.getElementById(id).value = "";
  document.getElementById("totp-secret-text").textContent = "";
  document.getElementById("totp-qr-img").removeAttribute("src");
  document.getElementById("totp-setup-box").classList.add("hidden");
}

function logout() {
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
  sessionStorage.removeItem("seika_admin_token");
  document.getElementById("login-form").classList.remove("hidden");
  document.getElementById("totp-form").classList.add("hidden");
  setSignedIn(false);
}

const byId = (id) => document.getElementById(id);
const paths = {
  overview: "M3 3h7v8H3zM14 3h7v5h-7zM3 15h7v6H3zM14 12h7v9h-7z",
  users: "M15 20v-1a5 5 0 0 0-5-5H7a5 5 0 0 0-5 5v1M12 7a3.5 3.5 0 1 1-7 0 3.5 3.5 0 0 1 7 0M16 4a3.5 3.5 0 0 1 0 7m2 3a5 5 0 0 1 4 5v1",
  invites: "M2 5h20v4a3 3 0 0 0 0 6v4H2v-4a3 3 0 0 0 0-6zM14 5v2m0 4v2m0 4v2",
  chats: "M3 3h13v11H8l-5 4zM10 17v1h6l5 3V8h-2",
  bots: "M7 6h10q3 0 3 3v8q0 3-3 3H7q-3 0-3-3V9q0-3 3-3M12 2v4M2 11v4m20-4v4M9 11v2m6-2v2m-5 3h4",
  audit: "M3 11a9 9 0 1 1 2 7M3 5v6h6m3-4v6l4 2",
  menu: "M3 6h18M3 12h18M3 18h18",
  language: "M21.5 12a9.5 9.5 0 1 1-19 0 9.5 9.5 0 0 1 19 0M2.5 12h19M12 2.5c-5.5 5-5.5 14 0 19 5.5-5 5.5-14 0-19",
  theme: "M12 2C6 2 2 7 2 12s4 10 10 10c2 0 3-2 2-4s0-3 2-3h2c3 0 4-2 4-5 0-5-5-8-10-8ZM6 12h.2M9 7h.2M14 6h.2M18 10h.2",
  logout: "M10 4H4v16h6M9 12h12m-5-5 5 5-5 5",
  shield: "M12 2c2 2 6 3.5 8 4v6q0 7-8 10-8-3-8-10V6c2-.5 6-2 8-4ZM8.5 12l2 2 5-5",
  refresh: "M3 10a9 9 0 0 1 17-2m0-5v5h-5m6 6a9 9 0 0 1-17 2m0 5v-5h5",
  plus: "M5 12h14M12 5v14",
  server: "M3 3h18v7H3zM3 14h18v7H3zM7 6.5h1M7 17.5h1",
  right: "M5 12h14m-6-6 6 6-6 6",
  phone: "M6 3H4Q1 3 3 9q3 9 12 12 6 2 6-1v-3q0-1-2-2l-3-1-2 2q-4-2-6-6l2-2-1-3Q8 3 6 3Z",
};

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
  el.append(svg("path", { d: paths[name] }));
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
  figure.append(node("strong", "", value), icon("right"));
  card.append(caption, figure);
  return card;
}

function renderServer(data) {
  byId("server-domain").textContent = data.domain;
  byId("server-domain").classList.remove("hidden");
  const mode = { open: 80, invite: 81, disabled: 82 }[data.registration_mode];
  const info = [
    [58, data.version],
    [105, mode ? t(mode) : data.registration_mode],
    [107, `${data.max_file_size_mb} ${t(96)}`],
    [104, data.file_ttl_days ? `${data.file_ttl_days} ${t(109)}` : t(42)],
    [106, data.push_modes?.join(", ") || "—"],
  ];
  byId("server-info").replaceChildren(...info.map(([label, value]) => {
    const line = node("div");
    line.append(node("dt", "", t(label)), node("dd", "", value));
    return line;
  }));
  byId("calls").textContent = data.counts.active_calls;
}

const actions = {
  "admin.user.create": 83, "admin.user.update": 84, "admin.user.delete": 85,
  "admin.invite.create": 86, "admin.invite.delete": 87,
  "admin.chat.delete": 88, "admin.bot.delete": 89,
};

function formatDate(raw, options) {
  return new Date(raw).toLocaleString(document.documentElement.lang, options);
}

function recent(target, entries, draw) {
  const el = byId(target);
  el.replaceChildren();
  if (!entries?.length) {
    el.append(node("p", "empty", t(entries ? 75 : 101)));
    return;
  }
  for (const entry of entries.slice(0, 5)) {
    const row = node("div", "entry");
    draw(entry, row);
    el.append(row);
  }
}

function eventRow(event, row) {
  const type = { user: "users", chat: "chats", bot: "bots", invite: "invites" }[event.target_type] || "audit";
  const mark = node("span", "avatar " + type);
  mark.append(icon(type));
  const label = node("span", "summary");
  label.append(node("b", "", t(actions[event.action]) || event.action));
  label.append(node("small", "", event.target_id || event.target_type));
  const time = formatDate(event.created_at, { day: "numeric", month: "short", hour: "2-digit", minute: "2-digit" });
  row.append(mark, label, node("time", "", time));
}

function userRow(user, row) {
  const name = node("span", "summary");
  name.append(node("b", "", user.display_name || user.username), node("small", "", "@" + user.username));
  row.append(initials(user), name);
  if (user.is_disabled) row.append(node("small", "disabled", t(53)));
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
    node("span", "date-range", range.formatRange(dates[0], today)));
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
}

function appendRow(body, row) {
  const headings = body.parentElement.tHead.rows[0].cells;
  for (const cell of row.cells) cell.dataset.heading = headings[cell.cellIndex].textContent;
  body.append(row);
}

function prepareTable(name, entries) {
  const table = byId(name + "-table");
  const body = table.tBodies[0];
  body.replaceChildren();
  if (!entries.length) {
    const cell = node("td", "empty", t(75));
    cell.colSpan = table.tHead.rows[0].cells.length;
    body.insertRow().append(cell);
  }
  return body;
}

async function renderUsers() {
  const users = await api("/admin/api/v1/users");
  const tbody = prepareTable("users", users);
  for (const u of users) {
    const tr = document.createElement("tr");
    const actions = document.createElement("td");
    actions.className = "actions-cell";

    if (!u.is_root) {
      const btnToggle = document.createElement("button");
      btnToggle.className = "btn secondary small";
      btnToggle.textContent = u.is_disabled ? t(34) : t(33);
      btnToggle.onclick = handle(async () => {
        await api(`/admin/api/v1/users/${u.id}`, {
          method: "PATCH",
          body: JSON.stringify({ is_disabled: !u.is_disabled }),
        });
        await renderUsers();
      });
      actions.appendChild(btnToggle);

      const btnReset = document.createElement("button");
      btnReset.className = "btn secondary small";
      btnReset.textContent = t(35);
      btnReset.onclick = handle(async () => {
        await api(`/admin/api/v1/users/${u.id}`, {
          method: "PATCH",
          body: JSON.stringify({ reset_totp: true }),
        });
        await renderUsers();
      });
      actions.appendChild(btnReset);

      const btnDel = document.createElement("button");
      btnDel.className = "btn danger small";
      btnDel.textContent = t(36);
      btnDel.onclick = handle(async () => {
        await api(`/admin/api/v1/users/${u.id}`, { method: "DELETE" });
        await renderUsers();
      });
      actions.appendChild(btnDel);
    }

    const user = node("div", "identity");
    user.append(initials(u), node("b", "", u.username));
    tr.insertCell().append(user);
    tr.append(node("td", "", u.display_name), node("td", "", u.is_root ? t(93) : t(78)));
    tr.insertCell().append(node("span", u.is_disabled ? "disabled" : "enabled", u.is_disabled ? t(53) : t(52)));
    tr.appendChild(actions);
    appendRow(tbody, tr);
  }
}

async function renderInvites() {
  const invites = await api("/admin/api/v1/invites");
  const tbody = prepareTable("invites", invites);
  for (const inv of invites) {
    const tr = document.createElement("tr");
    const expired = inv.expires_at && new Date(inv.expires_at) <= new Date();
    const status = inv.used_at ? 54 : expired ? 79 : 55;
    tr.append(node("td", "", inv.code_preview));
    tr.insertCell().append(node("span", status === 55 ? "enabled" : "disabled", t(status)));
    tr.append(node("td", "", formatDate(inv.created_at)));
    const tdAct = document.createElement("td");
    const btn = document.createElement("button");
    btn.className = "btn danger small";
    btn.textContent = t(37);
    btn.onclick = handle(async () => {
      await api(`/admin/api/v1/invites/${inv.id}`, { method: "DELETE" });
      await renderInvites();
    });
    tdAct.appendChild(btn);
    tr.appendChild(tdAct);
    appendRow(tbody, tr);
  }
}

async function renderChats() {
  const chats = await api("/admin/api/v1/chats");
  const tbody = prepareTable("chats", chats);
  for (const c of chats) {
    const tr = document.createElement("tr");
    const mode = { owner: t(94), communist: t(95) }[c.governance_mode];
    for (const text of [c.name || c.id, mode || c.governance_mode, String(c.member_count)]) {
      const td = document.createElement("td");
      td.textContent = text;
      tr.appendChild(td);
    }
    const tdAct = document.createElement("td");
    const btn = document.createElement("button");
    btn.className = "btn danger small";
    btn.textContent = t(36);
    btn.onclick = handle(async () => {
      await api(`/admin/api/v1/chats/${c.id}`, { method: "DELETE" });
      await renderChats();
    });
    tdAct.appendChild(btn);
    tr.appendChild(tdAct);
    appendRow(tbody, tr);
  }
}

async function renderBots() {
  const bots = await api("/admin/api/v1/bots");
  const tbody = prepareTable("bots", bots);
  for (const b of bots) {
    const tr = document.createElement("tr");
    for (const text of [
      b.name,
      b.username || "—",
      formatDate(b.created_at),
    ]) {
      const td = document.createElement("td");
      td.textContent = text;
      tr.appendChild(td);
    }
    const tdAct = document.createElement("td");
    const btn = document.createElement("button");
    btn.className = "btn danger small";
    btn.textContent = t(36);
    btn.onclick = handle(async () => {
      await api(`/admin/api/v1/bots/${b.id}`, { method: "DELETE" });
      await renderBots();
    });
    tdAct.appendChild(btn);
    tr.appendChild(tdAct);
    appendRow(tbody, tr);
  }
}

async function renderAudit() {
  const logs = await api("/admin/api/v1/audit");
  const tbody = prepareTable("audit", logs);
  for (const l of logs) {
    const tr = document.createElement("tr");
    for (const text of [
      formatDate(l.created_at),
      l.action,
      `${l.target_type}:${l.target_id}`,
    ]) {
      const td = document.createElement("td");
      td.textContent = text;
      tr.appendChild(td);
    }
    appendRow(tbody, tr);
  }
}

async function refreshActiveTab() {
  const loaders = {
    overview: renderOverview,
    users: renderUsers,
    invites: renderInvites,
    chats: renderChats,
    bots: renderBots,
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
  sessionStorage.setItem("seika_admin_token", state.token);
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
  document.getElementById("new-invite-code").textContent = data.code;
  document.getElementById("new-invite-box").classList.remove("hidden");
  await renderInvites();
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
      showAlert(t(113));
    }
  });
}

copyCode("btn-copy-invite", "new-invite-code");
copyCode("btn-copy-totp", "totp-secret-text");

function toggleMenu(open) {
  document.body.classList.toggle("menu-open", open);
  const menu = byId("btn-menu");
  menu.setAttribute("aria-expanded", String(open));
  menu.dataset.label = open ? 112 : 111;
  labelControl(menu);
}

function showTab(name) {
  toggleMenu(false);
  state.activeTab = name;
  for (const tab of document.querySelectorAll(".tab")) {
    const active = tab.dataset.tab === name;
    tab.classList.toggle("active", active);
    if (active) {
      tab.setAttribute("aria-current", "page");
      const key = name === "overview" ? 65 : tab.querySelector("span").dataset.i18n;
      byId("page-title").dataset.i18n = key;
      byId("page-title").textContent = t(key);
    } else tab.removeAttribute("aria-current");
  }
  for (const panel of document.querySelectorAll(".tab-panel")) {
    panel.classList.toggle("hidden", panel.id !== "tab-" + name);
  }
  byId("btn-invite").classList.toggle("hidden", name !== "overview");
  window.scrollTo(0, 0);
}

function setupNavigation() {
  const grip = byId("resize");
  const widthKey = "seika_admin_width";
  const menu = byId("btn-menu");
  let preferredWidth = Number(localStorage.getItem(widthKey)) || 244;
  const maxWidth = () => Math.max(212, Math.min(332, document.documentElement.clientWidth - 16));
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
    if (!menu.offsetWidth) toggleMenu(false);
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
  menu.onclick = () => toggleMenu(!document.body.classList.contains("menu-open"));
  document.addEventListener("focusin", (event) => {
    if (document.body.classList.contains("menu-open") && !event.target.closest("#tabs-nav, #btn-menu")) {
      toggleMenu(false);
    }
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && document.body.classList.contains("menu-open")) {
      toggleMenu(false);
      byId("btn-menu").focus();
    }
  });
  document.addEventListener("click", handle(async (e) => {
    if (!e.target.closest("#tabs-nav, #btn-menu")) toggleMenu(false);
    const btn = e.target.closest("[data-tab], [data-go]");
    if (!btn || !state.token) return;
    showTab(btn.dataset.go || btn.dataset.tab);
    await refreshActiveTab();
  }));
}

for (const el of document.querySelectorAll("[data-icon]")) el.prepend(icon(el.dataset.icon));
setupNavigation();
byId("period").onchange = drawActivity;


document.getElementById("btn-refresh").addEventListener("click", handle(refreshActiveTab));
document.getElementById("btn-logout").addEventListener("click", logout);

const langSelect = document.getElementById("lang-select");
const themeSelect = document.getElementById("theme-select");
langSelect.addEventListener("change", handle(() => loadLanguage(langSelect.value)));
themeSelect.addEventListener("change", () => applyTheme(themeSelect.value));

applyTheme(localStorage.getItem("seika_admin_theme") || "system");

const savedLang = localStorage.getItem("seika_admin_lang") || "auto";
langSelect.value = savedLang;
handle(() => loadLanguage(savedLang))();
