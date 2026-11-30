import type { TargetMatch } from "./targets.js";

export type SponsorshipSignal = "offered" | "not_offered" | "unknown";

export interface SponsorshipInfo {
  signal: SponsorshipSignal;
  evidence: string[];
  designatedEmployer: string | null; // official list label if matched
}

const POSITIVE = [
  /visa sponsorship (is )?(available|provided|offered)/i,
  /(we|company) ((will|can|do|does) )?(provide|offer|sponsor)s? ?(visa |work )?(sponsor|permit|visa)?/i,
  /sponsorship (is )?(available|provided|offered)/i,
  /\bLMIA\b/i,
  /relocation (assistance|package|support|allowance)/i,
  /(will|can) (support|assist with) (your )?(work )?(visa|permit|relocation|immigration)/i,
  /atlantic immigration/i,
  /open to (international|overseas) (candidates|applicants)/i,
];
const NEGATIVE = [
  /(no|not|unable to|cannot|can't|won't|will not|do not|does not) (provide |offer |able to )?(visa )?sponsor/i,
  /without (the need for )?(visa )?sponsorship/i,
  /must (already )?(be|have) (legally )?(authori[sz]ed|eligible|entitled|permitted) to work/i,
  /(valid|existing|current) work (permit|authori[sz]ation|visa|rights)/i,
  /citizens? (or|and) permanent residents? only/i,
  /\bcitizenship required\b/i,
  /security clearance/i,
];

/** Reads the job text for sponsorship wording and combines it with the official designated-employer lists. */
export function sponsorshipCheck(description: string, target: TargetMatch | null): SponsorshipInfo {
  const evidence: string[] = [];
  let pos = 0;
  let neg = 0;
  // Remove negated phrases first so "no sponsorship available" is not read as a positive.
  let positiveText = description;
  for (const re of NEGATIVE) positiveText = positiveText.replace(new RegExp(re.source, "gi"), " ");
  for (const re of POSITIVE) {
    const m = positiveText.match(re);
    if (m) { pos += 1; evidence.push(`Mentions: "${m[0]}"`); }
  }
  for (const re of NEGATIVE) {
    const m = description.match(re);
    if (m) { neg += 1; evidence.push(`Warning: "${m[0]}"`); }
  }
  if (target) evidence.push(`Employer is on the official list: ${target.label}`);
  let signal: SponsorshipSignal = "unknown";
  if (neg > 0 && pos === 0 && !target) signal = "not_offered";
  else if (pos > 0 || target) signal = neg > 0 && pos === 0 ? "unknown" : "offered";
  return { signal, evidence, designatedEmployer: target?.label ?? null };
}
