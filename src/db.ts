import Database from "better-sqlite3";
import { join } from "node:path";
import { ensureDataDir } from "./config.js";

export type Db = Database.Database;

const SCHEMA = `
CREATE TABLE IF NOT EXISTS settings (k TEXT PRIMARY KEY, v TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS companies (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL,
  ats TEXT NOT NULL CHECK (ats IN ('greenhouse','lever','ashby')),
  token TEXT NOT NULL,
  country TEXT NOT NULL DEFAULT '',
  active INTEGER NOT NULL DEFAULT 1,
  last_status TEXT NOT NULL DEFAULT 'untested',
  last_checked TEXT,
  UNIQUE (ats, token)
);
CREATE TABLE IF NOT EXISTS jobs (
  id TEXT PRIMARY KEY,
  source TEXT NOT NULL,
  title TEXT NOT NULL,
  employer TEXT NOT NULL,
  location TEXT NOT NULL DEFAULT '',
  country TEXT NOT NULL DEFAULT '',
  remote INTEGER NOT NULL DEFAULT 0,
  url TEXT NOT NULL,
  apply_url TEXT NOT NULL DEFAULT '',
  description TEXT NOT NULL DEFAULT '',
  salary_min REAL, salary_max REAL, currency TEXT NOT NULL DEFAULT '',
  posted_at TEXT,
  found_at TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'new',
  validation_status TEXT, validation_reasons TEXT,
  ghost_risk TEXT, ghost_reasons TEXT,
  scam_flag INTEGER NOT NULL DEFAULT 0,
  sponsorship TEXT,
  target_list TEXT,
  prescore REAL, breakdown TEXT, ai_reason TEXT, final_score REAL,
  applied_at TEXT,
  followups_done INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status);
CREATE INDEX IF NOT EXISTS idx_jobs_score ON jobs(final_score);
CREATE TABLE IF NOT EXISTS documents (
  job_id TEXT NOT NULL, kind TEXT NOT NULL, content TEXT NOT NULL, created_at TEXT NOT NULL,
  PRIMARY KEY (job_id, kind)
);
CREATE TABLE IF NOT EXISTS events (
  id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT NOT NULL, type TEXT NOT NULL,
  job_id TEXT, detail TEXT NOT NULL DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS reminders (
  job_id TEXT NOT NULL, n INTEGER NOT NULL, due TEXT NOT NULL, done INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (job_id, n)
);
CREATE TABLE IF NOT EXISTS friends (
  id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, email TEXT NOT NULL UNIQUE, created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT, started TEXT NOT NULL, finished TEXT,
  status TEXT NOT NULL, stats TEXT NOT NULL DEFAULT '{}'
);
`;

export function openDb(file?: string): Db {
  const path = file ?? join(ensureDataDir(), "crawlboard.db");
  const db = new Database(path);
  db.pragma("journal_mode = WAL");
  db.pragma("synchronous = NORMAL");
  db.pragma("foreign_keys = ON");
  db.exec(SCHEMA);
  addColumns(db, "jobs", { region: "TEXT", verdict: "TEXT", verdict_reasons: "TEXT", shared_by: "TEXT", shared_note: "TEXT" });
  return db;
}

function addColumns(db: Db, table: string, cols: Record<string, string>): void {
  const have = new Set((db.prepare(`PRAGMA table_info(${table})`).all() as { name: string }[]).map((c) => c.name));
  for (const [name, type] of Object.entries(cols)) if (!have.has(name)) db.exec(`ALTER TABLE ${table} ADD COLUMN ${name} ${type}`);
}

export function getSetting(db: Db, key: string): string | null {
  const row = db.prepare("SELECT v FROM settings WHERE k = ?").get(key) as { v: string } | undefined;
  return row?.v ?? null;
}

export function setSetting(db: Db, key: string, value: string): void {
  db.prepare("INSERT INTO settings (k, v) VALUES (?, ?) ON CONFLICT(k) DO UPDATE SET v = excluded.v").run(key, value);
}

export function getJson<T>(db: Db, key: string, fallback: T): T {
  const raw = getSetting(db, key);
  if (!raw) return fallback;
  try {
    return JSON.parse(raw) as T;
  } catch {
    return fallback;
  }
}
