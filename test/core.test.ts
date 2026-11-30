import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
process.env.DATA_DIR = mkdtempSync(join(tmpdir(), "fxt-"));
const { openDb } = await import("../src/db.js");
const { ensureDataDir } = await import("../src/config.js");
const { validateJob, ghostAndScamCheck, ageInDays } = await import("../src/pipeline/checks.js");
const { titleScore, locationScore } = await import("../src/pipeline/score.js");
const { parseCareersUrl } = await import("../src/sources/ats.js");
const { markApplied, dueReminders, completeReminder, parkStale } = await import("../src/reminders.js");
const { sponsorshipCheck } = await import("../src/sponsorship.js");
const { cleanupOldJobs } = await import("../src/pipeline/expire.js");
const { isPrivateAddress } = await import("../src/net.js");
const { gmailComposeUrl } = await import("../src/kit.js");
const { computeVerdict } = await import("../src/verdict.js");
const { cleanRegions } = await import("../src/regions.js");
const { DEFAULT_RULES } = await import("../src/types.js");

const DAY = 86_400_000;
const base = { postedAt: new Date(Date.now() - 3 * DAY).toISOString(), liveFromEmployer: true, url: "https://x.com/1", applyUrl: "https://x.com/1", description: "A real job description. ".repeat(40) };

describe("validation", () => {
  it("passes a fresh employer-hosted job", async () => expect((await validateJob(base, { maxAgeDays: 30 })).status).toBe("verified"));
  it("fails a job older than 30 days", async () => expect((await validateJob({ ...base, postedAt: new Date(Date.now() - 45 * DAY).toISOString() }, { maxAgeDays: 30 })).status).toBe("failed"));
  it("fails when the page says closed", async () => {
    const r = await validateJob({ ...base, liveFromEmployer: false }, { maxAgeDays: 30, fetcher: async () => ({ status: 200, body: "This job has expired", finalUrl: "https://x.com/1" }) as any });
    expect(r.status).toBe("failed");
  });
  it("age helper", () => expect(ageInDays(null)).toBeNull());
});
describe("ghost and scam", () => {
  it("flags scam wording", () => expect(ghostAndScamCheck({ ...base, title: "PM", employer: "X", location: "" , description: "Pay a fee to apply, wire transfer, WhatsApp only" }, { sameRoleSeenCount: 0, oldestSeenDays: null }).scam).toBe(true));
  it("flags long-reposted roles", () => expect(ghostAndScamCheck({ ...base, title: "PM", employer: "X", location: "" }, { sameRoleSeenCount: 6, oldestSeenDays: 120 }).risk).not.toBe("low"));
});
describe("title score", () => {
  const p = { targetTitles: ["project manager"], excludeTitles: ["director", "product"] };
  it("excludes director", () => expect(titleScore("Director of Projects", p).excluded).toBeTruthy());
  it("excludes product", () => expect(titleScore("Product Manager", p).excluded).toBeTruthy());
  it("scores a match high", () => expect(titleScore("Senior Project Manager", p).score).toBeGreaterThan(60));
});
describe("careers url parsing", () => {
  it("greenhouse", () => expect(parseCareersUrl("https://boards.greenhouse.io/stripe")).toEqual({ ats: "greenhouse", token: "stripe" }));
  it("lever", () => expect(parseCareersUrl("https://jobs.lever.co/spotify")?.ats).toBe("lever"));
  it("ashby", () => expect(parseCareersUrl("https://jobs.ashbyhq.com/notion")?.ats).toBe("ashby"));
  it("unknown", () => expect(parseCareersUrl("https://example.com/careers")).toBeNull());
});
describe("reminders", () => {
  const db = openDb(); ensureDataDir();
  db.prepare("INSERT INTO jobs (id, source, title, employer, url, status, found_at) VALUES ('j1','m','T','E','u','shortlisted',?)").run(new Date().toISOString());
  it("creates exactly two reminders, a week apart, nothing due today", () => {
    markApplied(db, "j1"); expect(dueReminders(db)).toHaveLength(0);
    expect((db.prepare("SELECT COUNT(*) c FROM reminders WHERE job_id='j1'").get() as any).c).toBe(2);
  });
  it("first due after 7 days", () => expect(dueReminders(db, Date.now() + 8 * DAY).map((r) => r.n)).toEqual([1]));
  it("then skipped after reminder 2 is ignored", () => {
    completeReminder(db, "j1", 1);
    expect(parkStale(db, Date.now() + 30 * DAY)).toBeGreaterThanOrEqual(1);
    expect((db.prepare("SELECT status FROM jobs WHERE id='j1'").get() as any).status).toBe("no_response");
  });
});
describe("sponsorship", () => {
  it("detects offered", () => expect(sponsorshipCheck("We provide visa sponsorship and relocation", null).signal).toBe("offered"));
  it("detects not offered", () => expect(sponsorshipCheck("Candidates must have the right to work. No sponsorship available.", null).signal).toBe("not_offered"));
});
describe("cleanup keeps applied jobs", () => {
  const db = openDb();
  const old = new Date(Date.now() - 90 * DAY).toISOString();
  db.prepare("INSERT INTO jobs (id, source, title, employer, url, status, found_at, posted_at) VALUES ('o1','m','T','E','u','new',?,?)").run(old, old);
  db.prepare("INSERT INTO jobs (id, source, title, employer, url, status, found_at, posted_at) VALUES ('o2','m','T','E','u','applied',?,?)").run(old, old);
  it("expires old, keeps applied", () => { cleanupOldJobs(db, 30); expect((db.prepare("SELECT status FROM jobs WHERE id='o2'").get() as any).status).toBe("applied"); });
});
describe("safety", () => {
  it("blocks private addresses", () => { expect(isPrivateAddress("127.0.0.1")).toBe(true); expect(isPrivateAddress("192.168.1.5")).toBe(true); expect(isPrivateAddress("8.8.8.8")).toBe(false); });
  it("gmail link is a compose draft only", () => expect(gmailComposeUrl("a@b.com", "Hi", "Body")).toContain("view=cm"));
});

describe("regions", () => {
  const prof = { locations: ["dubai"], remoteOk: true, regions: ["canada", "west_europe"] };
  const r = (location: string, remote = true) => locationScore({ location, country: "", remote }, prof);
  it("in scope for chosen regions, remote or not", () => { expect(r("Remote, Canada")).toBe(85); expect(r("Berlin, Germany", false)).toBe(85); expect(r("Remote - EMEA")).toBe(85); });
  it("USA is out of scope when not chosen", () => { expect(r("Remote - US")).toBe(15); expect(r("Chicago, US", false)).toBe(15); });
  it("worldwide and plain remote are kept", () => { expect(r("Anywhere")).toBe(80); expect(r("Remote")).toBe(70); });
  it("remote in a region nobody asked for is out", () => expect(r("Remote - India")).toBe(15));
  it("your own places score 100", () => expect(r("Dubai, UAE", false)).toBe(100));
  it("only two regions are kept", () => expect(cleanRegions(["canada", "usa", "gcc", "bogus"])).toEqual(["canada", "usa"]));
});
describe("title synonyms", () => {
  const p = { targetTitles: ["program manager"], excludeTitles: ["director"] };
  it("UK spelling matches", () => expect(titleScore("Senior Programme Manager", p).score).toBeGreaterThanOrEqual(95));
  it("delivery lead counts as a close family title", () => expect(titleScore("Delivery Lead", p).score).toBeGreaterThanOrEqual(72));
  it("unrelated stays low", () => expect(titleScore("Software Engineer", p).score).toBeLessThan(35));
});
describe("can I apply verdict", () => {
  const job = (o: Partial<Parameters<typeof computeVerdict>[0]> = {}) => ({ title: "Program Manager", location: "Toronto, Canada", country: "Canada", remote: false, description: "Lead delivery of programs.", salaryMin: null, salaryMax: null, currency: "", validation: "verified", ghost: "low", scam: false, sponsorship: { signal: "unknown" }, targetList: null, ...o });
  const rules = { ...DEFAULT_RULES, needsSponsorship: true };
  it("amber when sponsorship is not mentioned", () => expect(computeVerdict(job(), rules, null).level).toBe("amber"));
  it("green when sponsorship is offered", () => expect(computeVerdict(job({ sponsorship: { signal: "offered" } }), rules, null).level).toBe("green"));
  it("red when no sponsorship", () => expect(computeVerdict(job({ sponsorship: { signal: "not_offered" } }), rules, null).level).toBe("red"));
  it("green when you already can work there", () => expect(computeVerdict(job({ location: "Dubai, UAE", country: "UAE" }), { ...rules, rightToWorkIn: ["gcc"] }, null).level).toBe("green"));
  it("red for required language you do not speak", () => expect(computeVerdict(job({ sponsorship: { signal: "offered" }, description: "Fluent French is required." }), { ...rules, languages: ["french"] }, null).level).toBe("red"));
  it("amber when the language is only an asset", () => expect(computeVerdict(job({ sponsorship: { signal: "offered" }, description: "French is an asset." }), { ...rules, languages: ["french"] }, null).level).toBe("amber"));
  it("red for too many office days", () => expect(computeVerdict(job({ sponsorship: { signal: "offered" }, description: "Hybrid: 4 days a week in the office." }), { ...rules, office: "hybrid", maxOfficeDays: 3 }, null).level).toBe("red"));
  it("green for remote when you want remote", () => expect(computeVerdict(job({ remote: true, sponsorship: { signal: "offered" } }), { ...rules, office: "remote" }, null).level).toBe("green"));
  it("red for clearance", () => expect(computeVerdict(job({ sponsorship: { signal: "offered" }, description: "Requires active secret clearance." }), rules, null).level).toBe("red"));
  it("red for US-only remote when you need sponsorship", () => expect(computeVerdict(job({ remote: true, location: "Remote - US", sponsorship: { signal: "unknown" }, description: "You must reside in the United States." }), rules, null).level).toBe("red"));
  it("red for citizens only", () => expect(computeVerdict(job({ description: "Canadian citizens only." }), rules, null).level).toBe("red"));
  it("red when pay is far below your minimum", () => expect(computeVerdict(job({ sponsorship: { signal: "offered" }, salaryMax: 40000 }), rules, 100000).level).toBe("red"));
});

import { buildShare } from "../src/share.js";
describe("share draft", () => {
  const job = { title: "Programme Manager", employer: "Maple Cloud", location: "Halifax, Canada", url: "https://example.com/jobs/1" };
  it("contains only public facts and the note", () => {
    const d = buildShare(job, "Thought of you", "sam@example.com", "Sam Lee");
    expect(d.body).toContain("Programme Manager at Maple Cloud");
    expect(d.body).toContain("https://example.com/jobs/1");
    expect(d.body).toContain("Thought of you");
    expect(d.body).toContain("Hi Sam,");
    expect(d.gmailUrl).toContain("to=sam%40example.com");
    expect(d.gmailUrl.startsWith("https://mail.google.com/mail/")).toBe(true);
  });
  it("drops unsafe links and bad addresses", () => {
    const d = buildShare({ ...job, url: "javascript:alert(1)" }, "", "bad@@x", "");
    expect(d.body).not.toContain("javascript:");
    expect(d.to).toBe("");
  });
  it("cannot inject extra mail headers through the title", () => {
    const d = buildShare({ ...job, title: "A\r\nBcc: evil@example.com" }, "", "sam@example.com");
    expect(d.subject).not.toMatch(/[\r\n]/);
    expect(decodeURIComponent(d.mailtoUrl)).not.toMatch(/\r\nBcc/);
  });
});
