import type { Db } from "./db.js";
import { logEvent } from "./events.js";

const DAY = 86_400_000;

/** Marks a job as applied and schedules at most 2 follow-up reminders, one week apart. */
export function markApplied(db: Db, jobId: string, now = Date.now()): void {
  const iso = new Date(now).toISOString();
  db.prepare("UPDATE jobs SET status = 'applied', applied_at = ? WHERE id = ?").run(iso, jobId);
  const ins = db.prepare("INSERT OR IGNORE INTO reminders (job_id, n, due, done) VALUES (?, ?, ?, 0)");
  ins.run(jobId, 1, new Date(now + 7 * DAY).toISOString());
  ins.run(jobId, 2, new Date(now + 14 * DAY).toISOString());
  logEvent(db, "applied", jobId, {});
}

export interface DueReminder { job_id: string; n: number; due: string; title: string; employer: string }

export function dueReminders(db: Db, now = Date.now()): DueReminder[] {
  return db.prepare(
    `SELECT r.job_id, r.n, r.due, j.title, j.employer FROM reminders r JOIN jobs j ON j.id = r.job_id
     WHERE r.done = 0 AND r.due <= ? AND j.status = 'applied' ORDER BY r.due`,
  ).all(new Date(now).toISOString()) as DueReminder[];
}

/** The user has dealt with a reminder (opened the draft / sent the email himself). After reminder 2 the job is parked. */
export function completeReminder(db: Db, jobId: string, n: number): void {
  db.prepare("UPDATE reminders SET done = 1 WHERE job_id = ? AND n = ?").run(jobId, n);
  db.prepare("UPDATE jobs SET followups_done = MAX(followups_done, ?) WHERE id = ?").run(n, jobId);
  logEvent(db, "followup_done", jobId, { n });
  if (n >= 2) {
    db.prepare("UPDATE jobs SET status = 'no_response' WHERE id = ? AND status = 'applied'").run(jobId);
    logEvent(db, "no_response", jobId, {});
  }
}

/** If reminder 2 has been due for 7+ days and was ignored, stop chasing: park the job as no_response. */
export function parkStale(db: Db, now = Date.now()): number {
  const cutoff = new Date(now - 7 * DAY).toISOString();
  const rows = db.prepare(
    "SELECT r.job_id FROM reminders r JOIN jobs j ON j.id = r.job_id WHERE r.n = 2 AND r.due < ? AND j.status = 'applied'",
  ).all(cutoff) as { job_id: string }[];
  for (const { job_id } of rows) {
    db.prepare("UPDATE jobs SET status = 'no_response' WHERE id = ?").run(job_id);
    logEvent(db, "no_response", job_id, { auto: true });
  }
  return rows.length;
}
