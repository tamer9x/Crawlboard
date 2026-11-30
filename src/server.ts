import { config, ensureDataDir } from "./config.js";
import { getSetting, openDb } from "./db.js";
import { createApp, defaultPublicDir, startRun, type AppContext } from "./app.js";
import { setSetting } from "./db.js";
import { type Deps, idleState } from "./pipeline/run.js";
import { makeGemini, geminiKey } from "./llm.js";
import { recomputeVerdicts } from "./verdict.js";
import { searchAdzuna } from "./sources/adzuna.js";
import { scanCompany } from "./sources/ats.js";
import { fetchRemotive, fetchWwr } from "./sources/feeds.js";

ensureDataDir();
const db = openDb();
if (!config.user || !config.password) {
  console.warn("WARNING: CRAWLBOARD_USER / CRAWLBOARD_PASSWORD are empty. Set them in .env so only you can open Crawlboard.");
}
const feeds: Deps["feeds"] = async (titles) => [
  { name: "remotive", jobs: await fetchRemotive(titles.length ? titles : ["project manager"]).catch(() => []) },
  { name: "wwr", jobs: await fetchWwr().catch(() => []) },
];
const deps: Deps = { scan: scanCompany, adzuna: searchAdzuna, feeds, gen: null, now: () => Date.now(), aiGapMs: 4500 };
const gemini = makeGemini(db);
const ctx: AppContext = { db, deps, makeGen: () => (geminiKey(db) ? gemini : null), state: idleState(), publicDir: defaultPublicDir() };
const app = createApp(ctx);
try { recomputeVerdicts(db); } catch { /* old jobs get their verdict on the next run */ }

// Daily search: checked once a minute while Crawlboard is running (your PC and Docker must be on).
setInterval(() => {
  if (getSetting(db, "daily_enabled") !== "1") return;
  const now = new Date();
  const day = now.toISOString().slice(0, 10);
  const hhmm = `${String(now.getHours()).padStart(2, "0")}:${String(now.getMinutes()).padStart(2, "0")}`;
  const target = getSetting(db, "daily_time") ?? "07:00";
  if (getSetting(db, "daily_last") === day || hhmm < target) return;
  if (startRun(ctx)) setSetting(db, "daily_last", day);
}, 60_000).unref();
const bind = process.env.CRAWLBOARD_INTERNAL_BIND ?? "0.0.0.0"; // Docker maps this to 127.0.0.1 on your PC
app.listen(config.port, bind, () => console.log(`Crawlboard is running on port ${config.port}`));
