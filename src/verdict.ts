import { type Db, getJson } from "./db.js";
import { jobRegions } from "./regions.js";
import { EMPTY_PROFILE, type Profile, type Rules, getRules } from "./types.js";

export type Level = "green" | "amber" | "red";
export interface Reason { level: Level; text: string; }
export interface Verdict { level: Level; headline: string; reasons: Reason[]; }

export interface VerdictJob {
  title: string; location: string; country: string; remote: boolean; description: string;
  salaryMin: number | null; salaryMax: number | null; currency: string;
  validation: string | null; ghost: string | null; scam: boolean; sponsorship: { signal?: string; designatedEmployer?: string | null } | null;
  targetList: string | null;
}

const LANG_NAMES: Record<string, string> = { french: "French", german: "German", arabic: "Arabic", spanish: "Spanish", dutch: "Dutch", italian: "Italian", portuguese: "Portuguese", mandarin: "Mandarin", cantonese: "Cantonese", hindi: "Hindi", japanese: "Japanese", korean: "Korean", russian: "Russian", polish: "Polish", swedish: "Swedish" };
export const LANGUAGES = Object.values(LANG_NAMES);

const SOFT = /\b(asset|nice to have|an advantage|advantageous|preferred|a plus|bonus|desirable|beneficial)\b/i;

/** Returns "required" | "soft" | null for how a job text asks for a language. */
export function languageDemand(text: string, language: string): "required" | "soft" | null {
  const l = language.toLowerCase();
  const re = new RegExp(`(?:fluen\\w*|proficien\\w*|native|bilingual|business[- ]level|professional[- ]level|spoken and written|written and spoken|excellent|strong|working knowledge of)[^.\\n]{0,45}\\b${l}\\b|\\b${l}\\b[^.\\n]{0,40}(?:required|is a must|mandatory|fluen\\w*|proficien\\w*|speaking|speaker)|\\b${l}[- ]speaking\\b|bilingual[^.\\n]{0,25}\\b${l}\\b`, "i");
  const m = text.match(re);
  if (!m || m.index === undefined) {
    const soft = new RegExp(`\\b${l}\\b[^.\\n]{0,30}\\b(?:asset|advantage|plus|preferred|nice to have|bonus)\\b|\\b(?:asset|advantage|plus|preferred|nice to have|bonus)\\b[^.\\n]{0,30}\\b${l}\\b`, "i");
    return soft.test(text) ? "soft" : null;
  }
  const around = text.slice(Math.max(0, m.index - 60), m.index + m[0].length + 60);
  return SOFT.test(around) ? "soft" : "required";
}

export function officeDays(text: string): number | null {
  const m = text.match(/(\d)\s*(?:days?)\s*(?:a|per|each|\/)\s*week\s*(?:in|at|from)?\s*(?:the\s*)?(?:office|on-?site|workplace)|(?:in|at)\s*(?:the\s*)?(?:office|on-?site)\s*(\d)\s*days?/i);
  if (m) return Number(m[1] ?? m[2]);
  if (/\b(five|5) days (?:a|per) week (?:in|at) (?:the )?office/i.test(text)) return 5;
  return null;
}

const RESIDENCY = /(?:must|need to|required to|have to)\s+(?:currently\s+)?(?:reside|live|be\s+(?:located|based|resident)|work)\s+(?:and\s+\w+\s+)?(?:in|within|from)\s+(?:the\s+)?(US|U\.S\.|USA|United States|Canada|UK|United Kingdom|EU|European Union|Europe|Australia|[A-Z][a-z]+)|\b(US|USA|U\.S\.|Canada|UK|EU|Europe)[- ]only\b|only\s+(?:open|available)\s+to\s+(?:residents|candidates)\s+(?:in|of|based in)\s+(?:the\s+)?([A-Z][A-Za-z.]+)/;

export function computeVerdict(job: VerdictJob, rules: Rules, minSalary: number | null): Verdict {
  const reasons: Reason[] = [];
  const add = (level: Level, text: string) => reasons.push({ level, text });
  const text = `${job.title}\n${job.location}\n${job.description}`;
  const regions = jobRegions(`${job.location} ${job.country}`);

  if (job.validation === "failed") add("red", "The posting looks closed or too old.");
  else if (job.validation === "unverified") add("amber", "Could not confirm the posting is still open. Open it on the company site before spending time.");
  if (job.scam) add("red", "Scam warning on this posting.");
  if (job.ghost === "high") add("red", "High ghost-job risk: it may not be a real vacancy.");
  else if (job.ghost === "medium") add("amber", "Medium ghost-job risk: it has been reposted or looks stale.");

  // Work permit
  const canWorkHere = regions.length > 0 && regions.every((r) => rules.rightToWorkIn.includes(r));
  const sp = job.sponsorship?.signal ?? "unknown";
  const residency = text.match(RESIDENCY);
  if (rules.needsSponsorship && !canWorkHere) {
    if (sp === "not_offered") add("red", "The employer says no sponsorship or requires an existing right to work.");
    else if (sp === "offered" || job.sponsorship?.designatedEmployer || job.targetList) add("green", job.targetList ? `Designated employer: ${job.targetList}.` : "The text mentions visa sponsorship or relocation help.");
    else add("amber", "Sponsorship is not mentioned. Ask the recruiter before investing time.");
    if (residency && job.remote) add("red", `Remote, but limited to residents of ${(residency[1] ?? residency[2] ?? residency[3] ?? "one country")}.`);
  } else if (canWorkHere) add("green", "You already have the right to work in this region.");
  else if (residency && job.remote) add("amber", `Remote, but limited to residents of ${(residency[1] ?? residency[2] ?? residency[3] ?? "one country")}. Check you qualify.`);

  if (rules.skipClearance && /security clearance|secret clearance|top secret|ts\/sci|government clearance|enhanced reliability|public trust|nato (?:secret|clearance)/i.test(text)) add("red", "Needs a security clearance.");
  if (/\b(citizens?|nationals?)\s+(?:and permanent residents?\s+)?only\b|\bmust be a (?:canadian|us|u\.s\.|australian|uk|british) citizen\b|\bcitizenship required\b|\bpermanent residents? only\b/i.test(text) && !canWorkHere) add("red", "Citizens or permanent residents only.");

  for (const lang of rules.languages) {
    const d = languageDemand(text, lang);
    if (d === "required") add("red", `Requires ${lang[0].toUpperCase()}${lang.slice(1)}, which you marked as not spoken.`);
    else if (d === "soft") add("amber", `${lang[0].toUpperCase()}${lang.slice(1)} is listed as an asset or preference.`);
  }

  // Office
  if (rules.office !== "any") {
    const days = officeDays(text);
    const hybrid = /\bhybrid\b/i.test(text);
    const onsite = !job.remote && !hybrid;
    if (rules.office === "remote") {
      if (job.remote) add("green", "Remote role.");
      else if (hybrid || onsite) add("red", "Office-based or hybrid, and you want remote only.");
    } else if (job.remote) add("green", "Remote role.");
    else {
      const d = days ?? (onsite ? 5 : null);
      if (d !== null && d > rules.maxOfficeDays) add("red", `Needs ${d} office days a week; your limit is ${rules.maxOfficeDays}.`);
      else if (d === null) add("amber", "Hybrid, but the office days are not stated. Ask.");
      else add("green", `Office days (${d}) are within your limit.`);
    }
  }

  if (minSalary && job.salaryMax) {
    if (job.salaryMax < minSalary * 0.7) add("red", "Advertised pay is well below your minimum.");
    else if (job.salaryMax < minSalary) add("amber", "Advertised pay is slightly below your minimum (currencies are not converted).");
  }

  const level: Level = reasons.some((r) => r.level === "red") ? "red" : reasons.some((r) => r.level === "amber") ? "amber" : "green";
  const headline = level === "green" ? "Looks good to apply" : level === "amber" ? "Check these first" : "Probably not worth applying";
  const order = { red: 0, amber: 1, green: 2 };
  return { level, headline, reasons: reasons.sort((a, b) => order[a.level] - order[b.level]) };
}

export function jobFromRow(r: Record<string, any>): VerdictJob {
  let sponsorship: VerdictJob["sponsorship"] = null;
  try { sponsorship = r.sponsorship ? JSON.parse(r.sponsorship) : null; } catch { sponsorship = null; }
  return {
    title: r.title ?? "", location: r.location ?? "", country: r.country ?? "", remote: !!r.remote, description: r.description ?? "",
    salaryMin: r.salary_min ?? null, salaryMax: r.salary_max ?? null, currency: r.currency ?? "",
    validation: r.validation_status ?? null, ghost: r.ghost_risk ?? null, scam: !!r.scam_flag, sponsorship, targetList: r.target_list ?? null,
  };
}

export function loadProfile(db: Db): Profile {
  return { ...EMPTY_PROFILE, ...getJson<Partial<Profile>>(db, "profile", {}) };
}

/** Writes the verdict for one job row. */
export function saveVerdict(db: Db, id: string, v: Verdict): void {
  db.prepare("UPDATE jobs SET verdict = ?, verdict_reasons = ? WHERE id = ?").run(v.level, JSON.stringify({ headline: v.headline, reasons: v.reasons }), id);
}

/** Re-checks every open job against your current deal-breakers. Cheap and local: no AI, no internet. */
export function recomputeVerdicts(db: Db): number {
  const profile = loadProfile(db);
  const rules = getRules(profile);
  const rows = db.prepare("SELECT * FROM jobs WHERE status IN ('new','shortlisted','applied','interview','offer')").all() as Record<string, any>[];
  db.transaction(() => { for (const r of rows) saveVerdict(db, r.id, computeVerdict(jobFromRow(r), rules, profile.minSalary)); })();
  return rows.length;
}
