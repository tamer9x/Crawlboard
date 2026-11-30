import type { Profile, ScoreBreakdown } from "../types.js";
import { WEIGHTS } from "../types.js";
import type { Generator } from "../llm.js";
import { parseJsonLoose } from "../llm.js";
import { classifyLocation } from "../regions.js";

const tok = (s: string): string[] => s.toLowerCase().replace(/programme/g, "program").replace(/[^a-z0-9+\s]/g, " ").split(/\s+/).filter(Boolean);

// Titles that mean roughly the same job as a project/program/delivery manager.
const PM_FAMILY = ["project manager", "program manager", "delivery manager", "delivery lead", "engagement manager", "implementation manager",
  "pmo manager", "pmo lead", "head of pmo", "project lead", "program lead", "technical project manager", "technical program manager", "project management lead"];

export function titleScore(title: string, p: Pick<Profile, "targetTitles" | "excludeTitles">): { score: number; excluded: string | null } {
  const t = ` ${tok(title).join(" ")} `;
  const hit = p.excludeTitles.map((e) => tok(e).join(" ")).find((e) => e && t.includes(` ${e} `));
  if (hit) return { score: 0, excluded: hit };
  const tt = new Set(tok(title));
  let best = 0;
  for (const target of p.targetTitles) {
    const words = tok(target);
    if (!words.length) continue;
    const shared = words.filter((w) => tt.has(w)).length;
    let s = (shared / words.length) * 100;
    if (t.includes(` ${words.join(" ")} `)) s = 100;
    if (shared === words.length) s = Math.max(s, 95);
    best = Math.max(best, s);
  }
  // a generic "project manager" style title still counts when the profile asks for senior roles
  if (best < 60 && /\b(project|program|programme|delivery)\b/.test(t) && /\bmanager\b/.test(t)) best = Math.max(best, 60);
  const wantsPm = p.targetTitles.some((x) => /\b(project|program|programme|delivery|pmo)\b/i.test(x));
  if (wantsPm && best < 72 && PM_FAMILY.some((f) => t.includes(` ${f} `))) best = 72;
  if (/\b(senior|sr|lead|principal|head)\b/.test(t)) best = Math.min(100, best + 5);
  return { score: Math.round(best), excluded: null };
}

export function locationScore(job: { location: string; country: string; remote: boolean }, p: Pick<Profile, "locations" | "remoteOk"> & { regions?: string[] }): number {
  return classifyLocation(job, p, p.regions ?? []).score;
}

export function employerScore(opts: { target: boolean; ghost: "low" | "medium" | "high"; scam: boolean }): number {
  if (opts.scam) return 0;
  let s = opts.target ? 100 : 50;
  if (opts.ghost === "high") s -= 30;
  else if (opts.ghost === "medium") s -= 10;
  return Math.max(0, s);
}

export function salaryScore(job: { salaryMax: number | null; salaryMin: number | null }, p: Pick<Profile, "minSalary">): number {
  const top = job.salaryMax ?? job.salaryMin;
  if (!p.minSalary || !top) return 50;
  if (top >= p.minSalary) return 100;
  return top >= p.minSalary * 0.8 ? 60 : 20;
}

const r = (n: number): number => Math.round(n);

/** Score using only the cheap checks, scaled to 0-100 so jobs can be ranked before any AI is used. */
export function prescore(b: Omit<ScoreBreakdown, "skills">): number {
  const w = WEIGHTS.title + WEIGHTS.location + WEIGHTS.employer + WEIGHTS.salary;
  return r((b.title * WEIGHTS.title + b.location * WEIGHTS.location + b.employer * WEIGHTS.employer + b.salary * WEIGHTS.salary) / w);
}

export function finalScore(b: ScoreBreakdown): number {
  if (b.skills === null) return prescore(b);
  return r(b.skills * WEIGHTS.skills + b.title * WEIGHTS.title + b.location * WEIGHTS.location + b.employer * WEIGHTS.employer + b.salary * WEIGHTS.salary);
}

export interface AiFit { skills: number; reason: string; gaps: string[] }

export async function aiSkillsFit(
  gen: Generator,
  profile: Profile,
  job: { title: string; employer: string; location: string; description: string },
): Promise<AiFit> {
  const prompt = `You are screening one job for a candidate. Compare ONLY the candidate's real experience (CV below) to the job. Do not invent experience.
Return JSON: {"skills": <0-100 how well the CV's skills and experience match the job's requirements>, "reason": "<max 2 short sentences>", "gaps": ["<up to 3 real requirements the CV does not show>"]}

CANDIDATE CV:
${profile.cvText.slice(0, 6000)}

JOB: ${job.title} at ${job.employer} (${job.location})
${job.description.slice(0, 5000)}`;
  const parsed = parseJsonLoose<Partial<AiFit>>(await gen(prompt, { json: true }));
  const skills = Number(parsed?.skills);
  if (!parsed || !Number.isFinite(skills)) throw new Error("AI answer could not be read");
  return { skills: Math.max(0, Math.min(100, Math.round(skills))), reason: String(parsed.reason ?? "").slice(0, 400), gaps: Array.isArray(parsed.gaps) ? parsed.gaps.map(String).slice(0, 3) : [] };
}
