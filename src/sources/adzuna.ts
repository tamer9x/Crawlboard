import { fetchJson } from "../net.js";
import type { RawJob } from "../types.js";

interface AdzunaResult {
  id: string | number;
  title: string;
  description?: string;
  created?: string;
  redirect_url: string;
  company?: { display_name?: string };
  location?: { display_name?: string };
  salary_min?: number;
  salary_max?: number;
}

const COUNTRY: Record<string, { code: string; name: string; currency: string }> = {
  canada: { code: "ca", name: "Canada", currency: "CAD" },
  australia: { code: "au", name: "Australia", currency: "AUD" },
  "united kingdom": { code: "gb", name: "United Kingdom", currency: "GBP" },
  "united states": { code: "us", name: "United States", currency: "USD" },
  "new zealand": { code: "nz", name: "New Zealand", currency: "NZD" },
  singapore: { code: "sg", name: "Singapore", currency: "SGD" },
};

export function adzunaCountries(): string[] {
  return ["canada", "australia"];
}

export const isAdzunaCountry = (c: string) => c in COUNTRY;

export function mapAdzuna(country: string, rows: AdzunaResult[]): RawJob[] {
  const c = COUNTRY[country];
  return rows.map((r) => {
    const location = r.location?.display_name ?? "";
    return {
      source: `adzuna:${c.code}`, extId: String(r.id), title: r.title.replace(/<[^>]+>/g, ""),
      employer: r.company?.display_name ?? "Unknown employer", location, country: c.name,
      remote: /remote/i.test(`${r.title} ${location} ${r.description ?? ""}`), url: r.redirect_url, applyUrl: r.redirect_url,
      description: (r.description ?? "").replace(/<[^>]+>/g, ""), salaryMin: r.salary_min ?? null, salaryMax: r.salary_max ?? null,
      currency: c.currency, postedAt: r.created ? new Date(r.created).toISOString() : null, liveFromEmployer: false,
    };
  });
}

/** Searches Adzuna's official job API (free key). Only jobs up to maxDays old are requested. */
export async function searchAdzuna(opts: {
  appId: string; appKey: string; country: string; what: string; where?: string; maxDays: number; page?: number;
}): Promise<RawJob[]> {
  const c = COUNTRY[opts.country];
  if (!c) return [];
  const qs = new URLSearchParams({
    app_id: opts.appId, app_key: opts.appKey, results_per_page: "50", what: opts.what,
    max_days_old: String(opts.maxDays), sort_by: "date", "content-type": "application/json",
  });
  if (opts.where) qs.set("where", opts.where);
  const r = await fetchJson<{ results?: AdzunaResult[] }>(`https://api.adzuna.com/v1/api/jobs/${c.code}/search/${opts.page ?? 1}?${qs}`);
  return r.status === 200 && r.data?.results ? mapAdzuna(opts.country, r.data.results) : [];
}
