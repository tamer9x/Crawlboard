import type { Db } from "../db.js";
import { logEvent } from "../events.js";

const OPEN = "('new','shortlisted','other_region','close_match')";

/** Marks open jobs as expired when posted, or first found, more than maxAgeDays ago. Applied/in-progress jobs are never touched. */
export function expireOldJobs(db: Db, maxAgeDays: number, now = Date.now()): number {
  const cutoff = new Date(now - maxAgeDays * 86_400_000).toISOString();
  const res = db.prepare(
    `UPDATE jobs SET status = 'expired'
     WHERE status IN ${OPEN}
       AND ((posted_at IS NOT NULL AND posted_at < @cutoff) OR (found_at < @cutoff))`,
  ).run({ cutoff });
  if (res.changes > 0) logEvent(db, "expired", null, { count: res.changes, maxAgeDays });
  return res.changes;
}

export function countCleanup(db: Db, maxAgeDays: number, now = Date.now()): { toExpire: number; toDelete: number } {
  const cutoff = new Date(now - maxAgeDays * 86_400_000).toISOString();
  const toExpire = (db.prepare(`SELECT COUNT(*) c FROM jobs WHERE status IN ${OPEN} AND ((posted_at IS NOT NULL AND posted_at < ?) OR found_at < ?)`).get(cutoff, cutoff) as { c: number }).c;
  const toDelete = (db.prepare("SELECT COUNT(*) c FROM jobs WHERE status IN ('expired','skipped') AND found_at < ?").get(cutoff) as { c: number }).c;
  return { toExpire, toDelete };
}

/** "Clean up old jobs": expire, then delete expired/skipped jobs found more than maxAgeDays ago. Jobs you applied to are kept. */
export function cleanupOldJobs(db: Db, maxAgeDays: number, now = Date.now()): { expired: number; deleted: number } {
  const expired = expireOldJobs(db, maxAgeDays, now);
  const cutoff = new Date(now - maxAgeDays * 86_400_000).toISOString();
  const ids = db.prepare("SELECT id FROM jobs WHERE status IN ('expired','skipped') AND found_at < ?").all(cutoff) as { id: string }[];
  const del = db.transaction(() => {
    for (const { id } of ids) {
      db.prepare("DELETE FROM documents WHERE job_id = ?").run(id);
      db.prepare("DELETE FROM reminders WHERE job_id = ?").run(id);
      db.prepare("DELETE FROM jobs WHERE id = ?").run(id);
    }
  });
  del();
  logEvent(db, "cleanup", null, { expired, deleted: ids.length });
  return { expired, deleted: ids.length };
}
