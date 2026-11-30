import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
process.env.DATA_DIR = mkdtempSync(join(tmpdir(), "fx-"));
process.env.CRAWLBOARD_USER = ""; process.env.CRAWLBOARD_PASSWORD = "";
const { ensureDataDir } = await import("../src/config.js");
const { openDb } = await import("../src/db.js");
const { createApp, defaultPublicDir } = await import("../src/app.js");
const { idleState } = await import("../src/pipeline/run.js");
ensureDataDir();
const db = openDb();
const day = (n: number) => new Date(Date.now() - n * 864e5).toISOString();
const mk = (i: number, title: string, age: number, extra = {}) => ({ source: "greenhouse:acme", extId: String(i), title, employer: "Acme Corp", location: "Toronto, Canada", country: "Canada", remote: true, url: `https://example.com/j/${i}`, applyUrl: `https://example.com/j/${i}`, description: `We offer visa sponsorship. ${title} role. Skills in stakeholder management and delivery.`, postedAt: day(age), liveFromEmployer: true, ...extra });
const deps: any = {
  scan: async () => ({ status: "ok", jobs: [
    mk(1, "Senior Project Manager", 3, { description: "We offer visa sponsorship and relocation. Lead delivery of enterprise programs across stakeholders. ".repeat(6) }),
    mk(2, "Programme Manager", 4, { location: "Remote - US", country: "", description: "You must reside in the United States. Lead programs. ".repeat(8) }),
    mk(3, "Delivery Manager", 2, { location: "Berlin, Germany", country: "Germany", remote: false, description: "Hybrid: 4 days a week in the office. Sponsorship available. ".repeat(8) }),
    mk(4, "Project Manager", 5, { description: "Fluent French is required. We provide visa sponsorship. Manage projects. ".repeat(8) }),
    mk(5, "Program Manager", 5, { description: "Earn $5000 weekly, wire transfer fee, no experience, WhatsApp us" }),
    mk(6, "Project Manager", 6, { location: "Dubai, UAE", country: "UAE", remote: false, description: "Manage client delivery for telecom projects in the UAE. ".repeat(10) }),
    mk(7, "Delivery Lead", 3, { location: "Remote - Canada", country: "Canada", description: "No sponsorship available. Candidates must be authorized to work in Canada. ".repeat(6) }),
  ] }),
  adzuna: async () => [], gen: null, now: () => Date.now(), aiGapMs: 0,
};
const gen = async () => JSON.stringify({ skills: 85, reason: "Strong delivery match.", gaps: ["Visa status"] });
const ctx: any = { testGapMs: 0, db, deps, makeGen: () => gen, state: idleState(), publicDir: defaultPublicDir() };
const app = createApp(ctx);
const port = Number(process.env.SMOKE_PORT ?? 3999);
app.listen(port, "127.0.0.1", () => console.log("smoke up", port));
