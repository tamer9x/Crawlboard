/**
 * Sharing a job with a friend. Only public facts leave Crawlboard: title, employer, place and the posting link,
 * plus a note you type yourself. Never your CV, scores, verdict, deal-breakers or private notes.
 * Crawlboard sends nothing: it only builds the text and the links that open your own Gmail or email app.
 */
export interface ShareJob { title: string; employer: string; location: string; url: string }
export interface ShareDraft { to: string; subject: string; body: string; gmailUrl: string; mailtoUrl: string }

export const EMAIL_RE = /^[^\s@,;<>"'()]{1,64}@[^\s@,;<>"'()]{1,120}\.[^\s@,;<>"'()]{2,24}$/;

export function cleanLine(s: unknown, max: number): string {
  // eslint-disable-next-line no-control-regex
  return String(s ?? "").replace(/[\u0000-\u001f\u007f]+/g, " ").replace(/\s+/g, " ").trim().slice(0, max);
}

export function safePostingUrl(url: string): string {
  try {
    const u = new URL(url);
    return u.protocol === "https:" || u.protocol === "http:" ? u.toString() : "";
  } catch { return ""; }
}

export function buildShare(job: ShareJob, note: string, to: string, friendName = ""): ShareDraft {
  const link = safePostingUrl(job.url);
  const title = cleanLine(job.title, 120), employer = cleanLine(job.employer, 120), place = cleanLine(job.location, 120);
  const cleanNote = String(note ?? "").replace(/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/g, "").trim().slice(0, 600);
  const first = cleanLine(friendName, 40).split(" ")[0];
  const lines = [
    first ? `Hi ${first},` : "Hi,", "",
    "I came across this job and thought of you:", "",
    `${title} at ${employer}`,
    place ? `Where: ${place}` : "",
    link ? `Link: ${link}` : "(No link available. Search the title and company.)",
    "",
    cleanNote,
    cleanNote ? "" : "",
    "Please check the posting yourself before you apply. Jobs close and some listings are not real.",
    "",
    "Sent from my own email. Nothing here is automatic.",
  ];
  const body = lines.filter((l, i, a) => !(l === "" && a[i - 1] === "")).join("\n");
  const subject = `Job idea: ${title} at ${employer}`.slice(0, 150);
  const q = (s: string) => encodeURIComponent(s);
  const email = EMAIL_RE.test(to) ? to : "";
  return {
    to: email, subject, body,
    gmailUrl: `https://mail.google.com/mail/?view=cm&fs=1${email ? `&to=${q(email)}` : ""}&su=${q(subject)}&body=${q(body)}`,
    mailtoUrl: `mailto:${email ? q(email) : ""}?subject=${q(subject)}&body=${q(body)}`,
  };
}
