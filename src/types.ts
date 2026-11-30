export type Ats = "greenhouse" | "lever" | "ashby";

/** A job as returned by any source, before it is stored. */
export interface RawJob {
  source: string; // e.g. "greenhouse:stripe", "adzuna:ca", "manual"
  extId: string;
  title: string;
  employer: string;
  location: string;
  country: string; // "Canada" | "Australia" | "UAE" | ""
  remote: boolean;
  url: string;
  applyUrl: string;
  description: string;
  salaryMin?: number | null;
  salaryMax?: number | null;
  currency?: string;
  postedAt: string | null; // ISO date
  /** True when the posting was read live from the employer's own job system. */
  liveFromEmployer: boolean;
}

export interface Profile {
  name: string;
  email: string;
  phone: string;
  linkedin: string;
  city: string;
  cvText: string;
  targetTitles: string[]; // e.g. ["senior project manager", "program manager"]
  excludeTitles: string[]; // e.g. ["director", "product manager", "intern"]
  locations: string[]; // e.g. ["canada", "dubai", "australia"]
  remoteOk: boolean;
  rules?: Partial<Rules>;
  minSalary: number | null; // yearly, in any currency; compared loosely
  noticePeriod: string;
  expectedSalary: string;
  workAuthorization: string;
  languages: string;
}

export interface Rules {
  languages: string[]; // languages you do NOT speak: jobs that require them are marked red
  office: "any" | "hybrid" | "remote";
  maxOfficeDays: number;
  needsSponsorship: boolean; // you need the employer to sponsor a work permit
  rightToWorkIn: string[]; // region ids where you already have the right to work
  skipClearance: boolean;
}
export const DEFAULT_RULES: Rules = { languages: [], office: "any", maxOfficeDays: 3, needsSponsorship: true, rightToWorkIn: [], skipClearance: true };
export const getRules = (p: { rules?: Partial<Rules> }): Rules => ({ ...DEFAULT_RULES, ...(p.rules ?? {}) });

export const EMPTY_PROFILE: Profile = {
  name: "", email: "", phone: "", linkedin: "", city: "", cvText: "",
  targetTitles: [
    "senior project manager", "program manager", "it project manager",
    "technical project manager", "delivery manager",
  ],
  excludeTitles: ["intern", "junior", "associate", "assistant", "coordinator", "director", "product manager"],
  locations: ["canada", "united arab emirates", "dubai", "australia"],
  remoteOk: true,
  minSalary: null,
  noticePeriod: "", expectedSalary: "", workAuthorization: "", languages: "",
};

export interface ScoreBreakdown {
  skills: number | null; // from AI (0-100), null if not AI-scored
  title: number;
  location: number;
  employer: number;
  salary: number;
}

export const WEIGHTS = { skills: 0.45, title: 0.2, location: 0.15, employer: 0.1, salary: 0.1 } as const;
