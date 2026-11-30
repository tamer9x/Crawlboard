import { appendFileSync } from "node:fs";
import { join } from "node:path";
import { config, ensureDataDir } from "./config.js";
import type { Db } from "./db.js";

export function logEvent(db: Db, type: string, jobId: string | null, detail: Record<string, unknown> = {}): void {
  const ts = new Date().toISOString();
  db.prepare("INSERT INTO events (ts, type, job_id, detail) VALUES (?, ?, ?, ?)").run(ts, type, jobId, JSON.stringify(detail));
  try {
    ensureDataDir();
    appendFileSync(join(config.dataDir, "logs", "events.jsonl"), `${JSON.stringify({ ts, type, jobId, ...detail })}\n`, { mode: 0o600 });
  } catch {
    // the database copy is the source of truth; a file-write problem must not stop the app
  }
}

const csvCell = (v: unknown): string => {
  const s = v === null || v === undefined ? "" : String(v);
  const safe = /^[=+\-@]/.test(s) ? `'${s}` : s; // stop spreadsheet formula injection
  return /[",\n\r]/.test(safe) ? `"${safe.replace(/"/g, '""')}"` : safe;
};

export function toCsv(rows: Record<string, unknown>[]): string {
  if (rows.length === 0) return "";
  const cols = Object.keys(rows[0]);
  return [cols.join(","), ...rows.map((r) => cols.map((c) => csvCell(r[c])).join(","))].join("\r\n");
}

export function exportJobsCsv(db: Db): string {
  const rows = db.prepare(
    `SELECT id, status, employer, title, location, country, source, posted_at, found_at, final_score, prescore, validation_status,
            ghost_risk, scam_flag, target_list, applied_at, followups_done, url FROM jobs ORDER BY found_at DESC`,
  ).all() as Record<string, unknown>[];
  return toCsv(rows);
}

export function exportEventsCsv(db: Db): string {
  return toCsv(db.prepare("SELECT ts, type, job_id, detail FROM events ORDER BY id").all() as Record<string, unknown>[]);
}
