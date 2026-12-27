const state = {
  token: sessionStorage.getItem("seika_admin_token") || "",
  challengeToken: "",
  activeTab: "overview",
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

function applyTranslations() {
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
  if (state.token) await refreshActiveTab();
}

function applyTheme(theme) {
  localStorage.setItem("seika_admin_theme", theme);
  document.documentElement.dataset.theme = theme;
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

async function api(path, options = {}) {
  const headers = { "Content-Type": "application/json", ...(options.headers || {}) };
  if (state.token) headers["Authorization"] = `Bearer ${state.token}`;
  const res = await fetch(path, { ...options, headers });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) {
    if (res.status === 401 && state.token) {
      logout();
    }
    const errText = t(56, { code: data.code || res.status, message: data.message || res.statusText });
    showAlert(errText);
    throw new Error(errText);
  }
  showAlert("");
  return data;
}

function setSignedIn(signedIn) {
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
  clearCredentials();
  sessionStorage.removeItem("seika_admin_token");
  document.getElementById("login-form").classList.remove("hidden");
  document.getElementById("totp-form").classList.add("hidden");
  setSignedIn(false);
}

async function renderOverview() {
  const data = await api("/admin/api/v1/overview");
  const grid = document.getElementById("overview-grid");
  const cards = [
    [t(58), data.version],
    [t(22), data.domain],
    [t(23), data.registration_mode],
    [t(24), `${data.max_file_size_mb} MB`],
    [t(25), data.file_ttl_days === 0 ? t(42) : `${data.file_ttl_days} ${t(60)}`],
    [t(57), (data.push_modes || []).join(", ")],
    [t(12), data.counts.users],
    [t(14), data.counts.chats],
    [t(15), data.counts.bots],
    [t(26), data.counts.active_calls],
    [t(27), data.counts.open_invites],
  ];
  grid.innerHTML = "";
  for (const [label, value] of cards) {
    const div = document.createElement("div");
    div.className = "stat-card";
    div.innerHTML = `<div class="stat-label"></div><div class="stat-value"></div>`;
    div.querySelector(".stat-label").textContent = label;
    div.querySelector(".stat-value").textContent = String(value);
    grid.appendChild(div);
  }
}

async function renderUsers() {
  const users = await api("/admin/api/v1/users");
  const tbody = document.querySelector("#users-table tbody");
  tbody.innerHTML = "";
  for (const u of users) {
    const tr = document.createElement("tr");
    const actions = document.createElement("td");
    actions.className = "actions-cell";

    if (!u.is_root) {
      const btnToggle = document.createElement("button");
      btnToggle.className = "btn secondary small";
      btnToggle.textContent = u.is_disabled ? t(34) : t(33);
      btnToggle.onclick = async () => {
        await api(`/admin/api/v1/users/${u.id}`, {
          method: "PATCH",
          body: JSON.stringify({ is_disabled: !u.is_disabled }),
        });
        await renderUsers();
      };
      actions.appendChild(btnToggle);

      const btnReset = document.createElement("button");
      btnReset.className = "btn secondary small";
      btnReset.textContent = t(35);
      btnReset.onclick = async () => {
        await api(`/admin/api/v1/users/${u.id}`, {
          method: "PATCH",
          body: JSON.stringify({ reset_totp: true }),
        });
        await renderUsers();
      };
      actions.appendChild(btnReset);

      const btnDel = document.createElement("button");
      btnDel.className = "btn danger small";
      btnDel.textContent = t(36);
      btnDel.onclick = async () => {
        await api(`/admin/api/v1/users/${u.id}`, { method: "DELETE" });
        await renderUsers();
      };
      actions.appendChild(btnDel);
    }

    for (const text of [
      u.username,
      u.display_name,
      u.is_root ? "root" : "member",
      u.is_disabled ? t(53) : t(52),
    ]) {
      const td = document.createElement("td");
      td.textContent = text;
      tr.appendChild(td);
    }
    tr.appendChild(actions);
    tbody.appendChild(tr);
  }
}

async function renderInvites() {
  const invites = await api("/admin/api/v1/invites");
  const tbody = document.querySelector("#invites-table tbody");
  tbody.innerHTML = "";
  for (const inv of invites) {
    const tr = document.createElement("tr");
    const status = inv.used_at ? t(54) : t(55);
    for (const text of [inv.code_preview, status, new Date(inv.created_at).toLocaleString()]) {
      const td = document.createElement("td");
      td.textContent = text;
      tr.appendChild(td);
    }
    const tdAct = document.createElement("td");
    const btn = document.createElement("button");
    btn.className = "btn danger small";
    btn.textContent = t(37);
    btn.onclick = async () => {
      await api(`/admin/api/v1/invites/${inv.id}`, { method: "DELETE" });
      await renderInvites();
    };
    tdAct.appendChild(btn);
    tr.appendChild(tdAct);
    tbody.appendChild(tr);
  }
}

async function renderChats() {
  const chats = await api("/admin/api/v1/chats");
  const tbody = document.querySelector("#chats-table tbody");
  tbody.innerHTML = "";
  for (const c of chats) {
    const tr = document.createElement("tr");
    for (const text of [c.name || c.id, c.governance_mode, String(c.member_count)]) {
      const td = document.createElement("td");
      td.textContent = text;
      tr.appendChild(td);
    }
    const tdAct = document.createElement("td");
    const btn = document.createElement("button");
    btn.className = "btn danger small";
    btn.textContent = t(36);
    btn.onclick = async () => {
      await api(`/admin/api/v1/chats/${c.id}`, { method: "DELETE" });
      await renderChats();
    };
    tdAct.appendChild(btn);
    tr.appendChild(tdAct);
    tbody.appendChild(tr);
  }
}

async function renderBots() {
  const bots = await api("/admin/api/v1/bots");
  const tbody = document.querySelector("#bots-table tbody");
  tbody.innerHTML = "";
  for (const b of bots) {
    const tr = document.createElement("tr");
    for (const text of [
      b.name,
      b.username || "—",
      new Date(b.created_at).toLocaleString(),
    ]) {
      const td = document.createElement("td");
      td.textContent = text;
      tr.appendChild(td);
    }
    const tdAct = document.createElement("td");
    const btn = document.createElement("button");
    btn.className = "btn danger small";
    btn.textContent = t(36);
    btn.onclick = async () => {
      await api(`/admin/api/v1/bots/${b.id}`, { method: "DELETE" });
      await renderBots();
    };
    tdAct.appendChild(btn);
    tr.appendChild(tdAct);
    tbody.appendChild(tr);
  }
}

async function renderAudit() {
  const logs = await api("/admin/api/v1/audit");
  const tbody = document.querySelector("#audit-table tbody");
  tbody.innerHTML = "";
  for (const l of logs) {
    const tr = document.createElement("tr");
    for (const text of [
      new Date(l.created_at).toLocaleString(),
      l.action,
      `${l.target_type}:${l.target_id}`,
    ]) {
      const td = document.createElement("td");
      td.textContent = text;
      tr.appendChild(td);
    }
    tbody.appendChild(tr);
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
  await loaders[state.activeTab]();
}

document.getElementById("login-form").addEventListener("submit", async (e) => {
  e.preventDefault();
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
});

document.getElementById("totp-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const code = document.getElementById("totp-code").value.trim();
  const data = await api("/admin/api/v1/auth/totp/verify", {
    method: "POST",
    body: JSON.stringify({ challenge_token: state.challengeToken, code }),
  });
  if (!data.user || !data.user.is_root) {
    showAlert(t(56, { code: "SEIKA-SRV-1009", message: "Root privileges required" }));
    return;
  }
  clearCredentials();
  state.token = data.access_token;
  sessionStorage.setItem("seika_admin_token", state.token);
  setSignedIn(true);
  await refreshActiveTab();
});

document.getElementById("create-user-form").addEventListener("submit", async (e) => {
  e.preventDefault();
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
});

document.getElementById("create-invite-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const rawHours = document.getElementById("invite-hours").value.trim();
  const expires_hours = rawHours ? Number(rawHours) : undefined;
  const data = await api("/admin/api/v1/invites", {
    method: "POST",
    body: JSON.stringify({ expires_hours }),
  });
  document.getElementById("new-invite-code").textContent = data.code;
  document.getElementById("new-invite-box").classList.remove("hidden");
  await renderInvites();
});

document.getElementById("btn-copy-totp").addEventListener("click", async () => {
  const secret = document.getElementById("totp-secret-text").textContent;
  if (!secret) return;
  await navigator.clipboard.writeText(secret);
  const btn = document.getElementById("btn-copy-totp");
  btn.textContent = t(41);
  setTimeout(() => {
    btn.textContent = t(40);
  }, 1500);
});

document.getElementById("btn-copy-invite").addEventListener("click", async () => {
  const code = document.getElementById("new-invite-code").textContent;
  await navigator.clipboard.writeText(code);
  document.getElementById("btn-copy-invite").textContent = t(41);
  setTimeout(() => {
    document.getElementById("btn-copy-invite").textContent = t(40);
  }, 1500);
});

document.getElementById("tabs-nav").addEventListener("click", async (e) => {
  const btn = e.target.closest(".tab");
  if (!btn) return;
  state.activeTab = btn.dataset.tab;
  for (const tab of document.querySelectorAll(".tab")) {
    tab.classList.toggle("active", tab === btn);
  }
  for (const panel of document.querySelectorAll(".tab-panel")) {
    panel.classList.toggle("hidden", panel.id !== `tab-${state.activeTab}`);
  }
  await refreshActiveTab();
});

document.getElementById("btn-refresh").addEventListener("click", () => refreshActiveTab());
document.getElementById("btn-logout").addEventListener("click", logout);

const langSelect = document.getElementById("lang-select");
const themeSelect = document.getElementById("theme-select");
langSelect.addEventListener("change", () => loadLanguage(langSelect.value));
themeSelect.addEventListener("change", () => applyTheme(themeSelect.value));

const savedTheme = localStorage.getItem("seika_admin_theme") || "system";
themeSelect.value = savedTheme;
applyTheme(savedTheme);

const savedLang = localStorage.getItem("seika_admin_lang") || "auto";
langSelect.value = savedLang;
loadLanguage(savedLang).then(() => {
  if (state.token) {
    setSignedIn(true);
  }
});
