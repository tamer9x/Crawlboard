import { config } from "../config.js";
import { type Db, getJson, getSetting } from "../db.js";
import { logEvent } from "../events.js";
import { type Generator, LlmError } from "../llm.js";
import { adzunaCountries, isAdzunaCountry, searchAdzuna } from "../sources/adzuna.js";
import { type CompanyRef, type ScanResult, scanCompany } from "../sources/ats.js";
import { fetchRemotive, fetchWwr } from "../sources/feeds.js";
import { classifyLocation } from "../regions.js";
import { computeVerdict, jobFromRow, saveVerdict } from "../verdict.js";
import { sponsorshipCheck } from "../sponsorship.js";
import { matchTarget } from "../targets.js";
import { EMPTY_PROFILE, type Profile, type RawJob, getRules } from "../types.js";
import { type GhostRisk, ghostAndScamCheck, validateJob } from "./checks.js";
import { expireOldJobs } from "./expire.js";
import { aiSkillsFit, employerScore, finalScore, locationScore, prescore, salaryScore, titleScore } from "./score.js";

export const STAGES = ["scan", "import", "validate", "checks", "prescore", "ai", "done"] as const;
export type Stage = (typeof STAGES)[number];

export interface RunState {
  running: boolean;
  stage: Stage | "idle";
  message: string;
  startedAt: string | null;
  finishedAt: string | null;
  error: string | null;
  counts: Record<string, number>;
  needsYou: string | null; // plain-words action when the run needs the user
}

export const idleState = (): RunState => ({
  running: false, stage: "idle", message: "Idle", startedAt: null, finishedAt: null, error: null, counts: {}, needsYou: null,
});

export interface Deps {
  scan: (c: CompanyRef) => Promise<ScanResult>;
  feeds?: (titles: string[]) => Promise<{ name: string; jobs: RawJob[] }[]>;
  adzuna: typeof searchAdzuna;
  gen: Generator | null;
  now: () => number;
  aiGapMs: number;
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
const dedupeKey = (j: { employer: string; title: string; country: string }) =>
  `${j.employer}|${j.title}|${j.country}`.toLowerCase().replace(/[^a-z0-9|]/g, "");

export async function runPipeline(db: Db, state: RunState, deps: Deps): Promise<void> {
  const profile = { ...EMPTY_PROFILE, ...getJson<Partial<Profile>>(db, "profile", {}) };
  const set = (stage: Stage, message: string) => { state.stage = stage; state.message = message; };
  const bump = (k: string, n = 1) => { state.counts[k] = (state.counts[k] ?? 0) + n; };
  const runId = Number(db.prepare("INSERT INTO runs (started, status) VALUES (?, 'running')").run(new Date(deps.now()).toISOString()).lastInsertRowid);
  logEvent(db, "run_started", null, { runId });

  // ---- 1. scan sources
  set("scan", "Reading company job boards and job APIs");
  const raw: RawJob[] = [];
  const companies = db.prepare("SELECT * FROM companies WHERE active = 1").all() as { id: number; name: string; ats: CompanyRef["ats"]; token: string; country: string }[];
  let idx = 0;
  const worker = async () => {
    while (idx < companies.length) {
      const co = companies[idx++];
      const res = await deps.scan({ name: co.name, ats: co.ats, token: co.token, country: co.country });
      db.prepare("UPDATE companies SET last_status = ?, last_checked = ? WHERE id = ?").run(res.status, new Date(deps.now()).toISOString(), co.id);
      if (res.jobs) { raw.push(...res.jobs); bump("companies_ok"); } else bump(res.status === "not_found" ? "companies_missing" : "companies_failed");
      set("scan", `Read ${state.counts.companies_ok ?? 0} company boards (${raw.length} jobs so far)`);
    }
  };
  await Promise.all([worker(), worker()]);

  const appId = (getSetting(db, "adzuna_app_id") ?? process.env.ADZUNA_APP_ID ?? "").trim();
  const appKey = (getSetting(db, "adzuna_app_key") ?? process.env.ADZUNA_APP_KEY ?? "").trim();
  const places = getJson<{ country: string; city: string }[]>(db, "search_places", []);
  const targets = places.length
    ? places.filter((p) => isAdzunaCountry(p.country))
    : adzunaCountries().map((country) => ({ country, city: "" }));
  if (appId && appKey) {
    for (const { country, city } of targets) {
      for (const title of profile.targetTitles.slice(0, 6)) {
        const rows = await deps.adzuna({ appId, appKey, country, where: city || undefined, what: title, maxDays: config.maxAgeDays });
        raw.push(...rows);
        bump("adzuna_jobs", rows.length);
        set("scan", `Searching ${city ? `${city}, ` : ""}${country}: ${title} (${raw.length} jobs so far)`);
      }
    }
  } else {
    state.counts.adzuna_skipped = 1;
  }
  // remote job feeds (Remotive, We Work Remotely): at most once every 3 hours so we stay polite to them
  if (getJson<boolean>(db, "feeds_enabled", true) && deps.feeds) {
    const last = Number(getSetting(db, "feeds_last") ?? 0);
    if (deps.now() - last > 3 * 3_600_000) {
      set("scan", "Reading remote job feeds");
      try {
        for (const f of await deps.feeds(profile.targetTitles)) { raw.push(...f.jobs); bump(`feed_${f.name}`, f.jobs.length); }
        db.prepare("INSERT INTO settings (k, v) VALUES ('feeds_last', ?) ON CONFLICT(k) DO UPDATE SET v = excluded.v").run(String(deps.now()));
      } catch { bump("feeds_failed"); }
    } else bump("feeds_skipped_recent");
  }
  logEvent(db, "scan_done", null, { raw: raw.length, ...state.counts });

  // ---- 2. import (relevance filter, region scope, dedupe). Out-of-scope jobs are saved but hidden.
  set("import", `Filtering ${raw.length} jobs for your titles and places`);
  const selected = getJson<string[]>(db, "regions", []);
  const rules = getRules(profile);
  const known = new Set((db.prepare("SELECT employer, title, country FROM jobs").all() as { employer: string; title: string; country: string }[]).map(dedupeKey));
  const fresh: { j: RawJob; region: string }[] = [];
  const hidden: { j: RawJob; status: string; region: string }[] = [];
  for (const j of raw) {
    if (db.prepare("SELECT 1 FROM jobs WHERE id = ?").get(`${j.source}:${j.extId}`)) { bump("already_known"); continue; }
    const t = titleScore(j.title, profile);
    if (t.excluded) { bump("dropped_excluded_title"); continue; }
    if (t.score < 35) { bump("dropped_title_mismatch"); continue; }
    const key = dedupeKey(j);
    if (known.has(key)) { bump("duplicates"); continue; }
    known.add(key);
    const loc = classifyLocation(j, profile, selected);
    const region = loc.regions.join(",");
    if (!loc.inScope) { if (hidden.length < 3000) hidden.push({ j, status: "other_region", region }); bump("hidden_other_region"); continue; }
    if (t.score < 50) { if (hidden.length < 3000) hidden.push({ j, status: "close_match", region }); bump("hidden_close_match"); continue; }
    fresh.push({ j, region });
  }
  const insert = db.prepare(
    `INSERT OR IGNORE INTO jobs (id, source, title, employer, location, country, remote, url, apply_url, description, salary_min, salary_max, currency, posted_at, found_at, status, region)
     VALUES (@id, @source, @title, @employer, @location, @country, @remote, @url, @apply_url, @description, @salary_min, @salary_max, @currency, @posted_at, @found_at, @status, @region)`,
  );
  const foundAt = new Date(deps.now()).toISOString();
  db.transaction(() => {
    for (const { j, status, region } of [...fresh.map((f) => ({ ...f, status: "new" })), ...hidden]) {
      insert.run({
        id: `${j.source}:${j.extId}`, source: j.source, title: j.title, employer: j.employer, location: j.location, country: j.country,
        remote: j.remote ? 1 : 0, url: j.url, apply_url: j.applyUrl, description: j.description.slice(0, 20000),
        salary_min: j.salaryMin ?? null, salary_max: j.salaryMax ?? null, currency: j.currency ?? "", posted_at: j.postedAt, found_at: foundAt, status, region,
      });
    }
  })();
  // jobs promoted back into scope (you changed regions) are processed too
  const pending = (db.prepare("SELECT id FROM jobs WHERE status = 'new' AND validation_status IS NULL").all() as { id: string }[]).map((r) => r.id);
  const freshIds = fresh.map((f) => `${f.j.source}:${f.j.extId}`);
  state.counts.new_jobs = fresh.length;
  state.counts.hidden_saved = hidden.length;
  logEvent(db, "import_done", null, { imported: fresh.length, hidden: hidden.length });

  // ---- 3. validate: age and still open
  set("validate", `Checking ${freshIds.length + pending.length} new jobs are recent and still open`);
  let checked = 0;
  const live = new Map(fresh.map((f) => [`${f.j.source}:${f.j.extId}`, f.j.liveFromEmployer]));
  const newIds = [...new Set([...freshIds, ...pending])];
  let vi = 0;
  const validator = async () => {
    while (vi < newIds.length) {
      const id = newIds[vi++];
      const row = db.prepare("SELECT * FROM jobs WHERE id = ?").get(id) as Record<string, string | null>;
      const res = await validateJob(
        { postedAt: row.posted_at, liveFromEmployer: live.get(id) ?? false, url: row.url ?? "", applyUrl: row.apply_url ?? "", description: row.description ?? "" },
        { maxAgeDays: config.maxAgeDays, now: deps.now() },
      );
      db.prepare("UPDATE jobs SET validation_status = ?, validation_reasons = ?, status = CASE WHEN ? = 'failed' THEN 'expired' ELSE status END WHERE id = ?")
        .run(res.status, JSON.stringify(res.reasons), res.status, id);
      bump(`validation_${res.status}`);
      checked += 1;
      set("validate", `Checked ${checked}/${newIds.length} jobs`);
    }
  };
  await Promise.all([validator(), validator(), validator(), validator(), validator()]);

  // ---- 4. ghost / scam / sponsorship / designated employer
  set("checks", "Ghost-job, scam and visa-sponsorship checks");
  const openRows = db.prepare("SELECT * FROM jobs WHERE id IN (SELECT value FROM json_each(?)) AND status = 'new'").all(JSON.stringify(newIds)) as Record<string, any>[];
  for (const row of openRows) {
    const seen = db.prepare("SELECT COUNT(*) c, MIN(found_at) first FROM jobs WHERE employer = ? AND title = ? AND id != ?").get(row.employer, row.title, row.id) as { c: number; first: string | null };
    const oldest = seen.first ? Math.floor((deps.now() - Date.parse(seen.first)) / 86_400_000) : null;
    const g = ghostAndScamCheck(row as never, { sameRoleSeenCount: seen.c, oldestSeenDays: oldest, now: deps.now() });
    const target = matchTarget(row.employer, row.location);
    const sp = sponsorshipCheck(row.description, target);
    db.prepare("UPDATE jobs SET ghost_risk = ?, ghost_reasons = ?, scam_flag = ?, sponsorship = ?, target_list = ?, status = CASE WHEN ? = 1 THEN 'skipped' ELSE status END WHERE id = ?")
      .run(g.risk, JSON.stringify([...g.reasons, ...g.scamReasons]), g.scam ? 1 : 0, JSON.stringify(sp), target?.label ?? null, g.scam ? 1 : 0, row.id);
    const verdictRow = { ...row, ghost_risk: g.risk, scam_flag: g.scam ? 1 : 0, sponsorship: JSON.stringify(sp), target_list: target?.label ?? null };
    const v = computeVerdict(jobFromRow(verdictRow), rules, profile.minSalary);
    saveVerdict(db, row.id, v);
    bump(`verdict_${v.level}`);
    if (g.scam) bump("scam_flagged");
    if (g.risk === "high") bump("ghost_high");
  }

  // ---- 5. cheap pre-score
  set("prescore", "Scoring title, location, employer and salary");
  const candidates = db.prepare("SELECT * FROM jobs WHERE id IN (SELECT value FROM json_each(?)) AND status = 'new'").all(JSON.stringify(newIds)) as Record<string, any>[];
  for (const row of candidates) {
    const b = {
      title: titleScore(row.title, profile).score,
      location: locationScore({ location: row.location, country: row.country, remote: !!row.remote }, { ...profile, regions: selected }),
      employer: employerScore({ target: !!row.target_list, ghost: (row.ghost_risk ?? "low") as GhostRisk, scam: !!row.scam_flag }),
      salary: salaryScore({ salaryMin: row.salary_min, salaryMax: row.salary_max }, profile),
    };
    const pre = prescore(b);
    db.prepare("UPDATE jobs SET prescore = ?, breakdown = ?, final_score = ? WHERE id = ?").run(pre, JSON.stringify({ ...b, skills: null }), pre, row.id);
  }

  // ---- 6. AI on the best N only
  const topN = config.aiTopN;
  const queue = db.prepare(
    "SELECT * FROM jobs WHERE status = 'new' AND breakdown IS NOT NULL AND json_extract(breakdown,'$.skills') IS NULL AND ghost_risk != 'high' AND scam_flag = 0 AND COALESCE(verdict,'amber') != 'red' ORDER BY prescore DESC LIMIT ?",
  ).all(topN) as Record<string, any>[];
  set("ai", `AI is reading the best ${queue.length} jobs against your CV`);
  if (!deps.gen) state.needsYou = "No Gemini key set. Jobs are ranked by the quick checks only. Add a key in Settings.";
  else if (!profile.cvText.trim()) state.needsYou = "Paste your CV in Profile so the AI can match skills.";
  else {
    let done = 0;
    for (const row of queue) {
      try {
        const fit = await aiSkillsFit(deps.gen, profile, row as never);
        const b = { ...(JSON.parse(row.breakdown) as Record<string, number | null>), skills: fit.skills } as never;
        const final = finalScore(b);
        db.prepare("UPDATE jobs SET breakdown = ?, ai_reason = ?, final_score = ?, status = CASE WHEN ? >= 70 AND validation_status != 'failed' AND COALESCE(verdict,'amber') != 'red' THEN 'shortlisted' ELSE status END WHERE id = ?")
          .run(JSON.stringify(b), `${fit.reason}${fit.gaps.length ? ` Gaps: ${fit.gaps.join("; ")}.` : ""}`, final, final, row.id);
        done += 1;
        bump("ai_scored");
        set("ai", `AI scored ${done}/${queue.length}`);
        if (deps.aiGapMs) await sleep(deps.aiGapMs);
      } catch (e) {
        if (e instanceof LlmError) { state.needsYou = `AI stopped: ${e.message} The rest keep their quick-check score.`; break; }
        bump("ai_failed");
      }
    }
  }

  expireOldJobs(db, config.maxAgeDays, deps.now());
  set("done", "Finished");
  const finished = new Date(deps.now()).toISOString();
  db.prepare("UPDATE runs SET finished = ?, status = 'done', stats = ? WHERE id = ?").run(finished, JSON.stringify(state.counts), runId);
  logEvent(db, "run_finished", null, { runId, ...state.counts });
}
