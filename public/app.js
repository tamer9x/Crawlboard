// Crawlboard front end. All text from the server is inserted with textContent (never innerHTML).
const $ = (s, r = document) => r.querySelector(s);
const h = (tag, attrs = {}, ...kids) => {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (k === "class") e.className = v;
    else if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else if (v !== false && v != null) e.setAttribute(k, v === true ? "" : v);
  }
  for (const kid of kids.flat()) if (kid != null && kid !== false) e.append(kid.nodeType ? kid : document.createTextNode(String(kid)));
  return e;
};
const api = async (path, opts) => {
  const res = await fetch(path, opts && opts.body ? { ...opts, headers: { "content-type": "application/json" }, body: JSON.stringify(opts.body) } : opts);
  const data = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(data.error || "Request failed");
  return data;
};
const TABS = [["today", "Today"], ["jobs", "Jobs"], ["history", "History"], ["add", "Add a job"], ["companies", "Companies"], ["profile", "Profile"], ["friends", "Friends"], ["settings", "Settings"], ["log", "Log"]];
let lastAddMsg = [];
let tab = "today", status = null, timer = null;

const STAGES = [
  ["scan", "Search", "Reads company job boards and job APIs"],
  ["import", "Import", "Keeps only your titles and places, removes duplicates"],
  ["validate", "Validate", "Real? Under 30 days? Still open?"],
  ["checks", "Safety checks", "Ghost jobs, scams, visa sponsorship"],
  ["prescore", "Quick score", "Title, location, employer, salary"],
  ["ai", "AI match", "Reads the best 100 against your CV"],
  ["done", "Ready", "Shortlist is waiting"],
];

function stageStates(run) {
  const cur = STAGES.findIndex((s) => s[0] === run.stage);
  return STAGES.map((_, i) => {
    if (run.running) return i < cur ? "done" : i === cur ? "active" : "idle";
    return run.finishedAt ? "done" : "idle";
  });
}

function flowCard(st) {
  const run = st.run, s = stageStates(run), shortlisted = st.counts.shortlisted || 0, due = st.reminders.length;
  const setupNeeded = !st.hasKey || !st.hasProfile;
  const idle = !run.running;
  const you = [
    [setupNeeded ? "needed" : "done", "Set up", setupNeeded ? "Add your CV and an AI provider key" : "CV and provider key are set"],
    null, null,
    [idle && (st.counts.new || 0) > 0 ? "needed" : "idle", "Check amber jobs", "Unverified: open the company page yourself"],
    null,
    [idle && shortlisted > 0 ? "needed" : "idle", "Review shortlist", "Open each job, read the score breakdown"],
    [idle && shortlisted > 0 ? "needed" : "idle", "Apply on company site", "Use the Copy panel, then press Submit yourself"],
    [due > 0 ? "needed" : "idle", "Follow-up drafts", due > 0 ? `${due} due: open the Gmail draft and send it yourself` : "Max 2, one per week"],
  ];
  const agentRows = [...STAGES.map((x, i) => [s[i], x[1], x[2]]), null];
  const grid = h("div", { class: "flow" }, h("h4", {}, "Crawlboard does (automatic)"), h("span"), h("h4", { class: "you" }, "You do (manual)"));
  agentRows.forEach((a, i) => {
    const y = you[i];
    const prevActive = i > 0 && s[i - 1] === "done" && s[i] === "active";
    grid.append(
      a ? h("div", { class: `node ${a[0]}` }, h("b", {}, a[1]), h("span", {}, a[0] === "active" ? run.message : a[2])) : h("div"),
      y ? h("div", { class: `hline ${y[0] === "needed" ? "flow-on" : ""}` }) : h("span"),
      y ? h("div", { class: `node ${y[0]}` }, h("b", {}, y[1], y[0] === "needed" ? h("em", { class: "tag" }, "Your turn") : null), h("span", {}, y[2])) : h("div"),
    );
    if (i < agentRows.length - 1) grid.append(h("div", { class: `vline ${prevActive || (run.running && s[i] === "active") ? "flow-on" : ""}` }), h("span"), h("div", { class: "vline" }));
  });
  return h("div", { class: "card" }, h("h2", {}, "How it flows"), grid);
}

const STEP_OF = { scan: 0, import: 1, validate: 2, checks: 2, prescore: 3, ai: 3, done: 4 };
const PCT = { scan: 8, import: 25, validate: 40, checks: 55, prescore: 70, ai: 85, done: 100 };
const STEP_NAMES = ["Read company pages", "Save matches", "Safety checks", "Score your fit", "Shortlist ready"];
let progressEl = null;

// The progress card is built once and then updated in place, so the page no longer flickers while a search runs.
function progressCard() {
  const el = h("div", { class: "card prog" });
  const title = h("h2", { class: "grow", style: "margin:0" }), pill = h("span"), msg = h("div", { class: "small mute" });
  const fill = h("div", { class: "fill" }), track = h("div", { class: "track" }, fill);
  const stepEls = STEP_NAMES.map((n) => { const d = h("span", { class: "dotm" }), sub = h("span"); const e = h("div", { class: "step todo" }, d, h("div", {}, h("b", {}, n), sub)); e._d = d; e._s = sub; return e; });
  el.append(h("div", { class: "row" }, title, pill), h("div", { class: "steps" }, stepEls), track, msg);
  el.update = (run) => {
    const c = run.counts || {}, finished = !run.running && !!run.finishedAt, ai = run.aiState;
    const cur = run.running ? (STEP_OF[run.stage] ?? 0) : finished ? 5 : -1;
    const saved = c.new_jobs ?? 0, hidden = c.hidden_jobs ?? 0;
    const subs = ["Done", `${saved} newly saved (${hidden} hidden by region/title)`, `${c.scam_flagged ?? 0} scam flags`, `${c.ai_scored ?? 0} scored`, "Waiting for you"];
    const failedAt = run.error && !run.running ? (STEP_OF[run.stage] ?? 0) : -1;
    let worst = "ok";
    stepEls.forEach((e, i) => {
      // green = done, amber = done but needs attention, red = failed, orange = running right now
      let st = i < cur ? "done" : i === cur ? "active" : "todo", sym = st === "done" ? "✓" : String(i + 1), sub = st === "active" ? run.message : st === "done" ? subs[i] : "Waiting";
      if (failedAt >= 0 && i === failedAt) { st = "fail"; sym = "✕"; sub = "Stopped"; worst = "bad"; }
      else if (failedAt >= 0 && i > failedAt) { st = "todo"; sym = String(i + 1); sub = "Not run"; }
      else if (finished && i === 3 && ai && ai !== "ok") {
        st = "warn"; sym = "!";
        sub = ai === "partial" ? (run.aiNote || "Some not scored") : ai === "skipped" ? (run.aiNote || "Skipped") : "AI stopped. See the message above";
        if (worst !== "bad") worst = "warn";
      }
      e.className = `step ${st}`; e._d.textContent = sym; e._s.textContent = sub; e.title = i === 3 && run.aiNote ? run.aiNote : "";
    });
    title.textContent = run.running ? "Looking for jobs…" : run.stopped ? "Search stopped by you" : failedAt >= 0 ? "Last search stopped" : finished ? (worst === "warn" ? "Last search finished, needs a look" : "Last search finished") : "No search yet";
    const secs = run.startedAt ? Math.max(0, Math.round((Date.now() - new Date(run.startedAt).getTime()) / 1000)) : 0;
    pill.className = `pill ${run.running ? "live" : run.stopped ? "warn" : worst === "bad" ? "bad" : worst === "warn" && finished ? "warn" : finished ? "ok" : ""}`;
    pill.replaceChildren(...[run.running ? h("i") : null, run.running ? `Live · ${Math.floor(secs / 60)} min ${secs % 60} s` : finished ? `Finished ${new Date(run.finishedAt).toLocaleString()}` : "Ready"].filter(Boolean));
    fill.style.width = `${run.running ? (PCT[run.stage] ?? 5) : finished ? 100 : 0}%`;
    fill.className = `fill ${run.running ? "" : worst}`;
    track.className = `track ${run.running ? "live" : ""}`;
    msg.textContent = run.stopped && !run.running ? "You stopped this search. Jobs found so far are saved. Press Find jobs now to start again." : run.error ? `The run stopped: ${run.error}` : run.running ? "You can leave this page. The search keeps going." : finished ? (worst === "warn" ? "The search worked. Only the AI scoring needs attention (see the message above)." : "") : "Add your CV in Profile, then press Find jobs now.";
  };
  el.update(status.run);
  return el;
}

// Tries every model the key can use and shows which ones still answer (green) or are used up (amber).
async function checkAllModels(btn, out) {
  btn.disabled = true; const old = btn.textContent; btn.textContent = "Checking each model…"; out.replaceChildren(h("span", { class: "small mute" }, "This can take a minute."));
  try {
    const r = await api("/api/gemini/check-all", { method: "POST", body: {} });
    if (!r.ok) { out.replaceChildren(h("div", { class: "notice bad", style: "margin:0;flex:1" }, r.message)); }
    else {
      const label = { ok: "answers", limit: "free limit used up", busy: "busy", gone: "not available", error: "problem" };
      out.replaceChildren(...r.models.map((m) => h("span", { class: `chip check ${m.status}`, title: m.note }, `${m.model} · ${label[m.status] || m.note}`)),
        h("div", { class: "small mute", style: "flex-basis:100%" }, r.models.some((m) => m.status === "ok") ? "Crawlboard switches to a model that answers automatically." : "No model answers right now. Free limits reset daily; try again later."));
    }
  } catch (er) { out.replaceChildren(h("div", { class: "notice bad", style: "margin:0;flex:1" }, `Could not check: ${er.message}`)); }
  btn.disabled = false; btn.textContent = old;
}

async function testGemini(btn, endpoint = "/api/gemini/test") {
  btn.disabled = true; const old = btn.textContent; btn.textContent = "Testing (up to 2 minutes)…";
  try { const r = await api(endpoint, { method: "POST", body: {} }); alert(r.ok ? r.message : `AI test failed.\n\n${r.message}`); } catch (er) { alert(`The test could not finish: ${er.message}`); }
  btn.disabled = false; btn.textContent = old;
}
async function testProvider(provider, btn) {
  btn.disabled = true; const old = btn.textContent; btn.textContent = "Testing…";
  try { const r = await api(`/api/ai/test/${provider}`, { method: "POST", body: {} }); alert(r.ok ? r.message : `${provider} test failed.\n\n${r.message}`); }
  catch (er) { alert(`The test could not finish: ${er.message}`); }
  btn.disabled = false; btn.textContent = old;
}

async function renderToday() {
  const st = status, run = st.run, view = $("#view");
  view.replaceChildren();
  const [reg, cfg, sch0] = await Promise.all([api("/api/regions"), api("/api/settings"), api("/api/schedule")]); void sch0;
  const sel = [...reg.selected];
  const regMsg = h("div", { class: "small mute", style: "margin-top:6px" }, sel.length ? "Only these regions are searched and scored. Other regions are still saved (Jobs > Other regions)." : "No region picked yet: only your own places from Profile are searched.");
  const today = new Date().toLocaleDateString(undefined, { weekday: "long", day: "numeric", month: "long" });
  view.append(h("div", { class: "head" },
    h("div", { class: "grow" }, h("h1", {}, "Today"), h("div", { class: "mute" }, run.running ? `${today} · searching now` : today)),
    run.running ? h("button", { class: "btn", style: "margin-right:8px", onclick: async () => { try { await api("/api/run/stop", { method: "POST", body: {} }); status = await api("/api/status"); await renderToday(); } catch (e) { alert(e.message); } } }, "Stop search") : null,
    h("button", { class: "btn", disabled: run.running, onclick: async () => { try { await api("/api/run", { method: "POST", body: {} }); status = await api("/api/status"); await renderToday(); poll(); } catch (e) { alert(e.message); } } }, run.running ? "Searching…" : "Find jobs now")));
  view.append(h("div", { style: "margin-bottom:20px" }, h("div", { class: "small mute", style: "margin-bottom:6px;font-weight:600" }, "Search regions · pick up to 2"),
    regionButtons(reg.regions, sel, 2, async (chosen) => { let r; try { r = await api("/api/regions", { method: "PUT", body: { selected: chosen } }); } catch (e) { regMsg.textContent = `NOT saved: ${e.message}. Your regions were not changed.`; return; } regMsg.textContent = r.promoted ? `Saved. ${r.promoted} saved jobs from these regions will be checked on the next run.` : "Saved. Press Find jobs now to use it."; }), regMsg));
  if (run.needsYou) view.append(h("div", { class: "notice" }, run.needsYou));
  progressEl = progressCard(); view.append(progressEl);
  const vc = st.verdicts || {}, cn = st.counts || {};
  const tile = (lab, num, sub, dot) => h("div", { class: "tile" }, h("div", { class: "lab" }, h("i", { style: `background:${dot}` }), lab), run.running && lab !== "New" ? h("span", { class: `skel live`, style: "width:64px;height:38px;margin-top:6px" }) : h("div", { class: "num" }, String(num ?? 0)), h("div", { class: "sub" }, sub));
  view.append(h("div", { class: "tiles" }, tile("New saved", cn.new, "all searches and regions", "var(--accent-deep)"), tile("Can apply", vc.green, "no deal-breakers", "var(--ok-dot)"), tile("Check first", vc.amber, "one thing to verify", "var(--warn-dot)"), tile("Not for you", vc.red, "deal-breaker found", "var(--bad-dot)")),
    h("div", { class: "small mute", style: "margin:-12px 0 16px" }, "Today tiles cover saved jobs across searches and regions (fit counts cover New/Shortlisted). Jobs shows rows matching its selected filters."));
  const jobs = (await api("/api/jobs?status=shortlisted")).slice(0, 8);
  const best = h("div", { class: "card" }, h("div", { class: "row", style: "margin-bottom:6px" }, h("h2", { class: "grow", style: "margin:0" }, "Best matches"), h("button", { class: "btn ghost sm", onclick: () => { tab = "jobs"; refresh(); } }, "Open all jobs")));
  if (jobs.length) best.append(jobsTable(jobs));
  else if (run.running) for (let i = 0; i < 3; i++) best.append(h("div", { class: "row", style: "padding:12px 0" }, h("span", { class: "skel live", style: "width:42px;height:42px" }), h("span", { class: "skel live", style: "width:300px;height:14px" })));
  else best.append(h("div", { class: "mute" }, "Nothing shortlisted yet. Press Find jobs now."));
  const next = h("div", { class: "card" }, h("h2", {}, "Your next steps"));
  const todo = (text, on) => next.append(h("div", { class: "todo" }, h("i"), on ? h("a", { href: "#", onclick: (e) => { e.preventDefault(); on(); } }, text) : h("span", {}, text)));
  if (!st.hasProfile) todo("Add your CV in Profile", () => { tab = "profile"; refresh(); });
  if (!st.hasKey) todo("Add an AI provider in Settings", () => { tab = "settings"; refresh(); });
  for (const r of st.reminders) todo(`Send follow-up ${r.n} of 2 to ${r.employer} (you press Send)`, () => openJob(r.job_id));
  if (jobs.length) todo(`Review ${jobs.length} shortlisted job${jobs.length > 1 ? "s" : ""} and apply yourself`, () => openJob(jobs[0].id));
  if (vc.amber) todo(`Check ${vc.amber} “Check first” job${vc.amber > 1 ? "s" : ""}`, () => { tab = "jobs"; refresh(); });
  if (!next.querySelector(".todo")) next.append(h("div", { class: "mute small" }, "Nothing waiting for you."));
  const activeProvider = cfg.geminiKeySet ? `Gemini · ${cfg.model}` : cfg.openrouterKeySet ? "OpenRouter" : cfg.nvidiaKeySet ? "NVIDIA" : "";
  const ai = h("div", { class: "card" }, h("h2", {}, "AI helper"), h("div", { style: "margin-bottom:8px" }, st.hasKey ? h("span", { class: "badge b-ok" }, `Provider ready · ${activeProvider}`) : h("span", { class: "badge b-warn" }, "No provider key yet")),
    h("div", { class: "small mute" }, `Only the best ${cfg.aiTopN} jobs per search are sent to AI. A failed provider may have received the prompt before fallback.`),
    h("div", { class: "row", style: "margin-top:10px" }, h("button", { class: "btn sm", onclick: (e) => testGemini(e.target, "/api/ai/test") }, "Test AI"), h("button", { class: "btn ghost sm", onclick: () => { tab = "settings"; refresh(); } }, "Settings")));
  view.append(h("div", { class: "two" }, best, h("div", {}, next, ai)));
  view.append(flowCard(st));
  const sch = await api("/api/schedule");
  const en = h("input", { type: "checkbox", style: "width:auto" }); en.checked = sch.enabled;
  const tm = h("input", { type: "time", value: sch.time, style: "width:auto" });
  view.append(h("div", { class: "card" }, h("h2", {}, "Daily automatic search"),
    h("div", { class: "row" }, h("label", { style: "margin:0" }, en, " Run every day at "), tm,
      h("button", { class: "btn sm", onclick: async () => { await api("/api/schedule", { method: "PUT", body: { enabled: en.checked, time: tm.value } }); alert("Saved. Works while your PC and Docker are on."); } }, "Save")),
    h("div", { class: "small mute" }, "The search runs by itself, then your shortlist and follow-ups are waiting here. Crawlboard never sends anything.")));
  const mx = h("div", { class: "card" }, h("h2", {}, "Housekeeping"), h("div", { class: "row" },
    h("button", { class: "btn ghost sm", onclick: async () => { const p = await api("/api/cleanup/preview"); if (confirm(`Mark ${p.toExpire} jobs as expired? Nothing will be deleted; expired jobs remain available in History.`)) { const r = await api("/api/cleanup", { method: "POST", body: {} }); alert(`${r.expired} jobs marked expired. Nothing was deleted.`); refresh(); } } }, "Expire old jobs"),
    h("a", { class: "btn ghost sm", href: "/api/export/jobs.csv" }, "Download jobs (CSV)"), h("a", { class: "btn ghost sm", href: "/api/export/events.csv" }, "Download event log (CSV)")));
  view.append(mx);
}

function badge(text, cls) { return h("span", { class: `badge ${cls}` }, text); }
const REPORT_LABELS = {
  expired: "Posting appears expired",
  wrong_link: "Wrong or misleading link",
  wrong_location: "Location or remote details are wrong",
  suspicious: "Suspicious or misleading listing",
  other: "Other issue",
};
function badgesFor(j) {
  const out = [];
  if (j.newThisSearch) out.push(badge("Seen this search", "b-info"));
  if (j.validation_status === "verified") out.push(badge("Employer feed", "b-ok")); else if (j.validation_status === "unverified") out.push(badge("Unverified", "b-warn")); else if (j.validation_status === "failed") out.push(badge("Failed check", "b-bad"));
  if (j.report_type) out.push(badge(`Issue reported: ${REPORT_LABELS[j.report_type] || j.report_type}`, "b-warn"));
  if (j.shared_by) out.push(badge(`Shared by ${j.shared_by}`, "b-info"));
  if (j.scam_flag) out.push(badge("Scam warning", "b-bad"));
  if (j.ghost_risk === "high") out.push(badge("Ghost risk: high", "b-bad")); else if (j.ghost_risk === "medium") out.push(badge("Ghost risk: medium", "b-warn"));
  if (j.target_list) out.push(badge("Designated employer", "b-info"));
  try { const sp = j.sponsorship && typeof j.sponsorship === "object" ? j.sponsorship : JSON.parse(j.sponsorship || "null"); if (sp?.signal === "offered") out.push(badge("Sponsorship signals", "b-ok")); else if (sp?.signal === "not_offered") out.push(badge("No sponsorship", "b-bad")); } catch {}
  return out;
}
const VERDICT = { green: ["Can apply", "b-ok"], amber: ["Check first", "b-warn"], red: ["Not worth it", "b-bad"] };
function verdictBadge(v) { return v && VERDICT[v] ? h("span", { class: `badge ${VERDICT[v][1]}` }, VERDICT[v][0]) : h("span", { class: "small mute" }, "-"); }
function jobsTable(jobs) {
  const t = h("table", {}, h("thead", {}, h("tr", {}, ["Score", "Job", "Where", "Can I apply?", "Checks", "Status"].map((x) => h("th", {}, x)))));
  const b = h("tbody");
  for (const j of jobs) {
    b.append(h("tr", { class: "job", onclick: () => openJob(j.id) },
      h("td", {}, h("span", { class: "score" }, j.final_score ?? "-")),
      h("td", {}, h("b", {}, j.title), h("div", { class: "mute small" }, j.employer)),
      h("td", { class: "small" }, j.location || j.country),
      h("td", {}, verdictBadge(j.verdict)),
      h("td", {}, badgesFor(j)),
      h("td", { class: "small" }, j.status)));
  }
  t.append(b); return t;
}

async function renderJobs() {
  const view = $("#view"); view.replaceChildren();
  const reg = await api("/api/regions");
  const sel = h("select", { style: "width:auto" }, [["active", "Active jobs"], ["shortlisted", "Shortlisted"], ["new", "New"], ["applied", "Applied"], ["interview", "Interview"], ["offer", "Offer"], ["rejected", "Rejected"], ["no_response", "No response"], ["other_region", "Other regions (hidden)"], ["close_match", "Close matches (hidden)"], ["skipped", "Skipped"], ["all", "Everything"]].map(([v, l]) => h("option", { value: v }, l)));
  const ver = h("select", { style: "width:auto" }, [["", "Any verdict"], ["green", "Can apply"], ["amber", "Check first"], ["red", "Not worth it"]].map(([v, l]) => h("option", { value: v }, l)));
  const selectedLabel = reg.regions.filter((r) => reg.selected.includes(r.id)).map((r) => r.label).join(", ");
  const rg = h("select", { style: "width:auto" },
    h("option", { value: "selected" }, selectedLabel ? `Today: ${selectedLabel}` : "Today: your search regions"),
    h("option", { value: "all" }, "Any region"),
    ...reg.regions.map((r) => h("option", { value: r.id }, r.label)));
  rg.value = "selected";
  const q = h("input", { placeholder: "Search title, company, place", style: "max-width:260px" });
  const holder = h("div");
  const load = async () => {
    const qs = new URLSearchParams({ status: sel.value, verdict: ver.value, region: rg.value, q: q.value });
    const rows = await api(`/api/jobs?${qs}`);
    const statusLabel = sel.options[sel.selectedIndex].text;
    const regionLabel = rg.options[rg.selectedIndex].text;
    holder.replaceChildren(h("div", { class: "small mute", style: "margin-bottom:6px" }, `${rows.length} jobs match “${statusLabel}” · ${regionLabel}${rows.length === 500 ? " (showing the first 500)" : ""}`), jobsTable(rows));
  };
  let t; q.addEventListener("input", () => { clearTimeout(t); t = setTimeout(load, 300); });
  for (const el of [sel, ver, rg]) el.addEventListener("change", load);
  view.append(h("div", { class: "card" }, h("div", { class: "row" }, h("h2", { class: "grow" }, "Jobs"), q, sel, ver, rg),
    h("div", { class: "small mute", style: "margin:0 0 8px" }, "This is a filtered view. Use Everything + Any region to broaden it; expired and eligible jobs older than 14 days are in History."),
    holder));
  await load();
}

async function renderHistory() {
  const view = $("#view"); view.replaceChildren();
  const search = h("input", { placeholder: "Search history", style: "max-width:280px" });
  const holder = h("div");
  let timer;
  const load = async () => {
    const rows = await api(`/api/history?q=${encodeURIComponent(search.value)}`);
    holder.replaceChildren(
      h("div", { class: "small mute", style: "margin-bottom:8px" }, `${rows.length} archived jobs. Jobs are retained; bring one back to use the normal application steps.`),
      ...(rows.length ? rows.map((j) => h("div", { class: "card", style: "margin:8px 0" },
        h("div", { class: "row" }, h("div", { class: "grow" },
          h("b", {}, j.title), h("div", { class: "small mute" }, `${j.employer} · ${j.location || j.country} · ${j.status}`)),
          h("span", { class: "score" }, j.final_score ?? "-"),
          h("button", { class: "btn sm", onclick: async () => { await api(`/api/jobs/${encodeURIComponent(j.id)}/bring-back`, { method: "POST", body: {} }); await load(); } }, "Bring back")),
        h("div", { class: "row", style: "margin-top:6px" }, badgesFor(j)),
        h("button", { class: "btn ghost sm", style: "margin-top:6px", onclick: () => openJob(j.id) }, "Open job"))) : [h("div", { class: "small mute" }, "No jobs in History.")])
    );
  };
  search.addEventListener("input", () => { clearTimeout(timer); timer = setTimeout(load, 250); });
  view.append(h("div", { class: "card" }, h("div", { class: "row" },
    h("h2", { class: "grow" }, "History"), search), h("div", { class: "small mute" }, "Expired jobs and jobs found more than 14 days ago are archived here. Applied, interview, and offer jobs stay in Jobs."),
    holder));
  await load();
}

async function copyText(text, btn) { try { await navigator.clipboard.writeText(text); const o = btn.textContent; btn.textContent = "Copied"; setTimeout(() => (btn.textContent = o), 1200); } catch { prompt("Copy this:", text); } }
function downloadText(text, filename) {
  const url = URL.createObjectURL(new Blob([text], { type: "text/plain;charset=utf-8" }));
  const link = h("a", { href: url, download: filename });
  document.body.append(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}
function printText(text, title) {
  const win = window.open("about:blank", "_blank");
  if (!win) { alert("Allow pop-ups to print or save this document as PDF."); return; }
  win.opener = null;
  win.document.title = title;
  const style = win.document.createElement("style");
  style.textContent = "body{font:12pt/1.5 Georgia,serif;max-width:760px;margin:48px auto;padding:0 24px;color:#111}h1{font:600 18pt Arial,sans-serif;margin-bottom:28px}pre{white-space:pre-wrap;font:inherit}";
  const heading = win.document.createElement("h1");
  heading.textContent = title;
  const content = win.document.createElement("pre");
  content.textContent = text;
  win.document.body.replaceChildren(style, heading, content);
  win.focus();
  setTimeout(() => win.print(), 250);
}

async function openJob(id) {
  const d = await api(`/api/jobs/${encodeURIComponent(id)}`), j = d.job, docs = d.docs;
  const dr = $("#drawer"); dr.hidden = false; dr.replaceChildren();
  const isAggregator = j.source === "wwr" || j.source === "remotive" || j.source?.startsWith("adzuna:");
  const applicationUrl = isAggregator ? "" : (j.apply_url || "");
  const parsed = (value, fallback = null) => {
    if (value && typeof value === "object") return value;
    try { return JSON.parse(value || "null"); } catch { return fallback; }
  };
  const reasons = (value) => {
    const result = parsed(value, []);
    return Array.isArray(result) ? result : [];
  };
  const sp = parsed(j.sponsorship);
  const verifyAndOpen = async (endpoint, fallbackUrl, refreshExpired = false) => {
    const tab = window.open("about:blank", "_blank");
    if (!tab) { alert("Allow pop-ups to check this link."); return; }
    tab.opener = null;
    try {
      const checked = await api(`/api/jobs/${encodeURIComponent(id)}/${endpoint}`, { method: "POST", body: {} });
      if (!checked.available) {
        tab.close();
        await openJob(id);
        alert(checked.message || "This link could not be verified.");
        if (refreshExpired && checked.expired) { await refresh(); }
        return;
      }
      await openJob(id);
      tab.location.href = checked.url || fallbackUrl;
    } catch (error) {
      tab.close();
      alert(error.message);
    }
  };
  const failedCheck = j.validation_status === "failed" ||
    (j.link_check_type === "source" && j.link_check_status === "failed");
  const checkJobPost = h("button", {
    class: `btn sm ${failedCheck ? "" : "ghost"}`,
    onclick: async (e) => {
      const button = e.currentTarget;
      button.disabled = true;
      button.textContent = "Checking…";
      try {
        const result = await api(`/api/jobs/${encodeURIComponent(id)}/check-source`, { method: "POST", body: {} });
        await openJob(id);
        await refresh();
        alert(result.message || (result.available ? "The job post was checked." : "The job post could not be verified."));
      } catch (error) {
        button.disabled = false;
        button.textContent = failedCheck ? "Validate/check job post" : "Check job post";
        alert(error.message);
      }
    },
  }, failedCheck ? "Validate/check job post" : "Check job post");
  const openPosting = isAggregator
    ? h("button", { class: "btn sm", onclick: () => verifyAndOpen("check-source", j.url, true) }, "Check and open source listing")
    : (j.url ? h("a", { class: "btn sm", href: j.url, target: "_blank", rel: "noopener noreferrer" }, "Open the job posting") : null);
  const bd = parsed(j.breakdown);
  dr.append(h("div", { class: "row drawer-head" }, h("h2", { class: "grow" }, j.title), h("button", { class: "btn ghost sm", onclick: () => (dr.hidden = true) }, "Close")),
    h("div", { class: "mute" }, `${j.employer} | ${j.location || j.country} | ${j.status}`),
    h("div", { class: "row", style: "margin:8px 0" }, badgesFor(j)),
    h("div", { class: "row drawer-actions" }, checkJobPost, openPosting,
      h("button", { class: "btn ghost sm", onclick: () => openShare(j) }, "Share with a friend"),
      ...[["shortlisted", "Shortlist"], ["skipped", "Skip"], ["applied", "I applied"], ["interview", "Interview"], ["offer", "Offer"], ["rejected", "Rejected"]].map(([s, l]) => h("button", { class: "btn ghost sm", onclick: async () => {
        if ((s === "rejected" || s === "skipped") && !confirm(s === "rejected" ? "Mark this job as Rejected? It will leave your main list (find it under the Rejected filter)." : "Skip this job? It will leave your main list (find it under the Skipped filter).")) return;
        try {
          await api(`/api/jobs/${encodeURIComponent(id)}/status`, { method: "POST", body: { status: s } });
          dr.hidden = true;
          await refresh();
        } catch (error) { alert(error.message); }
      } }, l))));
  const sourceKind = String(j.source || "").split(":")[0];
  const sourceName = ({
    greenhouse: "Greenhouse employer feed",
    lever: "Lever employer feed",
    ashby: "Ashby employer feed",
    adzuna: "Adzuna third-party feed",
    remotive: "Remotive third-party feed",
    wwr: "We Work Remotely third-party feed",
    manual: "Manually added listing",
  })[sourceKind] || `Source: ${j.source || "unknown"}`;
  const dateLabel = (value) => value ? new Date(value).toLocaleString() : "Not provided";
  const checkLabel = ({
    verified: "Page responded and the job title matched",
    failed: "Check did not pass",
    unavailable: "No employer application link is available",
  })[j.link_check_status] || "Not checked in Crawlboard yet";
  const validationLabel = ({
    verified: "Returned by the employer feed with a posting date within the age limit",
    unverified: "Not fully verified from source data",
    failed: "Posting date exceeded the age limit",
  })[j.validation_status] || "Not checked";
  const sponsorshipLabel = ({
    offered: "Source text signals sponsorship may be offered",
    not_offered: "Source text says sponsorship is not offered",
    unknown: "Not stated / unknown",
  })[sp?.signal] || "Not stated / unknown";
  const reportKind = h("select", { style: "max-width:320px" },
    Object.entries(REPORT_LABELS).map(([value, label]) => h("option", { value }, label)));
  const reportNote = h("textarea", { rows: 2, maxlength: 500, placeholder: "Optional note (up to 500 characters)" });
  const reportResult = h("div", { class: "small mute", style: "margin-top:6px" });
  const reportBox = h("details", { class: "drawer-section" },
    h("summary", {}, j.report_type ? "Report another listing issue" : "Report a listing issue"),
    h("div", { class: "drawer-section-body" },
    h("div", { class: "small mute" }, "This report is saved only in this local Crawlboard database; it is not sent to the employer or Crawlboard."),
    j.report_type ? h("div", { class: "small", style: "margin:8px 0" }, `Previously reported here: ${REPORT_LABELS[j.report_type] || j.report_type} · ${dateLabel(j.reported_at)}${j.report_note ? ` · ${j.report_note}` : ""}`) : null,
    reportKind, reportNote,
    h("button", { class: "btn ghost sm", style: "margin-top:8px", onclick: async (e) => {
      e.target.disabled = true;
      try {
        await api(`/api/jobs/${encodeURIComponent(id)}/report`, { method: "POST", body: { kind: reportKind.value, note: reportNote.value } });
        dr.hidden = true;
        await refresh();
      } catch (error) {
        reportResult.textContent = error.message;
        e.target.disabled = false;
      }
    } }, "Save report locally"),
    reportResult));
  dr.append(h("details", { class: "drawer-section", open: failedCheck || !!j.report_type },
    h("summary", {}, "Trust & eligibility passport"),
    h("div", { class: "drawer-section-body" },
    h("div", { class: "small" }, h("b", {}, "Source: "), `${sourceName}${sourceKind !== "manual" ? ` · ${String(j.source || "").split(":").slice(1).join(":")}` : ""}`),
    h("div", { class: "small" }, h("b", {}, "First found: "), dateLabel(j.found_at), " · ", h("b", {}, "Posted: "), dateLabel(j.posted_at)),
    h("div", { class: "small" }, h("b", {}, "Location: "), `${j.location || j.country || "Not stated"}${j.remote ? " · remote" : ""}`),
    h("div", { class: "small" }, h("b", {}, "Feed validation: "), `${validationLabel}${reasons(j.validation_reasons).length ? ` · ${reasons(j.validation_reasons).join("; ")}` : ""}`),
    h("div", { class: "small" }, h("b", {}, "Application link: "), applicationUrl ? "Employer destination recorded; it is checked again before opening." : "No employer-specific application link is recorded."),
    h("div", { class: "small" }, h("b", {}, "Last link check: "), `${checkLabel}${j.last_link_checked_at ? ` · ${dateLabel(j.last_link_checked_at)} (${j.link_check_type || "link"})` : ""}`),
    j.link_check_message ? h("div", { class: "small mute" }, j.link_check_message) : null,
    h("div", { class: "small" }, h("b", {}, "Sponsorship: "), sponsorshipLabel),
    ...(sp?.evidence?.length ? [h("ul", { class: "small" }, sp.evidence.map((item) => h("li", {}, item)))] : []))));
  dr.append(reportBox);
  const vd = parsed(j.verdict_reasons);
  if (j.verdict && vd) {
    const col = { green: "good", amber: "", red: "bad" }[j.verdict];
    dr.append(h("div", { class: `notice ${col}`, style: "margin:10px 0" }, h("b", {}, `Can I apply? ${vd.headline}`),
      h("ul", { class: "small", style: "margin:6px 0 0" }, vd.reasons.map((r) => h("li", {}, `${{ red: "Red", amber: "Amber", green: "Green" }[r.level]}: ${r.text}`)))));
  }
  if (j.shared_by) dr.append(h("div", { class: "notice", style: "margin:10px 0" }, h("b", {}, `Shared by ${j.shared_by}`), j.shared_note ? h("div", { class: "small" }, j.shared_note) : null, h("div", { class: "small mute" }, "Treat shared jobs like any other: check the posting yourself.")));
  if (bd) {
    const scoreDetails = [];
    const rows = [["Skills fit (AI)", bd.skills, 45], ["Title / seniority", bd.title, 20], ["Location", bd.location, 15], ["Employer", bd.employer, 10], ["Salary", bd.salary, 10]];
    for (const [l, v, w] of rows) scoreDetails.push(h("div", { class: "row small", style: "gap:8px" }, h("div", { style: "width:130px" }, `${l} (${w}%)`), h("div", { class: "grow bar" }, h("i", { style: `width:${v ?? 0}%` })), h("div", { style: "width:46px;text-align:right" }, v === null ? "n/a" : v)));
    if (bd.skills === null) scoreDetails.push(h("div", { class: "small mute" }, "Not AI-scored yet: this is the quick-check score only."));
    if (j.ai_reason) scoreDetails.push(h("div", { class: "small", style: "margin-top:6px" }, j.ai_reason));
    dr.append(h("details", { class: "drawer-section" }, h("summary", {}, `Score ${j.final_score ?? "-"} (why)`), h("div", { class: "drawer-section-body" }, scoreDetails)));
  }
  const sec = (title, items) => items.length ? [h("h3", {}, title), h("ul", { class: "small" }, items.map((x) => h("li", {}, x)))] : [];
  const extraChecks = [
    ...sec("Validation", reasons(j.validation_reasons)),
    ...sec("Ghost / scam", reasons(j.ghost_reasons)),
    ...sec("Visa sponsorship", sp?.evidence ?? []),
  ];
  if (extraChecks.length) dr.append(h("details", { class: "drawer-section" }, h("summary", {}, "More checks and notes"), h("div", { class: "drawer-section-body" }, extraChecks)));

  if (isAggregator) dr.append(h("div", { class: "notice", style: "margin:10px 0" },
    "This listing came from a third-party job board. Crawlboard has no verified employer application link; check that the listing is still live before applying."));
  dr.append(h("details", { class: "drawer-section" }, h("summary", {}, "How to apply (you do this part)"),
    h("div", { class: "drawer-section-body" },
    h("ol", { class: "small" },
      h("li", {}, "Below, press Cover letter and Copy panel (Tailored CV if you want one)."),
      h("li", {}, applicationUrl ? "Press the orange button to open the employer's application page." : "Open the job posting, confirm it is still active, and follow the employer's application instructions."),
      h("li", {}, "Copy each answer from the Copy panel into the form, paste the cover letter, upload your CV."),
      h("li", {}, "Press Submit yourself on the company site, then come back and press I applied. The follow-up reminders start from that moment.")),
    applicationUrl ? h("button", { class: "btn sm", onclick: () => verifyAndOpen("check-application", applicationUrl) }, "Check and open application page") : null)));
  const em = encodeURIComponent(j.employer);
  dr.append(h("div", { class: "small", style: "margin:8px 0" }, h("b", {}, "Check the employer (opens in a new tab): "),
    ...[["LinkedIn", `https://www.linkedin.com/search/results/companies/?keywords=${em}`], ["Glassdoor", `https://www.glassdoor.com/Search/results.htm?keyword=${em}`], ["Recent news", `https://www.google.com/search?q=${em}+layoffs+OR+news&tbm=nws`]].map(([l, u]) => h("a", { class: "btn ghost sm", style: "margin-right:6px", href: u, target: "_blank", rel: "noopener noreferrer" }, l))));
  dr.append(h("h3", {}, "Application kit"));
  const kitBtn = (kind, label) => h("button", { class: `btn sm ${docs[kind] && ["cover_letter", "tailored_cv"].includes(kind) ? "success" : "ghost"}`, onclick: async (e) => { e.target.disabled = true; e.target.textContent = "Working…"; try { await api(`/api/jobs/${encodeURIComponent(id)}/kit/${kind}`, { method: "POST", body: {} }); await openJob(id); } catch (er) { alert(er.message); e.target.disabled = false; e.target.textContent = label; } } }, docs[kind] ? `Redo: ${label}` : label);
  dr.append(h("div", { class: "row" }, kitBtn("cover_letter", "Cover letter"), kitBtn("tailored_cv", "Tailored CV"), kitBtn("interview_prep", "Interview prep"), kitBtn("contacts", "Find contacts"), kitBtn("answers", "Copy panel")));
  if (docs.cover_letter) {
    const filename = `${j.title.replace(/[^a-z0-9._-]+/gi, "-").replace(/^-+|-+$/g, "").slice(0, 80) || "job"}-cover-letter.txt`;
    const coverLetterActions = h("div", { class: "row" },
      h("button", { class: "btn ghost sm", onclick: (e) => copyText(docs.cover_letter, e.target) }, "Copy"),
      h("button", { class: "btn ghost sm", onclick: () => downloadText(docs.cover_letter, filename) }, "Download .txt"),
      h("button", { class: "btn ghost sm", onclick: () => printText(docs.cover_letter, `${j.title} - Cover Letter`) }, "Print / save PDF"));
    dr.append(h("details", { class: "drawer-section" }, h("summary", {}, "Cover letter ready"),
      h("div", { class: "drawer-section-body" }, h("pre", { class: "doc" }, docs.cover_letter), coverLetterActions)));
  }
  if (docs.tailored_cv) dr.append(h("details", { class: "drawer-section" }, h("summary", {}, "Tailored CV ready"),
    h("div", { class: "drawer-section-body" }, h("a", { class: "btn sm", href: `/print/cv/${encodeURIComponent(id)}`, target: "_blank", rel: "noopener" }, "Open printable CV (Print > Save as PDF)"))));
  if (docs.interview_prep) dr.append(h("details", { class: "drawer-section" }, h("summary", {}, "Interview preparation ready"),
    h("div", { class: "drawer-section-body" }, h("pre", { class: "doc" }, docs.interview_prep))));
  if (docs.contacts) {
    const contactCards = JSON.parse(docs.contacts).map((c) =>
      h("div", { class: "card" }, h("b", {}, c.label), h("div", { class: "small" }, c.note),
        h("div", { class: "row", style: "margin-top:6px" },
          h("a", { class: "btn sm", href: c.searchUrl, target: "_blank", rel: "noopener noreferrer" }, "Search on LinkedIn"),
          c.note ? h("button", { class: "btn ghost sm", onclick: (e) => copyText(c.note, e.target) }, "Copy note") : null)));
    dr.append(h("details", { class: "drawer-section" }, h("summary", {}, "Contact finder"),
      h("div", { class: "drawer-section-body" }, contactCards)));
  }
  if (docs.answers) {
    const answerCards = JSON.parse(docs.answers).map((f) =>
      h("div", { class: "row", style: "margin-bottom:6px" },
        h("div", { class: "grow" }, h("div", { class: "small mute" }, f.label),
          h("div", { class: "small" }, f.value.length > 160 ? `${f.value.slice(0, 160)}…` : f.value)),
        h("button", { class: "btn ghost sm", onclick: (e) => copyText(f.value, e.target) }, "Copy")));
    dr.append(h("details", { class: "drawer-section" }, h("summary", {}, "Copy panel ready"),
      h("div", { class: "drawer-section-body" }, answerCards,
        h("div", { class: "small mute" }, "Crawlboard never submits anything. You press Submit yourself."))));
  }

  if (j.status === "applied" || j.status === "no_response") {
    dr.append(h("h3", {}, "Follow-ups (max 2, a week apart)"));
    for (const n of [1, 2]) {
      const rem = d.reminders.find((r) => r.n === n);
      dr.append(h("div", { class: "row", style: "margin-bottom:6px" }, h("div", { class: "grow small" }, `Follow-up ${n}: due ${rem ? new Date(rem.due).toLocaleDateString() : "-"}${rem?.done ? " (done)" : ""}`),
        h("button", { class: "btn ghost sm", onclick: async (e) => { try { const to = prompt("Recruiter email (optional, leave blank to type it in Gmail):", "") ?? ""; e.target.disabled = true; const r = await api(`/api/jobs/${encodeURIComponent(id)}/followup/${n}`, { method: "POST", body: { to } }); window.open(r.gmailUrl, "_blank", "noopener"); alert(`${r.note}\n\nSubject: ${r.subject}`); } catch (er) { alert(er.message); } e.target.disabled = false; } }, "Open Gmail draft"),
        h("button", { class: "btn ghost sm", onclick: async () => { await api(`/api/jobs/${encodeURIComponent(id)}/reminder/${n}/done`, { method: "POST", body: {} }); openJob(id); refresh(); } }, "I sent it")));
    }
  }
}

function field(label, input) { return h("div", {}, h("label", {}, label), input); }
const LANGS = ["French", "German", "Arabic", "Spanish", "Dutch", "Italian", "Portuguese", "Mandarin", "Hindi", "Japanese", "Russian", "Polish"];
function regionButtons(all, selected, max, onChange) {
  const row = h("div", { class: "row", style: "gap:6px" });
  const draw = () => row.replaceChildren(...all.map((r) => h("button", { class: `chip ${selected.includes(r.id) ? "on" : ""}`, type: "button", onclick: () => {
    if (selected.includes(r.id)) selected.splice(selected.indexOf(r.id), 1);
    else { if (max && selected.length >= max) { alert(`You can pick up to ${max} regions at once. Click a selected one to unselect it first.`); return; } selected.push(r.id); }
    draw(); onChange(selected);
  } }, r.label)));
  draw(); return row;
}

async function renderProfile() {
  const p = await api("/api/profile"), reg = await api("/api/regions"), view = $("#view"); view.replaceChildren();
  const rules = p.rules || {}; delete p.locations;
  const f = {}; const mk = (k, ph = "") => (f[k] = h("input", { value: p[k] ?? "", placeholder: ph }));
  const ta = (k, rows = 4) => { f[k] = h("textarea", { rows }); f[k].value = Array.isArray(p[k]) ? p[k].join("\n") : p[k] ?? ""; return f[k]; };
  f.remoteOk = h("input", { type: "checkbox", style: "width:auto" }); f.remoteOk.checked = p.remoteOk;
  const langBoxes = LANGS.map((l) => { const cb = h("input", { type: "checkbox", style: "width:auto" }); cb.checked = (rules.languages || []).includes(l.toLowerCase()); cb.dataset.lang = l.toLowerCase(); return h("label", { style: "margin:0 12px 0 0" }, cb, " " + l); });
  const office = h("select", { style: "width:auto" }, [["any", "Any (remote, hybrid or on-site)"], ["hybrid", "Remote or hybrid up to N days in the office"], ["remote", "Remote only"]].map(([v, l]) => h("option", { value: v }, l))); office.value = rules.office || "any";
  const days = h("input", { type: "number", min: 0, max: 5, value: rules.maxOfficeDays ?? 3, style: "width:70px" });
  const needs = h("input", { type: "checkbox", style: "width:auto" }); needs.checked = rules.needsSponsorship !== false;
  const clr = h("input", { type: "checkbox", style: "width:auto" }); clr.checked = rules.skipClearance !== false;
  const rtw = [...(rules.rightToWorkIn || [])];
  const save = async () => {
    const body = {}; for (const [k, el] of Object.entries(f)) body[k] = el.type === "checkbox" ? el.checked : el.value;
    body.rules = { languages: [...document.querySelectorAll("[data-lang]")].filter((c) => c.checked).map((c) => c.dataset.lang), office: office.value, maxOfficeDays: Number(days.value), needsSponsorship: needs.checked, rightToWorkIn: rtw, skipClearance: clr.checked };
    const r = await api("/api/profile", { method: "PUT", body }); alert(`Saved. ${r.rechecked} jobs were re-checked against your deal-breakers.`); refresh();
  };
  view.append(h("div", { class: "card" }, h("h2", {}, "Your profile"),
    h("div", { class: "grid2" }, field("Full name", mk("name")), field("Email", mk("email")), field("Phone", mk("phone")), field("LinkedIn link", mk("linkedin")), field("City / current location", mk("city")), field("Notice period", mk("noticePeriod", "e.g. 1 month")), field("Expected salary", mk("expectedSalary")), field("Work authorization / visa status", mk("workAuthorization")), field("Languages", mk("languages")), field("Minimum yearly salary (number, optional)", mk("minSalary"))),
    field("Paste your full CV text here (sent to the configured AI provider when you run a search or request an AI document)", ta("cvText", 14)),
    h("div", { class: "grid2" }, field("Job titles you want (one per line)", ta("targetTitles", 6)), field("Titles to exclude (one per line)", ta("excludeTitles", 6))),
    h("div", { id: "places" }),
    h("label", {}, f.remoteOk, " Remote roles are fine"),
    h("div", { class: "row", style: "margin-top:12px" }, h("button", { class: "btn", onclick: save }, "Save profile"))));
  view.append(h("div", { class: "card" }, h("h2", {}, "Deal-breakers: the \"Can I apply?\" check"),
    h("div", { class: "small mute" }, "Every job gets a Green, Amber or Red verdict from these rules. Red jobs are not sent to the AI and are never shortlisted automatically. They stay visible so you can overrule."),
    h("h3", {}, "Work permit"),
    h("label", {}, needs, " I need the employer to sponsor my work permit"),
    h("div", { class: "small mute" }, "I already have the right to work in these regions (sponsorship is not checked there):"),
    regionButtons(reg.regions, rtw, 0, () => {}),
    h("label", { style: "margin-top:8px" }, clr, " Skip jobs that need a security clearance"),
    h("h3", {}, "Languages I do NOT speak (jobs that require them become Red)"),
    h("div", { class: "row" }, langBoxes),
    h("h3", {}, "Office days"), h("div", { class: "row" }, office, h("span", { class: "small" }, "max office days a week:"), days),
    h("div", { class: "small mute", style: "margin-top:6px" }, "Minimum salary is set in your profile above. Pay is compared as written, without currency conversion."),
    h("div", { class: "row", style: "margin-top:12px" }, h("button", { class: "btn", onclick: save }, "Save deal-breakers"))));
}

async function drawPlaces() {
  const box = $("#places"); if (!box) return;
  const d = await api("/api/places"); let places = d.places;
  const save = async () => { await api("/api/places", { method: "PUT", body: { places } }); drawPlaces(); };
  const sel = h("select", { style: "width:auto" }, d.countries.map((c) => h("option", { value: c }, c)));
  const city = h("input", { placeholder: "City (optional), e.g. Toronto", style: "max-width:260px" });
  box.replaceChildren(h("label", {}, "Where should Crawlboard search? Pick a country, optionally a city, then press Add place."),
    h("div", { class: "row" }, sel, city, h("button", { class: "btn sm", onclick: async () => { places = [...places, { country: sel.value.toLowerCase(), city: city.value.trim() }]; await save(); } }, "Add place")),
    h("div", { class: "row", style: "margin:6px 0" }, places.length ? places.map((p, i) => h("span", { class: "badge b-info" }, `${p.city ? p.city + ", " : ""}${p.country} `, h("a", { href: "#", style: "margin-left:6px", onclick: async (e) => { e.preventDefault(); places = places.filter((_, k) => k !== i); await save(); } }, "x"))) : h("span", { class: "small mute" }, "No place chosen yet: Canada and Australia are searched by default.")),
    h("div", { class: "small mute" }, "Places are saved when you press Add or x. Adzuna city search is available for supported countries when configured in Settings. Company career feeds are also searched; GCC coverage currently comes from employer ATS feeds."));
}

async function renderSettings() {
  const [s, health, usage, outbound, sources] = await Promise.all([
    api("/api/settings"),
    api("/api/data/health").catch(() => null),
    api("/api/usage").catch(() => null),
    api("/api/privacy/outbound").catch(() => null),
    api("/api/companies").catch(() => []),
  ]);
  const view = $("#view"); view.replaceChildren();
  const g = h("input", { type: "password", placeholder: s.geminiKeySet ? "A key is saved. Paste a new one to replace it." : "Paste your Gemini key here", autocomplete: "off" });
  const ork = h("input", { type: "password", placeholder: s.openrouterKeySet ? "A key is saved. Paste a new one to replace it." : "OpenRouter API key (optional)", autocomplete: "off" });
  const nvk = h("input", { type: "password", placeholder: s.nvidiaKeySet ? "A key is saved. Paste a new one to replace it." : "NVIDIA API key (optional)", autocomplete: "off" });
  const feeds = h("input", { type: "checkbox", style: "width:auto" }); feeds.checked = s.feedsEnabled !== false;
  const aiFallback = h("input", { type: "checkbox", style: "width:auto" }); aiFallback.checked = s.aiFallbackEnabled === true;
  const geminiCap = h("input", { type: "number", min: "0", max: "1000000000", step: "1000", value: String(s.geminiMonthlyCap || 0) });
  const mdl = h("input", { placeholder: "e.g. gemini-3.8-flash (optional)", value: s.savedModel || "" });
  const orModel = h("input", { value: s.openrouterModel || "openai/gpt-4o-mini" });
  const nvModel = h("input", { value: s.nvidiaModel || "meta/llama-3.1-70b-instruct" });
  const a1 = h("input", { placeholder: "Adzuna app id (optional)" }), a2 = h("input", { type: "password", placeholder: "Adzuna app key (optional)" });
  const save = async (extra) => { await api("/api/settings", { method: "PUT", body: { geminiKey: g.value, openrouterKey: ork.value, nvidiaKey: nvk.value, openrouterModel: orModel.value, nvidiaModel: nvModel.value, feedsEnabled: feeds.checked, aiFallbackEnabled: aiFallback.checked, geminiMonthlyCap: Number(geminiCap.value || 0), model: mdl.value, adzunaAppId: a1.value, adzunaAppKey: a2.value, ...extra } }); alert("Saved."); refresh(); };
  // What Google says this key can use: filled in after the page appears
  const detected = h("div", { class: "detected" }, s.geminiKeySet ? h("span", { class: "pill live" }, h("i"), "Checking your key with Google…") : h("div", { class: "small mute" }, "Save your key and Crawlboard will check it and show the models it can use."));
  if (s.geminiKeySet) api("/api/gemini/models").then((r) => {
    if (!detected.isConnected) return;
    if (!r.ok) { detected.replaceChildren(h("div", { class: "notice bad", style: "margin:0" }, h("b", {}, "This key is not working. "), r.message)); return; }
    detected.replaceChildren(h("div", { class: "row", style: "margin-bottom:8px" }, h("span", { class: "badge b-ok" }, "Key accepted by Google"), h("span", { class: "small mute" }, `Now using ${r.inUse}`)),
      h("div", { class: "small mute", style: "margin-bottom:6px" }, "Models this key can use (click one to use it):"),
      h("div", { class: "row", style: "gap:6px" }, r.models.slice(0, 8).map((m, i) => h("button", { class: `chip model ${m === r.inUse ? "on" : ""}`, type: "button", title: i === 0 ? "Newest stable model" : "", onclick: () => save({ model: m, geminiKey: "" }) }, m + (i === 0 ? " · newest" : "")))));
  }).catch((e) => detected.replaceChildren(h("div", { class: "small mute" }, `Could not check the key: ${e.message}`)));
  view.append(h("div", { class: "head" }, h("div", { class: "grow" }, h("h1", {}, "Settings"), h("div", { class: "mute" }, `Crawlboard v${status.version || ""} · keys are stored only on this PC`)),
    h("button", { class: "btn", onclick: () => save() }, "Save settings")));
  const modelsOut = h("div", { class: "row", style: "gap:6px;margin-top:10px" });
  const ai = h("div", { class: "card" }, h("h2", {}, "AI providers"), h("div", { class: "small mute" }, "Crawlboard uses Gemini by default. OpenRouter and NVIDIA are never used automatically unless you explicitly enable fallback below."),
    field("Gemini API key", g), h("div", { style: "margin-top:12px" }, detected),
    h("div", { class: "notice", style: "margin:8px 0" }, "Gemini privacy: CV text and job details are sent to Google when Gemini handles an AI task. Review Google's privacy terms and your key's billing or free-tier conditions."),
    field("Gemini model (optional)", mdl),
    field("Gemini local monthly safety cap (estimated input tokens; 0 = no cap)", geminiCap),
    h("div", { class: "notice", style: "margin:8px 0" }, usage ? `Local estimate for ${usage.month}: ${Number(usage.usedEstimatedTokens).toLocaleString()} input tokens. This is not Google's authoritative quota. ${usage.monthlyCap ? `${Math.max(0, Number(usage.monthlyCap) - Number(usage.usedEstimatedTokens)).toLocaleString()} estimated input tokens remain before the local cap of ${Number(usage.monthlyCap).toLocaleString()}.` : "No local cap is set."}` : "Gemini usage estimate is unavailable."),
    h("label", { style: "margin:12px 0;display:flex;gap:8px;align-items:flex-start;color:var(--text)" }, aiFallback, h("span", {}, h("b", {}, "Allow automatic fallback to OpenRouter and NVIDIA"), h("div", { class: "small mute" }, "Off by default. If Gemini fails, the same prompt may include your CV text and job details and will be sent to configured fallback providers. Save to apply this choice."))),
    field("OpenRouter API key (optional)", ork),
    h("div", { class: "notice", style: "margin:8px 0" }, "OpenRouter is contacted automatically only when the fallback option above is enabled. Review OpenRouter's and the selected model provider's data terms and charges."),
    field("OpenRouter model", orModel),
    h("div", { class: "row" }, h("button", { class: "btn ghost sm", onclick: (e) => testProvider("openrouter", e.target) }, "Test OpenRouter"), s.openrouterKeyStored ? h("button", { class: "btn ghost sm", onclick: async () => { await save({ clearOpenrouterKey: true }); } }, "Clear saved key") : null),
    field("NVIDIA API key (optional)", nvk),
    h("div", { class: "notice", style: "margin:8px 0" }, "NVIDIA is contacted automatically only when the fallback option above is enabled. Review NVIDIA's data terms and charges."),
    field("NVIDIA model", nvModel),
    h("div", { class: "row" }, h("button", { class: "btn ghost sm", onclick: (e) => testProvider("nvidia", e.target) }, "Test NVIDIA"), s.nvidiaKeyStored ? h("button", { class: "btn ghost sm", onclick: async () => { await save({ clearNvidiaKey: true }); } }, "Clear saved key") : null),
    h("div", { class: "small mute", style: "margin-top:8px" }, "A provider may receive the prompt before an error occurs. When fallback is enabled, subsequent configured providers may also receive the same prompt."),
    h("div", { class: "row", style: "margin-top:12px" }, h("button", { class: "btn", onclick: (e) => testGemini(e.target, "/api/ai/test") }, "Test configured AI"), h("button", { class: "btn ghost", onclick: (e) => checkAllModels(e.target, modelsOut) }, "Check Gemini models"), h("span", { class: "small mute" }, `Gemini: ${s.model}. Save first if you changed anything.`)), modelsOut);
  const src = h("div", { class: "card" }, h("h2", {}, "Job sources"),
    h("div", { class: "small mute" }, "Company career pages are always searched. These add more."),
    h("label", { style: "margin-top:12px;display:flex;gap:8px;align-items:center;color:var(--text)" }, feeds, "Remote job feeds (Remotive and We Work Remotely, at most every 3 hours)"),
    field("Adzuna job API (optional; supports selected countries)", h("div", { class: "grid2" }, a1, a2)),
    h("div", { class: "small mute", style: "margin-top:6px" }, s.adzunaSet ? "Adzuna keys are saved." : "No Adzuna keys yet. Optional."));
  const rules = h("div", { class: "card" }, h("h2", {}, "How your data is handled"),
    h("ul", { class: "small", style: "margin:6px 0 0;padding-left:18px;line-height:1.8" },
      h("li", {}, "API keys are encrypted in the local database; the master key is stored separately."),
      h("li", {}, `Only the best ${s.aiTopN} jobs per search are sent to the configured AI provider(s), with the CV details needed to score them.`),
      h("li", {}, "Gemini processes AI prompts. OpenRouter or NVIDIA receives prompts only when you enable automatic fallback; providers may process them under their own privacy and retention terms."),
      h("li", {}, `Expired jobs and jobs found more than 14 days ago move to History; nothing is automatically deleted.`),
      h("li", {}, "Crawlboard never applies for you and never sends email. You press Send and Submit.")));
  const backupInput = h("input", { type: "file", accept: "application/json,.json", style: "display:none" });
  const backupCard = h("div", { class: "card" }, h("h2", {}, "Backup and restore"),
    h("div", { class: "small mute" }, "Backups include local jobs, profile, documents, settings, and history. API keys and automatic AI-fallback consent are never included. Restore merges missing records and keeps existing conflicts."),
    h("div", { class: "row", style: "margin-top:10px" },
      h("button", { class: "btn", onclick: async () => {
        try {
          const response = await fetch("/api/backup");
          const data = await response.json().catch(() => ({}));
          if (!response.ok) throw new Error(data.error || "Could not create backup.");
          const blob = new Blob([JSON.stringify(data, null, 2)], { type: "application/json" });
          const link = document.createElement("a");
          link.href = URL.createObjectURL(blob);
          link.download = `crawlboard-backup-${new Date().toISOString().slice(0, 10)}.json`;
          link.click();
          URL.revokeObjectURL(link.href);
        } catch (error) { alert(error.message); }
      } }, "Download backup"),
      h("button", { class: "btn ghost", onclick: () => backupInput.click() }, "Restore backup"),
      backupInput),
    h("div", { class: health && !health.saveable ? "notice bad" : "notice", style: "margin-top:10px" },
      health ? `Data folder: ${health.dataDirectory} · ${health.saveable ? "can save data" : "cannot write data"}` : "Storage health could not be checked."),
    health && health.oneDrive ? h("div", { class: "notice bad", style: "margin-top:8px" }, "The detected data folder is under OneDrive. Concurrent syncing can damage or conflict with SQLite data; move it to a local folder.") : null,
    h("div", { class: "small mute", style: "margin-top:6px" }, "Docker may show the container path rather than the host mount path, so check the host's CRAWLBOARD_DATA_DIR too."));
  backupInput.addEventListener("change", async () => {
    const file = backupInput.files && backupInput.files[0];
    backupInput.value = "";
    if (!file) return;
    if (file.size > 20 * 1024 * 1024) { alert("Backup file is larger than 20 MB."); return; }
    if (!confirm("Merge this backup into Crawlboard? Existing conflicting records will be kept.")) return;
    try {
      const backup = JSON.parse(await file.text());
      const result = await api("/api/backup", { method: "PUT", body: backup });
      alert(`Restore complete. Added records: ${Object.entries(result.added || {}).map(([name, count]) => `${name}: ${count}`).join(", ")}`);
      refresh();
    } catch (error) { alert(error.message); }
  });

  const failedSources = Array.isArray(sources) ? sources.filter((source) => Number(source.failure_count) >= 3) : [];
  const sourceCard = h("div", { class: "card" }, h("h2", {}, "Source health"),
    failedSources.length
      ? h("div", { class: "notice bad" }, "These job boards have failed repeatedly. Check the board address or pause/remove it: ", failedSources.map((source) => `${source.name} (${source.failure_count} consecutive failures)`).join(", "))
      : h("div", { class: "small mute" }, "No company board has reached three consecutive failures. Run Test all boards on the Companies page to refresh health."));

  const outboundCalls = outbound && Array.isArray(outbound.calls) ? outbound.calls : [];
  const outboundCard = h("div", { class: "card" }, h("h2", {}, "What leaves this PC"),
    h("div", { class: "small mute" }, "Crawlboard records service, task, time, outcome, and whether CV text was sent. It never stores the prompt or CV content here."),
    outboundCalls.length ? h("div", { style: "margin-top:8px;max-height:320px;overflow:auto" }, outboundCalls.slice(0, 50).map((call) =>
      h("div", { class: "small", style: "padding:6px 0;border-bottom:1px solid var(--line)" },
        `${new Date(call.time).toLocaleString()} · ${call.service} · ${call.task} · CV text ${call.cvIncluded ? "included" : "not included"} · ${call.result}${call.estimatedTokens ? ` · ~${Number(call.estimatedTokens).toLocaleString()} input tokens` : ""}`)
    )) : h("div", { class: "small mute" }, "No outbound activity recorded yet."));

  const wipe = h("button", { class: "btn danger", onclick: async () => {
    if (!confirm("Permanently erase the local profile, CV, saved jobs, documents, company sources, contacts, settings (including API keys), logs, and usage history? This cannot be undone.")) return;
    try {
      await api("/api/data", { method: "DELETE" });
      alert("Local Crawlboard data was erased. Add your profile and provider keys again to resume.");
      refresh();
    } catch (error) { alert(error.message); }
  } }, "Erase all local data");
  const wipeCard = h("div", { class: "card" }, h("h2", {}, "Erase local data"),
    h("div", { class: "small mute" }, "Removes the profile/CV, jobs, generated documents, contacts, company sources, saved settings and API keys, events, and usage history. The database and secret-key file remain in place; Docker configuration is not changed."),
    h("div", { style: "margin-top:10px" }, wipe));

  view.append(h("div", { class: "settings-grid" }, ai, h("div", {}, src, rules)));
  view.append(h("div", { class: "settings-grid", style: "margin-top:14px" }, backupCard, sourceCard));
  view.append(h("div", { class: "settings-grid", style: "margin-top:14px" }, outboundCard, wipeCard));
}

async function renderCompanies() {
  const view = $("#view"); view.replaceChildren();
  const list = await api("/api/companies");
  const links = h("textarea", { rows: 5, placeholder: "One per line, for example:\nhttps://boards.greenhouse.io/stripe\nhttps://jobs.lever.co/spotify | Spotify\nhttps://jobs.ashbyhq.com/notion" });
  const out = h("div", { class: "small" });
  if (lastAddMsg.length) { out.replaceChildren(...lastAddMsg.map((x) => h("div", { class: x.ok ? "notice good" : "notice bad" }, x.message))); lastAddMsg = []; }
  view.append(h("div", { class: "card" }, h("h2", {}, "Company career pages (Greenhouse, Lever, Ashby)"),
    h("div", { class: "small mute" }, "Crawlboard reads employer job-board feeds. A feed response does not guarantee a posting is still open; use Test all boards and check each job page before applying."),
    links, h("div", { class: "row", style: "margin-top:8px" },
      h("button", { class: "btn", onclick: async () => { const r = await api("/api/companies", { method: "POST", body: { links: links.value } }); lastAddMsg = r.results; renderCompanies(); } }, "Add companies"),
      h("button", { class: "btn ghost", onclick: async () => { if (!confirm("Refresh the built-in company sources? Previous starter boards outside the focused list will be paused, not deleted. Saved jobs are not changed.")) return; const r = await api("/api/companies/seed", { method: "POST", body: {} }); lastAddMsg = [{ ok: true, message: `Starter sources refreshed: ${r.added} added, ${r.retired} previous starter boards paused. No saved jobs were changed.` }]; renderCompanies(); } }, "Refresh starter sources"),
      h("button", { class: "btn ghost", onclick: async (e) => { e.target.disabled = true; e.target.textContent = "Testing…"; const r = await api("/api/companies/test", { method: "POST", body: {} }); alert(`${r.ok} of ${r.tested} boards work.\n` + Object.entries(r.by || {}).filter(([k]) => k !== "ok").map(([k, n]) => `${n} ${({ not_found: "do not exist (safe to remove)", busy: "were busy: press Test again later", too_large: "are too large", error: "gave an error" })[k] || k}`).join("\n")); renderCompanies(); } }, "Test all boards")), out));
  const t = h("table", {}, h("thead", {}, h("tr", {}, ["Company", "System", "Board name", "Status", ""].map((x) => h("th", {}, x)))), h("tbody", {}, list.map((c) => h("tr", {}, h("td", {}, c.name), h("td", {}, c.ats), h("td", {}, c.token), h("td", {}, badge(({ ok: "ok", not_found: "board not found", busy: "busy, retry later", too_large: "too large", error: "error", untested: "untested", retired: "outside starter list" })[c.last_status] || c.last_status, c.last_status === "ok" ? "b-ok" : c.last_status === "not_found" ? "b-bad" : "b-warn"), Number(c.failure_count) >= 3 ? h("div", { class: "badge b-bad", style: "margin-top:5px" }, `${c.failure_count} consecutive failures`) : null),
    h("td", {}, h("button", { class: "btn ghost sm", onclick: async () => { await api(`/api/companies/${c.id}/toggle`, { method: "POST", body: {} }); renderCompanies(); } }, c.active ? "Pause" : "Resume"), " ", h("button", { class: "btn ghost sm", onclick: async () => { await api(`/api/companies/${c.id}`, { method: "DELETE" }); renderCompanies(); } }, "Remove"))))));
  view.append(h("div", { class: "card" }, h("h2", {}, `${list.length} companies`), t));
}

async function renderAdd() {
  const view = $("#view"); view.replaceChildren();
  const f = {}; const i = (k, ph) => (f[k] = h("input", { placeholder: ph }));
  f.description = h("textarea", { rows: 10, placeholder: "Paste the job description here" });
  const lk = h("input", { placeholder: "https://... link to the job (company site, Remotive, etc.)" });
  const sb = h("input", { placeholder: "Friend's name" }), sn = h("input", { placeholder: "What they said about it" });
  const tx = h("textarea", { rows: 5, placeholder: "If the link needs a login (LinkedIn, Indeed, SEEK), paste the job text here instead" });
  view.append(h("div", { class: "card" }, h("h2", {}, "Paste a job link"), h("div", { class: "small mute" }, "Crawlboard reads the page, pulls out the job, and gives it the full check, including Can I apply?. Uses your configured AI provider(s)."),
    field("Link", lk), field("Or paste the job text", tx), field("Shared by a friend? Their name (optional)", sb), field("Their note (optional)", sn),
    h("div", { class: "row", style: "margin-top:10px" }, h("button", { class: "btn", onclick: async (e) => { e.target.disabled = true; e.target.textContent = "Reading and scoring…"; try { const r = await api("/api/jobs/from-link", { method: "POST", body: { url: lk.value, text: tx.value, sharedBy: sb.value, sharedNote: sn.value } }); if (r.message) alert(r.message); tab = "jobs"; await refresh(); openJob(r.id); } catch (er) { alert(er.message); e.target.disabled = false; e.target.textContent = "Read this job"; } } }, "Read this job"))));
  view.append(h("div", { class: "card" }, h("h2", {}, "Or fill in the details yourself"), h("div", { class: "grid2" }, field("Job title", i("title")), field("Company", i("employer")), field("Location", i("location")), field("Country", i("country", "Canada / Australia / UAE")), field("Link to the job", i("url")), field("Date posted (optional)", Object.assign(i("postedAt"), { type: "date" }))), field("Description", f.description),
    h("div", { class: "grid2" }, field("Shared by a friend (optional)", i("sharedBy", "Friend's name")), field("Their note (optional)", i("sharedNote", "What they said about it"))),
    h("div", { class: "row", style: "margin-top:10px" }, h("button", { class: "btn", onclick: async () => { try { const body = {}; for (const [k, el] of Object.entries(f)) body[k] = el.value; const r = await api("/api/jobs/manual", { method: "POST", body }); if (r.message) alert(r.message); tab = "jobs"; await refresh(); openJob(r.id); } catch (e) { alert(e.message); } } }, "Add to my shortlist"))));
}

async function renderLog() {
  const view = $("#view"); view.replaceChildren();
  const ev = await api("/api/events");
  const eventDetail = (e) => {
    if (e.type === "job_issue_reported") {
      const label = REPORT_LABELS[e.detail?.kind] || e.detail?.kind || "Listing issue";
      return `${label}${e.detail?.note ? ` · ${e.detail.note}` : ""}`;
    }
    return typeof e.detail === "string" ? e.detail : JSON.stringify(e.detail);
  };
  const rows = ev.map((e) => h("tr", {},
    h("td", { class: "small" }, new Date(e.ts).toLocaleString()),
    h("td", {}, e.type),
    h("td", { class: "small mute" }, eventDetail(e))));
  const table = h("table", {},
    h("thead", {}, h("tr", {}, ["When", "Event", "Details"].map((x) => h("th", {}, x)))),
    h("tbody", {}, rows));
  view.append(h("div", { class: "card" },
    h("h2", {}, "Event log (latest 200)"),
    h("div", { class: "row" },
      h("a", { class: "btn ghost sm", href: "/api/export/events.csv" }, "Download all events (CSV)"),
      h("a", { class: "btn ghost sm", href: "/api/export/jobs.csv" }, "Download all jobs (CSV)")),
    table));
}

const RENDER = { today: renderToday, jobs: renderJobs, history: renderHistory, add: renderAdd, companies: renderCompanies, profile: renderProfile, settings: renderSettings, log: renderLog, friends: renderFriends };
const _rp = renderProfile; RENDER.profile = async () => { await _rp(); await drawPlaces(); };
function drawTabs() { $("#tabs").replaceChildren(...TABS.map(([k, l]) => h("button", { class: tab === k ? "on" : "", onclick: () => { tab = k; $("#drawer").hidden = true; refresh(); } }, l))); }
async function refresh() { status = await api("/api/status"); const v = $("#ver"); if (v && status.version) v.textContent = `v${status.version}${status.versionName ? " " + status.versionName : ""}`; drawTabs(); await RENDER[tab](); }
function poll() {
  clearInterval(timer);
  timer = setInterval(async () => {
    try {
      status = await api("/api/status");
      if (tab === "today") { if (status.run.running && progressEl && progressEl.isConnected) progressEl.update(status.run); else await renderToday(); }
      if (!status.run.running) clearInterval(timer);
    } catch { /* try again on the next tick */ }
  }, 1500);
}
refresh().then(() => { if (status.run.running) poll(); });

// ---------- Share a job with a friend (opens YOUR Gmail or email app; Crawlboard sends nothing) ----------
async function openShare(j) {
  const dr = $("#drawer"); dr.hidden = false; dr.replaceChildren();
  const friends = await api("/api/friends");
  const sel = h("select", {}, h("option", { value: "" }, "Choose a friend…"), friends.map((f) => h("option", { value: f.id }, `${f.name} (${f.email})`)));
  const em = h("input", { type: "email", placeholder: "or type an email address" });
  const note = h("textarea", { rows: 3, maxlength: 600, placeholder: "Add a personal note (optional)" });
  const pre = h("pre", { class: "doc" }, "");
  const gmail = h("a", { class: "btn", target: "_blank", rel: "noopener noreferrer" }, "Open Gmail draft");
  const mail = h("a", { class: "btn ghost", target: "_blank", rel: "noopener noreferrer" }, "Open in my email app");
  const copy = h("button", { class: "btn ghost", type: "button" }, "Copy message");
  let last = null, t;
  const draw = async () => {
    try { last = await api(`/api/jobs/${encodeURIComponent(j.id)}/share-draft`, { method: "POST", body: { friendId: sel.value ? Number(sel.value) : undefined, email: em.value, note: note.value } }); } catch (e) { pre.textContent = e.message; return; }
    pre.textContent = `To: ${last.to || "(you choose in your email app)"}\nSubject: ${last.subject}\n\n${last.body}`;
    gmail.href = last.gmailUrl; mail.href = last.mailtoUrl;
  };
  const later = () => { clearTimeout(t); t = setTimeout(draw, 300); };
  sel.addEventListener("change", later); em.addEventListener("input", later); note.addEventListener("input", later);
  copy.addEventListener("click", () => last && copyText(last.body, copy));
  dr.append(h("div", { class: "row" }, h("h2", { class: "grow" }, "Share this job"), h("button", { class: "btn ghost sm", onclick: () => openJob(j.id) }, "Back")),
    h("div", { class: "mute" }, `${j.title} at ${j.employer}`),
    h("div", { class: "notice good", style: "margin:12px 0" }, h("b", {}, "What is shared: "), "only the job title, company, place and the posting link, plus your note. Your CV, score and “Can I apply?” verdict are never included. You press Send yourself. Tip: use your personal email, not your work account."),
    field("To", sel), field("", em), field("Your note", note), h("h3", {}, "Preview"), pre, h("div", { class: "row" }, gmail, mail, copy),
    h("div", { class: "small mute", style: "margin-top:8px" }, "No friends yet? Add them on the Friends page, or just type an email above."));
  await draw();
}

async function renderFriends() {
  const view = $("#view"); view.replaceChildren();
  const list = await api("/api/friends");
  const nm = h("input", { placeholder: "Friend's name" }), em = h("input", { type: "email", placeholder: "friend@example.com" });
  const add = async () => { try { await api("/api/friends", { method: "POST", body: { name: nm.value, email: em.value } }); renderFriends(); } catch (e) { alert(e.message); } };
  view.append(h("div", { class: "head" }, h("div", { class: "grow" }, h("h1", {}, "Friends"), h("div", { class: "mute" }, "People you share jobs with. Stored only on this PC."))));
  view.append(h("div", { class: "card" }, h("h2", {}, "Add a friend"), h("div", { class: "grid2" }, field("Name", nm), field("Email", em)),
    h("div", { class: "row", style: "margin-top:10px" }, h("button", { class: "btn", onclick: add }, "Add friend")),
    h("div", { class: "small mute", style: "margin-top:8px" }, "Their email is only used to fill the “To” box of your own Gmail or email draft. Crawlboard never sends anything and never contacts your friends.")));
  const c = h("div", { class: "card" }, h("h2", {}, `Your friends (${list.length})`));
  if (!list.length) c.append(h("div", { class: "mute" }, "Nobody yet. Open any job and press “Share with a friend” once you have added someone."));
  else c.append(h("table", {}, h("thead", {}, h("tr", {}, ["Name", "Email", ""].map((x) => h("th", {}, x)))), h("tbody", {}, list.map((f) => h("tr", {}, h("td", {}, f.name), h("td", {}, f.email), h("td", {}, h("button", { class: "btn ghost sm", onclick: async () => { if (confirm(`Remove ${f.name}?`)) { await api(`/api/friends/${f.id}`, { method: "DELETE" }); renderFriends(); } } }, "Remove")))))));
  view.append(c);
}
