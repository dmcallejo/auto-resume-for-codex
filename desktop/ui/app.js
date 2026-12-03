// auto-resume panel. All visible text comes from I18N (locales/*.json).
const core = window.__TAURI__ && window.__TAURI__.core;
const events = window.__TAURI__ && window.__TAURI__.event;
const $ = (id) => document.getElementById(id);
const t = (k, p) => I18N.t(k, p);

const PAD = 24; // must match PAD in src/main.rs and --pad in style.css
const MORPH_MS = 190;
const IS_MAC = /Mac/i.test(navigator.platform || navigator.userAgent);
if (/Win/i.test(navigator.platform || navigator.userAgent)) document.documentElement.dataset.os = "win";

const el = {
  pill: $("pill"), pillPlus: $("pill-plus"), pillNext: $("pill-next"), pillTime: $("pill-time"),
  panel: $("panel"), card: $("card"),
  chat: $("chat"), chatName: $("chat-name"), status: $("status"), close: $("close"),
  chooser: $("chooser"), search: $("chat-search"), chatList: $("chat-list"),
  attn: $("attn"), attnText: $("attn-text"), attnName: $("attn-name"), attnBtn: $("attn-btn"),
  message: $("message"),
  when: $("when"), whenLabel: $("when-label"), whenTime: $("when-time"), whenRel: $("when-rel"),
  menu: $("when-menu"), menuReset: $("menu-reset"), menuAt: $("menu-at"),
  queue: $("queue"), queueLabel: $("queue-label"), dirty: $("dirty"), kbd: $("kbd"),
  picker: $("picker"), day: $("day"), hh: $("hh"), mm: $("mm"),
  wake: $("wake"), goal: $("goal"), del: $("delete"), newBtn: $("new"), listToggle: $("list-toggle"),
  listWrap: $("list-wrap"), list: $("list"), toast: $("toast"),
  attAdd: $("att-add"), attRow: $("att-row"), attMore: $("att-more"),
  preview: $("preview"), pvImg: $("pv-img"), pvCap: $("pv-cap"), pvClose: $("pv-close"),
  dropbox: $("dropbox"), dbDone: $("db-done"), dbZone: $("db-zone"), dbText: $("db-text"),
  dbBrowse: $("db-browse"), dbHint: $("db-hint"), dbRow: $("db-row"), dbMore: $("db-more"),
  prompt: document.querySelector(".prompt"), promptLayer: $("prompt-layer"),
  skillAdd: $("skill-add"), skillPicker: $("skill-picker"), skillHint: $("skill-hint"), skillLive: $("skill-live"),
};

// ---------- state ----------
let payload = null;          // detection result
let schedules = [];          // editable schedules
let threadId = null;         // selected chat
let needsConfirm = false;    // partial match not yet confirmed
let editing = null;          // schedule being edited
let baseline = "";           // form snapshot when loaded, for the unsaved marker
let timing = "after_reset";  // after_reset | at | now
let atDate = null;           // Date for "at"
let atAuto = false;          // atDate is our default (follows a fresher reset time)
let resetAt = null;          // Date when an after-reset schedule fires
let limited = false;
let panelOpen = false;
let pillOffset = { x: PAD, y: PAD };
let lastBounds = null;
let pillW = 178; // the pill's current width; its window is sized to match
let pillCounting = false;
let pollBusy = false;
let transition = false;
let overlayHold = false;
let holdTimer = 0;
let statusTimer = 0;
let toastTimer = 0;
let delArmed = false;
let delTimer = 0;

function log(msg) {
  try { invoke("ui_log", { msg: String(msg) }).catch(() => {}); } catch { /* never affects the UI */ }
}

function invoke(command, args) {
  if (!core) return Promise.reject(new Error("This screen must run inside the auto-resume desktop app."));
  return core.invoke(command, args);
}

const store = {
  get(k, d) { try { const v = localStorage.getItem("ar." + k); return v == null ? d : JSON.parse(v); } catch { return d; } },
  set(k, v) { try { localStorage.setItem("ar." + k, JSON.stringify(v)); } catch { /* optional */ } },
};

// ---------- formatting ----------
function fmtTime(d) {
  const now = new Date();
  const sameDay = d.toDateString() === now.toDateString();
  const opts = sameDay ? { hour: "2-digit", minute: "2-digit" } : { weekday: "short", hour: "2-digit", minute: "2-digit" };
  try { return new Intl.DateTimeFormat(I18N.lang, opts).format(d); } catch { return d.toLocaleTimeString(); }
}

function fmtIn(d) {
  const ms = d.getTime() - Date.now();
  if (ms < 60e3) return t("time.soon");
  const mins = Math.round(ms / 60e3);
  const h = Math.floor(mins / 60);
  const m = mins % 60;
  return h ? t("time.hm", { h, m }) : t("time.m", { m });
}

function dayLabel(d) {
  const today = new Date();
  const tomorrow = new Date(today.getTime() + 86400e3);
  if (d.toDateString() === today.toDateString()) return t("timing.today");
  if (d.toDateString() === tomorrow.toDateString()) return t("timing.tomorrow");
  try { return new Intl.DateTimeFormat(I18N.lang, { month: "short", day: "numeric" }).format(d); } catch { return d.toDateString(); }
}

// "3m ago" for a Codex timestamp (seconds, or milliseconds if that large).
function fmtAgo(ts) {
  if (!ts) return "";
  const ms = Date.now() - (ts > 1e12 ? ts : ts * 1000);
  const m = Math.floor(ms / 60e3);
  if (m < 1) return t("time.ago_now");
  if (m < 60) return t("time.ago_m", { m });
  const h = Math.floor(m / 60);
  if (h < 48) return t("time.ago_h", { h });
  return t("time.ago_d", { d: Math.floor(h / 24) });
}

function basename(path) {
  const parts = String(path || "").split(/[\\/]/).filter(Boolean);
  return parts.length ? parts[parts.length - 1] : "";
}

function threads() { return payload ? payload.threads || [] : []; }
function threadById(id) { return threads().find((x) => x.id === id) || (payload && payload.candidates || []).find((x) => x.id === id); }
function chatName(id) { const x = threadById(id); return x ? (x.name || t("chat.unnamed")) : id ? id.slice(0, 8) : ""; }

function fireDate(s) {
  // A saved schedule has a pinned fire_at. Do not substitute the live reset
  // time: after the reset it moves to the next window, while the schedule is
  // about to fire at the pinned time.
  if (s && s.fire_at) return new Date(s.fire_at);
  if (s && s.fire_kind === "after_reset") return resetAt;
  return null;
}

// ---------- messages that never move the layout ----------
function flash(key) {
  el.status.textContent = t(key);
  el.status.classList.add("show");
  clearTimeout(statusTimer);
  statusTimer = setTimeout(() => el.status.classList.remove("show"), 2600);
}

function showError(text) {
  // The backend names a known error by its message key ("i18n:<key>").
  if (text.startsWith("i18n:")) text = t(text.slice(5));
  el.toast.textContent = text;
  el.toast.hidden = false;
  hideToastLater();
}
// Long enough to read (longer for long messages); kept while the pointer is on it.
function hideToastLater() {
  clearTimeout(toastTimer);
  const ms = Math.max(6000, el.toast.textContent.length * 60);
  toastTimer = setTimeout(() => { el.toast.hidden = true; }, ms);
}
el.toast.addEventListener("click", () => { el.toast.hidden = true; });
el.toast.addEventListener("pointerenter", () => clearTimeout(toastTimer));
el.toast.addEventListener("pointerleave", () => { if (!el.toast.hidden) hideToastLater(); });

// ---------- panel height follows its content ----------
let fitQueued = false;
function fit() {
  if (!panelOpen || fitQueued || previewItem) return;
  fitQueued = true;
  requestAnimationFrame(async () => {
    fitQueued = false;
    if (!panelOpen || !lastBounds) return;
    // Layout height: unlike getBoundingClientRect, it ignores the morph's scale.
    // The chooser floats over the card and may reach below it: grow the window
    // to fit it while it is open, so its list isn't cut off.
    let h = el.card.offsetHeight;
    if (!el.chooser.hidden) h = Math.max(h, el.chooser.offsetTop + el.chooser.offsetHeight + 8);
    // The skill picker floats below the prompt: grow to show it too.
    if (!el.skillPicker.hidden) {
      const below = el.prompt.offsetTop + el.skillPicker.offsetTop + el.skillPicker.offsetHeight + 8;
      h = Math.max(h, below);
    }
    h = Math.ceil(h);
    try { await invoke("resize_panel", { bounds: lastBounds, height: h }); } catch { /* keep the last size */ }
  });
}
new ResizeObserver(fit).observe(el.card);

// The box keeps its 4-row height and grows only once the text overflows it.
// Hidden (panel closed) it can't be measured, so it is sized again on open.
// WebKit (the macOS app) doesn't always wrap a textarea's lines again after an edit: delete
// the end of a word that had moved to the next line and it stays there, though it fits on the
// line above. The layer behind, drawn afresh, puts it back up, so the text and the caret part.
// Nudging the padding for one layout makes WebKit wrap the whole text again; the caret and the
// scroll position stay. Not while an IME composes (the textarea is left alone then).
function rewrap() {
  const m = el.message;
  m.style.paddingRight = "26.5px";
  void m.offsetHeight;
  m.style.paddingRight = "";
}

function autoGrow() {
  const m = el.message;
  m.style.height = "";
  if (!m.offsetParent || m.scrollHeight <= m.clientHeight) return;
  const border = m.offsetHeight - m.clientHeight;
  m.style.height = Math.min(m.scrollHeight + border, 320) + "px";
}

// ---------- timing ----------
function defaultAt() {
  // The reset time if known and ahead; otherwise 30 minutes from now, rounded up to 5.
  if (resetAt && resetAt.getTime() > Date.now() + 60e3) return new Date(resetAt);
  const d = new Date(Date.now() + 30 * 60e3);
  d.setSeconds(0, 0);
  d.setMinutes(Math.ceil(d.getMinutes() / 5) * 5);
  return d;
}

function setTiming(next, keepAt = false) {
  timing = next;
  if (next === "at" && (!keepAt || !atDate)) { atDate = defaultAt(); atAuto = true; }
  renderTiming();
  renderDirty();
}

function renderTiming() {
  el.when.classList.remove("warn");
  el.whenTime.textContent = "";
  el.whenRel.textContent = "";
  if (timing === "after_reset") {
    el.whenLabel.textContent = t("timing.after_reset");
    // Editing a saved schedule shows its pinned fire time, not the live reset
    // time (which moves to the next window as soon as the reset lands).
    const showAt = editing && editing.fire_kind === "after_reset" && editing.fire_at
      ? new Date(editing.fire_at)
      : resetAt;
    if (showAt) {
      el.whenTime.textContent = fmtTime(showAt);
      el.whenRel.textContent = "· " + fmtIn(showAt);
    } else {
      el.whenRel.textContent = "· " + t("timing.reset_unknown");
    }
  } else if (timing === "at") {
    el.whenLabel.textContent = t("timing.at");
    el.whenTime.textContent = fmtTime(atDate);
    if (atDate.getTime() <= Date.now()) {
      el.when.classList.add("warn");
      el.whenRel.textContent = "· " + t("timing.past");
    } else if (limited && resetAt && atDate.getTime() < resetAt.getTime()) {
      el.when.classList.add("warn");
      el.whenRel.textContent = "· " + t("timing.before_reset");
    } else {
      el.whenRel.textContent = "· " + fmtIn(atDate);
    }
  } else {
    el.whenLabel.textContent = t("timing.now");
  }
  el.picker.hidden = timing !== "at";
  if (timing === "at") {
    el.day.textContent = dayLabel(atDate);
    el.hh.value = String(atDate.getHours()).padStart(2, "0");
    el.mm.value = String(atDate.getMinutes()).padStart(2, "0");
  }
  el.menuReset.textContent = resetAt ? `${fmtTime(resetAt)} · ${fmtIn(resetAt)}` : "";
  el.menuAt.textContent = timing === "at" ? fmtTime(atDate) : "";
  for (const b of el.menu.querySelectorAll("[data-timing]")) b.classList.toggle("sel", b.dataset.timing === timing);
}

el.when.addEventListener("click", (e) => {
  e.stopPropagation();
  closeChooser();
  el.menu.hidden = !el.menu.hidden;
});
el.menu.addEventListener("click", (e) => {
  const b = e.target.closest("[data-timing]");
  if (!b) return;
  el.menu.hidden = true;
  setTiming(b.dataset.timing);
  if (timing !== "now") store.set("timing", timing);
  if (timing === "at") el.hh.focus();
});

function setClock() {
  const h = Math.min(23, Math.max(0, parseInt(el.hh.value, 10) || 0));
  const m = Math.min(59, Math.max(0, parseInt(el.mm.value, 10) || 0));
  const d = new Date(atDate);
  d.setHours(h, m, 0, 0);
  atDate = d;
  atAuto = false;
  renderTiming();
  renderDirty();
}
for (const input of [el.hh, el.mm]) {
  input.addEventListener("change", setClock);
  input.addEventListener("keydown", (e) => {
    if (e.key !== "ArrowUp" && e.key !== "ArrowDown") return;
    e.preventDefault();
    const step = (e.key === "ArrowUp" ? 1 : -1) * (input === el.hh ? 60 : 5);
    atDate = new Date(atDate.getTime() + step * 60e3);
    atAuto = false;
    renderTiming();
    renderDirty();
  });
}
el.day.addEventListener("click", () => {
  // Toggle today <-> tomorrow, keeping the clock time.
  const today = new Date().toDateString() === atDate.toDateString();
  atDate = new Date(atDate.getTime() + (today ? 1 : -1) * 86400e3);
  atAuto = false;
  renderTiming();
  renderDirty();
});
for (const b of el.picker.querySelectorAll("[data-add]")) {
  b.addEventListener("click", () => {
    atDate = new Date(atDate.getTime() + Number(b.dataset.add) * 60e3);
    atAuto = false;
    renderTiming();
    renderDirty();
  });
}

// ---------- skills: pills in the prompt (tokens.js; README "Skills") ----------
// The textarea holds display text, where a picked skill is a token that the layer behind
// it draws as a pill with the cube icon. The schedule stores saved text: $name, or
// [$name](path) when two skills share the name. Each token has a record of the skill it
// means; records follow edits (track), undo/redo (history) and IME composition.
const ST = window.SkillTokens;
let skills = [];              // the chosen chat's skills (list_skills)
let skillsFor = undefined;    // the cwd they were loaded for
let skillsState = "idle";     // idle | loading | ready | error
let skillsSeq = 0;            // the latest list_skills request; an older answer is ignored
let records = [];             // { start, name, path, state } per token
let graveyard = [];           // recently dropped records (undo brings them back)
let pendingRecords = [];      // records for tokens an edit is inserting on purpose
let dragged = null;           // text dragged within the box, with its pills' records
let prevText = "";            // the display text before the current edit
let undoStack = [];           // { text, records } before each edit
let redoStack = [];
let composing = false;
let ime = null;               // { start, text } while an IME composes
let pick = null;              // the open picker: { from, to, items, idx, replace }
let loadedSaved = null;       // the saved text the form was loaded with (re-shown once skills arrive)
let loadedEdited = false;     // the box was edited since (then it's left as it is)
let pillMeasured = false;
let pasting = false;          // the current edit is a paste: no $ picker for it

const CUBE_SVG = '<svg class="cube" viewBox="0 0 24 24" aria-hidden="true"><path d="M21 8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16Z"/><path d="m3.3 7 8.7 5 8.7-5"/><path d="M12 22V12"/></svg>';
const escHtml = (x) => x.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");

/** The prompt as it will be stored and sent, and the tokens still needing a choice. */
function promptSaved() { return ST.toSaved(el.message.value, records, skills); }
function promptText() { return promptSaved().text; }

/** Show a saved prompt in the box (a fresh form or a loaded schedule). */
function setPromptText(saved) {
  loadedSaved = saved;
  loadedEdited = false;
  const d = ST.toDisplay(saved, skills);
  el.message.value = d.text;
  records = d.records;
  prevText = d.text;
  graveyard = []; pendingRecords = []; undoStack = []; redoStack = [];
  closeSkillPicker();
  renderPromptLayer();
}

/** A pill's record against the chat's current skills (tokens.js recheck). */
function recheckPill(r) { return ST.recheck(r, skills); }

// Skills of the chosen chat's folder, loaded in the background (stable read-only skills/list).
// `reload`: re-scan even if this folder's skills are loaded (every panel open does, so a skill
// installed while the app runs shows up). The current list stays in use until the new one
// arrives, and a failed refresh keeps it.
async function loadSkills({ reload = false } = {}) {
  const th = threadById(threadId);
  const cwd = th && th.cwd ? th.cwd : null;
  const same = skillsFor === cwd && skillsState !== "error";
  if (same && !reload) return;
  const seq = ++skillsSeq;
  if (!same) {
    skillsFor = cwd;
    skills = [];
    skillsState = "loading";
    if (pick && !pick.closed) drawSkillPicker();
  }
  try {
    const list = await invoke("list_skills", { cwd, reload });
    if (seq !== skillsSeq) return; // a newer request (or another chat) took over
    skills = list || [];
    skillsState = "ready";
  } catch (e) {
    if (seq !== skillsSeq) return;
    log(`list_skills failed: ${e}`);
    if (same) return; // keep the list we had
    // Another folder's skills couldn't be read: show that, but leave the pills as they are
    // rather than mark them all missing against an empty list.
    skills = [];
    skillsState = "error";
    if (pick && !pick.closed) drawSkillPicker();
    return;
  }
  // A loaded prompt is shown again with its skills as pills, unless it was edited since.
  // Only rewrite the box if that changes its text: rewriting drops the selection (e.g. the
  // default prompt, selected on open, which has no skills to show).
  const shown = loadedSaved != null && !loadedEdited ? ST.toDisplay(loadedSaved, skills) : null;
  // Unedited, the prompt is still the one loaded: what it saves as may change with the skills
  // (a link to a name that's no longer shared saves as $name), and the form isn't changed by it.
  const was = shown ? promptText().trim() : null;
  if (shown && shown.text !== el.message.value) {
    const m = el.message;
    const sel = document.activeElement === m ? [m.selectionStart, m.selectionEnd] : null;
    setPromptText(loadedSaved);
    if (sel) {
      // The caret goes back where it was, but never inside what's now a pill.
      const [s0, s1] = [Math.min(sel[0], m.value.length), Math.min(sel[1], m.value.length)];
      const tk = s0 === s1 ? ST.tokenAt(m.value, s0, { inside: true }) : null;
      const c = tk ? (s0 - tk.start < tk.end - s0 ? tk.start : tk.end) : null;
      if (tk) m.setSelectionRange(c, c);
      else { m.setSelectionRange(s0, s1); expandSelectionToPills(); }
    }
    autoGrow(); // pills are wider than their $name
  } else if (shown) {
    records = shown.records;
    renderPromptLayer();
  } else {
    // The same text, re-checked against this chat's skills (a pill moved here from another
    // chat may name a skill this one doesn't have, or now have exactly one by its name).
    records = ST.track(prevText, el.message.value, records, skills, {}).records.map(recheckPill);
    renderPromptLayer();
  }
  if (shown && baseline) {
    const b = JSON.parse(baseline);
    if (b[1] === was) { b[1] = promptText().trim(); baseline = JSON.stringify(b); }
  }
  renderDirty();
  if (pick && !pick.closed) openSkillPicker(pick);
}

// Pill geometry from the font's metrics (so it holds for SF and Segoe UI): even room on all
// four sides around the cube and name, the cube's outline (its stroke spans 20 of its 24
// units) sized to leave a 3.5 px gap before the name and centred on the capitals' middle.
function measurePill() {
  if (!el.promptLayer.offsetParent) return; // hidden: measured on open
  const cs = getComputedStyle(el.message);
  const ctx = document.createElement("canvas").getContext("2d");
  ctx.font = `${cs.fontSize} ${cs.fontFamily}`;
  const w = (x) => ctx.measureText(x).width;
  const capH = ctx.measureText("H").actualBoundingBoxAscent;
  const ascH = ctx.measureText("Hdfi").actualBoundingBoxAscent;
  const desc = ctx.measureText("gjpqy").actualBoundingBoxDescent;
  const nb = w(ST.NB), nn = w(ST.NN), reserved = w(ST.SYM);
  const probe = document.createElement("span");
  probe.textContent = "Hp";
  const base = document.createElement("span");
  base.style.cssText = "display:inline-block;width:0;height:0;vertical-align:baseline";
  probe.append(base);
  el.promptLayer.append(probe);
  const pr = probe.getBoundingClientRect();
  const baseline = base.getBoundingClientRect().top - pr.top;
  probe.remove();
  const pad = nb + 0.5;
  const ink = Math.min(capH, reserved + nn + 0.9 - (pad - nb) - 3.5);
  const boxSize = ink / (20 / 24);
  const margin = (boxSize - ink) / 2;
  const icoTop = baseline - capH / 2 - ink / 2;
  const top = Math.min(baseline - ascH, icoTop);
  const bottom = baseline + desc;
  const set = (k, v) => el.prompt.style.setProperty(k, `${v.toFixed(2)}px`);
  set("--pill-pad-t", Math.max(0, pad - top));
  set("--pill-pad-b", Math.max(0, pad - (pr.height - bottom)));
  set("--pill-ico-size", boxSize);
  set("--pill-ico-left", pad - nb - margin);
  set("--pill-ico-top", icoTop - margin);
  pillMeasured = true;
}

function renderPromptLayer() {
  if (!pillMeasured) measurePill();
  const text = el.message.value;
  const plain = (from, to) => {
    if (!ime || !ime.text) return escHtml(text.slice(from, to));
    const a = Math.max(from, ime.start), b = Math.min(to, ime.start + ime.text.length);
    if (a >= b) return escHtml(text.slice(from, to));
    return escHtml(text.slice(from, a)) + `<u class="ime">${escHtml(text.slice(a, b))}</u>` + escHtml(text.slice(b, to));
  };
  let html = "";
  let last = 0;
  for (const tk of ST.scan(text)) {
    const r = records.find((x) => x.start === tk.start) || { state: "ok" };
    const active = pick && pick.replace && pick.replace.start === tk.start ? " active" : "";
    const [lead, sym, rest] = ST.tokenParts(text.slice(tk.start, tk.end));
    html += plain(last, tk.start) +
      `<mark class="${r.state}${active}">${escHtml(lead)}<span class="sym">${escHtml(sym)}</span>${escHtml(rest)}</mark>`;
    last = tk.end;
  }
  el.promptLayer.innerHTML = html + plain(last, text.length) + "\n";
  el.promptLayer.scrollTop = el.message.scrollTop;
  renderSkillHint();
}

function renderSkillHint() {
  const h = el.skillHint;
  const at = el.message.selectionStart === el.message.selectionEnd ? ST.tokenAt(el.message.value, el.message.selectionStart) : null;
  const r = at && (records.find((x) => x.start === at.start) || ST.resolve(skills, at.name));
  if (!r || document.activeElement !== el.message) { if (!h.hidden) { h.hidden = true; fit(); } return; }
  h.classList.toggle("warn", r.state !== "ok");
  if (r.state === "choose") h.textContent = t("skills.choose", { name: at.name });
  else if (r.state === "missing") h.textContent = t("skills.missing", { name: at.name });
  else {
    const sk = skills.find((x) => x.path === r.path);
    h.innerHTML = `${CUBE_SVG} ${escHtml(at.name)}${sk ? " · " + escHtml(sk.origin) : ""}`;
  }
  if (h.hidden) { h.hidden = false; fit(); }
}

// Undo/redo follow the browser's history: each edit saves the records from before it, and a
// text seen before brings its records back exactly (this also undoes a pick).
function onPromptInput(e) {
  loadedEdited = true;
  const now = el.message.value;
  const type = (e && e.inputType) || "";
  if (type === "insertFromDrop" && dragged) {
    // The dropped text is selected: its pills are the dragged ones, at their new place.
    const m = el.message, e1 = m.selectionEnd, s1 = e1 - dragged.text.length;
    if (s1 >= 0 && now.slice(s1, e1) === dragged.text) pendingRecords = dragged.recs.map((r) => ({ ...r, start: r.start + s1 }));
  }
  const before = prevText;
  const history = type === "historyUndo" || type === "historyRedo";
  let restored = false;
  if (history) {
    const from = type === "historyUndo" ? undoStack : redoStack;
    const to = type === "historyUndo" ? redoStack : undoStack;
    const i = from.map((x) => x.text).lastIndexOf(now);
    if (i >= 0) {
      to.push({ text: prevText, records: records.map((r) => ({ ...r })) });
      records = from[i].records.map((r) => ({ ...r }));
      from.length = i;
      restored = true;
    }
  } else {
    undoStack.push({ text: prevText, records: records.map((r) => ({ ...r })) });
    if (undoStack.length > 300) undoStack.shift();
    redoStack = [];
  }
  if (!restored) {
    const caret = history ? null : el.message.selectionEnd; // undo/redo misplace the caret
    const res = ST.track(prevText, now, records, skills, { caret, graveyard, pending: pendingRecords });
    records = res.records;
    graveyard = res.graveyard;
  }
  pendingRecords = [];
  prevText = now;
  renderPromptLayer(); // safe while an IME composes: only the textarea must be left alone
  if (composing) return;
  rewrap();
  const m = el.message;
  if (history && m.selectionStart !== m.selectionEnd) {
    // The browser selects what it believes an undo put back; next to a pill's no-break
    // spaces that includes unchanged text. Keep only what changed.
    const ch = ST.changedRange(before, now);
    const s0 = m.selectionStart, e0 = m.selectionEnd;
    const s1 = ch ? Math.max(s0, ch.from) : e0, e1 = ch ? Math.min(e0, ch.to) : e0;
    if (s1 < e1) m.setSelectionRange(s1, e1);
    else { const c = ch ? ch.from : e0; m.setSelectionRange(c, c); }
  }
  // A caret left inside a pill goes to its start after undo/redo, else its nearer edge.
  const inside = m.selectionStart === m.selectionEnd ? ST.tokenAt(m.value, m.selectionStart, { inside: true }) : null;
  if (inside) {
    const c = m.selectionStart;
    const to = history || c - inside.start < inside.end - c ? inside.start : inside.end;
    m.setSelectionRange(to, to);
  }
  // The picker opens while typing a $, not after pasting text that ends in one.
  if (pasting || type === "insertFromPaste") { pasting = false; closeSkillPicker(); return; }
  updateSkillPicker();
}

// A selection that cuts through a pill grows to cover it; a caret is never made a selection.
function expandSelectionToPills() {
  const m = el.message;
  let a = m.selectionStart, b = m.selectionEnd;
  if (a === b) return;
  for (const tk of ST.scan(m.value)) {
    if (tk.start < a && a < tk.end) a = tk.start;
    if (tk.start < b && b < tk.end) b = tk.end;
  }
  if (a !== m.selectionStart || b !== m.selectionEnd) m.setSelectionRange(a, b, m.selectionDirection);
}

// A click inside a pill puts the caret at its nearer edge; a pill needing a choice opens
// the picker for that pill.
function snapToPill() {
  if (composing) return;
  const m = el.message;
  if (m.selectionStart !== m.selectionEnd) { expandSelectionToPills(); renderSkillHint(); return; }
  const c = m.selectionStart;
  const tk = ST.tokenAt(m.value, c, { inside: true });
  if (tk) { const to = c - tk.start < tk.end - c ? tk.start : tk.end; m.setSelectionRange(to, to); }
  renderSkillHint();
  const at = tk || ST.tokenAt(m.value, m.selectionStart);
  const r = at && records.find((x) => x.start === at.start);
  if (r && r.state === "choose") openSkillPicker({ replace: at, query: "", onlyName: at.name });
}

// ----- the picker -----
function pickTarget() {
  const r = pick && pick.replace;
  if (!r) return null;
  return ST.scan(el.message.value).find((x) => x.start === r.start && x.end === r.end && x.name === r.name) || null;
}
function updateSkillPicker() {
  if (composing) return;
  if (pick && pick.replace) { if (!pickTarget()) closeSkillPicker(); return; }
  const m = el.message;
  const q = m.selectionStart === m.selectionEnd ? ST.dollarQuery(m.value, m.selectionStart) : null;
  if (!q) { closeSkillPicker(); return; }
  if (pick && pick.closed && pick.from === q.from) return; // closed with Esc for this $
  openSkillPicker({ from: q.from, to: m.selectionStart, query: q.query });
}
// The picker belongs to where the caret is: moving the caret away closes it.
function skillPickerFollowsCaret() {
  if (!pick || pick.closed || composing) return;
  const m = el.message, a = m.selectionStart, b = m.selectionEnd;
  if (pick.replace) {
    const tk = pickTarget();
    if (!tk || a !== b || a < tk.start || a > tk.end) closeSkillPicker();
    return;
  }
  const q = a === b ? ST.dollarQuery(m.value, a) : null;
  if (!q || q.from !== pick.from) closeSkillPicker();
}
function openSkillPicker({ from = 0, to = 0, query = "", onlyName = null, replace = null }) {
  const items = ST.filterSkills(skills, query, onlyName);
  const keep = pick && !pick.closed && pick.from === from && !replace ? Math.min(pick.idx, Math.max(items.length - 1, 0)) : 0;
  pick = { from, to, query, onlyName, replace, items, idx: keep, closed: false };
  loadSkills();
  drawSkillPicker();
  if (replace) renderPromptLayer();
}
// For screen readers (a textarea can't be a combobox): say what the picker shows.
let announced = "";
function announce(text) {
  if (text === announced) return;
  announced = text;
  el.skillLive.textContent = text;
}
function drawSkillPicker() {
  const p = el.skillPicker;
  p.hidden = false;
  if (!pick.items.length) {
    const key = skillsState === "loading" ? "skills.loading" : skillsState === "error" ? "skills.error"
      : skills.length ? "skills.no_match" : "skills.none";
    p.innerHTML = `<div class="skill-empty">${escHtml(t(key))}</div>`;
    announce(t(key));
  } else {
    p.innerHTML = pick.items.map((x, i) => `<div class="skill-row${i === pick.idx ? " on" : ""}" role="option" aria-selected="${i === pick.idx}" id="skill-opt${i}" data-i="${i}" title="${escHtml(x.path)}">${CUBE_SVG}<span class="n">${escHtml(x.name)}</span><span class="d">${escHtml(x.description || "")}</span>${x.shared ? `<span class="o">${escHtml(x.origin)}</span>` : ""}</div>`).join("");
    el.message.setAttribute("aria-activedescendant", `skill-opt${pick.idx}`);
    p.querySelector(".skill-row.on")?.scrollIntoView({ block: "nearest" });
    const cur = pick.items[pick.idx];
    announce(`${t("skills.count", { n: pick.items.length })}. ${cur.name}${cur.description ? ", " + cur.description : ""}`);
  }
  fit();
}
function closeSkillPicker(byEsc = false) {
  const had = pick && pick.replace;
  announced = "";
  el.skillPicker.hidden = true;
  el.message.removeAttribute("aria-activedescendant");
  if (pick) pick = byEsc && !pick.replace ? { ...pick, closed: true } : null;
  if (had) renderPromptLayer();
  fit();
}
function chooseSkill(sk) {
  const m = el.message;
  let from, to, before = "", after = "";
  if (pick.replace) {
    const tk = pickTarget();
    if (!tk) { closeSkillPicker(); return; }
    ({ start: from, end: to } = tk);
  } else {
    from = pick.from; to = pick.to;
    ({ before, after } = ST.padFor(m.value, from, to));
  }
  pendingRecords = [{ name: sk.name, path: sk.path, state: "ok", pinned: Boolean(sk.shared), start: from + before.length }];
  closeSkillPicker();
  m.focus();
  m.setSelectionRange(from, to);
  document.execCommand("insertText", false, before + ST.tokenText(sk.name) + after); // one undo step
}
el.skillPicker.addEventListener("mousedown", (e) => {
  e.preventDefault(); // keep the caret in the box (also on the scrollbar, which would close the picker)
  const row = e.target.closest(".skill-row");
  if (!row || !pick) return;
  chooseSkill(pick.items[+row.dataset.i]);
});
el.skillAdd.addEventListener("mousedown", (e) => e.preventDefault()); // keep the caret
el.skillAdd.addEventListener("click", () => {
  const m = el.message;
  m.focus();
  const c = m.selectionStart;
  const before = c > 0 && !/[ \t\n\r]/.test(m.value[c - 1]) ? " " : "";
  document.execCommand("insertText", false, before + "$"); // the $ opens the picker
});

// ----- keys, mouse, clipboard, IME -----
// Where a word step from `c` ends when the browser's own step would reach a pill: the pill's
// far edge; else null (the browser takes the step). The browser is asked where its step
// goes, because word boundaries differ between engines (WebKit steps over punctuation and line
// breaks next to a pill, Chromium doesn't); the selection is put back as it was.
function wordStep(c, back) {
  const m = el.message, sel = window.getSelection();
  if (!sel || !sel.modify) return ST.wordEdge(m.value, c, back);
  const a = m.selectionStart, b = m.selectionEnd, dir = m.selectionDirection;
  m.setSelectionRange(c, c);
  sel.modify("move", back ? "backward" : "forward", "word");
  const to = m.selectionStart;
  m.setSelectionRange(a, b, dir);
  // The nearest pill the step enters or crosses is where it stops: WebKit's step can also run
  // past a one-word pill ("Check $inspire" → before "Check") or on into the pill before it.
  const tks = ST.scan(m.value);
  const tk = back
    ? tks.filter((x) => x.start < c && x.end > to).pop()
    : tks.find((x) => x.end > c && x.start < to);
  return tk ? (back ? tk.start : tk.end) : null;
}

el.message.addEventListener("keydown", (e) => {
  if (e.isComposing || e.keyCode === 229) return; // the IME owns these keys
  if (pick && !pick.closed) {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const n = pick.items.length;
      if (n) pick.idx = (pick.idx + (e.key === "ArrowDown" ? 1 : n - 1)) % n;
      drawSkillPicker();
      return;
    }
    if ((e.key === "Enter" || e.key === "Tab") && !e.metaKey && !e.ctrlKey && !e.shiftKey && pick.items.length) {
      e.preventDefault();
      chooseSkill(pick.items[pick.idx]);
      return;
    }
    if (e.key === "Escape") { e.preventDefault(); e.stopPropagation(); closeSkillPicker(true); return; }
  }
  const m = el.message, a = m.selectionStart, b = m.selectionEnd;
  // A word at a time: Option on macOS, Ctrl on Windows. macOS's Ctrl+H / Ctrl+D are Backspace /
  // Delete. Cmd steps to a line's edge, which is never inside a pill (pills don't wrap).
  const emacs = IS_MAC && e.ctrlKey && !e.altKey && !e.metaKey && (e.key === "h" || e.key === "d");
  const plain = (!e.altKey && !e.metaKey && !e.ctrlKey) || emacs;
  const word = IS_MAC ? e.altKey && !e.ctrlKey && !e.metaKey : e.ctrlKey && !e.altKey && !e.metaKey;
  const key = emacs ? (e.key === "h" ? "Backspace" : "Delete") : e.key;
  const edge = (c, back) => (plain ? ST.pillEdge(m.value, c, back) : word ? wordStep(c, back) : null);
  if (key === "Backspace" || key === "Delete") {
    if (a !== b) { expandSelectionToPills(); return; } // any delete removes the selection
    const to = edge(a, key === "Backspace");
    if (to != null) m.setSelectionRange(Math.min(a, to), Math.max(a, to)); // the native delete removes it
    return;
  }
  if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
  const back = e.key === "ArrowLeft";
  if (!e.shiftKey) {
    if (a !== b) return;
    const to = edge(a, back);
    if (to != null) { e.preventDefault(); m.setSelectionRange(to, to); renderSkillHint(); }
    return;
  }
  // Shift: the selection's moving end steps over a whole pill, so it can shrink back too.
  const dir = m.selectionDirection; // "none" after a double-click: it grows the way the arrow points
  const fwd = dir === "forward" || (dir === "none" && !back);
  const focus = a === b || fwd ? b : a, anchor = a === b || fwd ? a : b;
  const to = edge(focus, back);
  if (to == null) return;
  e.preventDefault();
  if (to === anchor) m.setSelectionRange(to, to);
  else m.setSelectionRange(Math.min(anchor, to), Math.max(anchor, to), to < anchor ? "backward" : "forward");
  renderSkillHint();
});
el.message.addEventListener("mouseup", () => setTimeout(snapToPill));
// Text dragged within the box (dragged, above): what its pills were, so the drop brings them
// back as they were.
el.message.addEventListener("dragstart", () => {
  const m = el.message, a = m.selectionStart, b = m.selectionEnd;
  dragged = { text: m.value.slice(a, b), recs: records.filter((r) => r.start >= a && r.start < b).map((r) => ({ ...r, start: r.start - a })) };
});
el.message.addEventListener("dragend", () => { dragged = null; });
el.message.addEventListener("keyup", (e) => { if (!e.isComposing && /^(Arrow|Home|End|Page)/.test(e.key)) { snapToPill(); updateSkillPicker(); } });
el.message.addEventListener("select", () => { if (!composing) expandSelectionToPills(); });
el.message.addEventListener("scroll", () => { el.promptLayer.scrollTop = el.message.scrollTop; });
el.message.addEventListener("blur", () => { renderSkillHint(); setTimeout(() => { if (document.activeElement !== el.message) closeSkillPicker(); }, 0); });
document.addEventListener("selectionchange", () => {
  if (document.activeElement !== el.message) return;
  renderSkillHint();
  skillPickerFollowsCaret();
});
el.message.addEventListener("compositionstart", () => {
  composing = true;
  ime = { start: el.message.selectionStart, text: "" };
  closeSkillPicker();
});
el.message.addEventListener("compositionupdate", (e) => { if (ime) ime.text = e.data || ""; });
el.message.addEventListener("compositionend", () => {
  composing = false;
  ime = null;
  requestAnimationFrame(() => {
    if (!composing) { rewrap(); autoGrow(); }
    renderPromptLayer();
    updateSkillPicker();
  });
});
// Copy and cut put two forms on the clipboard, as the Codex app does: plain text in the saved
// form (a skill still works pasted into Codex's CLI or a plain editor), and HTML in which
// each pill is a span naming its skill. Pasting HTML brings back exactly those pills, and
// a typed "$name" stays text; pasting plain text makes pills only of skill links.
function selectedSaved() {
  expandSelectionToPills();
  const m = el.message, a = m.selectionStart, b = m.selectionEnd;
  const recs = records.filter((r) => r.start >= a && r.start < b).map((r) => ({ ...r, start: r.start - a }));
  return ST.toSaved(m.value.slice(a, b), recs, skills).text;
}
function selectedHtml() {
  const m = el.message, a = m.selectionStart, b = m.selectionEnd;
  const recs = records.filter((r) => r.start >= a && r.start < b).map((r) => ({ ...r, start: r.start - a }));
  return ST.toClipboardHtml(m.value.slice(a, b), recs, skills);
}
// The browser's own copy and cut unless the selection holds a pill (plain text stays plain,
// also in rich-text apps).
function selectionHasPills() {
  const m = el.message;
  if (m.selectionStart === m.selectionEnd) return false;
  expandSelectionToPills();
  return ST.scan(m.value).some((t) => t.start < m.selectionEnd && t.end > m.selectionStart);
}
el.message.addEventListener("copy", (e) => {
  if (!selectionHasPills()) return;
  e.preventDefault();
  e.clipboardData.setData("text/plain", selectedSaved()); // also widens the selection to whole pills
  e.clipboardData.setData("text/html", selectedHtml());
});
el.message.addEventListener("cut", (e) => {
  if (!selectionHasPills()) return;
  e.preventDefault();
  e.clipboardData.setData("text/plain", selectedSaved());
  e.clipboardData.setData("text/html", selectedHtml());
  document.execCommand("delete"); // one undo step
});
// Clipboard HTML with skill spans (ours, or the Codex app's) → saved text in which each span
// is a skill link and everything else is the text as it was.
function skillHtmlToSaved(html) {
  const doc = new DOMParser().parseFromString(html, "text/html");
  let text = "";
  const pills = new Set(); // where a pill without a chosen copy (no path) starts
  const walk = (node) => {
    for (const n of node.childNodes) {
      if (n.nodeType === Node.TEXT_NODE) { text += n.data; continue; }
      if (n.nodeType !== Node.ELEMENT_NODE) continue;
      const name = n.getAttribute("skill-mention-name");
      if (name) {
        const path = n.getAttribute("skill-mention-path");
        if (path) text += `[$${name}](${path})`;
        else { pills.add(text.length); text += `$${name}`; }
        continue;
      }
      if (n.tagName === "BR") { text += "\n"; continue; }
      const block = /^(P|DIV|LI|H[1-6])$/.test(n.tagName);
      if (block && text && !text.endsWith("\n")) text += "\n";
      walk(n);
    }
  };
  walk(doc.body);
  return { text, pills };
}
function pasteSkillLinks(e) {
  const html = e.clipboardData.getData("text/html");
  const fromHtml = html && /skill-mention-name=/.test(html);
  const got = fromHtml ? skillHtmlToSaved(html) : { text: e.clipboardData.getData("text/plain"), pills: null };
  got.text = got.text.replace(/\r\n?/g, "\n"); // as the textarea keeps them (Windows copies \r\n)
  // Only the spans and links become pills; a "$name" typed in the text stays text.
  const d = ST.toDisplay(got.text, skills, { bare: false, bareAt: got.pills });
  if (!d.records.length) return; // no pills in it: the native paste
  e.preventDefault();
  const at = el.message.selectionStart;
  pendingRecords = d.records.map((r) => ({ ...r, start: r.start + at }));
  pasting = true;
  document.execCommand("insertText", false, d.text);
}
new ResizeObserver(() => { el.promptLayer.style.height = el.message.offsetHeight + "px"; }).observe(el.message);

// ---------- form state ----------
function snapshot() {
  return JSON.stringify([threadId, promptText().trim(), timing, timing === "at" && atDate ? atDate.getTime() : 0, el.wake.checked, el.goal.checked, attKeys()]);
}

function renderDirty() {
  const changed = snapshot() !== baseline;
  const hasPrompt = promptText().trim().length > 0;
  el.dirty.hidden = !(editing && changed);
  el.queue.disabled = !threadId || !hasPrompt || needsConfirm || (editing && !changed);
}

// Focus the prompt; while it still holds the untouched default, select it so the
// first keystroke replaces it.
function focusPrompt() {
  el.message.focus();
  if (!editing && el.message.value === t("prompt.default")) el.message.select();
}

function loadForm(s) {
  editing = s;
  delArmed = false;
  clearTimeout(delTimer);
  if (s) {
    threadId = s.thread_id;
    setPromptText(s.message);
    if (s.fire_kind === "after_reset") {
      timing = "after_reset";
    } else {
      timing = "at";
      atDate = new Date(s.fire_at);
      atAuto = false;
    }
    el.wake.checked = Boolean(s.keep_awake);
    el.goal.checked = Boolean(s.resume_goal);
  } else {
    // A ready-made prompt, so Queue works without typing (an idea from
    // codex-auto-resume-windows' default continuation message).
    setPromptText(t("prompt.default"));
    timing = store.get("timing", "after_reset") === "at" ? "at" : "after_reset";
    atDate = timing === "at" ? defaultAt() : null;
    atAuto = timing === "at";
    el.wake.checked = Boolean(store.get("wake", false));
    el.goal.checked = Boolean(store.get("goal", false));
  }
  el.queueLabel.textContent = t(s ? "action.update" : "action.queue");
  el.del.hidden = !s;
  el.newBtn.hidden = !s;
  el.del.textContent = t("action.delete");
  closePreview();
  setAttachments(s ? (s.attachments || []).map(fromSaved) : []);
  autoGrow();
  renderTiming();
  renderChat();
  renderList();
  baseline = snapshot();
  renderDirty();
}

// ---------- unsent drafts (memory only) ----------
// A prompt edited but not queued or updated is kept per chat while the app runs, and comes
// back when the panel opens on that chat again. Only in this page's memory, never written to
// disk: quitting the app clears it.
const drafts = new Map(); // thread id -> the form as it was left

function saveDraft() {
  if (!threadId) return;
  const editingId = editing ? editing.id : null;
  // An empty prompt isn't a draft: the box starts from the default prompt (or the saved
  // schedule) again next time.
  if (!promptText().trim()) { drafts.delete(threadId); return; }
  if (snapshot() === baseline) {
    // Nothing unsaved here; a draft for another schedule of this chat stays.
    const d = drafts.get(threadId);
    if (d && d.editingId === editingId) drafts.delete(threadId);
    return;
  }
  drafts.set(threadId, {
    editingId,
    display: el.message.value, // the box's own text and pills, so typed and picked skills stay as they were
    records: records.map((r) => ({ ...r })),
    timing,
    atDate: atDate ? atDate.getTime() : null,
    atAuto,
    wake: el.wake.checked,
    goal: el.goal.checked,
    atts: atts.map((a) => ({ ...a })),
  });
}

/** Bring back this chat's draft, if any, over the form just loaded for it. */
function restoreDraft(id) {
  const d = drafts.get(id);
  if (!d) return false;
  const own = d.editingId ? schedules.find((s) => s.id === d.editingId) : null;
  if (own) {
    loadForm(own);
  } else {
    // A new prompt, or one whose schedule has since been sent or deleted: it's compared with
    // this chat's fresh form, so it still counts as unsent.
    threadId = id;
    loadForm(null);
  }
  el.message.value = d.display;
  records = d.records.map((r) => ({ ...r }));
  prevText = d.display;
  loadedSaved = null;
  graveyard = []; pendingRecords = []; undoStack = []; redoStack = [];
  timing = d.timing;
  atDate = d.atDate != null ? new Date(d.atDate) : null;
  atAuto = d.atAuto;
  el.wake.checked = d.wake;
  el.goal.checked = Boolean(d.goal);
  // Without its schedule, saved items can't be kept by position: a file is added again by its
  // path, a loaded image by its data, and an image that was never loaded is dropped.
  const items = d.atts.map((a) => ({ ...a, imagePromise: null }));
  setAttachments(own ? items : items.flatMap((a) => {
    if (a.keep == null) return [a];
    if (a.kind === "file" ? !a.path : !a.dataUrl) return [];
    return [{ ...a, keep: null, uid: ++attSeq }];
  }));
  autoGrow();
  renderPromptLayer();
  renderTiming();
  renderDirty();
  return true;
}

function renderChat() {
  el.chatName.classList.remove("pending");
  el.chatName.textContent = threadId ? chatName(threadId) : "";
  if (!payload) {
    el.chatName.textContent = t("chat.detecting");
    el.chatName.classList.add("pending");
  }
  if (threadId && payload) loadSkills(); // in the background; a no-op for the same folder
}

function renderAttention() {
  const partial = payload && payload.resolved && payload.tier && payload.tier !== "exact";
  needsConfirm = Boolean(partial) && threadId === payload.resolved.id;
  if (needsConfirm) {
    el.attnText.textContent = t("chat.partial");
    el.attnName.textContent = payload.resolved.name;
    el.attnBtn.textContent = t("chat.confirm");
    el.attnBtn.dataset.act = "confirm";
    el.attn.hidden = false;
    el.chat.hidden = true;
  } else if (payload && !threadId && payload.ambiguous && (payload.same_name || []).length > 1) {
    el.attnText.textContent = t("chat.ambiguous", { n: payload.same_name.length });
    el.attnName.textContent = chatName(payload.same_name[0]);
    el.attnBtn.textContent = t("chat.choose") + " ▾";
    el.attnBtn.dataset.act = "choose";
    el.attn.hidden = false;
    el.chat.hidden = true;
  } else if (payload && !threadId) {
    el.attnText.textContent = t("chat.none");
    el.attnName.textContent = "";
    el.attnBtn.textContent = t("chat.choose") + " ▾";
    el.attnBtn.dataset.act = "choose";
    el.attn.hidden = false;
    el.chat.hidden = true;
  } else {
    el.attn.hidden = true;
    el.chat.hidden = false;
  }
}

// A partial match's name opens the chooser, like the chat name it stands in for.
el.attnName.addEventListener("click", (e) => { e.stopPropagation(); openChooser(); });

el.attnBtn.addEventListener("click", (e) => {
  e.stopPropagation();
  if (el.attnBtn.dataset.act === "confirm") {
    needsConfirm = false;
    el.attn.hidden = true;
    el.chat.hidden = false;
    renderDirty();
    focusPrompt();
  } else {
    openChooser();
  }
});

// ---------- chat chooser ----------
function openChooser() {
  el.menu.hidden = true;
  el.chooser.hidden = false;
  el.search.value = "";
  renderChooser();
  el.search.focus();
}

function closeChooser() {
  if (el.chooser.hidden) return;
  el.chooser.hidden = true;
  fit();
}

// Pending schedules per chat, for the chooser's badges.
function scheduleCounts() {
  const n = new Map();
  for (const s of schedules) n.set(s.thread_id, (n.get(s.thread_id) || 0) + 1);
  return n;
}

const STOPWATCH_SVG = '<svg viewBox="0 0 100 100" aria-hidden="true"><circle cx="50" cy="57" r="31" fill="none"/><path d="M50 26V16M40 13h20" fill="none"/><path d="M43 43 L66 57 L43 71 Z" fill="currentColor" stroke-width="6"/></svg>';

// Chats whose name matched the detected one (one, or several with the same name)
// come first: those with schedules first, then by last edit. The rest by last edit.
function renderChooser() {
  const q = el.search.value.trim().toLowerCase();
  const counts = scheduleCounts();
  const recent = (a, b) => (b.updated_at || 0) - (a.updated_at || 0);
  // The near-tie group (same name), not weaker partial matches.
  const matchIds = new Set((payload && payload.same_name) || []);
  const hit = (x) => !q || (x.name || "").toLowerCase().includes(q) || basename(x.cwd).toLowerCase().includes(q);
  const all = threads().filter(hit);
  const matches = all
    .filter((x) => matchIds.has(x.id))
    .sort((a, b) => (counts.has(b.id) - counts.has(a.id)) || recent(a, b));
  const others = all.filter((x) => !matchIds.has(x.id)).sort(recent);
  el.chatList.replaceChildren();
  if (!all.length) {
    const li = document.createElement("li");
    li.className = "empty";
    li.textContent = t("chat.empty");
    el.chatList.appendChild(li);
    fit();
    return;
  }
  const label = (key) => {
    const li = document.createElement("li");
    li.className = "group";
    li.textContent = t(key);
    el.chatList.appendChild(li);
  };
  const row = (x, match) => {
    const li = document.createElement("li");
    const b = document.createElement("button");
    if (x.id === threadId) b.classList.add("sel");
    if (match) b.classList.add("match");
    const top = document.createElement("span");
    top.className = "r1";
    const n = document.createElement("span");
    n.className = "n";
    n.textContent = x.name || t("chat.unnamed");
    top.appendChild(n);
    const c = counts.get(x.id);
    if (c) {
      const badge = document.createElement("span");
      badge.className = "badge";
      badge.title = t("chat.scheduled_n", { n: c });
      badge.innerHTML = STOPWATCH_SVG; // static markup, no user text
      badge.append(String(c));
      top.appendChild(badge);
    }
    const d = document.createElement("span");
    d.className = "d";
    d.textContent = [basename(x.cwd), fmtAgo(x.updated_at)].filter(Boolean).join(" · ");
    b.append(top, d);
    b.addEventListener("click", () => chooseChat(x.id));
    li.appendChild(b);
    el.chatList.appendChild(li);
  };
  // Label the groups only when there is something to tell apart.
  const grouped = matches.length > 1 || (matches.length && others.length && payload && payload.ambiguous);
  if (grouped) label("chat.same_name");
  matches.forEach((x) => row(x, true));
  if (grouped && others.length) label("chat.others");
  others.slice(0, 200).forEach((x) => row(x, false));
  fit();
}

function chooseChat(id) {
  closeChooser();
  // A new prompt being written moves to a chat with nothing of its own. Otherwise (the chat
  // has its own schedule or draft, or what's being edited is a saved schedule) the edit stays
  // with its chat as a draft and the chosen chat shows its own form, so nothing is lost.
  const untouched = snapshot() === baseline;
  const own = schedules.find((s) => s.thread_id === id);
  const targetHasOwn = Boolean(own) || drafts.has(id);
  const moves = !untouched && !editing && !targetHasOwn;
  if (!untouched && threadId !== id) {
    if (moves) {
      // It moves, not copies: it becomes the chosen chat's draft, shown below over that
      // chat's fresh form, so it still counts as unsent.
      const from = threadId;
      threadId = id;
      saveDraft();
      if (from) drafts.delete(from);
    } else {
      saveDraft(); // stays with the chat it was written for
    }
  }
  threadId = id;
  needsConfirm = false;
  if (own) {
    loadForm(own);
  } else {
    if (editing) loadForm(null);
    threadId = id;
    renderChat();
    baseline = snapshot();
  }
  restoreDraft(id);
  renderAttention();
  renderDirty();
  focusPrompt();
}

el.chat.addEventListener("click", (e) => {
  e.stopPropagation();
  if (el.chooser.hidden) openChooser(); else closeChooser();
});
el.search.addEventListener("input", renderChooser);
el.search.addEventListener("keydown", (e) => {
  if (e.key === "Enter") {
    const first = el.chatList.querySelector("button");
    if (first) first.click();
  }
});
document.addEventListener("click", (e) => {
  if (!el.chooser.hidden && !el.chooser.contains(e.target)) closeChooser();
  if (!el.menu.hidden && !el.menu.contains(e.target)) el.menu.hidden = true;
});

// ---------- other schedules ----------
function renderList() {
  const n = schedules.length;
  el.listToggle.hidden = n === 0;
  const open = el.listWrap.classList.contains("open");
  el.listToggle.textContent = t("list.count", { n }) + (open ? " ▾" : " ▸");
  el.list.replaceChildren();
  for (const s of schedules) {
    const li = document.createElement("li");
    const b = document.createElement("button");
    if (editing && s.id === editing.id) b.classList.add("cur");
    const m = document.createElement("div");
    m.className = "m";
    const p = document.createElement("div");
    p.className = "p";
    // A skill named by path ([$name](path)) shows as $name.
    p.textContent = ST.linkNames(s.message).replace(/\s+/g, " ").trim();
    const c = document.createElement("div");
    c.className = "s";
    c.textContent = chatName(s.thread_id);
    m.append(p, c);
    const w = document.createElement("span");
    w.className = "w";
    const d = fireDate(s);
    w.textContent = s.fire_kind === "after_reset" ? t("list.after_reset") + (d ? " " + fmtTime(d) : "") : fmtTime(d);
    const na = (s.attachments || []).length;
    if (na) w.prepend(clipIcon(), `${na} · `);
    b.append(m, w);
    b.addEventListener("click", () => {
      needsConfirm = false;
      saveDraft();
      loadForm(s);
      const d = drafts.get(s.thread_id);
      if (d && d.editingId === s.id) restoreDraft(s.thread_id);
      renderAttention();
      renderDirty();
      focusPrompt();
    });
    li.appendChild(b);
    el.list.appendChild(li);
  }
  if (n === 0) el.listWrap.classList.remove("open");
}

el.listToggle.addEventListener("click", () => {
  el.listWrap.classList.toggle("open");
  renderList();
});

async function loadSchedules() {
  try {
    const all = await invoke("list_schedules");
    schedules = all.filter((s) => s.state === "pending" || s.state === "waiting_reset");
  } catch (e) {
    schedules = [];
    if (panelOpen) showError(String(e));
  }
  renderPill();
}

// ---------- pill ----------
function renderPill() {
  const times = schedules.map(fireDate).filter(Boolean).map((d) => d.getTime());
  const next = times.length ? new Date(Math.min(...times)) : null;
  const any = schedules.length > 0;
  el.pillPlus.hidden = any;
  el.pillNext.hidden = !any;
  el.pill.classList.toggle("counting", any);
  el.pillTime.textContent = next ? fmtIn(next) : "";
  el.pill.title = next ? t("pill.next", { time: fmtIn(next) }) : t("pill.title");
  fitPill();
}

function fitPill() {
  if (panelOpen || el.pill.hidden || drag || dragView) return;
  // While a countdown shows, only grow: a ticking countdown must not make the pill twitch.
  const counting = !el.pillNext.hidden;
  if (counting !== pillCounting) {
    pillCounting = counting;
    el.pill.style.minWidth = ""; // a new shape starts from its natural width
  } else {
    el.pill.style.minWidth = counting ? pillW + "px" : "";
  }
  const w = Math.ceil(el.pill.offsetWidth);
  if (!w || w === pillW) return;
  pillW = w;
  invoke("resize_pill", { bounds: lastBounds, width: w }).catch(() => {});
}

// ---------- attachments ----------
// Files and images sent with the prompt (see src/attach.rs). Files are references Codex
// reads when the prompt runs; images are embedded. One row: the clip, then thumbnails
// and file chips; the row scrolls, and a counter pinned at its end shows how many are
// out of view. Clicking a file reveals it in Finder / Explorer; clicking an image
// previews it, with the panel enlarged within caps.
const IMAGE_MAX_BYTES = 5 * 1024 * 1024; // attach::MAX_IMAGE_BYTES
const PREVIEW_MAX = { w: 640, h: 480, screen: 0.7 };
let atts = [];          // { kind, name, path?, dataUrl?, bytes, missing?, large?, keep? }
let previewItem = null;
let previewSeq = 0;      // the latest preview request; an older image load is ignored
let attSeq = 0;          // a local id for each attachment added in this form

// Icons are built from markup (no namespace URL needed; the UI loads nothing remote).
function svgIcon(d) {
  const tpl = document.createElement("template");
  tpl.innerHTML = `<svg viewBox="0 0 24 24" aria-hidden="true"><path d="${d}"/></svg>`;
  return tpl.content.firstElementChild;
}
const clipIcon = () => {
  const i = svgIcon("M15.5 6.5 8.4 13.6a2 2 0 0 0 2.8 2.8l7.1-7.1a4 4 0 0 0-5.7-5.7L5.5 10.7a6 6 0 0 0 8.5 8.5l6.4-6.4");
  i.classList.add("list-clip");
  return i;
};
const fileIcon = () => svgIcon("M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8zM14 3v5h5");

// A saved attachment (from list_schedules) as a row item; "keep" refers to it.
function fromSaved(a) {
  return { kind: a.kind, name: a.name, path: a.path || null, bytes: a.bytes || 0, missing: Boolean(a.missing), keep: a.position };
}

// What decides "unsaved changes": each item's identity.
function attKeys() {
  return atts.map((a) => (a.keep != null ? `keep:${a.keep}` : a.kind === "file" ? `file:${a.path}` : `image:${a.uid}`));
}

// The list the backend saves (service::AttachmentInput).
function attInputs() {
  return atts.map((a) => (a.keep != null ? { kind: "keep", position: a.keep }
    : a.kind === "file" ? { kind: "file", path: a.path }
    : { kind: "image", name: a.name, data_url: a.dataUrl }));
}

function setAttachments(list) {
  atts = list;
  renderAttachments();
}

function addAttachments(items) {
  if (!items.length) return;
  for (const a of items) a.uid = ++attSeq;
  atts = atts.concat(items);
  renderAttachments();
  renderDirty();
  // Show the newest ones in whichever row is visible.
  requestAnimationFrame(() => {
    el.attRow.scrollLeft = el.attRow.scrollWidth;
    el.dbRow.scrollLeft = el.dbRow.scrollWidth;
    updateAttMore();
  });
}

function removeAttachment(item) {
  atts = atts.filter((a) => a !== item);
  renderAttachments();
  renderDirty();
}

// Paths picked or dropped: ask the backend what each is (image or file).
async function addPaths(paths) {
  if (!paths || !paths.length) return;
  let results;
  try { results = await invoke("inspect_attachments", { paths }); } catch (e) { showError(String(e)); return; }
  const items = [];
  for (const r of results) {
    if (r.Err) { showError(r.Err); continue; }
    const v = r.Ok;
    items.push(v.kind === "image"
      ? { kind: "image", name: v.name, path: v.path, dataUrl: v.data_url, bytes: v.bytes }
      : { kind: "file", name: v.name, path: v.path, bytes: v.bytes, large: v.large_image });
  }
  addAttachments(items);
}

function readAsDataUrl(file) {
  return new Promise((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => resolve(r.result);
    r.onerror = () => reject(r.error);
    r.readAsDataURL(file);
  });
}

function renderAttachments() {
  renderAttachmentsInto(el.attRow);
  renderAttachmentsInto(el.dbRow);
  requestAnimationFrame(updateAttMore);
}

function ensureSavedImage(a) {
  if (a.dataUrl) return Promise.resolve(a.dataUrl);
  if (a.imagePromise) return a.imagePromise;
  a.imagePromise = invoke("attachment_image", { scheduleId: editing.id, position: a.keep })
    .then((url) => { a.dataUrl = url; return url; })
    .finally(() => { a.imagePromise = null; });
  return a.imagePromise;
}

function renderAttachmentsInto(container) {
  container.replaceChildren();
  for (const a of atts) {
    const wrap = document.createElement("div");
    wrap.className = "att";
    let body;
    if (a.kind === "image") {
      body = document.createElement("img");
      body.className = "att-thumb";
      body.alt = a.name;
      body.title = a.name;
      if (a.dataUrl) body.src = a.dataUrl;
      else if (a.keep != null && editing) {
        // A saved image: one request per item, shared by both visible rows.
        ensureSavedImage(a)
          .then((url) => { if (body.isConnected) body.src = url; })
          .catch(() => {});
      }
      body.addEventListener("click", () => { if (a.dataUrl) openPreview(a); });
    } else {
      body = document.createElement("button");
      body.className = "att-file" + (a.missing ? " missing" : "");
      const label = document.createElement("span");
      label.textContent = a.name;
      body.append(fileIcon(), label);
      body.title = a.missing ? `${t("attach.missing")}: ${a.path}`
        : a.large ? `${a.path}\n${t("attach.large")}`
        : a.path || a.name;
      body.addEventListener("click", async () => {
        if (!a.path) return;
        try { await invoke("reveal_file", { path: a.path }); }
        catch (e) { a.missing = true; renderAttachments(); showError(t("attach.missing")); }
      });
    }
    const x = document.createElement("button");
    x.className = "att-x";
    x.textContent = "×";
    x.title = t("attach.remove");
    x.setAttribute("aria-label", `${t("attach.remove")} ${a.name}`);
    x.addEventListener("click", (e) => { e.stopPropagation(); removeAttachment(a); });
    wrap.append(body, x);
    container.appendChild(wrap);
  }
}

// The counter at a row's end: how many are out of view to the right, or ← at
// the end. It must be measured with the counter hidden and again after showing
// it, because the counter itself takes width from the row.
function countHidden(row) {
  const right = row.getBoundingClientRect().right;
  let hidden = 0;
  for (const c of row.children) if (c.getBoundingClientRect().right > right + 1) hidden++;
  return hidden;
}

function updateMore(row, more) {
  if (!row || !more) return;
  more.hidden = true;
  let hidden = countHidden(row);
  if (hidden) {
    more.hidden = false;
    hidden = countHidden(row);
    more.textContent = `+${hidden}`;
    more.dataset.dir = "more";
  } else if (row.scrollLeft > 0) {
    more.hidden = false;
    more.textContent = "←";
    more.dataset.dir = "back";
  } else {
    more.hidden = true;
  }
}

function updateAttMore() {
  updateMore(el.attRow, el.attMore);
  updateMore(el.dbRow, el.dbMore);
}

function fmtBytes(n) {
  if (n >= 1024 * 1024) return `${(n / (1024 * 1024)).toFixed(1)} MB`;
  return `${Math.max(1, Math.round(n / 1024))} KB`;
}

// The preview: the panel grows to show the image at up to 640 × 480 points and 70% of
// the screen, never above the image's own size, never below the panel's current size.
function openPreview(a) {
  const seq = ++previewSeq;
  const img = new Image();
  img.onload = () => {
    if (!panelOpen || seq !== previewSeq) return;
    const dpr = window.devicePixelRatio || 1;
    const natW = img.naturalWidth / dpr, natH = img.naturalHeight / dpr;
    // Cap the whole card, not just the image: the card adds padding and a caption.
    const panelMaxW = Math.min(PREVIEW_MAX.w, screen.availWidth * PREVIEW_MAX.screen);
    const panelMaxH = Math.min(PREVIEW_MAX.h, screen.availHeight * PREVIEW_MAX.screen);
    const maxW = Math.max(1, panelMaxW - 32), maxH = Math.max(1, panelMaxH - 60);
    const k = Math.min(1, maxW / natW, maxH / natH);
    const w = Math.round(natW * k), h = Math.round(natH * k);
    const cardW = el.card.offsetWidth, cardH = el.card.offsetHeight;
    const panelW = Math.max(cardW, Math.min(panelMaxW, w + 32));
    const panelH = Math.max(cardH, Math.min(panelMaxH, h + 32 + 28));
    previewItem = a;
    el.pvImg.src = a.dataUrl;
    el.pvImg.style.width = `${w}px`;
    el.pvImg.style.height = `${h}px`;
    el.pvCap.textContent = [a.name, `${img.naturalWidth} × ${img.naturalHeight}`, fmtBytes(a.bytes || Math.round((a.dataUrl.length * 3) / 4))].join(" · ");
    el.card.style.width = `${panelW}px`;
    el.card.style.minHeight = `${panelH}px`;
    el.preview.hidden = false;
    invoke("resize_panel", { bounds: lastBounds, height: panelH, width: panelW }).catch(() => {});
  };
  img.src = a.dataUrl;
}

function closePreview() {
  previewSeq++; // an image still loading must not open the preview after this
  if (!previewItem) return;
  previewItem = null;
  el.preview.hidden = true;
  el.pvImg.removeAttribute("src");
  el.card.style.width = "";
  el.card.style.minHeight = "";
  fit(); // back to the normal width and the content's height
}

// The drop box: the clip turns the panel into it. It stays up and in front (no
// stepping aside) until Done or Esc, so files can be dragged over from Finder /
// Explorer; Browse… opens the usual file picker; pasting a screenshot works too.
let dropboxOpen = false;

function renderDropText(dragging = 0) {
  el.dbZone.classList.toggle("hot", dragging > 0);
  el.dbText.textContent = dragging > 0 ? t("attach.release", { n: dragging }) : t("attach.drop_here");
  el.dbHint.textContent = t("attach.paste_hint", { key: IS_MAC ? "⌘V" : "Ctrl+V" });
}

function openDropbox() {
  if (dropboxOpen || !panelOpen) return;
  closePreview();
  dropboxOpen = true;
  el.menu.hidden = true;
  closeChooser();
  renderDropText();
  // Keep the panel's size; the drop zone fills it.
  const h = el.card.offsetHeight;
  el.card.style.minHeight = `${h}px`;
  el.card.classList.add("dropbox-mode");
  el.dropbox.hidden = false;
  const cs = getComputedStyle(el.card);
  el.dropbox.style.minHeight = `${h - parseFloat(cs.paddingTop) - parseFloat(cs.paddingBottom) - 2}px`;
  invoke("set_dropbox", { open: true }).catch(() => {});
  el.dbBrowse.focus();
}

function resetDropboxChrome() {
  el.dropbox.hidden = true;
  el.dropbox.style.minHeight = "";
  el.card.classList.remove("dropbox-mode");
  el.card.style.minHeight = "";
}

function closeDropbox() {
  if (!dropboxOpen) return;
  dropboxOpen = false;
  resetDropboxChrome();
  invoke("set_dropbox", { open: false }).catch(() => {});
  renderAttachments();
  fit();
  focusPrompt();
}

el.attAdd.addEventListener("click", openDropbox);
el.dbDone.addEventListener("click", closeDropbox);
el.dbBrowse.addEventListener("click", async () => {
  try { await addPaths(await invoke("pick_attachments")); } catch (e) { showError(String(e)); }
});
function wireMore(row, more) {
  row.addEventListener("scroll", () => updateMore(row, more));
  more.addEventListener("click", () => {
    if (more.dataset.dir === "back") row.scrollLeft = 0;
    else row.scrollLeft += row.clientWidth * 0.8;
  });
}
wireMore(el.attRow, el.attMore);
wireMore(el.dbRow, el.dbMore);
el.pvImg.addEventListener("click", closePreview);
el.pvClose.addEventListener("click", closePreview);
// Pasting an image (e.g. a screenshot) attaches it; pasted text goes in as usual.
// In the drop box (the prompt box is hidden) a paste anywhere attaches it.
document.addEventListener("paste", (e) => { if (dropboxOpen) pasteImages(e); });
// Images attach; text with skill links becomes pills; other text pastes as usual.
el.message.addEventListener("paste", (e) => {
  if ([...(e.clipboardData?.files || [])].some((f) => f.type.startsWith("image/"))) pasteImages(e);
  else pasteSkillLinks(e);
});
async function pasteImages(e) {
  const files = [...(e.clipboardData?.files || [])].filter((f) => f.type.startsWith("image/"));
  if (!files.length) return;
  e.preventDefault();
  const items = [];
  for (const f of files) {
    if (f.size > IMAGE_MAX_BYTES) { showError(t("attach.paste_too_large")); continue; }
    try { items.push({ kind: "image", name: t("attach.pasted"), dataUrl: await readAsDataUrl(f), bytes: f.size }); }
    catch (err) { showError(String(err)); }
  }
  addAttachments(items);
}

// ---------- actions ----------
el.message.addEventListener("input", (e) => { onPromptInput(e); autoGrow(); renderDirty(); });
el.wake.addEventListener("change", () => {
  if (!editing) store.set("wake", el.wake.checked);
  renderDirty();
});
el.goal.addEventListener("change", () => {
  if (!editing) store.set("goal", el.goal.checked);
  renderDirty();
});

el.queue.addEventListener("click", async () => {
  const saved = promptSaved();
  const message = saved.text.trim();
  if (!threadId) return showError(t("error.no_chat"));
  if (!message) { focusPrompt(); return showError(t("error.no_prompt")); }
  if (saved.blocked.length) {
    // A skill name two skills share, with no copy chosen: Codex would ignore it.
    const tk = saved.blocked[0];
    el.message.focus();
    el.message.setSelectionRange(tk.end, tk.end);
    openSkillPicker({ replace: tk, query: "", onlyName: tk.name });
    return showError(t("skills.blocked", { name: tk.name }));
  }
  if (needsConfirm) return showError(t("error.confirm"));
  if (timing === "at" && atDate.getTime() <= Date.now()) return showError(t("error.past"));
  const pad = (n) => String(n).padStart(2, "0");
  const at = timing === "at"
    ? `${atDate.getFullYear()}-${pad(atDate.getMonth() + 1)}-${pad(atDate.getDate())} ${pad(atDate.getHours())}:${pad(atDate.getMinutes())}`
    : null;
  const req = { thread_id: threadId, message, timing, at, keep_awake: el.wake.checked, resume_goal: el.goal.checked, attachments: attInputs() };
  el.queue.disabled = true;
  try {
    if (editing) {
      await invoke("update_schedule", { req: { ...req, id: editing.id } });
      drafts.delete(threadId);
      await loadSchedules();
      loadForm(schedules.find((s) => s.id === editing.id) || null);
      flash("status.updated");
    } else {
      const created = await invoke("queue_prompt", { req });
      drafts.delete(threadId);
      await loadSchedules();
      loadForm(schedules.find((s) => s.id === created.id) || null);
      flash("status.scheduled");
    }
  } catch (e) {
    showError(String(e));
    renderDirty();
  }
});

// Editing a schedule: start another one for the same chat instead.
el.newBtn.addEventListener("click", () => {
  const chat = threadId;
  loadForm(null);
  threadId = chat;
  baseline = snapshot();
  renderChat();
  renderList();
  renderDirty();
  focusPrompt();
  fit();
});

el.del.addEventListener("click", async () => {
  if (!editing) return;
  if (!delArmed) {
    delArmed = true;
    el.del.textContent = t("action.confirm_delete");
    delTimer = setTimeout(() => { delArmed = false; el.del.textContent = t("action.delete"); }, 3000);
    return;
  }
  clearTimeout(delTimer);
  try {
    await invoke("cancel_schedule", { id: editing.id });
    const keep = threadId;
    drafts.delete(keep);
    await loadSchedules();
    // Next: this chat's most recently created remaining schedule, so several can be
    // deleted in a row; an empty form only once none is left.
    const next = schedules
      .filter((s) => s.thread_id === keep)
      .sort((a, b) => Date.parse(b.created_at) - Date.parse(a.created_at))[0];
    if (next) {
      loadForm(next);
    } else {
      loadForm(null);
      threadId = keep;
      renderChat();
      baseline = snapshot();
      renderDirty();
    }
    fit();
    flash("status.deleted");
  } catch (e) {
    showError(String(e));
  }
});

document.addEventListener("keydown", (e) => {
  if (!panelOpen) return;
  if (e.key === "Escape") {
    if (previewItem) { closePreview(); return; }
    if (dropboxOpen) { closeDropbox(); return; }
    if (!el.menu.hidden || !el.chooser.hidden) { el.menu.hidden = true; closeChooser(); return; }
    setOpen(false);
  } else if ((e.metaKey || e.ctrlKey) && e.key === "Enter" && !el.queue.disabled) {
    e.preventDefault();
    el.queue.click();
  }
});

// ---------- detection ----------
// The reset time comes from a separate, slower (network) call. It changes rarely,
// so it is read ahead in the background and the panel never waits for it; opening
// the panel re-reads it and corrects the chip if it changed.
const RESET_MAX_AGE_MS = 5 * 60e3;
let resetReadAt = 0; // when reset_info last succeeded (ms)
let resetBusy = false;
async function refreshReset(maxAge = 0) {
  if (resetBusy || Date.now() - resetReadAt < maxAge) return;
  resetBusy = true;
  let changed = false;
  try {
    const r = await invoke("reset_info");
    const next = new Date(r.reset_at);
    changed = !resetAt || next.getTime() !== resetAt.getTime() || Boolean(r.limited) !== limited;
    resetAt = next;
    limited = Boolean(r.limited);
    store.set("reset", r.reset_at);
    resetReadAt = Date.now();
    if (atAuto && timing === "at") atDate = defaultAt();
  } catch {
    return; // keep the cached reset time
  } finally {
    resetBusy = false;
  }
  if (!changed) return;
  renderPill();
  if (!panelOpen) return;
  renderTiming();
  fit();
}

async function detect() {
  payload = null;
  renderChat();
  try {
    payload = await invoke("detect_active");
  } catch (e) {
    payload = { threads: [], candidates: [], resolved: null };
    showError(String(e));
  }
  // The detected chat's own schedule opens for editing; another chat's never does.
  const resolved = payload.resolved;
  const own = resolved ? schedules.find((s) => s.thread_id === resolved.id) : null;
  if (own) {
    loadForm(own);
  } else {
    const typed = !editing && snapshot() !== baseline; // written before the chat was known
    if (editing) loadForm(null);
    threadId = resolved ? resolved.id : null;
    if (typed && threadId && !drafts.has(threadId)) saveDraft(); // restored below as unsent
    // No chat found: the prompt stays in the box, still unsent (the old baseline), and goes
    // with whichever chat is chosen.
    if (!typed || threadId) baseline = snapshot();
    renderTiming();
    renderChat();
  }
  if (threadId) restoreDraft(threadId);
  // On every later open, re-scan (newly installed skills appear); the first load for a folder
  // is already running from renderChat.
  if (threadId) loadSkills({ reload: skillsState === "ready" });
  renderAttention();
  renderList();
  renderDirty();
  fit();
}

// ---------- open / close with a morph between pill and panel ----------
function holdOverlay() {
  overlayHold = true;
  clearTimeout(holdTimer);
  holdTimer = setTimeout(() => { if (!panelOpen) overlayHold = false; }, 3000);
}

function morphFrom(offset) {
  // Start the card at the pill's place and size, then let it grow into place.
  const card = el.card.getBoundingClientRect();
  const sx = pillW / card.width;
  const sy = 36 / card.height;
  const dx = offset.x + pillW / 2 - (card.left + card.width / 2);
  const dy = offset.y - card.top;
  return `translate(${dx}px, ${dy}px) scale(${sx}, ${sy})`;
}

async function setOpen(next) {
  if (transition || panelOpen === next) return;
  transition = true;
  overlayHold = true;
  try {
    if (next) {
      if (!lastBounds) lastBounds = await invoke("active_codex_window");
      // Lay the panel out invisibly first so the window gets its real height.
      loadForm(editing);
      el.panel.hidden = false;
      autoGrow();
      renderPromptLayer(); // measures the pills once the panel is visible
      el.card.style.transition = "none";
      el.card.classList.add("from-pill");
      const height = Math.ceil(el.card.offsetHeight);
      el.pill.classList.add("gone");
      const offset = await invoke("toggle_panel", { open: true, bounds: lastBounds, height });
      if (offset) pillOffset = offset;
      panelOpen = true;
      el.card.style.transform = morphFrom(pillOffset);
      void el.card.offsetWidth;
      el.card.style.transition = "";
      el.card.classList.remove("from-pill");
      el.card.style.transform = "";
      el.pill.hidden = true;
      focusPrompt();
      fit();
      detect();
      // Always re-read on open (a reset card can move the reset at any time);
      // the read-ahead value shows until this one corrects it.
      refreshReset();
    } else {
      saveDraft();
      closeSkillPicker();
      el.menu.hidden = true;
      el.chooser.hidden = true;
      // Leaving drop-box mode with the panel (the backend resets its flag on close).
      dropboxOpen = false;
      resetDropboxChrome();
      closePreview();
      el.card.style.transform = morphFrom(pillOffset);
      el.card.classList.add("from-pill");
      el.pill.hidden = false;
      el.pill.style.left = pillOffset.x + "px";
      el.pill.style.top = pillOffset.y + "px";
      await new Promise((r) => setTimeout(r, MORPH_MS));
      panelOpen = false;
      el.panel.hidden = true;
      el.card.style.transform = "";
      el.card.classList.remove("from-pill");
      el.pill.style.left = "";
      el.pill.style.top = "";
      await invoke("toggle_panel", { open: false, bounds: lastBounds });
      el.pill.classList.remove("gone");
      overlayHold = false;
      loadSchedules();
    }
  } catch (e) {
    log(`setOpen error ${e}`);
    resetDropboxChrome();
    dropboxOpen = false;
    panelOpen = false;
    el.panel.hidden = true;
    el.pill.hidden = false;
    el.pill.classList.remove("gone");
    overlayHold = false;
  } finally {
    transition = false;
  }
}

// Click opens the panel; dragging (past a few px) moves the pill. While dragging,
// the overlay covers the on-screen part of the Codex window and marks the eight
// anchors on its edges (an L in each corner, a bar mid-edge), the nearest one
// longer and in the accent colour (the pill snaps onto an anchor within a few px).
// The pill keeps that anchor and its offset.
const DRAG_START_PX = 4;
const SNAP_PX = 10;
const layer = $("drag-layer");
let marks = {};      // anchor id -> its edge mark
let nearId = "";
let drag = null;     // the drag in progress
let lastDrag = null; // the drag that just ended: its click must not open the panel
let dragView = false;
let dragEnding = false; // the drop's slide-out is running
const MARK_MS = 300; // the slide-out of .edge-mark in style.css

// Anchors whose home is off screen are neither drawn nor picked (all, if none is on screen).
function dragAnchors(v) {
  const shown = v.anchors.filter((a) => a.shown);
  return shown.length ? shown : v.anchors;
}

function dragPlace(v, d) {
  const w = el.pill.offsetWidth || pillW;
  const x = Math.max(v.min_x, Math.min(v.pill_x + d.dx, v.max_x));
  const y = Math.max(v.min_y, Math.min(v.pill_y + d.dy, v.max_y));
  let best = null;
  let dist = Infinity;
  for (const a of dragAnchors(v)) {
    const dd = Math.hypot(x - a.x, y - a.y);
    if (dd < dist) { dist = dd; best = a; }
  }
  const snap = dist <= SNAP_PX;
  const px = snap ? best.x : x;
  const py = snap ? best.y : y;
  return { x: px, y: py, w, anchor: best, snap, dx: px - best.x, dy: py - best.y };
}

function showDragView(v) {
  dragView = true;
  // One mark per anchor that is on screen, on Codex's real edges (v.codex_*).
  // Solid shapes only, sliding in from the edge rather than fading in:
  // translucent pixels reach the screen differently on some Windows setups.
  layer.replaceChildren();
  marks = {};
  nearId = "";
  const cx = v.codex_x, cy = v.codex_y, cw = v.codex_w, ch = v.codex_h;
  for (const a of dragAnchors(v)) {
    const [side, pos] = a.id.split("-");
    const mark = document.createElement("span");
    mark.className = `edge-mark ${a.id}`;
    // The anchor's point on the edge: the corner itself, or the edge's middle.
    const x = pos === "left" ? cx : pos === "right" ? cx + cw : cx + cw / 2;
    const y = side === "top" ? cy : side === "bottom" ? cy + ch : cy + ch / 2;
    mark.style.setProperty("--x", x + "px");
    mark.style.setProperty("--y", y + "px");
    layer.append(mark);
    marks[a.id] = mark;
  }
  layer.hidden = false;
  document.body.classList.add("drag-view");
  void layer.offsetWidth; // commit the marks outside the edge first, so they slide in
  layer.classList.add("on");
}

function renderDrag(d) {
  const r = dragPlace(d.view, d);
  el.pill.style.left = r.x + "px";
  el.pill.style.top = r.y + "px";
  el.pill.style.visibility = "";
  if (nearId !== r.anchor.id) {
    if (marks[nearId]) marks[nearId].classList.remove("near");
    nearId = r.anchor.id;
    if (marks[nearId]) marks[nearId].classList.add("near");
  }
}

function hideDragView() {
  dragView = false;
  layer.hidden = true;
  layer.classList.remove("on");
  layer.replaceChildren();
  marks = {};
  nearId = "";
  document.body.classList.remove("drag-view");
  el.pill.style.left = "";
  el.pill.style.top = "";
  el.pill.style.visibility = "";
}

el.pill.addEventListener("pointerdown", (e) => {
  holdOverlay();
  if (e.button !== 0 || transition || panelOpen || drag || dragEnding) return;
  drag = { sx: e.screenX, sy: e.screenY, dx: 0, dy: 0, moved: false, view: null, begin: null };
  try { el.pill.setPointerCapture(e.pointerId); } catch { /* not an active pointer */ }
});

el.pill.addEventListener("pointermove", (e) => {
  const d = drag;
  if (!d) return;
  d.dx = e.screenX - d.sx;
  d.dy = e.screenY - d.sy;
  if (!d.moved) {
    if (Math.hypot(d.dx, d.dy) < DRAG_START_PX || !lastBounds) return;
    d.moved = true;
    el.pill.classList.add("dragging");
    // Hidden for the moment the overlay grows, so the pill doesn't jump.
    el.pill.style.visibility = "hidden";
    d.begin = invoke("drag_begin", { bounds: lastBounds })
      .then((v) => {
        d.view = v;
        if (v && v.bounds) lastBounds = v.bounds;
        if (drag === d) { showDragView(v); renderDrag(d); }
        return v;
      })
      .catch(() => { el.pill.style.visibility = ""; return null; });
  }
  holdOverlay();
  if (d.view) renderDrag(d);
});

async function endDrag(e) {
  const d = drag;
  if (!d) return;
  drag = null;
  if (!d.moved) return;
  lastDrag = d; // swallows the click that follows this pointerup (if any)
  setTimeout(() => { if (lastDrag === d) lastDrag = null; }, 400);
  d.dx = e.screenX - d.sx;
  d.dy = e.screenY - d.sy;
  dragEnding = true;
  const v = d.view || (await d.begin);
  const args = { bounds: lastBounds, anchor: null, dx: 0, dy: 0 };
  if (v) {
    if (dragView) renderDrag(d); // the pill rests where it was let go (snapped)
    const r = dragPlace(v, d);
    Object.assign(args, { anchor: r.anchor.id, dx: r.dx, dy: r.dy });
  }
  // Slide the marks back into the edge while the overlay still covers Codex; only
  // then shrink the overlay back to the pill (that would cut them off mid-slide).
  if (dragView && layer.classList.contains("on")) {
    layer.classList.remove("on");
    await new Promise((r) => setTimeout(r, MARK_MS));
  }
  layer.hidden = true;
  try { await invoke("drag_end", args); } catch { /* the next poll re-places it */ }
  dragEnding = false;
  hideDragView();
  el.pill.classList.remove("dragging");
  holdOverlay();
}
el.pill.addEventListener("pointerup", endDrag);
el.pill.addEventListener("pointercancel", endDrag);

el.pill.addEventListener("click", () => {
  if (lastDrag) { lastDrag = null; return; }
  holdOverlay();
  setOpen(true);
});
el.close.addEventListener("click", () => setOpen(false));

async function poll() {
  // A drag owns the overlay until it ends (it may hold still longer than overlayHold).
  if (pollBusy || transition || drag || dragView || dragEnding) return;
  if (!panelOpen && overlayHold) return;
  pollBusy = true;
  try {
    const b = await invoke("active_codex_window");
    if (b) lastBounds = b;
    if (panelOpen) {
      // The follower (src/main.rs) owns the open panel: it hides it while another
      // app is in front and brings it back with Codex. Showing it here would undo that.
    } else if (b) {
      await invoke("position_overlay", { bounds: b, open: false });
    } else if (!overlayHold) {
      await invoke("hide_overlay");
    }
  } catch {
    // Transient failures leave the last state.
  } finally {
    pollBusy = false;
  }
}

// ---------- start ----------
async function applyLocale(pref) {
  // An untouched default prompt follows the language switch; an edited one is kept.
  const untouchedDefault = !editing && el.message.value === t("prompt.default");
  await I18N.init(pref);
  if (untouchedDefault) {
    setPromptText(t("prompt.default"));
    baseline = snapshot();
  }
  el.kbd.textContent = IS_MAC ? "⌘↵" : "Ctrl+↵";
  el.queueLabel.textContent = t(editing ? "action.update" : "action.queue");
  el.del.textContent = t(delArmed ? "action.confirm_delete" : "action.delete");
  renderTiming();
  renderChat();
  renderAttention();
  renderList();
  renderPill();
  try { await invoke("set_tray_labels", { labels: I18N.trayLabels() }); } catch { /* preview */ }
}

// "light" / "dark" pin the colours; "auto" follows the system (prefers-color-scheme).
function applyTheme(theme) {
  if (theme === "light" || theme === "dark") document.documentElement.dataset.theme = theme;
  else delete document.documentElement.dataset.theme;
}

async function start() {
  let pref = "auto";
  try { pref = await invoke("ui_locale"); } catch { /* preview */ }
  try { applyTheme(await invoke("ui_theme")); } catch { /* preview */ }
  const cached = store.get("reset", null);
  if (cached) resetAt = new Date(cached);
  timing = "after_reset";
  await applyLocale(pref);
  if (events) {
    // Never let a listener failure (sync or async) stop start-up.
    const listen = (name, fn) =>
      Promise.resolve()
        .then(() => events.listen(name, fn))
        .catch((e) => log(`listen ${name} failed: ${e}`));
    listen("locale-changed", (e) => applyLocale(e.payload));
    listen("theme-changed", (e) => applyTheme(e.payload));
    listen("files-dropped", (e) => { if (panelOpen) addPaths(e.payload); });
    listen("files-dragging", (e) => { if (dropboxOpen) renderDropText(e.payload); });
    listen("codex-bounds", (e) => { if (!panelOpen && !drag && !dragView) lastBounds = e.payload; });
  }
  await loadSchedules();
  refreshReset();
  setInterval(() => refreshReset(RESET_MAX_AGE_MS), RESET_MAX_AGE_MS);
  poll();
  setInterval(poll, 1200);
  // Tells the shell the page is alive (it reloads a page that stays silent).
  const beat = () => invoke("heartbeat").catch(() => {});
  beat();
  setInterval(beat, 2000);
  // Refresh countdowns and the schedule list now and then.
  setInterval(() => {
    if (!panelOpen) loadSchedules();
    else renderTiming();
    renderPill();
  }, 30000);
}

start();
