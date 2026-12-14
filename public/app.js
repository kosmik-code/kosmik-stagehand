// Control page: polls /api/state and drives the API. No framework, no build step.
import { t, initialLanguage, setLanguage, getLanguage, has } from "/i18n.js";

const $ = (s, r = document) => r.querySelector(s);
const SVG = "http://www.w3.org/2000/svg";
let S = null;
let serverVersion = null; // the app version first seen; a new one after an update reloads the page
let updateSig = "";
const UPDATE_DISMISS_KEY = "sh-update-dismissed";
const TABS = ["status", "programs", "check", "settings"];
let tab = "status";
const enc = encodeURIComponent;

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
  constructor(message, data, status) {
    super(message);
    this.data = data;
    this.status = status;
  }
}

export async function api(path, method = "GET", body) {
  const res = await fetch(path, {
    method,
    headers: body ? { "Content-Type": "application/json" } : {},
    body: body ? JSON.stringify(body) : undefined,
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new ApiError(data.errors?.join("; ") || data.error || `HTTP ${res.status}`, data, res.status);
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
  if (next !== tab) cancelCapture();
  tab = TABS.includes(next) ? next : "status";
  document.querySelectorAll("[data-panel]").forEach((p) => (p.hidden = p.dataset.panel !== tab));
  document.querySelectorAll("[data-tab]").forEach((a) => {
    const on = a.dataset.tab === tab;
    a.classList.toggle("active", on);
    if (on) a.setAttribute("aria-current", "page");
    else a.removeAttribute("aria-current");
  });
  if (tab === "programs") loadPresets();
  if (tab === "settings") loadHooks();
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
  renderBoard(force);
  renderPrograms(force);
  renderSettings(force);
  renderHooks(force);
  renderHotkeys(force);
  renderCheck(force);
  if (force) renderEdit();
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

// ---------------------------------------------------------------- server errors

/** "app:tool.wait.value: out_of_range" -> { field: "wait.value", code: "out_of_range" }. */
function errorParts(err) {
  const i = String(err).lastIndexOf(": ");
  const where = i < 0 ? "" : err.slice(0, i);
  const code = i < 0 ? String(err) : err.slice(i + 2);
  return { field: where.replace(/^(app|profile):[^.]*\.?/, ""), code };
}

function errorMessage(err) {
  const { field, code } = errorParts(err);
  if (field && has(`err.${field}.${code}`)) return t(`err.${field}.${code}`);
  return has(`err.${code}`) ? t(`err.${code}`) : String(err);
}

/** Server errors by form field; the ones no field shows go under "". */
function errorsByField(errors, fields) {
  const out = { "": [] };
  for (const err of errors ?? []) {
    const { field } = errorParts(err);
    const key = fields.includes(field) ? field : "";
    (out[key] ??= []).push(errorMessage(err));
  }
  return out;
}

function errorText(e) {
  if (e?.data?.errors) return e.data.errors.map(errorMessage).join(" ");
  if (e?.status === 404) return t("err.notFound");
  return t("err.save", { reason: e?.message ?? "" });
}

const fail = (e) => {
  toast(errorText(e), "bad");
  if (S) apply(S, true);
};

// ---------------------------------------------------------------- form parts

const getPath = (obj, path) => path.split(".").reduce((o, k) => o?.[k], obj);
function setPath(obj, path, v) {
  const keys = path.split(".");
  const last = keys.pop();
  keys.reduce((o, k) => o[k], obj)[last] = v;
}
const lines = (text) => text.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
const whole = (v) => {
  const n = parseInt(v, 10);
  return Number.isFinite(n) ? Math.min(Math.max(n, 0), 99999) : 0;
};
/** Explorer's "Copy as path" adds quotes. */
const unquote = (s) => String(s ?? "").trim().replace(/^"(.*)"$/, "$1").trim();

function field(id, label, control, hint, errs) {
  const msgs = errs?.[id] ?? [];
  const input = control.matches("input, select, textarea") ? control : control.querySelector("input, select, textarea") ?? control;
  input.id ||= `f-${id.replace(/\./g, "-")}`;
  return h("div", { class: `field${msgs.length ? " has-error" : ""}`, "data-field": id },
    h("label", { for: input.id, text: label }),
    control,
    hint ? h("span", { class: "hint", text: hint }) : null,
    ...msgs.map((m) => h("span", { class: "hint tone-bad", text: m })));
}

function checkField(label, checked, onchange, hint) {
  return h("div", { class: "field" },
    h("label", { class: "check" }, h("input", { type: "checkbox", checked, onchange: (e) => onchange(e.target.checked) }), label),
    hint ? h("span", { class: "hint", text: hint }) : null);
}

function select(options, value, onchange) {
  const el = h("select", { onchange: (e) => onchange(e.target.value) }, ...options.map(([v, text]) => h("option", { value: v, text })));
  el.value = value;
  return el;
}

function radios(name, label, options, value, onchange) {
  return h("div", { class: "seg", role: "radiogroup", "aria-label": label }, ...options.map(([v, text]) =>
    h("label", {}, h("input", { type: "radio", name, value: v, checked: v === value, onchange: () => onchange(v) }), text)));
}

/** A path box with "Browse…": Windows' Open dialog (shown by the app), starting at the current path. */
function withBrowse(input, titleKey, onPick) {
  const button = h("button", { type: "button", class: "browse", text: t("browse.button"), onclick: async () => {
    button.disabled = true;
    try {
      const { path } = await api("/api/browse", "POST", { current: unquote(input.value), title: t(titleKey) });
      if (path) {
        input.value = path;
        onPick(path);
      }
    } catch (e) {
      toast(t(e?.status === 409 ? "browse.busy" : "browse.failed"), "bad");
    } finally {
      button.disabled = false;
      input.focus();
    }
  } });
  return h("div", { class: "input-row" }, input, button);
}

/** "C:\…\Streamer.bot.exe" -> "Streamer.bot". */
const fileStem = (path) => path.split(/[\\/]/).pop().replace(/\.exe$/i, "");

/** The shield shown next to programs that start as administrator. */
function adminMark() {
  const label = t("board.admin");
  return h("svg:svg", { class: "admin-mark", viewBox: "0 0 16 16", role: "img", "aria-label": label },
    h("svg:title", { text: label }),
    h("svg:path", { d: "M8 1.2 2.6 3.3v4.1c0 3.2 2.2 5.9 5.4 7.1 3.2-1.2 5.4-3.9 5.4-7.1V3.3z", fill: "currentColor" }));
}

function errorBox(msgs) {
  return msgs?.length ? h("div", { class: "errors", role: "alert" }, ...msgs.map((m) => h("p", { class: "msg tone-bad", text: m }))) : null;
}

/** Rebuilds a box and puts the focus back on the control that had it (by data-key). */
function rebuild(box, ...kids) {
  const key = box.contains(document.activeElement) ? document.activeElement.dataset.key : null;
  box.replaceChildren(...kids.filter((k) => k != null && k !== false));
  if (key) box.querySelector(`[data-key="${CSS.escape(key)}"]`)?.focus();
}

// ---------------------------------------------------------------- status tab: the board

let starterSig = "";
let boardSig = "";
const RUN_TONE = { running: "ok", skipped: "ok", starting: "warn", closing: "warn", failed: "bad" };
// A close that didn't end the program (or had to force it) is worth a look.
const FORCE_CLOSE_MESSAGES = new Set(["still_open", "no_window", "force_failed"]);
const SHOWABLE = new Set(["running", "skipped", "failed", "starting"]);
const MSG_TONE = { still_open: "warn", no_window: "warn", force_failed: "warn", close_access_denied: "warn", killed: "warn" };
const CLOSING_ERR = "programs are being closed";
/** States with a pid Stagehand may close (the server's rule for Close and Restart). */
const CLOSABLE = new Set(["running", "skipped", "failed"]);
/** States in which Start would do nothing useful. */
const NO_START = new Set(["running", "skipped", "starting", "closing"]);
/** A board button was just pressed and its answer hasn't come yet. */
let acting = false;
/** The board's "Other programs" section is open (kept across rebuilds). */
let othersOpen = false;
/** data-key of a board control that lost the focus because it got disabled: it gets it back once enabled. */
let pendingFocus = null;
/** Each program's last shown state, so changes can be read out. */
let shownStates = new Map();

document.addEventListener("focusin", (e) => {
  if (pendingFocus && e.target?.dataset?.key !== pendingFocus) pendingFocus = null;
});

/** Like rebuild(), and a control that was disabled by a click or the poll gets the focus back once enabled. */
function rebuildBoard(box, ...kids) {
  const active = document.activeElement;
  const key = box.contains(active) ? active.dataset.key : !active || active === document.body ? pendingFocus : null;
  box.replaceChildren(...kids.filter((k) => k != null && k !== false));
  const fallback = key?.replace(/^(close|force-close|configure):/, "launch:");
  const el = key ? box.querySelector(`[data-key="${CSS.escape(key)}"]`)
    ?? box.querySelector(`[data-key="${CSS.escape(fallback)}"]`) : null;
  if (!el) return;
  if (el.disabled) pendingFocus = el.dataset.key;
  else {
    el.focus();
    if (pendingFocus === key) pendingFocus = null;
  }
}

/** A start or close is running (the server refuses the buttons meanwhile), or a button's answer is pending. */
function boardBusy(eng) {
  return eng.chain.running || eng.apps.some((r) => r.state === "closing");
}

function renderBoard(force = false) {
  const cfg = S?.config;
  const eng = S?.engine;
  if (!cfg || !eng) return;
  renderStarter(cfg, eng, force);
  renderRows(cfg, eng, force);
  updateSince();
}

/** Close question, profile switcher, the two start buttons and what the start is doing. */
function renderStarter(cfg, eng, force) {
  const prompt = S.close_prompt;
  const busy = boardBusy(eng);
  const locked = busy || acting;
  const active = activeProfile(cfg);
  const pf = S.preflight;
  const sig = JSON.stringify([eng.chain, busy, acting, prompt, cfg.apps.map((a) => [a.id, a.name]), cfg.profiles.map((p) => [p.id, p.name]), active.id,
    pf?.ran_at_ms, pf?.items?.map((i) => i.status), checking, S.skip_next, getLanguage()]);
  if (sig === starterSig && !force) return;
  starterSig = sig;
  const name = (id) => cfg.apps.find((a) => a.id === id)?.name ?? id;
  const step = eng.chain.step;
  const closing = busy && !eng.chain.running;
  const note = closing ? t("status.closing")
    : !busy ? null
    : step === "obs" ? t("status.waitObs")
    : step ? t("status.starting", { name: name(step) }) : t("status.busy");
  const why = eng.chain.message;
  const sel = select(cfg.profiles.map((p) => [p.id, p.name]), active.id, switchProfile);
  sel.id = "board-profile";
  sel.dataset.key = "board-profile";
  rebuildBoard($("#starter"),
    prompt?.ids?.length
      ? h("div", { class: "close-prompt", role: "alert" },
          h("strong", { text: t("close.title") }),
          h("p", { class: "msg", text: t("close.body") }),
          h("ul", {}, ...prompt.ids.map((id) => h("li", { text: name(id) }))),
          h("div", { class: "actions" },
            h("button", { type: "button", class: "primary", "data-key": "close-yes", text: t("close.yes"), onclick: () => answerClose(true) }),
            h("button", { type: "button", "data-key": "close-no", text: t("close.no"), onclick: () => answerClose(false) })))
      : null,
    h("div", { class: "starter-controls" },
      cfg.profiles.length > 1
        ? h("div", { class: "field" }, h("label", { for: "board-profile", text: t("profiles.active") }), sel)
        : h("div", { class: "field" }, h("span", { class: "label", text: t("profiles.active") }), h("strong", { text: active.name })),
      h("div", { class: "actions" },
        h("button", { type: "button", class: "primary", "data-key": "start-all", disabled: locked, text: t("status.startAll"), onclick: () => start("/api/start/everything", "start-all") }),
        h("button", { type: "button", "data-key": "start-programs", disabled: locked, text: t("status.startPrograms"), onclick: () => start("/api/start/programs", "start-programs") }))),
    h("label", { class: "check skip-next" },
      h("input", { type: "checkbox", "data-key": "skip-next", checked: S.skip_next === true, onchange: (e) => setSkipNext(e.target.checked) }),
      t("status.skipNext")),
    S.skip_next ? h("p", { class: "msg tone-warn", role: "status", text: t("status.skipNextOn") }) : null,
    starterCheck(pf),
    note ? h("p", { class: "hint", role: "status", text: note }) : null,
    why ? h("p", { class: "msg tone-bad chain-msg", role: "alert", text: has(`chain.msg.${why}`) ? t(`chain.msg.${why}`) : why }) : null);
}

/** "Pre-flight: All good · Last checked 5 min ago [Check now]", so the check is in sight before going live. */
function starterCheck(r) {
  const items = r?.items ?? [];
  const look = items.filter((i) => i.status !== "pass").length;
  const tone = checking ? null : !r ? "warn" : items.some((i) => i.status === "fail") ? "bad" : look ? "warn" : "ok";
  const text = checking ? t("check.running") : !r ? t("status.checkNever")
    : !look ? t("check.allGood") : t(look === 1 ? "check.lookOne" : "check.lookMany", { n: look });
  return h("div", { class: "starter-check" },
    h("span", { class: `pill${tone ? ` tone-${tone}` : ""}`, role: "status" }, h("span", { class: "pill-text", text: `${t("tab.check")}: ${text}` })),
    r && !checking ? h("span", { class: "hint", id: "starter-check-ago", "data-ran": String(r.ran_at_ms), text: agoText(r.ran_at_ms) }) : null,
    h("button", { type: "button", class: "small", "data-key": "starter-check", disabled: checking, text: t("check.now"), onclick: runCheck }),
    look && !checking ? h("a", { href: "#check", text: t("status.checkDetails") }) : null);
}

/** Skip the programs (once) the next time OBS opens: a test session. */
async function setSkipNext(on) {
  try {
    await api("/api/skip-next", "POST", { on });
  } catch (e) {
    fail(e);
  }
}

async function switchProfile(id) {
  try {
    await api("/api/profiles/active", "POST", { id });
    toast(t("profiles.switched", { name: activeProfile(S.config).name }));
  } catch (e) {
    fail(e);
  }
}

/** The active profile's programs in start order; the rest (not in it, or switched off) apart. */
function boardLists(cfg, eng) {
  const active = activeProfile(cfg);
  const runs = new Map(eng.apps.map((r) => [r.id, r]));
  const rows = cfg.apps.map((app) => ({
    app,
    run: runs.get(app.id) ?? { id: app.id, state: "stopped", pid: null, since_ms: null, message: null },
    inProfile: active.apps.includes(app.id),
  }));
  return { active, main: rows.filter((r) => r.inProfile && r.app.enabled), others: rows.filter((r) => !(r.inProfile && r.app.enabled)) };
}

function renderRows(cfg, eng, force) {
  const busy = boardBusy(eng);
  const locked = busy || acting;
  const { active, main, others } = boardLists(cfg, eng);
  const rowSig = (r) => [r.app.id, r.app.name, r.app.enabled, r.app.run_as_admin, r.app.open_url, r.app.window, r.inProfile, r.run];
  const sig = JSON.stringify([main.map(rowSig), others.map(rowSig), locked, active.name, cfg.apps.length, getLanguage()]);
  if (sig === boardSig && !force) return;
  boardSig = sig;
  announce([...main, ...others]);
  const up = main.filter((r) => r.run.state === "running" || r.run.state === "skipped").length;
  const count = $("#board-count");
  count.textContent = main.length ? t("board.count", { up, total: main.length }) : "";
  count.className = `hint board-count${main.length && up === main.length ? " tone-ok" : ""}`;
  const row = (r) => boardRow(r, locked, active.name);
  rebuildBoard($("#board"),
    main.length
      ? h("ol", { class: "board-list" }, ...main.map(row))
      : h("div", { class: "board-empty" },
          h("p", { class: "empty", text: cfg.apps.length ? t("board.emptyProfile", { profile: active.name }) : t("board.emptyAll") }),
          h("button", { type: "button", "data-key": "go-programs", text: t("board.goPrograms"), onclick: () => (location.hash = "#programs") })),
    others.length
      ? h("details", { class: "board-others", open: othersOpen, ontoggle: (e) => (othersOpen = e.currentTarget.open) },
          h("summary", { "data-key": "others", text: t("board.others", { count: others.length }) }),
          h("p", { class: "hint", text: t("board.othersHint", { profile: active.name }) }),
          h("ul", { class: "board-list" }, ...others.map(row)))
      : null);
}

function boardRow({ app: a, run: r, inProfile }, locked, profile) {
  const id = a.id;
  const closable = r.pid != null && CLOSABLE.has(r.state);
  const external = closable && !r.launched;
  const status = r.state === "stopped" && r.since_ms == null ? "unchecked" : r.state;
  const launch = closable || r.state === "closing" ? "restart" : "start";
  const canForce = r.pid != null && r.state === "running" && FORCE_CLOSE_MESSAGES.has(r.message);
  // Programs set to start minimized or hidden: the way back to their window.
  const showable = r.pid != null && (a.window === "minimized" || a.window === "hidden") && SHOWABLE.has(r.state);
  const tone = RUN_TONE[r.state];
  const msg = r.message ? (has(`run.msg.${r.message}`) ? t(`run.msg.${r.message}`) : r.message) : null;
  const msgTone = r.state === "failed" ? " tone-bad" : MSG_TONE[r.message] ? ` tone-${MSG_TONE[r.message]}` : "";
  const tag = !inProfile ? t("board.notInProfile", { profile }) : !a.enabled ? t("programs.off") : null;
  const button = (kind, key, enabled) => h("button", {
    type: "button", class: "small", "data-key": `${key}:${id}`, disabled: locked || !enabled,
    text: t(`board.${kind}`), "aria-label": t(`board.${kind}Aria`, { name: a.name }),
    onclick: () => {
      if (external && !confirm(t(`board.confirmExternal.${kind}`, { name: a.name }))) return;
      appAction(a, kind);
    },
  });
  const url = /^https?:\/\//i.test(a.open_url ?? "") ? a.open_url : "";
  return h("li", { class: `board-row is-${r.state}` },
    h("div", { class: "board-id" },
      h("strong", { class: "board-name", text: a.name }),
      a.run_as_admin ? adminMark() : null,
      external ? h("span", { class: "badge board-tag", text: t("board.external") }) : null,
      tag ? h("span", { class: "badge board-tag", text: tag }) : null),
    h("div", { class: "board-state" },
      h("span", { class: `badge${tone ? ` tone-${tone}` : ""}`, role: "status", text: t(`run.${status}`) }),
      r.since_ms
        ? h("time", { class: "hint board-since", datetime: new Date(r.since_ms).toISOString(), "data-since": String(r.since_ms),
            title: t("board.sinceTitle", { time: new Date(r.since_ms).toLocaleTimeString(getLanguage()) }), text: sinceText(r.since_ms) })
        : null),
    msg ? h("p", { class: `hint board-msg${msgTone}`, text: msg }) : null,
    h("div", { class: "actions board-actions" },
      button(launch, "launch", launch === "restart" ? closable : !NO_START.has(r.state)),
      closable || r.state === "closing" ? button("close", "close", closable) : null,
      showable ? h("button", { type: "button", class: "small", "data-key": `show:${id}`, disabled: acting,
        text: t("board.show"), "aria-label": t("board.showAria", { name: a.name }), onclick: () => showApp(a) }) : null,
      canForce ? h("button", { type: "button", class: "small danger", "data-key": `force-close:${id}`, disabled: locked,
        text: t("board.forceClose"), "aria-label": t("board.forceCloseAria", { name: a.name }), onclick: () => forceClose(a, r) }) : null,
      r.message === "needs_admin" ? h("button", { type: "button", class: "small", "data-key": `configure:${id}`,
        text: t("board.configure"), onclick: (e) => openEdit(id, e.currentTarget) }) : null,
      url ? h("a", { class: "framed board-open", href: url, target: "_blank", rel: "noopener noreferrer", "data-key": `open:${id}`, text: t("board.open"), "aria-label": t("board.openAria", { name: a.name }) }) : null));
}

/** "for 5 min": how long it has been in its state. */
function sinceText(ms) {
  const s = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (s < 10) return t("board.since.now");
  if (s < 60) return t("board.since.sec", { n: s });
  const m = Math.floor(s / 60);
  if (m < 60) return t("board.since.min", { n: m });
  return t("board.since.hour", { h: Math.floor(m / 60), m: m % 60 });
}

/** On every poll: the relative times move on without rebuilding the rows. */
function updateSince() {
  document.querySelectorAll("#board time[data-since]").forEach((el) => {
    const text = sinceText(Number(el.dataset.since));
    if (el.textContent !== text) el.textContent = text;
  });
  const ago = $("#starter-check-ago");
  if (ago) ago.textContent = agoText(Number(ago.dataset.ran));
}

/** Reads out state changes (the rows are rebuilt, so their own status text isn't announced reliably). */
function announce(rows) {
  const said = rows.filter((r) => shownStates.has(r.app.id) && shownStates.get(r.app.id) !== r.run.state).map((r) => `${r.app.name}: ${t(`run.${r.run.state}`)}`);
  shownStates = new Map(rows.map((r) => [r.app.id, r.run.state]));
  if (said.length) $("#board-live").textContent = said.join(". ");
}

/** Runs one board button: everything stays disabled until the answer is in. */
async function act(key, call, done, name) {
  pendingFocus = key;
  acting = true;
  renderBoard(true);
  try {
    const answer = await call();
    if (typeof done === "function") toast(...done(answer));
    else toast(done);
  } catch (e) {
    toast(actionError(e, name), "bad");
  } finally {
    acting = false;
    if (S) renderBoard(true);
  }
}

/** Why the server refused a board button, in words. */
function actionError(e, name) {
  const why = e?.data?.error;
  if (e?.status === 409) {
    if (why === CLOSING_ERR) return t("status.closingErr");
    if (why === "a start is already running") return t("status.busyErr");
    if (why === "not_running") return t("board.notRunning", { name });
    if (why === "force_unavailable") return t("board.forceUnavailable", { name });
    return why || errorText(e);
  }
  const noPath = (e?.data?.errors ?? []).some((x) => {
    const { field, code } = errorParts(x);
    return field === "path" && code === "required";
  });
  if (e?.status === 400 && noPath && name) return t("board.noPath", { name });
  return errorText(e);
}

function start(path, key) {
  return act(key, () => api(path, "POST", {}), t("status.started"));
}

const DONE = { start: "status.starting", restart: "board.did.restart", close: "board.did.close" };

function appAction(a, kind) {
  const key = kind === "close" ? "close" : "launch";
  return act(`${key}:${a.id}`, () => api(`/api/apps/${enc(a.id)}/${kind}`, "POST", {}), t(DONE[kind], { name: a.name }), a.name);
}

/** Show: the program's windows back on screen and in front. A tray program has none to show. */
function showApp(a) {
  return act(`show:${a.id}`, () => api(`/api/apps/${enc(a.id)}/show`, "POST", {}),
    (r) => (r?.shown ? [t("board.did.show", { name: a.name })] : [t("board.noWindow", { name: a.name }), "warn"]), a.name);
}

function forceClose(a, r) {
  if (!confirm(t("board.confirmForceClose", { name: a.name }))) return;
  return act(`force-close:${a.id}`, () => api(`/api/apps/${enc(a.id)}/force-close`, "POST", { pid: r.pid, since_ms: r.since_ms }),
    t("board.did.close", { name: a.name }), a.name);
}

/** The answer to "OBS closed: close the programs Stagehand opened?". */
async function answerClose(close) {
  try {
    await api("/api/close/answer", "POST", { close });
    toast(t(close ? "close.closing" : "close.kept"));
  } catch (e) {
    const busy = e.data?.error === CLOSING_ERR ? "status.closingErr" : "status.busyErr";
    toast(e.status === 409 ? t(e.data?.error === "no close question is open" ? "close.gone" : busy) : errorText(e), "bad");
    if (S) apply(S, true);
  }
}

// ---------------------------------------------------------------- programs tab

let presets = [];
let programsSig = "";
let profileMode = null; // null | "new" | "rename"
const pageDrafts = new Map();
const savingPages = new Set();
let profileName = "";
let profileErrors = [];
/** { id (null = new), draft, errors } while a program is being edited. */
let editing = null;
const programDialog = $("#program-dialog");
let dialogTrigger = null;
let savingProgram = false;

$("#add-program").addEventListener("click", (e) => {
  if (!S) return;
  showProgramDialog(e.currentTarget);
  void loadPresets();
});
$("#close-program-dialog").addEventListener("click", closeEdit);
programDialog.addEventListener("cancel", (e) => {
  e.preventDefault();
  closeEdit();
});

async function loadPresets() {
  try {
    const list = await (await fetch("/api/presets")).json();
    if (Array.isArray(list)) {
      presets = list;
      if (programDialog.open && !editing) renderEdit();
    }
  } catch {
    // shown again on the next visit
  }
}

const activeProfile = (cfg) => cfg.profiles.find((p) => p.id === cfg.active_profile) ?? cfg.profiles[0];

function renderPrograms(force = false) {
  const cfg = S?.config;
  if (!cfg) return;
  const sig = JSON.stringify([cfg.apps, cfg.profiles, cfg.active_profile, profileMode, profileErrors, getLanguage()]);
  if (sig === programsSig && !force) return;
  // Nobody's typing is thrown away: the profile name box waits until it's closed.
  const editingPages = document.activeElement?.id === "profile-pages" && document.activeElement.dataset.profile === cfg.active_profile;
  if ((profileMode || editingPages) && !force && $("#profiles").contains(document.activeElement)) return;
  programsSig = sig;
  renderProfiles(cfg);
  renderAppList(cfg);
}

function renderProfiles(cfg) {
  const box = $("#profiles");
  const active = activeProfile(cfg);
  if (profileMode) {
    const input = h("input", {
      type: "text", id: "profile-name", maxlength: "60", value: profileName, placeholder: t("profiles.placeholder"),
      oninput: (e) => (profileName = e.target.value),
      onkeydown: (e) => {
        if (e.key === "Enter") saveProfileName();
        if (e.key === "Escape") closeProfileName();
      },
    });
    const msgs = profileErrors.map(errorMessage);
    rebuild(box,
      h("div", { class: `field${msgs.length ? " has-error" : ""}` },
        h("label", { for: "profile-name", text: t(profileMode === "new" ? "profiles.newLabel" : "profiles.renameLabel") }), input,
        ...msgs.map((m) => h("span", { class: "hint tone-bad", text: m }))),
      h("div", { class: "actions profile-actions" },
        h("button", { type: "button", class: "primary", text: t(profileMode === "new" ? "profiles.create" : "common.save"), onclick: saveProfileName }),
        h("button", { type: "button", text: t("common.cancel"), onclick: closeProfileName })));
    if (!box.contains(document.activeElement)) input.focus();
    return;
  }
  const sel = select(cfg.profiles.map((p) => [p.id, p.name]), active.id, async (id) => {
    try {
      await api("/api/profiles/active", "POST", { id });
      toast(t("profiles.switched", { name: activeProfile(S.config).name }));
    } catch (e) {
      fail(e);
    }
  });
  sel.id = "profile-select";
  sel.dataset.key = "profile-select";
  const only = cfg.profiles.length < 2;
  rebuild(box,
    h("div", { class: "profile-bar" },
      h("div", { class: "field" }, h("label", { for: "profile-select", text: t("profiles.active") }), sel),
      h("div", { class: "actions" },
        h("button", { type: "button", "data-key": "p-new", text: t("profiles.new"), onclick: () => openProfileName("new", "") }),
        h("button", { type: "button", "data-key": "p-rename", text: t("profiles.rename"), onclick: () => openProfileName("rename", active.name) }),
        h("button", { type: "button", class: "danger", "data-key": "p-delete", text: t("profiles.delete"), disabled: only, title: only ? t("err.profiles.last_profile") : null, onclick: () => deleteProfile(active) }))),
    h("p", { class: "hint", text: t("profiles.hint", { name: active.name, count: active.apps.length, total: cfg.apps.length }) }),
    pagesField(active));
}

/** Web pages the profile opens once its programs have started: one address per line. */
function pagesField(active) {
  const saved = (active.pages ?? []).join("\n");
  const draft = pageDrafts.get(active.id);
  const text = draft?.text ?? saved;
  const msgs = (draft?.errors ?? []).flatMap((error) => {
    if (errorParts(error).code !== "invalid_url") return [errorMessage(error)];
    const invalid = [];
    text.split(/\r?\n/).forEach((line, index) => {
      const address = line.trim();
      if (!address) return;
      const params = { line: index + 1 };
      if (!/^https?:\/\/.+/i.test(address)) invalid.push(t("profiles.scheme", params));
      else if (/[\s\x00-\x1f\x7f-\x9f]/.test(address)) invalid.push(t("profiles.spaces", params));
      else if (new TextEncoder().encode(address).length > 2000) invalid.push(t("profiles.length", params));
    });
    return invalid.length ? invalid : [errorMessage(error)];
  });
  const unsaved = h("span", { class: "hint tone-warn", hidden: text === saved, text: t("profiles.unsaved") });
  const save = h("button", { type: "button", class: "small", "data-key": "pages-save", disabled: !draft || savingPages.has(active.id), text: t("common.save"), onclick: () => savePages(active) });
  return h("div", { class: `field pages-field${msgs.length ? " has-error" : ""}` },
    h("label", { for: "profile-pages", text: t("profiles.pages", { name: active.name }) }),
    h("textarea", {
      id: "profile-pages", "data-key": "profile-pages", "data-profile": active.id, rows: "3", spellcheck: "false", class: "mono-input", value: text,
      placeholder: "https://dashboard.twitch.tv/\nhttps://www.twitch.tv/popout/…/chat",
      oninput: (event) => {
        const value = event.target.value;
        unsaved.hidden = value === saved;
        save.disabled = unsaved.hidden || savingPages.has(active.id);
        if (value === saved && !savingPages.has(active.id)) pageDrafts.delete(active.id);
        else pageDrafts.set(active.id, { text: value });
        const field = event.target.closest(".field");
        field.classList.remove("has-error");
        field.querySelectorAll(".tone-bad").forEach((message) => message.remove());
      },
    }),
    ...msgs.map((m) => h("span", { class: "hint tone-bad", text: m })),
    h("small", { class: "hint", text: t("profiles.pagesHint") }),
    h("div", { class: "actions" }, save, unsaved));
}

async function savePages(active) {
  const draft = pageDrafts.get(active.id);
  if (!draft || savingPages.has(active.id)) return;
  savingPages.add(active.id);
  renderPrograms(true);
  try {
    await api(`/api/profiles/${enc(active.id)}`, "PUT", { pages: lines(draft.text) });
    if (pageDrafts.get(active.id) === draft) pageDrafts.delete(active.id);
    toast(t("profiles.pagesSaved"));
  } catch (e) {
    if (!e.data?.errors) return fail(e);
    draft.errors = e.data.errors;
  } finally {
    savingPages.delete(active.id);
    renderPrograms(true);
  }
}

function openProfileName(mode, name) {
  profileMode = mode;
  profileName = name;
  profileErrors = [];
  renderPrograms(true);
}

function closeProfileName() {
  profileMode = null;
  profileErrors = [];
  renderPrograms(true);
  $("#profile-select")?.focus();
}

async function saveProfileName() {
  const name = profileName.trim();
  try {
    if (profileMode === "new") {
      const before = new Set(S.config.profiles.map((p) => p.id));
      const s = await api("/api/profiles", "POST", { name });
      const made = s.config.profiles.find((p) => !before.has(p.id));
      if (made) await api("/api/profiles/active", "POST", { id: made.id });
      toast(t("profiles.created", { name }));
    } else {
      await api(`/api/profiles/${enc(S.config.active_profile)}`, "PUT", { name });
      toast(t("profiles.renamed"));
    }
    closeProfileName();
  } catch (e) {
    if (!e.data?.errors) return fail(e);
    profileErrors = e.data.errors;
    renderPrograms(true);
  }
}

async function deleteProfile(p) {
  if (!confirm(t("profiles.confirmDelete", { name: p.name }))) return;
  try {
    await api(`/api/profiles/${enc(p.id)}`, "DELETE");
    pageDrafts.delete(p.id);
    toast(t("profiles.deleted", { name: activeProfile(S.config).name }));
  } catch (e) {
    fail(e);
  }
}

function waitText(w) {
  return t(`programs.wait.${w.kind}`, { value: w.value });
}

/** Index of the row being dragged (null = no drag). */
let dragFrom = null;

function clearDrop() {
  document.querySelectorAll(".app-row.drop-before, .app-row.drop-after").forEach((el) => el.classList.remove("drop-before", "drop-after"));
}

/** Drag by the handle: the row shows where it would land; dropping moves it there (↑ ↓ stay for the keyboard). */
function dragRow(li, a, i) {
  const after = (e) => {
    const r = li.getBoundingClientRect();
    return e.clientY > r.top + r.height / 2;
  };
  li.addEventListener("dragstart", (e) => {
    dragFrom = i;
    e.dataTransfer.effectAllowed = "move";
    e.dataTransfer.setData("text/plain", a.name);
    li.classList.add("is-dragging");
  });
  li.addEventListener("dragend", () => {
    dragFrom = null;
    li.draggable = false;
    li.classList.remove("is-dragging");
    clearDrop();
  });
  li.addEventListener("dragover", (e) => {
    if (dragFrom == null) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = "move";
    const below = after(e);
    if (li.classList.contains(below ? "drop-after" : "drop-before")) return;
    clearDrop();
    li.classList.add(below ? "drop-after" : "drop-before");
  });
  li.addEventListener("drop", (e) => {
    if (dragFrom == null) return;
    e.preventDefault();
    const gap = i + (after(e) ? 1 : 0);
    const to = gap > dragFrom ? gap - 1 : gap;
    const from = S.config.apps[dragFrom];
    clearDrop();
    if (from && to !== dragFrom) moveApp(from, to);
  });
  return li;
}

function renderAppList(cfg) {
  const box = $("#programs");
  const active = activeProfile(cfg);
  if (!cfg.apps.length) return rebuild(box, h("p", { class: "empty", text: t("programs.empty") }));
  const last = cfg.apps.length - 1;
  rebuild(box,
    h("p", { class: "hint rule", text: t("programs.order") + " " + t("programs.boxes", { profile: active.name }) }),
    h("ol", { class: "app-list" }, ...cfg.apps.map((a, i) => {
      const li = h("li", { class: `app-row${a.enabled ? "" : " is-off"}` });
      li.append(
        h("span", { class: "drag-handle", "aria-hidden": "true", title: t("programs.drag"),
          onpointerdown: () => (li.draggable = true), onpointerup: () => (li.draggable = false) }),
        h("div", { class: "app-main" },
          h("strong", { class: "app-name" }, a.name, a.run_as_admin ? adminMark() : null, a.enabled ? null : h("span", { class: "badge", text: t("programs.off") })),
          h("span", { class: "hint mono app-path", title: a.path || null, text: a.path || t("programs.noPath") }),
          h("span", { class: "hint", text: waitText(a.wait) })),
        h("label", { class: "chip-toggle", title: t("programs.inProfile", { name: a.name, profile: active.name }) },
          h("input", { type: "checkbox", "data-key": `in:${a.id}`, checked: active.apps.includes(a.id), "aria-label": t("programs.inProfile", { name: a.name, profile: active.name }), onchange: (e) => setMembership(a.id, e.target.checked) }),
          h("span", { text: t("programs.inChip", { profile: active.name }) })),
        h("label", { class: "check" }, h("input", { type: "checkbox", "data-key": `on:${a.id}`, checked: a.enabled, onchange: (e) => setEnabled(a, e.target.checked) }), t("programs.on")),
        h("div", { class: "actions" },
          h("button", { type: "button", class: "small", "data-key": `up:${a.id}`, text: "↑", title: t("programs.up"), "aria-label": t("programs.upAria", { name: a.name }), disabled: i === 0, onclick: () => moveApp(a, i - 1) }),
          h("button", { type: "button", class: "small", "data-key": `down:${a.id}`, text: "↓", title: t("programs.down"), "aria-label": t("programs.downAria", { name: a.name }), disabled: i === last, onclick: () => moveApp(a, i + 1) }),
          h("button", { type: "button", class: "small", "data-key": `edit:${a.id}`, text: t("programs.edit"), onclick: (e) => openEdit(a.id, e.currentTarget) }),
          h("button", { type: "button", class: "small danger", "data-key": `del:${a.id}`, text: t("programs.delete"), onclick: () => deleteApp(a) })));
      return dragRow(li, a, i);
    })));
}

async function setMembership(id, on) {
  const cfg = S.config;
  const active = activeProfile(cfg);
  const apps = cfg.apps.map((a) => a.id).filter((x) => (x === id ? on : active.apps.includes(x)));
  try {
    await api(`/api/profiles/${enc(active.id)}`, "PUT", { apps });
  } catch (e) {
    fail(e);
  }
}

async function setEnabled(a, enabled) {
  try {
    await api(`/api/apps/${enc(a.id)}`, "PUT", { enabled });
  } catch (e) {
    fail(e);
  }
}

async function moveApp(a, to) {
  try {
    await api(`/api/apps/${enc(a.id)}/move`, "POST", { to });
  } catch (e) {
    fail(e);
  }
}

async function deleteApp(a) {
  if (!confirm(t("programs.confirmDelete", { name: a.name }))) return;
  try {
    await api(`/api/apps/${enc(a.id)}`, "DELETE");
    if (editing?.id === a.id) closeEdit();
    toast(t("programs.deleted", { name: a.name }));
  } catch (e) {
    fail(e);
  }
}

function renderAdd() {
  rebuild($("#add"),
    h("p", { class: "hint", text: t("add.hint") }),
    h("div", { class: "preset-grid" },
      h("button", { type: "button", class: "preset-choice is-custom", "data-key": "add-custom", onclick: () => openNew() },
        h("strong", { text: t("add.custom") }), h("span", { class: "hint", text: t("add.customHint") })),
      ...presets.map((p) =>
        h("button", { type: "button", class: "preset-choice", "data-key": `add:${p.key}`, onclick: () => openNew(p) },
          h("strong", { text: p.name }),
          p.found_path
            ? h("span", { class: "hint tone-ok app-path", title: p.found_path, text: t("add.found") })
            : h("span", { class: "hint", text: t("add.notFound", { exe: p.exe }) })))));
}

const NEW_APP = {
  name: "", path: "", cwd: "", args: [], window: "normal", enabled: true, run_as_admin: false,
  wait: { kind: "process", value: "", timeout_secs: 30 },
  on_obs_close: "default", close_timeout_secs: 10, kill_if_stuck: false, restart_on_crash: false, open_url: "",
};
const APP_FIELDS = ["name", "path", "cwd", "args", "window", "enabled", "wait.kind", "wait.value", "wait.timeout_secs", "on_obs_close", "close_timeout_secs", "open_url"];

function openEdit(id, trigger) {
  const a = S.config.apps.find((x) => x.id === id);
  if (!a) return;
  editing = { id, name: a.name, draft: structuredClone(a), errors: [] };
  showProgramDialog(trigger);
}

function openNew(preset) {
  const draft = structuredClone(NEW_APP);
  if (preset) Object.assign(draft, {
    name: preset.name, path: preset.found_path ?? "", wait: structuredClone(preset.wait), open_url: preset.open_url,
  });
  editing = { id: null, name: draft.name, draft, errors: [] };
  renderEdit();
  $(preset && !draft.path ? "#f-path" : "#f-name").focus();
}

function showProgramDialog(trigger) {
  dialogTrigger = trigger;
  renderEdit();
  programDialog.showModal();
  (editing ? $("#f-name") : $("#add [data-key='add-custom']")).focus();
}

function closeEdit() {
  if (savingProgram) return;
  editing = null;
  programDialog.close();
  $("#edit").replaceChildren();
  const key = dialogTrigger?.dataset.key;
  const fallback = key ? document.querySelector(`[data-key="${CSS.escape(key)}"]`) : null;
  (dialogTrigger?.isConnected ? dialogTrigger : fallback ?? $("#add-program")).focus();
  dialogTrigger = null;
}

/** The edit form is built from `editing.draft` (updated on every keystroke), never from the poll. */
function renderEdit() {
  const box = $("#edit");
  $("#add").hidden = Boolean(editing);
  box.hidden = !editing;
  if (!editing) {
    $("#edit-title").textContent = t("add.title");
    renderAdd();
    return;
  }
  const d = editing.draft;
  $("#edit-title").textContent = editing.id ? t("edit.title", { name: editing.name }) : t("edit.newTitle");
  const errs = errorsByField(editing.errors, APP_FIELDS);
  const text = (path, opts = {}) => h("input", { type: "text", value: getPath(d, path), oninput: (e) => setPath(d, path, e.target.value), ...opts });
  const number = (path, min, max) => h("input", { type: "number", min, max, step: "1", value: String(getPath(d, path)), oninput: (e) => setPath(d, path, whole(e.target.value)) });
  const kind = select(["process", "port", "url", "delay"].map((k) => [k, t(`edit.wait.${k}`)]), d.wait.kind, (k) => {
    d.wait.kind = k;
    renderEdit();
    $("#f-wait-kind")?.focus();
  });
  const onClose = select(["default", "leave", "close"].map((k) => [k, t(`edit.onClose.${k}`)]), d.on_obs_close, (v) => (d.on_obs_close = v));
  const args = h("textarea", { rows: "3", spellcheck: "false", value: d.args.join("\n"), oninput: (e) => (d.args = lines(e.target.value)) });
  const advancedErrors = Object.keys(errs).some((k) => k && k !== "name" && k !== "path" && k !== "window");
  const section = (key, ...fields) => h("section", { class: "program-section" }, h("h3", { text: t(key) }), ...fields);
  box.replaceChildren(
    h("form", { class: "stack", novalidate: true, onsubmit: (e) => {
      e.preventDefault();
      saveEdit();
    } },
      h("div", { class: "program-fields" },
        field("name", t("edit.name"), text("name", { maxlength: "60", autocomplete: "off" }), null, errs),
        field("path", t("edit.path"), withBrowse(text("path", { class: "mono-input", spellcheck: "false", placeholder: "C:\\…\\program.exe" }), "browse.title", (path) => {
          d.path = path;
          if (!d.name.trim()) {
            d.name = fileStem(path).slice(0, 60);
            $("#f-name").value = d.name;
          }
        }), t("edit.pathHint"), errs),
        checkField(t("edit.enabled"), d.enabled, (v) => (d.enabled = v), t("edit.enabledHint")),
        checkField(t("edit.admin"), d.run_as_admin, (v) => (d.run_as_admin = v), t("edit.adminHint")),
        h("div", { class: `field${errs.window ? " has-error" : ""}`, "data-field": "window" }, h("span", { class: "label", text: t("edit.window") }),
          radios("edit-window", t("edit.window"), ["normal", "minimized", "hidden"].map((w) => [w, t(`edit.window.${w}`)]), d.window, (v) => {
            d.window = v;
            $("#edit-window-hint").textContent = t(`edit.window.${v}Hint`);
          }),
          h("span", { class: "hint", id: "edit-window-hint", text: t(`edit.window.${d.window}Hint`) }),
          ...(errs.window ?? []).map((m) => h("span", { class: "hint tone-bad", text: m })))),
      h("details", { class: "program-advanced", open: advancedErrors || box.querySelector(".program-advanced")?.open },
        h("summary", { text: t("edit.advanced") }),
        h("div", { class: "program-options" },
          section("edit.section.launch",
            field("cwd", t("edit.cwd"), text("cwd", { class: "mono-input", spellcheck: "false" }), t("edit.cwdHint"), errs),
            field("args", t("edit.args"), args, t("edit.argsHint"), errs),
            field("open_url", t("edit.openUrl"), text("open_url", { class: "mono-input", spellcheck: "false", inputmode: "url", placeholder: "http://127.0.0.1:…" }), t("edit.openUrlHint"), errs)),
          section("edit.section.start",
            field("wait.kind", t("edit.wait"), kind, t("edit.waitHint"), errs),
            d.wait.kind === "process" ? null : field("wait.value", t(`edit.value.${d.wait.kind}`), text("wait.value", { class: "mono-input", spellcheck: "false", inputmode: d.wait.kind === "url" ? "url" : "numeric" }), t(`edit.valueHint.${d.wait.kind}`), errs),
            field("wait.timeout_secs", t("edit.timeout"), number("wait.timeout_secs", 1, 600), t("edit.timeoutHint"), errs),
            checkField(t("edit.restart"), d.restart_on_crash, (v) => (d.restart_on_crash = v), t("edit.restartHint"))),
          section("edit.section.close",
            field("on_obs_close", t("edit.onClose"), onClose, null, errs),
            field("close_timeout_secs", t("edit.closeTimeout"), number("close_timeout_secs", 1, 120), t("edit.closeTimeoutHint"), errs),
            checkField(t("edit.kill"), d.kill_if_stuck, (v) => (d.kill_if_stuck = v), t("edit.killHint"))))),
      errorBox(editing.errors.length ? [t("edit.errors"), ...errs[""]] : null),
      h("div", { class: "actions dialog-actions" },
        h("button", { type: "submit", class: "primary", disabled: savingProgram, text: t(editing.id ? "common.save" : "edit.create") }))));
}

async function saveEdit() {
  if (savingProgram) return;
  savingProgram = true;
  $("#edit button[type='submit']").disabled = true;
  const d = editing.draft;
  const body = { ...d, name: d.name.trim(), path: unquote(d.path), cwd: unquote(d.cwd), open_url: d.open_url.trim(), wait: { ...d.wait, value: d.wait.value.trim() } };
  delete body.id;
  try {
    if (editing.id) await api(`/api/apps/${enc(editing.id)}`, "PUT", body);
    else await api("/api/apps", "POST", body);
    toast(t("edit.saved", { name: body.name }));
    savingProgram = false;
    closeEdit();
  } catch (e) {
    if (!e.data?.errors) return fail(e);
    editing.errors = e.data.errors;
    renderEdit();
    $("#edit .has-error input, #edit .has-error select, #edit .has-error textarea, #edit .errors")?.focus?.();
  } finally {
    savingProgram = false;
    const submit = $("#edit button[type='submit']");
    if (submit) submit.disabled = false;
  }
}

// ---------------------------------------------------------------- pre-flight tab

let checkSig = "";
/** A run was asked for and its answer hasn't come yet. */
let checking = false;
const CHECK_TONE = { pass: "ok", warn: "warn", fail: "bad" };

/** "Last checked 5 min ago". */
function agoText(ms) {
  const s = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (s < 10) return t("check.ago.now");
  if (s < 60) return t("check.ago.sec", { n: s });
  const m = Math.floor(s / 60);
  if (m < 60) return t("check.ago.min", { n: m });
  return t("check.ago.hour", { h: Math.floor(m / 60), m: m % 60 });
}

/** 120.5 in the page's language ("120,5" in Spanish). */
const gb = (n) => Number(n).toLocaleString(getLanguage(), { minimumFractionDigits: 1, maximumFractionDigits: 1 });

function renderCheck(force = false) {
  if (!S) return;
  const r = S.preflight;
  const sig = JSON.stringify([r, checking, getLanguage()]);
  if (sig === checkSig && !force) {
    // Only the "Last checked … ago" text moves on.
    const ago = $("#check-ago");
    if (ago && r) ago.textContent = agoText(r.ran_at_ms);
    return;
  }
  checkSig = sig;
  const items = r?.items ?? [];
  const look = items.filter((i) => i.status !== "pass").length;
  const tone = !r ? null : items.some((i) => i.status === "fail") ? "bad" : look ? "warn" : "ok";
  const summary = checking ? t("check.running") : !r ? t("check.never") : !look ? t("check.allGood") : t(look === 1 ? "check.lookOne" : "check.lookMany", { n: look });
  rebuild($("#checks"),
    h("p", { class: "hint rule", text: t("check.intro") }),
    h("div", { class: "check-head" },
      h("button", { type: "button", class: "primary", "data-key": "check-now", disabled: checking, "aria-busy": checking ? "true" : null, text: t(checking ? "check.running" : "check.now"), onclick: runCheck }),
      h("div", { class: "check-summary", role: "status" },
        h("p", { class: `msg check-total${tone && !checking ? ` tone-${tone}` : ""}`, text: summary }),
        r ? h("p", { class: "hint", id: "check-ago", title: new Date(r.ran_at_ms).toLocaleTimeString(getLanguage()), text: agoText(r.ran_at_ms) }) : null)),
    items.length ? h("ul", { class: "check-list" }, ...items.map(checkRow)) : null);
}

function checkRow(i) {
  const d = i.detail ?? {};
  const params = { name: d.name ?? "", drive: d.drive ?? "", port: d.port ?? "" };
  const label = i.id === "programs" && d.name ? d.name : has(`check.item.${i.id}`) ? t(`check.item.${i.id}`) : i.id;
  const reason = has(`check.reason.${i.reason}`) ? t(`check.reason.${i.reason}`, params) : i.reason;
  const hint = i.status !== "pass" && has(`check.hint.${i.reason}`) ? t(`check.hint.${i.reason}`, params) : null;
  const disk = i.id === "disk";
  return h("li", { class: `check-row is-${i.status}` },
    h("span", { class: `badge tone-${CHECK_TONE[i.status] ?? "warn"}`, text: t(`check.status.${i.status}`) }),
    h("div", { class: "check-main" },
      h("strong", { class: "check-name", text: label }),
      h("p", { class: "msg", text: reason }),
      disk && d.free_gb != null ? h("p", { class: "msg mono", text: t("check.disk", { drive: d.drive, free: gb(d.free_gb), min: d.min_free_gb }) }) : null,
      disk && d.source && has(`check.source.${d.source}`) ? h("p", { class: "hint", text: t(`check.source.${d.source}`) }) : null,
      hint ? h("p", { class: "hint check-hint", text: hint }) : null));
}

/** Runs the check (read-only on the server) and shows its answer. */
async function runCheck() {
  checking = true;
  renderCheck(true);
  renderBoard(true);
  try {
    const result = await api("/api/preflight", "POST", {});
    if (S) S.preflight = result;
  } catch (e) {
    toast(errorText(e), "bad");
  } finally {
    checking = false;
    renderBoard(true);
    const lost = !document.activeElement || document.activeElement === document.body;
    renderCheck(true);
    if (lost && tab === "check") $("#checks [data-key='check-now']")?.focus();
  }
}

// ---------------------------------------------------------------- settings tab

let settingsSig = "";
/** { obs, preflight } once the user changed something and until it's saved or undone. */
let settingsDraft = null;
let settingsErrors = [];
const SETTINGS_FIELDS = ["obs.path", "obs.args", "obs.on_close", "preflight.min_free_gb", "preflight.drive"];

function renderSettings(force = false) {
  const cfg = S?.config;
  if (!cfg) return;
  const sig = JSON.stringify([cfg.obs, cfg.preflight, settingsErrors, getLanguage()]);
  if (!force && (sig === settingsSig || settingsDraft)) return;
  settingsSig = sig;
  const d = settingsDraft ?? { obs: structuredClone(cfg.obs), preflight: structuredClone(cfg.preflight) };
  const errs = errorsByField(settingsErrors, SETTINGS_FIELDS);
  const save = h("button", { type: "submit", class: "primary", text: t("common.save"), disabled: !settingsDraft });
  const undo = h("button", { type: "button", text: t("settings.undo"), disabled: !settingsDraft, onclick: () => {
    settingsDraft = null;
    settingsErrors = [];
    renderSettings(true);
  } });
  const touch = () => {
    settingsDraft = d;
    save.disabled = undo.disabled = false;
  };
  const set = (path, v) => {
    setPath(d, path, v);
    touch();
  };
  const text = (path, opts = {}) => h("input", { type: "text", value: getPath(d, path), oninput: (e) => set(path, e.target.value), ...opts });
  const args = h("textarea", { rows: "2", spellcheck: "false", value: d.obs.args.join("\n"), oninput: (e) => set("obs.args", lines(e.target.value)) });
  $("#settings").replaceChildren(
    h("form", { class: "stack", novalidate: true, onsubmit: (e) => {
      e.preventDefault();
      saveSettings(d);
    } },
      h("h3", { text: "OBS" }),
      field("obs.path", t("settings.obsPath"), withBrowse(text("obs.path", { class: "mono-input", spellcheck: "false", placeholder: "C:\\Program Files\\obs-studio\\bin\\64bit\\obs64.exe" }), "browse.titleObs", (path) => set("obs.path", path)), t("settings.obsPathHint"), errs),
      field("obs.args", t("settings.obsArgs"), args, t("settings.obsArgsHint"), errs),
      h("div", { class: "field", "data-field": "obs.on_close" },
        h("span", { class: "label", text: t("settings.onClose") }),
        radios("obs-on-close", t("settings.onClose"), ["leave", "close", "ask"].map((k) => [k, t(`settings.onClose.${k}`)]), d.obs.on_close, (v) => set("obs.on_close", v)),
        h("span", { class: "hint", text: t("settings.onCloseHint") }),
        ...(errs["obs.on_close"] ?? []).map((m) => h("span", { class: "hint tone-bad", text: m }))),
      h("h3", { text: t("settings.preflight") }),
      h("div", { class: "settings-pair" },
        field("preflight.min_free_gb", t("settings.minFree"), h("input", { type: "number", min: "0", max: "10000", step: "1", value: String(d.preflight.min_free_gb), oninput: (e) => set("preflight.min_free_gb", whole(e.target.value)) }), t("settings.minFreeHint"), errs),
        field("preflight.drive", t("settings.drive"), text("preflight.drive", { class: "mono-input", maxlength: "3", placeholder: "C:" }), t("settings.driveHint"), errs)),
      errorBox(settingsErrors.length ? [t("edit.errors"), ...errs[""]] : null),
      h("div", { class: "actions" }, save, undo)));
}

async function saveSettings(d) {
  const body = { obs: { ...d.obs, path: unquote(d.obs.path) }, preflight: { ...d.preflight, drive: d.preflight.drive.trim() } };
  try {
    await api("/api/settings", "PUT", body);
    settingsDraft = null;
    settingsErrors = [];
    renderSettings(true);
    toast(t("settings.saved"));
  } catch (e) {
    if (!e.data?.errors) return fail(e);
    settingsErrors = e.data.errors;
    renderSettings(true);
    $("#settings .has-error :is(input, select, textarea), #settings .errors")?.focus();
  }
}

// ---------------------------------------------------------------- settings tab: Stream Deck

/** { base, actions } from /api/hooks. It holds the secret token, so it's asked for apart (never in the state). */
let hooks = null;
let hooksSig = "";
const HOOK_LABELS = { "start-everything": "hooks.a.startEverything", "start-programs": "hooks.a.startPrograms", "stop-all": "hooks.a.stopAll", preflight: "hooks.a.preflight" };

async function loadHooks() {
  try {
    const res = await fetch("/api/hooks");
    if (res.ok) hooks = await res.json();
  } catch {
    // asked again on the next visit
  }
  renderHooks(true);
}

/** Copies an address; when the browser won't, the whole address is shown selected so Ctrl+C does it. */
async function copyHook(url, label, shown) {
  try {
    await navigator.clipboard.writeText(url);
    toast(t("hooks.copied"));
  } catch {
    const input = h("input", { type: "text", readonly: true, class: "mono-input", spellcheck: "false", value: url, "aria-label": label, "data-key": shown.dataset.key });
    if (shown.isConnected) shown.replaceWith(input);
    input.focus();
    input.select();
    toast(t("hooks.copyManual"), "warn");
  }
}

/** The address without its secret: ".../hook/…/start-everything". */
const maskedHook = (url) => url.replace(/\/hook\/[^/]+\//, "/hook/…/");

async function renewHooks() {
  if (!confirm(t("hooks.confirmNew"))) return;
  try {
    hooks = await api("/api/hooks/token", "POST", {});
    renderHooks(true);
    toast(t("hooks.renewed"));
  } catch (e) {
    toast(errorText(e), "bad");
  }
}

function hookRow(label, url, key) {
  const shown = h("code", { class: "hook-url", "data-key": `url:${key}`, text: maskedHook(url) });
  return h("div", { class: "hook-row" },
    h("span", { class: "hook-label", text: label }),
    shown,
    h("button", { type: "button", class: "small", "data-key": `copy:${key}`, text: t("hooks.copy"), "aria-label": t("hooks.copyAria", { name: label }), onclick: () => copyHook(url, label, shown) }));
}

/** How to set up a key, one address per action (programs and profiles come from the config), and new addresses. */
function renderHooks(force = false) {
  const cfg = S?.config;
  if (!cfg) return;
  const sig = JSON.stringify([hooks, cfg.apps.map((a) => [a.id, a.name]), cfg.profiles.map((p) => [p.id, p.name]), getLanguage()]);
  if (sig === hooksSig && !force) return;
  hooksSig = sig;
  const intro = [
    h("p", { class: "hint rule", text: t("hooks.intro") }),
    h("ol", { class: "hook-steps" }, ...["hooks.step1", "hooks.step2", "hooks.step3"].map((k) => h("li", { text: t(k) }))),
    h("p", { class: "hint", text: t("hooks.masked") }),
  ];
  if (!hooks?.base) return rebuild($("#hooks"), h("div", { class: "stack" }, ...intro, h("p", { class: "empty", text: t("hooks.loading") })));
  const list = (rows) => h("div", { class: "hook-list" }, ...rows);
  const url = (action) => `${hooks.base}${action}`;
  rebuild($("#hooks"),
    h("div", { class: "stack" },
      ...intro,
      h("h3", { text: t("hooks.main") }),
      list(Object.entries(HOOK_LABELS).map(([action, key]) => hookRow(t(key), url(action), action))),
      cfg.apps.length ? h("h3", { text: t("hooks.restartTitle") }) : null,
      cfg.apps.length ? list(cfg.apps.map((a) => hookRow(t("hooks.a.restart", { name: a.name }), url(`restart/${a.id}`), `restart/${a.id}`))) : null,
      h("h3", { text: t("hooks.profileTitle") }),
      list(cfg.profiles.map((p) => hookRow(t("hooks.a.profile", { name: p.name }), url(`profile/${p.id}`), `profile/${p.id}`))),
      h("div", { class: "stack hook-renew" },
        h("p", { class: "hint", text: t("hooks.secret") }),
        h("div", { class: "actions" }, h("button", { type: "button", class: "danger", "data-key": "hooks-renew", text: t("hooks.renew"), onclick: renewHooks })))));
}

// ---------------------------------------------------------------- settings tab: hotkeys

const HK_LABELS = { start_everything: "hk.startEverything", stop_all: "hk.stopAll", next_profile: "hk.nextProfile" };
let hkCapture = null; // action id waiting for a new key combination
let hkError = null; // why the last combination was refused
let hkSig = "";

/** "Ctrl+Alt+Shift+S" as key caps; "no hotkey" when there's none. */
function keyCaps(key) {
  if (!key) return [h("span", { class: "hint", text: t("hk.none") })];
  return key.split("+").flatMap((k, i) => (i ? [h("span", { class: "kbd-plus", text: "+" }), h("kbd", { text: k })] : [h("kbd", { text: k })]));
}

/** The combination a keydown makes, in the app's form, or null for keys hotkeys can't use. */
function comboFromEvent(e) {
  let m;
  let key = null;
  if ((m = /^Key([A-Z])$/.exec(e.code))) key = m[1];
  else if ((m = /^Digit(\d)$/.exec(e.code))) key = m[1];
  else if ((m = /^F(\d{1,2})$/.exec(e.code)) && +m[1] >= 1 && +m[1] <= 24) key = `F${m[1]}`;
  if (!key) return null;
  return [e.ctrlKey && "Ctrl", e.altKey && "Alt", e.shiftKey && "Shift", key].filter(Boolean).join("+");
}

async function setHotkey(id, key) {
  try {
    await api("/api/hotkeys", "PUT", { id, key });
    hkError = null;
    await endCapture();
  } catch (err) {
    hkError = err.data?.error ?? "failed";
    renderHotkeys(true);
  }
}

let captureTimer;
let pauseRequest = Promise.resolve();

function pauseHotkeys(paused) {
  pauseRequest = pauseRequest.then(() => api("/api/hotkeys/pause", "POST", { paused })).catch(() => {});
  return pauseRequest;
}

async function startCapture(id) {
  hkCapture = id;
  hkError = null;
  renderHotkeys(true);
  // Let go of the hotkeys meanwhile, so even the current combination reaches this page.
  captureTimer = setTimeout(cancelCapture, 30000);
  await pauseHotkeys(true);
  if (hkCapture === id) $("#hk-capture")?.focus();
}

async function endCapture(restoreFocus = true) {
  clearTimeout(captureTimer);
  const was = hkCapture;
  hkCapture = null;
  renderHotkeys(true);
  if (!was) return;
  if (restoreFocus) $(`[data-change-key="${CSS.escape(was)}"]`)?.focus();
  await pauseHotkeys(false);
}

function cancelCapture() {
  if (hkCapture) endCapture(false);
}

window.addEventListener("blur", cancelCapture);
document.addEventListener("visibilitychange", () => {
  if (document.hidden) cancelCapture();
});

window.addEventListener("keydown", (e) => {
  if (!hkCapture) return;
  e.preventDefault();
  e.stopPropagation();
  if (e.key === "Escape" || e.key === "Tab") return endCapture();
  if (["Control", "Alt", "Shift", "Meta", "AltGraph", "OS"].includes(e.key)) return; // wait for the real key
  const combo = comboFromEvent(e);
  if (!combo) {
    hkError = "unsupported_key";
    return renderHotkeys(true);
  }
  setHotkey(hkCapture, combo);
}, true);

/** One row per hotkey: what it does, its keys, and Change / Default / Off. */
function renderHotkeys(force = false) {
  const box = $("#hotkeys");
  const list = Array.isArray(S?.hotkeys) && S.hotkeys.length ? S.hotkeys : null;
  box.hidden = !list;
  if (!list) return;
  const sig = JSON.stringify([list, hkCapture, hkError, getLanguage()]);
  if (sig === hkSig && !force) return;
  hkSig = sig;
  $("#hk-rows").replaceChildren(...list.map((k) => {
    const capturing = hkCapture === k.id;
    const err = capturing ? hkError : k.error;
    const errKey = err ? (has(`hk.err.${err}`) ? `hk.err.${err}` : "hk.err.failed") : null;
    return h("div", { class: "hk-row" },
      h("span", { class: "hk-label", text: t(HK_LABELS[k.id] ?? k.id) }),
      capturing
        ? h("span", { class: "hk-keys capturing", id: "hk-capture", tabindex: "-1", role: "status", text: t("hk.press") })
        : h("span", { class: "hk-keys" }, ...keyCaps(k.key)),
      h("span", { class: "hk-actions" },
        capturing
          ? h("button", { type: "button", class: "small", text: t("hk.cancel"), onclick: () => endCapture() })
          : h("button", { type: "button", class: "small", "data-change-key": k.id, text: t("hk.change"), disabled: hkCapture != null, onclick: () => startCapture(k.id) }),
        // An action that is off out of the box has no default to go back to: Off covers it.
        !capturing && k.default && k.key !== k.default ? h("button", { type: "button", class: "small", text: t("hk.default", { key: k.default }), onclick: () => setHotkey(k.id, k.default) }) : null,
        !capturing && k.key ? h("button", { type: "button", class: "small", text: t("hk.off"), onclick: () => setHotkey(k.id, "") }) : null,
      ),
      errKey ? h("p", { class: "msg tone-bad hk-error", text: t(errKey) }) : null,
    );
  }));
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
