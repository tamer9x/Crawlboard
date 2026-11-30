import express, { type NextFunction, type Request, type Response } from "express";
import { join } from "node:path";
import { config } from "./config.js";
import { type Db, getJson, getSetting, setSetting } from "./db.js";
import { exportEventsCsv, exportJobsCsv, logEvent } from "./events.js";
import {
  type DocKind, getDoc, gmailComposeUrl, loadProfile, makeAnswers, makeContacts, makeCoverLetter, makeFollowup,
  makeInterviewPrep, makeTailoredCv,
} from "./kit.js";
import { type Generator, checkKey, currentModel, geminiKey, parseJsonLoose, resetModelChoice } from "./llm.js";
import { REGIONS, classifyLocation, cleanRegions } from "./regions.js";
import { EMAIL_RE, buildShare, cleanLine } from "./share.js";
import { computeVerdict, jobFromRow, recomputeVerdicts, saveVerdict } from "./verdict.js";
import { sponsorshipCheck } from "./sponsorship.js";
import { matchTarget } from "./targets.js";
import { fetchPage } from "./net.js";
import { cleanupOldJobs, countCleanup } from "./pipeline/expire.js";
import { type Deps, type RunState, idleState, runPipeline } from "./pipeline/run.js";
import { completeReminder, dueReminders, markApplied, parkStale } from "./reminders.js";
import { basicAuth, rateLimit, securityHeaders } from "./security.js";
import { type Ats, DEFAULT_RULES, EMPTY_PROFILE, getRules } from "./types.js";
import { parseCareersUrl, scanCompany } from "./sources/ats.js";
import { SEED_COMPANIES } from "./sources/seed-companies.js";

export interface AppContext {
  db: Db;
  deps: Deps;
  makeGen: () => Generator | null;
  testGapMs?: number;
  state: RunState;
  publicDir: string;
}

/** Starts a search run. Returns false if one is already running. */
export function startRun(ctx: AppContext): boolean {
  if (ctx.state.running) return false;
  Object.assign(ctx.state, idleState(), { running: true, stage: "scan", message: "Starting", startedAt: new Date().toISOString() });
  runPipeline(ctx.db, ctx.state, { ...ctx.deps, gen: ctx.makeGen() })
    .catch((e) => { ctx.state.error = e instanceof Error ? e.message : String(e); logEvent(ctx.db, "run_error", null, { error: ctx.state.error }); })
    .finally(() => { ctx.state.running = false; ctx.state.finishedAt = new Date().toISOString(); parkStale(ctx.db); });
  return true;
}

const asyncH = (fn: (req: Request, res: Response) => Promise<void> | void) => (req: Request, res: Response, next: NextFunction) => {
  Promise.resolve(fn(req, res)).catch(next);
};

function sanitizeRules(input: any, current: typeof DEFAULT_RULES) {
  if (!input || typeof input !== "object") return current;
  const days = Number(input.maxOfficeDays);
  return {
    languages: (Array.isArray(input.languages) ? input.languages : []).map((x: unknown) => String(x).toLowerCase().trim()).filter((x: string) => /^[a-z]{3,20}$/.test(x)).slice(0, 12),
    office: ["any", "hybrid", "remote"].includes(input.office) ? input.office : "any",
    maxOfficeDays: Number.isFinite(days) ? Math.min(5, Math.max(0, Math.round(days))) : current.maxOfficeDays,
    needsSponsorship: input.needsSponsorship !== false,
    rightToWorkIn: (Array.isArray(input.rightToWorkIn) ? input.rightToWorkIn : []).map(String).filter((r: string) => REGIONS.some((x) => x.id === r)).slice(0, 10),
    skipClearance: input.skipClearance !== false,
  };
}

const STATUSES = ["new", "shortlisted", "applied", "interview", "offer", "rejected", "no_response", "skipped", "expired", "other_region", "close_match"];

export function createApp(ctx: AppContext) {
  const { db } = ctx;
  const app = express();
  app.disable("x-powered-by");
  app.set("trust proxy", false);
  app.use(securityHeaders);
  if (config.user && config.password) app.use(basicAuth(config.user, config.password));
  app.use("/api", rateLimit({ windowMs: 60_000, max: 600 }));
  app.use(express.json({ limit: "1mb" }));
  app.use(express.static(ctx.publicDir, { maxAge: "5m" }));

  const jobRow = (id: string) => db.prepare("SELECT * FROM jobs WHERE id = ?").get(id) as Record<string, any> | undefined;

  // ---------- status / run
  app.get("/api/status", (_req, res) => {
    const due = dueReminders(db);
    res.json({
      run: ctx.state,
      counts: Object.fromEntries((db.prepare("SELECT status, COUNT(*) c FROM jobs GROUP BY status").all() as { status: string; c: number }[]).map((r) => [r.status, r.c])),
      verdicts: Object.fromEntries((db.prepare("SELECT verdict, COUNT(*) c FROM jobs WHERE status IN ('new','shortlisted') AND verdict IS NOT NULL GROUP BY verdict").all() as { verdict: string; c: number }[]).map((r) => [r.verdict, r.c])),
      regions: getJson<string[]>(db, "regions", []),
      reminders: due,
      version: config.version, hasKey: !!geminiKey(db),
      hasProfile: !!loadProfile(db).cvText.trim(),
      companies: (db.prepare("SELECT COUNT(*) c FROM companies WHERE active = 1").get() as { c: number }).c,
    });
  });

  app.post("/api/run", rateLimit({ windowMs: 60_000, max: 6 }), (_req, res) => {
    if (!startRun(ctx)) { res.status(409).json({ error: "A search is already running." }); return; }
    res.json({ ok: true });
  });
  app.get("/api/schedule", (_req, res) => res.json({ enabled: getSetting(db, "daily_enabled") === "1", time: getSetting(db, "daily_time") ?? "07:00", lastRunDay: getSetting(db, "daily_last") ?? "" }));
  app.put("/api/schedule", (req, res) => {
    const time = /^\d{2}:\d{2}$/.test(String(req.body?.time)) ? String(req.body.time) : "07:00";
    setSetting(db, "daily_enabled", req.body?.enabled ? "1" : "0");
    setSetting(db, "daily_time", time);
    res.json({ ok: true });
  });

  // ---------- profile & settings
  app.get("/api/profile", (_req, res) => res.json({ ...EMPTY_PROFILE, ...getJson(db, "profile", {}) }));
  app.put("/api/profile", (req, res) => {
    const b = req.body ?? {};
    const list = (v: unknown) => (Array.isArray(v) ? v.map((x) => String(x).trim()).filter(Boolean) : String(v ?? "").split(/[\n,]/).map((x) => x.trim()).filter(Boolean));
    const str = (v: unknown, max = 200) => String(v ?? "").slice(0, max);
    const profile = {
      name: str(b.name), email: str(b.email), phone: str(b.phone), linkedin: str(b.linkedin, 300), city: str(b.city),
      cvText: str(b.cvText, 60000), targetTitles: list(b.targetTitles), excludeTitles: list(b.excludeTitles), locations: b.locations === undefined ? ((getJson(db, "profile", {}) as { locations?: string[] }).locations ?? EMPTY_PROFILE.locations) : list(b.locations),
      remoteOk: b.remoteOk !== false, minSalary: Number.isFinite(Number(b.minSalary)) && Number(b.minSalary) > 0 ? Number(b.minSalary) : null,
      noticePeriod: str(b.noticePeriod), expectedSalary: str(b.expectedSalary), workAuthorization: str(b.workAuthorization), languages: str(b.languages),
      rules: sanitizeRules(b.rules, getRules({ rules: (getJson(db, "profile", {}) as { rules?: object }).rules })),
    };
    setSetting(db, "profile", JSON.stringify(profile));
    res.json({ ok: true, rechecked: recomputeVerdicts(db) });
  });
  app.post("/api/verdicts/recompute", (_req, res) => res.json({ rechecked: recomputeVerdicts(db) }));

  // ---------- search regions (max 2). Jobs outside them are saved but hidden.
  app.get("/api/regions", (_req, res) => res.json({ regions: REGIONS.map((r) => ({ id: r.id, label: r.label })), selected: getJson<string[]>(db, "regions", []) }));
  app.put("/api/regions", (req, res) => {
    const selected = cleanRegions(req.body?.selected);
    setSetting(db, "regions", JSON.stringify(selected));
    const prof = { ...EMPTY_PROFILE, ...getJson(db, "profile", {}) } as typeof EMPTY_PROFILE;
    const hiddenRows = db.prepare("SELECT id, location, country, remote FROM jobs WHERE status = 'other_region'").all() as { id: string; location: string; country: string; remote: number }[];
    let promoted = 0;
    db.transaction(() => {
      for (const r of hiddenRows) {
        if (classifyLocation({ location: r.location, country: r.country, remote: !!r.remote }, prof, selected).inScope) {
          db.prepare("UPDATE jobs SET status = 'new', validation_status = NULL WHERE id = ?").run(r.id); promoted += 1;
        }
      }
    })();
    logEvent(db, "regions_changed", null, { selected, promoted });
    res.json({ ok: true, selected, promoted });
  });
  app.get("/api/settings", (_req, res) => res.json({
    geminiKeySet: !!geminiKey(db), adzunaSet: !!(getSetting(db, "adzuna_app_id") ?? process.env.ADZUNA_APP_ID),
    model: currentModel(db), savedModel: (getSetting(db, "gemini_model") ?? "").trim(), maxAgeDays: config.maxAgeDays, aiTopN: config.aiTopN, feedsEnabled: getJson<boolean>(db, "feeds_enabled", true),
  }));
  app.put("/api/settings", (req, res) => {
    const b = req.body ?? {};
    if (typeof b.geminiKey === "string" && b.geminiKey.trim()) setSetting(db, "gemini_key", b.geminiKey.trim().slice(0, 200));
    if (typeof b.feedsEnabled === "boolean") setSetting(db, "feeds_enabled", JSON.stringify(b.feedsEnabled));
    if (typeof b.model === "string") {
      const m = b.model.trim();
      if (m && (/^AIza/.test(m) || m.length > 60 || /\s/.test(m) || !/^[A-Za-z0-9._-]+$/.test(m))) { res.status(400).json({ error: "The model box must hold a model name such as gemini-2.5-flash, or stay empty. If you pasted your API key there, paste it in the top box instead." }); return; }
      setSetting(db, "gemini_model", m);
    }
    if (typeof b.adzunaAppId === "string" && b.adzunaAppId.trim()) setSetting(db, "adzuna_app_id", b.adzunaAppId.trim().slice(0, 100));
    if (typeof b.adzunaAppKey === "string" && b.adzunaAppKey.trim()) setSetting(db, "adzuna_app_key", b.adzunaAppKey.trim().slice(0, 100));
    resetModelChoice();
    res.json({ ok: true });
  });

  // Asks Google what this saved key can use, so Settings can show and highlight the model.
  app.get("/api/gemini/models", rateLimit({ windowMs: 60_000, max: 10 }), asyncH(async (_req, res) => {
    const key = geminiKey(db);
    if (!key) { res.json({ ok: false, models: [], message: "No key saved yet.", inUse: currentModel(db) }); return; }
    res.json({ ...(await checkKey(key)), inUse: currentModel(db) });
  }));
  app.post("/api/gemini/test", rateLimit({ windowMs: 60_000, max: 6 }), asyncH(async (_req, res) => {
    const gen = ctx.makeGen();
    if (!gen) { res.json({ ok: false, message: "No Gemini key saved yet." }); return; }
    try { await gen("Reply with the single word OK.", {}); res.json({ ok: true, message: `Gemini works (model: ${currentModel(db)}).` }); }
    catch (e) { res.json({ ok: false, message: e instanceof Error ? e.message : "Gemini test failed" }); }
  }));

  // ---------- where to search
  const PLACE_COUNTRIES = ["Canada", "Australia", "UAE", "United Kingdom", "United States", "New Zealand", "Singapore"];
  app.get("/api/places", (_req, res) => res.json({ countries: PLACE_COUNTRIES, places: getJson(db, "search_places", []) }));
  app.put("/api/places", (req, res) => {
    const raw = Array.isArray(req.body?.places) ? req.body.places : [];
    const places = raw.slice(0, 20).map((p: any) => ({ country: String(p?.country ?? "").toLowerCase().trim().slice(0, 40), city: String(p?.city ?? "").trim().slice(0, 60) }))
      .filter((p: { country: string }) => PLACE_COUNTRIES.some((c) => c.toLowerCase() === p.country));
    setSetting(db, "search_places", JSON.stringify(places));
    const loc = new Set<string>();
    for (const p of places) {
      if (p.country === "uae") { loc.add("united arab emirates"); loc.add("uae"); loc.add("dubai"); } else loc.add(p.country);
      if (p.city) loc.add(p.city.toLowerCase());
    }
    const cur = { ...EMPTY_PROFILE, ...getJson(db, "profile", {}) } as Record<string, unknown>;
    setSetting(db, "profile", JSON.stringify({ ...cur, locations: [...loc] }));
    res.json({ ok: true, places });
  });

  // ---------- companies (Greenhouse / Lever / Ashby)
  app.get("/api/companies", (_req, res) => res.json(db.prepare("SELECT * FROM companies ORDER BY name").all()));
  app.post("/api/companies/seed", (_req, res) => {
    const ins = db.prepare("INSERT OR IGNORE INTO companies (name, ats, token, country) VALUES (?, ?, ?, ?)");
    let added = 0;
    const removed = new Set(getJson<string[]>(db, "removed_companies", []));
    for (const c of SEED_COMPANIES) if (!removed.has(`${c.ats}:${c.token}`)) added += ins.run(c.name, c.ats, c.token, c.country ?? "").changes;
    res.json({ added });
  });
  app.post("/api/companies", asyncH(async (req, res) => {
    const lines = String(req.body?.links ?? "").split(/\r?\n/).map((l: string) => l.trim()).filter(Boolean).slice(0, 200);
    const results: { line: string; ok: boolean; message: string }[] = [];
    const ins = db.prepare("INSERT OR IGNORE INTO companies (name, ats, token, country) VALUES (?, ?, ?, ?)");
    for (const line of lines) {
      const [linkPart, namePart] = line.split("|").map((s) => s.trim());
      const ref = parseCareersUrl(linkPart);
      if (!ref) { results.push({ line, ok: false, message: /indeed|linkedin|glassdoor|seek\.com|bayt|naukri|jobbank/i.test(line) ? "This is a job-board search page (Indeed, LinkedIn, Seek...). Crawlboard cannot read those. Use a company careers link (boards.greenhouse.io/..., jobs.lever.co/..., jobs.ashbyhq.com/...) or the Add a job tab." : "Not a Greenhouse, Lever or Ashby careers link" }); continue; }
      const name = namePart || ref.token.replace(/[-_]/g, " ").replace(/\b\w/g, (m) => m.toUpperCase());
      ins.run(name, ref.ats, ref.token, String(req.body?.country ?? ""));
      results.push({ line, ok: true, message: `Added ${name} (${ref.ats})` });
    }
    res.json({ results });
  }));
  app.post("/api/companies/:id/toggle", (req, res) => {
    db.prepare("UPDATE companies SET active = 1 - active WHERE id = ?").run(Number(req.params.id));
    res.json({ ok: true });
  });
  app.delete("/api/companies/:id", (req, res) => {
    const row = db.prepare("SELECT ats, token FROM companies WHERE id = ?").get(Number(req.params.id)) as { ats: string; token: string } | undefined;
    if (row) setSetting(db, "removed_companies", JSON.stringify([...new Set([...getJson<string[]>(db, "removed_companies", []), `${row.ats}:${row.token}`])]));
    db.prepare("DELETE FROM companies WHERE id = ?").run(Number(req.params.id));
    res.json({ ok: true });
  });
  app.post("/api/companies/test", rateLimit({ windowMs: 60_000, max: 4 }), asyncH(async (_req, res) => {
    const rows = db.prepare("SELECT * FROM companies").all() as { id: number; name: string; ats: Ats; token: string }[];
    let ok = 0;
    const by: Record<string, number> = {};
    for (const c of rows) {
      const r = await ctx.deps.scan({ name: c.name, ats: c.ats, token: c.token });
      db.prepare("UPDATE companies SET last_status = ?, last_checked = ? WHERE id = ?").run(r.status, new Date().toISOString(), c.id);
      by[r.status] = (by[r.status] ?? 0) + 1;
      if (r.status === "ok") ok += 1;
      await new Promise((resolve) => setTimeout(resolve, ctx.testGapMs ?? 400));
    }
    res.json({ tested: rows.length, ok, by });
  }));

  // ---------- jobs
  app.get("/api/jobs", (req, res) => {
    const status = String(req.query.status ?? "");
    const q = String(req.query.q ?? "").trim().slice(0, 80);
    const region = String(req.query.region ?? "");
    const verdict = String(req.query.verdict ?? "");
    const where: string[] = []; const args: (string | number)[] = [];
    if (status === "all") where.push("1=1");
    else if (STATUSES.includes(status)) { where.push("status = ?"); args.push(status); }
    else where.push("status NOT IN ('expired','skipped','other_region','close_match')");
    if (q) { where.push("(title LIKE ? OR employer LIKE ? OR location LIKE ?)"); args.push(`%${q}%`, `%${q}%`, `%${q}%`); }
    if (region && REGIONS.some((r) => r.id === region)) { where.push("(',' || COALESCE(region,'') || ',') LIKE ?"); args.push(`%,${region},%`); }
    if (["green", "amber", "red"].includes(verdict)) { where.push("verdict = ?"); args.push(verdict); }
    const rows = db.prepare(`SELECT id, status, title, employer, location, country, source, posted_at, found_at, final_score, prescore, validation_status, ghost_risk, scam_flag, target_list, sponsorship, breakdown, url, region, verdict, remote FROM jobs WHERE ${where.join(" AND ")} ORDER BY final_score DESC NULLS LAST, found_at DESC LIMIT 500`).all(...args);
    res.json(rows);
  });
  // Region, sponsorship and "Can I apply?" for a job you added by hand.
  const analyzeAdded = (id: string) => {
    const row = jobRow(id); if (!row) return;
    const prof = { ...EMPTY_PROFILE, ...getJson(db, "profile", {}) } as typeof EMPTY_PROFILE;
    const selected = getJson<string[]>(db, "regions", []);
    const loc = classifyLocation({ location: row.location, country: row.country, remote: !!row.remote }, prof, selected);
    const target = matchTarget(row.employer, row.location);
    const sp = sponsorshipCheck(row.description ?? "", target);
    db.prepare("UPDATE jobs SET region = ?, sponsorship = ?, target_list = ?, ghost_risk = 'low', ghost_reasons = '[]' WHERE id = ?").run(loc.regions.join(","), JSON.stringify(sp), target?.label ?? null, id);
    saveVerdict(db, id, computeVerdict(jobFromRow({ ...jobRow(id)! }), getRules(prof), prof.minSalary));
  };
  const addManual = (b: Record<string, unknown>) => {
    const title = String(b.title ?? "").trim(); const employer = String(b.employer ?? "").trim();
    if (!title || !employer) return null;
    const id = `manual:${Date.now().toString(36)}${Math.random().toString(36).slice(2, 5)}`;
    const posted = b.postedAt ? new Date(String(b.postedAt)).toISOString() : new Date().toISOString();
    const remote = b.remote === true || /\bremote\b/i.test(`${b.location ?? ""} ${title}`) ? 1 : 0;
    db.prepare(`INSERT INTO jobs (id, source, title, employer, location, country, remote, url, apply_url, description, posted_at, found_at, status, validation_status, validation_reasons)
                VALUES (?, 'manual', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'shortlisted', 'unverified', ?)`)
      .run(id, title.slice(0, 200), employer.slice(0, 200), String(b.location ?? "").slice(0, 200), String(b.country ?? "").slice(0, 50), remote, String(b.url ?? "").slice(0, 1000), String(b.url ?? "").slice(0, 1000), String(b.description ?? "").slice(0, 20000), posted, new Date().toISOString(), JSON.stringify(["Added by you manually, check it is still open"]));
    const by = cleanLine(b.sharedBy, 80), sharedNote = String(b.sharedNote ?? "").trim().slice(0, 600);
    if (by) db.prepare("UPDATE jobs SET shared_by = ?, shared_note = ? WHERE id = ?").run(by, sharedNote, id);
    logEvent(db, "manual_added", id, { title, employer, sharedBy: by || undefined });
    analyzeAdded(id);
    return id;
  };
  app.post("/api/jobs/manual", (req, res) => {
    const id = addManual(req.body ?? {});
    if (!id) { res.status(400).json({ error: "Title and company are required." }); return; }
    res.json({ id });
  });
  // Paste a link (or the job text): Crawlboard reads the page and extracts the job. Needs the Gemini key.
  app.post("/api/jobs/from-link", rateLimit({ windowMs: 60_000, max: 20 }), asyncH(async (req, res) => {
    const url = String(req.body?.url ?? "").trim();
    let text = String(req.body?.text ?? "").trim();
    if (!text && url) {
      const page = await fetchPage(url);
      if (!page || page.status !== 200) { res.status(422).json({ error: "Could not open that link (sites like LinkedIn and Indeed need a login). Paste the job text in the second box instead." }); return; }
      text = page.body.replace(/<script[\s\S]*?<\/script>|<style[\s\S]*?<\/style>/gi, " ").replace(/<[^>]+>/g, " ").replace(/&nbsp;/g, " ").replace(/&amp;/g, "&").replace(/\s+/g, " ").trim();
    }
    if (text.length < 200) { res.status(422).json({ error: "There is not enough text to read. Paste the full job description in the second box." }); return; }
    const gen = ctx.makeGen();
    if (!gen) { res.status(422).json({ error: "Add your Gemini key in Settings first, or use the form below." }); return; }
    const out = parseJsonLoose<{ title?: string; employer?: string; location?: string; remote?: boolean; description?: string }>(await gen(
      `Extract the job posting from this page text. Reply as JSON: {"title": string, "employer": string, "location": string, "remote": boolean, "description": string (the responsibilities and requirements, copied faithfully, max 5000 characters)}. Use "" when unknown; never invent facts.\n\nPAGE TEXT:\n${text.slice(0, 14000)}`, { json: true }));
    if (!out?.title || !out.employer) { res.status(422).json({ error: "Could not tell the job title and company from that text. Use the form below." }); return; }
    const id = addManual({ title: out.title, employer: out.employer, location: out.location ?? "", remote: !!out.remote, url, description: out.description ?? text.slice(0, 5000), sharedBy: req.body?.sharedBy, sharedNote: req.body?.sharedNote });
    res.json({ id });
  }));
  // ---- Friends and sharing: local list only; Crawlboard never sends anything, it opens your own Gmail/email app ----
  app.get("/api/friends", (_req, res) => res.json(db.prepare("SELECT id, name, email FROM friends ORDER BY name COLLATE NOCASE").all()));
  app.post("/api/friends", (req, res) => {
    const name = cleanLine(req.body?.name, 80), email = cleanLine(req.body?.email, 190).toLowerCase();
    if (!name) { res.status(400).json({ error: "Type your friend's name." }); return; }
    if (!EMAIL_RE.test(email)) { res.status(400).json({ error: "That email address does not look right. Example: sam@example.com" }); return; }
    try { db.prepare("INSERT INTO friends (name, email, created_at) VALUES (?, ?, ?)").run(name, email, new Date().toISOString()); }
    catch { res.status(409).json({ error: "That email is already in your Friends list." }); return; }
    res.json({ ok: true });
  });
  app.delete("/api/friends/:id", (req, res) => { db.prepare("DELETE FROM friends WHERE id = ?").run(Number(req.params.id)); res.json({ ok: true }); });
  app.post("/api/jobs/:id/share-draft", (req, res) => {
    const job = jobRow(req.params.id);
    if (!job) { res.status(404).json({ error: "Not found" }); return; }
    const friend = req.body?.friendId ? db.prepare("SELECT name, email FROM friends WHERE id = ?").get(Number(req.body.friendId)) as { name: string; email: string } | undefined : undefined;
    const to = friend?.email ?? cleanLine(req.body?.email, 190);
    const draft = buildShare({ title: job.title, employer: job.employer, location: job.location, url: job.url }, String(req.body?.note ?? ""), to, friend?.name ?? "");
    logEvent(db, "share_drafted", job.id, { to: draft.to ? "friend" : "none" }); // the address itself is not logged
    res.json(draft);
  });
  app.get("/api/jobs/:id", (req, res) => {
    const job = jobRow(req.params.id);
    if (!job) { res.status(404).json({ error: "Not found" }); return; }
    const docs = Object.fromEntries((db.prepare("SELECT kind, content FROM documents WHERE job_id = ?").all(req.params.id) as { kind: string; content: string }[]).map((d) => [d.kind, d.content]));
    res.json({ job, docs, reminders: db.prepare("SELECT * FROM reminders WHERE job_id = ? ORDER BY n").all(req.params.id) });
  });
  app.post("/api/jobs/:id/status", (req, res) => {
    const status = String(req.body?.status ?? "");
    if (!STATUSES.includes(status)) { res.status(400).json({ error: "Bad status" }); return; }
    if (status === "applied") markApplied(db, req.params.id);
    else { db.prepare("UPDATE jobs SET status = ? WHERE id = ?").run(status, req.params.id); logEvent(db, "status", req.params.id, { status }); }
    res.json({ ok: true });
  });

  // ---------- kit (AI documents). Each call is explicit: you click, it runs once.
  const kitRoute = (kind: DocKind) => asyncH(async (req, res) => {
    const job = jobRow(String(req.params.id));
    if (!job) { res.status(404).json({ error: "Not found" }); return; }
    const gen = ctx.makeGen();
    if (!gen) { res.status(400).json({ error: "Add your Gemini key in Settings first." }); return; }
    try {
      const j = job as never;
      if (kind === "cover_letter") res.json({ content: await makeCoverLetter(db, gen, j) });
      else if (kind === "tailored_cv") res.json({ content: await makeTailoredCv(db, gen, j) });
      else if (kind === "interview_prep") res.json({ content: await makeInterviewPrep(db, gen, j) });
      else if (kind === "contacts") res.json({ content: JSON.stringify(await makeContacts(db, gen, j)) });
      else if (kind === "answers") res.json({ content: JSON.stringify(await makeAnswers(db, gen, j)) });
      else res.status(400).json({ error: "Unknown document" });
    } catch (e) {
      res.status(400).json({ error: e instanceof Error ? e.message : "Could not create the document." });
    }
  });
  for (const k of ["cover_letter", "tailored_cv", "interview_prep", "contacts", "answers"] as const) {
    app.post(`/api/jobs/:id/kit/${k}`, rateLimit({ windowMs: 60_000, max: 20 }), kitRoute(k));
  }

  // Follow-up: creates the TEXT and a Gmail compose link. Nothing is ever sent by Crawlboard.
  app.post("/api/jobs/:id/followup/:n", rateLimit({ windowMs: 60_000, max: 20 }), asyncH(async (req, res) => {
    const job = jobRow(String(req.params.id));
    const n = Number(req.params.n) === 2 ? 2 : 1;
    const gen = ctx.makeGen();
    if (!job || !gen) { res.status(400).json({ error: job ? "Add your Gemini key in Settings first." : "Not found" }); return; }
    try {
      const existing = getDoc(db, job.id, n === 1 ? "followup_1" : "followup_2");
      const draft = existing ? (JSON.parse(existing) as { subject: string; body: string }) : await makeFollowup(db, gen, job as never, n);
      const to = String(req.body?.to ?? "").trim().slice(0, 200);
      res.json({ ...draft, gmailUrl: gmailComposeUrl(to, draft.subject, draft.body), note: "Draft only. Crawlboard never sends email. Open it in Gmail, review, and press Send yourself." });
    } catch (e) {
      res.status(400).json({ error: e instanceof Error ? e.message : "Could not create the draft." });
    }
  }));
  app.post("/api/jobs/:id/reminder/:n/done", (req, res) => { completeReminder(db, req.params.id, Number(req.params.n)); res.json({ ok: true }); });

  // Printable tailored CV (use the browser's Print > Save as PDF)
  app.get("/print/cv/:id", (req, res) => {
    const job = jobRow(req.params.id);
    const p = loadProfile(db);
    const raw = job ? getDoc(db, job.id, "tailored_cv") : null;
    if (!job || !raw) { res.status(404).send("Create the tailored CV first."); return; }
    const t = JSON.parse(raw) as { headline?: string; summary?: string; highlights?: string[]; keywords?: string[] };
    const esc = (s: unknown) => String(s ?? "").replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c] as string));
    res.type("html").send(`<!doctype html><meta charset="utf-8"><title>${esc(p.name)} - CV for ${esc(job.employer)}</title>
<style>body{font:14px/1.5 Calibri,Arial,sans-serif;max-width:780px;margin:30px auto;color:#111}h1{margin:0}h2{border-bottom:1px solid #999;margin-top:22px;font-size:15px;text-transform:uppercase}.sub{color:#444}pre{white-space:pre-wrap;font:inherit}@media print{button{display:none}}</style>
<button onclick="print()">Print / Save as PDF</button>
<h1>${esc(p.name)}</h1><div class="sub">${esc(p.email)} | ${esc(p.phone)} | ${esc(p.city)} | ${esc(p.linkedin)}</div>
<h2>${esc(t.headline)}</h2><p>${esc(t.summary)}</p>
<h2>Key highlights for this role</h2><ul>${(t.highlights ?? []).map((h) => `<li>${esc(h)}</li>`).join("")}</ul>
<h2>Keywords</h2><p>${esc((t.keywords ?? []).join(" | "))}</p>
<h2>Full CV</h2><pre>${esc(p.cvText)}</pre>`);
  });

  // ---------- maintenance + log
  app.get("/api/cleanup/preview", (_req, res) => res.json(countCleanup(db, config.maxAgeDays)));
  app.post("/api/cleanup", (_req, res) => res.json(cleanupOldJobs(db, config.maxAgeDays)));
  app.get("/api/export/jobs.csv", (_req, res) => { res.type("text/csv").attachment("crawlboard-jobs.csv").send(exportJobsCsv(db)); });
  app.get("/api/export/events.csv", (_req, res) => { res.type("text/csv").attachment("crawlboard-events.csv").send(exportEventsCsv(db)); });
  app.get("/api/events", (_req, res) => res.json(db.prepare("SELECT ts, type, job_id, detail FROM events ORDER BY id DESC LIMIT 200").all()));

  app.use("/api", (_req, res) => { res.status(404).json({ error: "Not found" }); });
  app.use((err: unknown, _req: Request, res: Response, _next: NextFunction) => {
    console.error(err);
    res.status(500).json({ error: "Something went wrong on the server." });
  });
  return app;
}

export const defaultPublicDir = () => join(process.cwd(), "public");
