import { fetchJson, fetchPage } from "../net.js";
import type { RawJob } from "../types.js";

const strip = (h: string) => h.replace(/<style[\s\S]*?<\/style>/gi, " ").replace(/<script[\s\S]*?<\/script>/gi, " ").replace(/<[^>]+>/g, " ").replace(/&nbsp;/g, " ").replace(/&amp;/g, "&").replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&#39;|&apos;/g, "'").replace(/&quot;/g, '"').replace(/\s+/g, " ").trim();
const iso = (v?: string | null) => { const t = v ? Date.parse(v) : NaN; return Number.isFinite(t) ? new Date(t).toISOString() : null; };

interface RemotiveJob { id: number; url: string; title: string; company_name: string; candidate_required_location?: string; salary?: string; publication_date?: string; description?: string }

export function mapRemotive(rows: RemotiveJob[]): RawJob[] {
  return rows.map((j) => ({
    source: "remotive", extId: String(j.id), title: j.title, employer: j.company_name || "Unknown employer",
    location: j.candidate_required_location || "Remote", country: "", remote: true, url: j.url, applyUrl: j.url,
    description: strip(j.description ?? "") + (j.salary ? ` Salary: ${j.salary}` : ""), postedAt: iso(j.publication_date), liveFromEmployer: false,
  }));
}

export async function fetchRemotive(searches: string[]): Promise<RawJob[]> {
  const out: RawJob[] = [];
  for (const q of searches.slice(0, 2)) {
    const r = await fetchJson<{ jobs?: RemotiveJob[] }>(`https://remotive.com/api/remote-jobs?search=${encodeURIComponent(q)}`);
    if (r.status === 200 && r.data?.jobs) out.push(...mapRemotive(r.data.jobs));
  }
  return out;
}

const tag = (block: string, name: string) => {
  const m = block.match(new RegExp(`<${name}[^>]*>([\\s\\S]*?)</${name}>`, "i"));
  return m ? m[1].replace(/^\s*<!\[CDATA\[/, "").replace(/\]\]>\s*$/, "").trim() : "";
};

/** Reads We Work Remotely's public RSS feed. */
export function parseWwr(xml: string): RawJob[] {
  const items = xml.match(/<item>[\s\S]*?<\/item>/gi) ?? [];
  return items.map((it) => {
    const full = strip(tag(it, "title"));
    const [company, ...rest] = full.split(":");
    const title = rest.length ? rest.join(":").trim() : full;
    const link = strip(tag(it, "link")) || strip(tag(it, "guid"));
    return {
      source: "wwr", extId: strip(tag(it, "guid")) || link, title, employer: rest.length ? company.trim() : "Unknown employer",
      location: strip(tag(it, "region")) || "Remote", country: "", remote: true, url: link, applyUrl: link,
      description: strip(tag(it, "description")), postedAt: iso(tag(it, "pubDate")), liveFromEmployer: false,
    } satisfies RawJob;
  }).filter((j) => j.title && j.url);
}

export async function fetchWwr(): Promise<RawJob[]> {
  const page = await fetchPage("https://weworkremotely.com/remote-jobs.rss", { accept: "application/rss+xml,application/xml,text/xml" });
  return page && page.status === 200 ? parseWwr(page.body) : [];
}
