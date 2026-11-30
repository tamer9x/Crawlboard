import { fetchJson } from "../net.js";
import type { Ats, RawJob } from "../types.js";

export interface CompanyRef {
  name: string;
  ats: Ats;
  token: string;
  country?: string;
}

/** Recognise a company careers link and return which job system and board name it uses. */
export function parseCareersUrl(input: string): { ats: Ats; token: string } | null {
  let u: URL;
  try {
    u = new URL(input.trim());
  } catch {
    return null;
  }
  const host = u.hostname.toLowerCase();
  const first = u.pathname.split("/").filter(Boolean)[0];
  if (/(^|\.)greenhouse\.io$/.test(host)) {
    if (host.startsWith("boards-api.")) {
      const m = u.pathname.match(/\/boards\/([^/]+)/);
      return m ? { ats: "greenhouse", token: m[1] } : null;
    }
    if (first) return { ats: "greenhouse", token: first };
  }
  if (host === "jobs.lever.co" || host === "jobs.eu.lever.co") {
    if (first) return { ats: "lever", token: first };
  }
  if (host === "api.lever.co") {
    const m = u.pathname.match(/\/postings\/([^/]+)/);
    if (m) return { ats: "lever", token: m[1] };
  }
  if (host === "jobs.ashbyhq.com") {
    if (first) return { ats: "ashby", token: first };
  }
  return null;
}

const stripHtml = (html: string): string =>
  html
    .replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&amp;/g, "&").replace(/&quot;/g, '"').replace(/&#39;/g, "'").replace(/&nbsp;/g, " ")
    .replace(/<br\s*\/?>|<\/p>|<\/li>|<\/h\d>/gi, "\n")
    .replace(/<[^>]+>/g, " ")
    .replace(/[ \t]+/g, " ")
    .replace(/\n\s*\n+/g, "\n")
    .trim();

export function guessCountry(location: string): string {
  const l = location.toLowerCase();
  if (/(canada|, on\b|ontario|toronto|vancouver|montreal|montréal|calgary|ottawa|british columbia|alberta|quebec|nova scotia|halifax|new brunswick|newfoundland|st\. john|winnipeg|manitoba|saskatchewan)/.test(l)) return "Canada";
  if (/(australia|sydney|melbourne|brisbane|perth|adelaide|canberra|\bnsw\b|\bvic\b|\bqld\b)/.test(l)) return "Australia";
  if (/(united arab emirates|\buae\b|dubai|abu dhabi|sharjah)/.test(l)) return "UAE";
  return "";
}

const isRemote = (s: string): boolean => /\bremote\b|work from home|anywhere/i.test(s);

interface GhJob { id: number; title: string; updated_at?: string; first_published?: string; absolute_url: string; location?: { name?: string }; content?: string }
interface LeverJob { id: string; text: string; createdAt?: number; hostedUrl: string; applyUrl?: string; descriptionPlain?: string; description?: string; workplaceType?: string; categories?: { location?: string; allLocations?: string[] } }
interface AshbyJob { id: string; title: string; location?: string; publishedAt?: string; isListed?: boolean; isRemote?: boolean; jobUrl: string; applyUrl?: string; descriptionPlain?: string; descriptionHtml?: string }

export function mapGreenhouse(co: CompanyRef, jobs: GhJob[]): RawJob[] {
  return jobs.map((j) => {
    const location = j.location?.name ?? "";
    return {
      source: `greenhouse:${co.token}`, extId: String(j.id), title: j.title, employer: co.name, location,
      country: guessCountry(location) || co.country || "", remote: isRemote(location), url: j.absolute_url, applyUrl: j.absolute_url,
      description: stripHtml(j.content ?? ""), postedAt: toIso(j.first_published ?? j.updated_at), liveFromEmployer: true,
    };
  });
}

export function mapLever(co: CompanyRef, jobs: LeverJob[]): RawJob[] {
  return jobs.map((j) => {
    const location = j.categories?.allLocations?.join("; ") || j.categories?.location || "";
    return {
      source: `lever:${co.token}`, extId: j.id, title: j.text, employer: co.name, location,
      country: guessCountry(location) || co.country || "", remote: j.workplaceType === "remote" || isRemote(location),
      url: j.hostedUrl, applyUrl: j.applyUrl ?? j.hostedUrl, description: j.descriptionPlain ?? stripHtml(j.description ?? ""),
      postedAt: j.createdAt ? new Date(j.createdAt).toISOString() : null, liveFromEmployer: true,
    };
  });
}

export function mapAshby(co: CompanyRef, jobs: AshbyJob[]): RawJob[] {
  return jobs
    .filter((j) => j.isListed !== false)
    .map((j) => {
      const location = j.location ?? "";
      return {
        source: `ashby:${co.token}`, extId: j.id, title: j.title, employer: co.name, location,
        country: guessCountry(location) || co.country || "", remote: j.isRemote === true || isRemote(location),
        url: j.jobUrl, applyUrl: j.applyUrl ?? j.jobUrl, description: j.descriptionPlain ?? stripHtml(j.descriptionHtml ?? ""),
        postedAt: toIso(j.publishedAt), liveFromEmployer: true,
      };
    });
}

function toIso(v: string | undefined | null): string | null {
  if (!v) return null;
  const t = Date.parse(v);
  return Number.isNaN(t) ? null : new Date(t).toISOString();
}

export type BoardStatus = "ok" | "not_found" | "busy" | "too_large" | "error";
export interface ScanResult { status: BoardStatus; jobs: RawJob[] | null; }

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

function classify<T>(r: { status: number; data: T | null }, ok: (d: T) => boolean): BoardStatus {
  if (r.status === 404) return "not_found";
  if (r.status === 200 && r.data && ok(r.data)) return "ok";
  if (r.status === 200) return "too_large"; // answered, but the body was cut off or not readable
  if (r.status === 0 || r.status === 429 || r.status >= 500) return "busy";
  return "error";
}

async function scanOnce(co: CompanyRef): Promise<ScanResult> {
  const t = encodeURIComponent(co.token);
  if (co.ats === "greenhouse") {
    let r = await fetchJson<{ jobs?: GhJob[] }>(`https://boards-api.greenhouse.io/v1/boards/${t}/jobs?content=true`);
    let st = classify(r, (d) => Array.isArray(d.jobs));
    if (st === "too_large") { // very large board: read the list without long descriptions
      r = await fetchJson<{ jobs?: GhJob[] }>(`https://boards-api.greenhouse.io/v1/boards/${t}/jobs`);
      st = classify(r, (d) => Array.isArray(d.jobs));
    }
    return { status: st, jobs: st === "ok" ? mapGreenhouse(co, r.data!.jobs!) : null };
  }
  if (co.ats === "lever") {
    const r = await fetchJson<LeverJob[]>(`https://api.lever.co/v0/postings/${t}?mode=json`);
    const st = classify(r, (d) => Array.isArray(d));
    return { status: st, jobs: st === "ok" ? mapLever(co, r.data!) : null };
  }
  const r = await fetchJson<{ jobs?: AshbyJob[] }>(`https://api.ashbyhq.com/posting-api/job-board/${t}?includeCompensation=true`);
  const st = classify(r, (d) => Array.isArray(d.jobs));
  return { status: st, jobs: st === "ok" ? mapAshby(co, r.data!.jobs!) : null };
}

/** Reads every open job from one company's own job board. Retries once when the site is busy. */
export async function scanCompany(co: CompanyRef): Promise<ScanResult> {
  let res = await scanOnce(co);
  if (res.status === "busy") { await sleep(1500); res = await scanOnce(co); }
  return res;
}
