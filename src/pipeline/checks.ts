import { fetchPage as defaultFetch, type PageResult } from "../net.js";
import type { RawJob } from "../types.js";

export type ValidationStatus = "verified" | "unverified" | "failed";
export type GhostRisk = "low" | "medium" | "high";

const AGGREGATORS = ["linkedin.com", "indeed.com", "glassdoor.com", "ziprecruiter.com", "monster.com", "bayt.com", "naukrigulf.com", "gulftalent.com", "jooble.org", "adzuna.com", "adzuna.ca", "adzuna.com.au", "talent.com", "simplyhired.com", "careerjet.com", "jobbank.gc.ca", "seek.com.au", "hiringcafe.com"];

const CLOSED_PHRASES = [
  "no longer accepting applications", "no longer available", "this job has expired", "job has expired", "position has been filled",
  "this position is closed", "posting has been closed", "job posting is no longer", "this job is closed", "applications are closed",
  "vacancy has closed", "this role has been filled", "no longer open", "page not found", "job not found",
];

const SCAM_PHRASES = [
  "wire transfer", "western union", "pay a fee to apply", "registration fee", "send your bank details", "whatsapp only",
  "telegram only", "buy gift cards", "cashier's cheque", "no interview needed", "no experience needed",
];

const GHOST_PHRASES = [
  "talent pool", "talent community", "future opportunities", "future openings", "evergreen", "pipeline of candidates",
  "we are always looking", "general application", "expression of interest", "multiple locations",
];

const FREE_MAIL = /@(gmail|yahoo|hotmail|outlook|proton|aol)\./i;

export const hostOf = (url: string): string | null => {
  try { return new URL(url).hostname.toLowerCase().replace(/^www\./, ""); } catch { return null; }
};

export function isAggregator(url: string): boolean {
  const h = hostOf(url);
  return !!h && AGGREGATORS.some((a) => h === a || h.endsWith(`.${a}`));
}

export function ageInDays(postedAt: string | null, now = Date.now()): number | null {
  if (!postedAt) return null;
  const t = Date.parse(postedAt);
  return Number.isNaN(t) ? null : Math.floor((now - t) / 86_400_000);
}

export interface ValidationResult { status: ValidationStatus; reasons: string[] }

export async function validateJob(
  job: Pick<RawJob, "postedAt" | "liveFromEmployer" | "url" | "applyUrl" | "description">,
  opts: { maxAgeDays: number; now?: number; fetcher?: (u: string) => Promise<PageResult | null> },
): Promise<ValidationResult> {
  const now = opts.now ?? Date.now();
  const fetcher = opts.fetcher ?? defaultFetch;
  const reasons: string[] = [];
  let failed = false;
  let verified = true;

  const age = ageInDays(job.postedAt, now);
  if (age === null) { verified = false; reasons.push("Posting date unknown, could not confirm it is under 30 days old"); }
  else if (age > opts.maxAgeDays) { failed = true; reasons.push(`Posted ${age} days ago (limit ${opts.maxAgeDays})`); }
  else reasons.push(`Posted ${Math.max(age, 0)} day(s) ago`);

  if (!failed) {
    if (job.liveFromEmployer) {
      reasons.push("Read live from the employer's own job system");
    } else {
      const link = job.applyUrl || job.url;
      const page = await fetcher(link);
      if (!page) { verified = false; reasons.push("Job page could not be reached, check it yourself"); }
      else if (page.status === 404 || page.status === 410) { failed = true; reasons.push(`Job page is gone (HTTP ${page.status})`); }
      else if (page.status >= 400) { verified = false; reasons.push(`Site blocked the check (HTTP ${page.status}), open it yourself`); }
      else {
        const text = page.body.replace(/<script[\s\S]*?<\/script>/gi, " ").replace(/<style[\s\S]*?<\/style>/gi, " ").replace(/<[^>]+>/g, " ").replace(/\s+/g, " ").toLowerCase();
        const closed = CLOSED_PHRASES.find((p) => text.includes(p));
        if (closed) { failed = true; reasons.push(`Page says closed: "${closed}"`); }
        else if (/"validThrough"\s*:\s*"([^"]+)"/.test(page.body)) {
          const vt = Date.parse(page.body.match(/"validThrough"\s*:\s*"([^"]+)"/)![1]);
          if (!Number.isNaN(vt) && vt < now) { failed = true; reasons.push("Page lists an expired closing date"); }
          else reasons.push("Job page is live");
        } else reasons.push(isAggregator(page.finalUrl) ? "Live on a job board (not confirmed on the employer's own site)" : "Job page is live");
        if (isAggregator(page.finalUrl)) verified = false;
      }
    }
  }
  return { status: failed ? "failed" : verified ? "verified" : "unverified", reasons };
}

export interface GhostResult { risk: GhostRisk; reasons: string[]; scam: boolean; scamReasons: string[] }

/** Cheap, text-only ghost-job and scam signals. Looks at the job itself and how often the same role was seen before. */
export function ghostAndScamCheck(
  job: Pick<RawJob, "title" | "employer" | "description" | "location" | "postedAt" | "applyUrl">,
  ctx: { sameRoleSeenCount: number; oldestSeenDays: number | null; now?: number },
): GhostResult {
  const reasons: string[] = [];
  const desc = job.description.toLowerCase();
  let points = 0;

  const phrase = GHOST_PHRASES.find((p) => desc.includes(p) || job.title.toLowerCase().includes(p));
  if (phrase) { points += 2; reasons.push(`Wording typical of a talent-pool listing: "${phrase}"`); }
  if (job.description.trim().length < 300) { points += 1; reasons.push("Very short description"); }
  if (ctx.sameRoleSeenCount >= 3) { points += 2; reasons.push(`Same role by this employer already seen ${ctx.sameRoleSeenCount} times`); }
  if (ctx.oldestSeenDays !== null && ctx.oldestSeenDays > 45) { points += 2; reasons.push(`Same role first seen ${ctx.oldestSeenDays} days ago (reposted?)`); }
  if ((job.location.match(/;/g) ?? []).length >= 4) { points += 1; reasons.push("Listed in many locations at once"); }
  const age = ageInDays(job.postedAt, ctx.now);
  if (age !== null && age > 60) { points += 1; reasons.push(`Posting date is ${age} days old`); }

  const scamReasons: string[] = [];
  const scam = SCAM_PHRASES.find((p) => desc.includes(p));
  if (scam) scamReasons.push(`Scam wording: "${scam}"`);
  if (FREE_MAIL.test(job.description) && /\b(send|email|apply)\b.{0,40}@(gmail|yahoo|hotmail)/i.test(job.description)) scamReasons.push("Asks you to apply through a free personal email address");
  if (/(\$|usd|aed|cad|aud)\s?\d{3},?\d{3}.{0,20}(per|a)\s?(month|week)/i.test(job.description)) scamReasons.push("Unrealistic pay claim");

  return { risk: points >= 4 ? "high" : points >= 2 ? "medium" : "low", reasons, scam: scamReasons.length > 0, scamReasons };
}
