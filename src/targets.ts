import { TARGET_EMPLOYER_LISTS, type TargetEmployerList } from "./data/target-employers.js";

export interface TargetMatch { listId: string; label: string; matchedName: string }

const NOISE = new Set(["inc", "ltd", "limited", "corp", "corporation", "ulc", "lp", "co", "company", "the", "of", "and", "oa", "ao", "a", "o"]);

export function normalizeName(value: string): string[] {
  return value.toLowerCase().replace(/&/g, " and ").replace(/[^a-z0-9+\s]/g, " ").split(/\s+/).filter((t) => t && !NOISE.has(t));
}

function containsTokens(hay: string[], needle: string[]): boolean {
  if (needle.length === 0) return false;
  let i = 0;
  for (const t of hay) {
    if (t === needle[i]) i += 1;
    if (i === needle.length) return true;
  }
  return false;
}

function locationAllowed(list: TargetEmployerList, location: string): boolean {
  if (!location.trim()) return true;
  const l = ` ${location.toLowerCase()} `;
  return list.locationHints.some((h) => l.includes(h));
}

/** Is this employer on an official immigration-designated employer list (and in that region)? */
export function matchTarget(employer: string, location: string, lists: TargetEmployerList[] = TARGET_EMPLOYER_LISTS): TargetMatch | null {
  const jobTokens = normalizeName(employer);
  if (jobTokens.length === 0) return null;
  for (const list of lists) {
    if (!locationAllowed(list, location)) continue;
    for (const entry of list.entries) {
      for (const name of [entry.name, ...(entry.aliases ?? [])]) {
        if (containsTokens(jobTokens, normalizeName(name))) return { listId: list.id, label: list.label, matchedName: entry.name };
      }
    }
  }
  return null;
}
