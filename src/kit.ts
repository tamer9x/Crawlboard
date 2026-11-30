import { type Db, getJson } from "./db.js";
import { logEvent } from "./events.js";
import { type Generator, parseJsonLoose } from "./llm.js";
import { EMPTY_PROFILE, type Profile } from "./types.js";

export type DocKind = "cover_letter" | "tailored_cv" | "interview_prep" | "contacts" | "answers" | "followup_1" | "followup_2";

interface JobRow { id: string; title: string; employer: string; location: string; description: string; url: string; apply_url: string }

export function loadProfile(db: Db): Profile {
  return { ...EMPTY_PROFILE, ...getJson<Partial<Profile>>(db, "profile", {}) };
}

export function getDoc(db: Db, jobId: string, kind: DocKind): string | null {
  const r = db.prepare("SELECT content FROM documents WHERE job_id = ? AND kind = ?").get(jobId, kind) as { content: string } | undefined;
  return r?.content ?? null;
}

function saveDoc(db: Db, jobId: string, kind: DocKind, content: string): void {
  db.prepare("INSERT INTO documents (job_id, kind, content, created_at) VALUES (?, ?, ?, ?) ON CONFLICT(job_id, kind) DO UPDATE SET content = excluded.content, created_at = excluded.created_at")
    .run(jobId, kind, content, new Date().toISOString());
}

const RULES = `Rules: use ONLY facts that appear in the CV. Never invent employers, dates, numbers, tools, certificates or achievements. If the CV lacks something the job asks for, do not claim it. Plain, professional tone. No placeholders in square brackets except none at all.`;

function context(p: Profile, j: JobRow): string {
  return `CANDIDATE: ${p.name || "the candidate"}\nCV:\n${p.cvText.slice(0, 6000)}\n\nJOB: ${j.title} at ${j.employer} (${j.location})\n${j.description.slice(0, 5000)}`;
}

function need(p: Profile): void {
  if (!p.cvText.trim()) throw new Error("Paste your CV in the Profile tab first.");
}

export async function makeCoverLetter(db: Db, gen: Generator, job: JobRow): Promise<string> {
  const p = loadProfile(db); need(p);
  const text = await gen(`Write a cover letter of 230-300 words for this job. Start with "Dear Hiring Team,". Open with why this role at this company, then 2 short paragraphs mapping the CV's real experience to the job's top requirements, then a brief close. End with "Kind regards," and the candidate's name.\n${RULES}\n\n${context(p, job)}`);
  saveDoc(db, job.id, "cover_letter", text.trim());
  logEvent(db, "doc_created", job.id, { kind: "cover_letter" });
  return text.trim();
}

export async function makeTailoredCv(db: Db, gen: Generator, job: JobRow): Promise<string> {
  const p = loadProfile(db); need(p);
  const raw = await gen(`Tailor the candidate's CV for this job without inventing anything. Return JSON: {"headline":"<one line title>","summary":"<3 sentences>","highlights":["<5-7 achievements or responsibilities copied or condensed from the CV that best match the job>"],"keywords":["<8-12 job keywords the CV genuinely supports>"]}\n${RULES}\n\n${context(p, job)}`, { json: true });
  const parsed = parseJsonLoose<Record<string, unknown>>(raw);
  if (!parsed) throw new Error("The AI answer could not be read. Try again.");
  const out = JSON.stringify(parsed);
  saveDoc(db, job.id, "tailored_cv", out);
  logEvent(db, "doc_created", job.id, { kind: "tailored_cv" });
  return out;
}

export async function makeInterviewPrep(db: Db, gen: Generator, job: JobRow): Promise<string> {
  const p = loadProfile(db); need(p);
  const text = await gen(`Prepare interview notes. Sections: 1) 8 likely questions for this role (mix of delivery, stakeholder, risk, behavioural). 2) For each, a short answer outline using ONLY experience from the CV (STAR format, no invented numbers). 3) 5 smart questions to ask the employer. 4) 3 risks or gaps in the CV for this job and how to address them honestly.\n${RULES}\n\n${context(p, job)}`);
  saveDoc(db, job.id, "interview_prep", text.trim());
  logEvent(db, "doc_created", job.id, { kind: "interview_prep" });
  return text.trim();
}

const q = encodeURIComponent;

export interface ContactSuggestion { label: string; searchUrl: string; note: string }

/** Contact finder: LinkedIn people-search links (you open them yourself) plus a drafted note under 300 characters. */
export async function makeContacts(db: Db, gen: Generator, job: JobRow): Promise<ContactSuggestion[]> {
  const p = loadProfile(db); need(p);
  const roles = [
    { label: "Hiring manager (likely your boss)", kw: `${job.employer} ${job.title.replace(/senior|sr\.?|lead|principal/gi, "").trim()} manager` },
    { label: "Recruiter / talent acquisition", kw: `${job.employer} recruiter talent acquisition` },
    { label: "Someone in a similar role (for a referral)", kw: `${job.employer} ${job.title}` },
  ];
  const raw = await gen(`Write 3 LinkedIn connection notes, each UNDER 280 characters, polite and specific, from the candidate to: (1) the hiring manager, (2) a recruiter, (3) a peer in a similar role, about the role "${job.title}" at ${job.employer}. Mention one real, relevant strength from the CV. No flattery, no made-up facts, no emojis. Return JSON: {"notes":["...","...","..."]}\n${RULES}\n\n${context(p, job)}`, { json: true });
  const notes = parseJsonLoose<{ notes?: string[] }>(raw)?.notes ?? [];
  const out = roles.map((r, i) => ({
    label: r.label,
    searchUrl: `https://www.linkedin.com/search/results/people/?keywords=${q(r.kw)}`,
    note: (notes[i] ?? "").slice(0, 299),
  }));
  saveDoc(db, job.id, "contacts", JSON.stringify(out));
  logEvent(db, "doc_created", job.id, { kind: "contacts" });
  return out;
}

export interface AnswerField { label: string; value: string }

/** Copy-paste panel: your standard details plus drafted answers to common questions. Nothing is submitted anywhere. */
export async function makeAnswers(db: Db, gen: Generator | null, job: JobRow): Promise<AnswerField[]> {
  const p = loadProfile(db);
  const fields: AnswerField[] = [
    { label: "Full name", value: p.name }, { label: "Email", value: p.email }, { label: "Phone", value: p.phone },
    { label: "LinkedIn", value: p.linkedin }, { label: "City / current location", value: p.city },
    { label: "Notice period", value: p.noticePeriod }, { label: "Expected salary", value: p.expectedSalary },
    { label: "Work authorization / visa status", value: p.workAuthorization }, { label: "Languages", value: p.languages },
  ].filter((f) => f.value.trim());
  if (gen && p.cvText.trim()) {
    const raw = await gen(`Draft answers (each 60-110 words, first person) to common application questions for this job. Return JSON: {"why_company":"Why do you want to work at ${job.employer}?","why_role":"Why are you a good fit for ${job.title}?","achievement":"Describe your most relevant achievement.","stakeholders":"Describe managing difficult stakeholders."}\n${RULES}\n\n${context(p, job)}`, { json: true });
    const a = parseJsonLoose<Record<string, string>>(raw) ?? {};
    const titles: Record<string, string> = { why_company: `Why ${job.employer}?`, why_role: "Why you for this role?", achievement: "Most relevant achievement", stakeholders: "Managing difficult stakeholders" };
    for (const k of Object.keys(titles)) if (a[k]) fields.push({ label: titles[k], value: String(a[k]) });
  }
  saveDoc(db, job.id, "answers", JSON.stringify(fields));
  logEvent(db, "doc_created", job.id, { kind: "answers" });
  return fields;
}

// ---------------- follow-ups (drafts only, never sent) ----------------

export async function makeFollowup(db: Db, gen: Generator, job: JobRow, n: 1 | 2): Promise<{ subject: string; body: string }> {
  const p = loadProfile(db); need(p);
  const raw = await gen(`Write follow-up email #${n} (of 2) about my application for "${job.title}" at ${job.employer}. ${n === 1 ? "Polite check-in about 7 days after applying, restate interest, one relevant strength." : "Brief, final, gracious follow-up 14 days after applying, offer to provide anything needed, no pressure."} Under 110 words. Return JSON: {"subject":"...","body":"..."}. Sign with the candidate's name.\n${RULES}\n\n${context(p, job)}`, { json: true });
  const parsed = parseJsonLoose<{ subject?: string; body?: string }>(raw);
  if (!parsed?.body) throw new Error("The AI answer could not be read. Try again.");
  const out = { subject: parsed.subject ?? `Following up: ${job.title}`, body: parsed.body };
  saveDoc(db, job.id, n === 1 ? "followup_1" : "followup_2", JSON.stringify(out));
  logEvent(db, "doc_created", job.id, { kind: `followup_${n}` });
  return out;
}

/** Opens Gmail's compose window with the text filled in. It only opens a DRAFT window: nothing is sent by Crawlboard. */
export function gmailComposeUrl(to: string, subject: string, body: string): string {
  return `https://mail.google.com/mail/?view=cm&fs=1&to=${q(to)}&su=${q(subject)}&body=${q(body.slice(0, 1500))}`;
}
