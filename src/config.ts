import { mkdirSync } from "node:fs";
import { join } from "node:path";

export const config = {
  version: "0.3.2",
  versionName: "Gemini timeout fix",
  port: Number.parseInt(process.env.PORT ?? "3010", 10),
  dataDir: process.env.DATA_DIR ?? join(process.cwd(), "data"),
  user: (process.env.CRAWLBOARD_USER ?? "").trim(),
  password: process.env.CRAWLBOARD_PASSWORD ?? "",
  geminiModel: process.env.GEMINI_MODEL?.trim() || "gemini-3.8-flash",
  maxAgeDays: positiveInt(process.env.CRAWLBOARD_MAX_AGE_DAYS, 30),
  aiTopN: positiveInt(process.env.CRAWLBOARD_AI_TOP_N, 100),
};

function positiveInt(raw: string | undefined, fallback: number): number {
  const n = Number.parseInt(raw ?? "", 10);
  return Number.isFinite(n) && n > 0 ? n : fallback;
}

export function ensureDataDir(): string {
  mkdirSync(config.dataDir, { recursive: true, mode: 0o700 });
  mkdirSync(join(config.dataDir, "logs"), { recursive: true, mode: 0o700 });
  return config.dataDir;
}
