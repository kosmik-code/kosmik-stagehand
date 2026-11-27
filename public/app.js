// Control page: polls /api/state and drives the API. No framework, no build step.
import { t, initialLanguage, setLanguage, getLanguage } from "/i18n.js";

const $ = (s, r = document) => r.querySelector(s);
const SVG = "http://www.w3.org/2000/svg";
let S = null;
let serverVersion = null; // the app version first seen; a new one after an update reloads the page
let updateSig = "";
const UPDATE_DISMISS_KEY = "sh-update-dismissed";
const TABS = ["status", "programs", "check", "settings"];
let tab = "status";

export function h(tag, props = {}, ...kids) {
  const el = tag.startsWith("svg:") ? document.createElementNS(SVG, tag.slice(4)) : document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (v == null || v === false) continue;
    if (k === "class") el.setAttribute("class", v);
    else if (k === "text") el.textContent = v;
    else if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (k === "checked" || k === "value") el[k] = v;
    else el.setAttribute(k, v === true ? "" : v);
  }
  for (const kid of kids.flat()) if (kid != null && kid !== false) el.append(kid);
  return el;
}

class ApiError extends Error {
  constructor(message, data) {
    super(message);
    this.data = data;
  }
}

export async function api(path, method = "GET", body) {
  const res = await fetch(path, {
    method,
    headers: body ? { "Content-Type": "application/json" } : {},
    body: body ? JSON.stringify(body) : undefined,
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new ApiError(data.errors?.join("; ") || data.error || `HTTP ${res.status}`, data);
  if (data.version) apply(data);
  return data;
}

const store = {
  get(k) {
    try {
      return localStorage.getItem(k);
    } catch {
      return null;
    }
  },
  set(k, v) {
    try {
      localStorage.setItem(k, v);
    } catch {
      // not remembered
    }
  },
};

export function toast(text, tone = "ok") {
  const box = $("#toast");
  box.textContent = text;
  box.className = `toast tone-${tone}`;
  box.hidden = false;
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => (box.hidden = true), tone === "ok" ? 3000 : 6000);
}

// ---------------------------------------------------------------- language

function applyLanguage(lang, remember) {
  setLanguage(lang, remember);
  document.querySelectorAll("[data-i18n]").forEach((el) => (el.textContent = t(el.dataset.i18n)));
  document.querySelectorAll("[data-i18n-attr]").forEach((el) => {
    for (const pair of el.dataset.i18nAttr.split(";")) {
      const [attr, key] = pair.split(":");
      el.setAttribute(attr, t(key));
    }
  });
  document.querySelectorAll("#lang-switch button").forEach((b) => {
    const on = b.dataset.lang === getLanguage();
    b.classList.toggle("active", on);
    b.setAttribute("aria-pressed", String(on));
  });
  window.KosmikUI?.mountLooks($("#looks"), { studio: t("look.studio"), daylight: t("look.daylight"), pixel: t("look.pixel") });
  if (S) apply(S, true);
}
document.querySelectorAll("#lang-switch button").forEach((b) => b.addEventListener("click", () => applyLanguage(b.dataset.lang, true)));

// ---------------------------------------------------------------- tabs

function setTab(next) {
  tab = TABS.includes(next) ? next : "status";
  document.querySelectorAll("[data-panel]").forEach((p) => (p.hidden = p.dataset.panel !== tab));
  document.querySelectorAll("[data-tab]").forEach((a) => {
    const on = a.dataset.tab === tab;
    a.classList.toggle("active", on);
    if (on) a.setAttribute("aria-current", "page");
    else a.removeAttribute("aria-current");
  });
}
addEventListener("hashchange", () => setTab(location.hash.slice(1)));

// ---------------------------------------------------------------- state

function renderPill() {
  const pill = $("#obs");
  if (!S) {
    pill.className = "pill tone-bad";
    pill.firstElementChild.textContent = t("app.offline");
    return;
  }
  const open = Boolean(S.obs?.running);
  pill.className = `pill tone-${open ? "ok" : "warn"}`;
  pill.firstElementChild.textContent = t(open ? "obs.running" : "obs.closed");
}

function apply(state, force = false) {
  if (serverVersion && state.version !== serverVersion) return location.reload();
  serverVersion = state.version;
  S = state;
  renderPill();
  renderUpdate(force);
}

function renderUpdate(force = false) {
  const box = $("#update");
  const u = S?.update;
  const sig = JSON.stringify(u ?? null) + getLanguage();
  if (sig === updateSig && !force) return;
  updateSig = sig;
  if (u?.state === "installing") {
    box.hidden = false;
    return box.replaceChildren(
      h("strong", { text: t("update.installing", { version: u.latest?.version ?? "" }) }),
      h("span", { text: t("update.restarting") }),
    );
  }
  const key = u?.state === "available" ? `${u.url}|${u.latest?.version}` : "";
  box.hidden = !key || store.get(UPDATE_DISMISS_KEY) === key;
  if (box.hidden) return box.replaceChildren();
  box.replaceChildren(
    h("strong", { text: t("update.title") }),
    h("span", { text: t("update.version", { version: u.latest.version }) }),
    h("span", { text: t(u.error ? "update.failed" : u.install ? "update.how" : "update.howDownload") }),
    h("a", { href: u.url, target: "_blank", rel: "noopener noreferrer", text: t(u.install && !u.error ? "update.changes" : "update.download") }),
    u.install
      ? h("button", { type: "button", class: "small primary", text: t(u.error ? "update.retry" : "update.install"), onclick: async (e) => {
          const button = e.currentTarget;
          button.disabled = true;
          try {
            await api("/api/update/install", "POST", {});
          } catch {
            button.disabled = false;
          }
        } })
      : null,
    h("button", { type: "button", class: "small", text: t("update.dismiss"), onclick: () => {
      store.set(UPDATE_DISMISS_KEY, key);
      renderUpdate(true);
    } }),
  );
}

async function poll() {
  try {
    apply(await (await fetch("/api/state")).json());
  } catch {
    S = null;
    renderPill();
  }
  setTimeout(poll, 1500);
}

applyLanguage(initialLanguage(), false);
setTab(location.hash.slice(1));
poll();
