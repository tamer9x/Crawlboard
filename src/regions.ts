/** Search regions. A job text is matched against these words to decide which region(s) it belongs to. */
export interface Region { id: string; label: string; words: RegExp; }

const w = (s: string) => new RegExp(`\\b(?:${s})\\b`, "i");

export const REGIONS: Region[] = [
  { id: "canada", label: "Canada", words: w("canada|canadian|ontario|quebec|british columbia|alberta|manitoba|saskatchewan|nova scotia|new brunswick|newfoundland|prince edward island|toronto|vancouver|montreal|ottawa|calgary|edmonton|halifax|winnipeg|north america|americas") },
  { id: "usa", label: "USA & Mexico", words: w("united states|usa|u\\.s\\.a?\\.?|us|america|american|new york|california|texas|florida|washington|illinois|colorado|massachusetts|seattle|austin|boston|chicago|san francisco|atlanta|denver|mexico|north america|americas") },
  { id: "uk_ireland", label: "UK & Ireland", words: w("united kingdom|uk|england|scotland|wales|northern ireland|ireland|london|dublin|manchester|edinburgh|europe|european|emea") },
  { id: "west_europe", label: "Western Europe", words: w("germany|france|netherlands|belgium|luxembourg|switzerland|austria|berlin|paris|amsterdam|munich|brussels|zurich|europe|european|emea|eu") },
  { id: "south_europe", label: "Southern Europe", words: w("spain|portugal|italy|greece|malta|cyprus|madrid|barcelona|lisbon|rome|milan|athens|europe|european|emea|eu") },
  { id: "north_east_europe", label: "Northern & Eastern Europe", words: w("sweden|norway|denmark|finland|iceland|estonia|latvia|lithuania|poland|czech(?:ia)?|slovakia|hungary|romania|bulgaria|croatia|serbia|ukraine|warsaw|prague|stockholm|copenhagen|oslo|helsinki|bucharest|europe|european|emea|eu") },
  { id: "gcc", label: "GCC (UAE, Saudi, Qatar...)", words: w("uae|united arab emirates|dubai|abu dhabi|sharjah|saudi(?: arabia)?|riyadh|jeddah|qatar|doha|kuwait|bahrain|oman|muscat|gcc|mena|middle east|emea") },
  { id: "mena", label: "Middle East & N. Africa", words: w("egypt|cairo|jordan|amman|lebanon|beirut|morocco|casablanca|tunisia|algeria|iraq|turkey|t[uü]rkiye|istanbul|israel|mena|middle east|north africa|emea") },
  { id: "anz", label: "Australia & NZ", words: w("australia|australian|new zealand|sydney|melbourne|brisbane|perth|canberra|adelaide|auckland|wellington|apac|anz") },
  { id: "worldwide", label: "Worldwide", words: w("worldwide|anywhere|global|globally|any location|work from anywhere|fully remote anywhere") },
];

export const REGION_IDS = REGIONS.map((r) => r.id);
export const MAX_REGIONS = 2;

/** Which regions a job location text belongs to (may be several). */
export function jobRegions(text: string): string[] {
  const t = text.trim();
  if (!t) return [];
  return REGIONS.filter((r) => r.words.test(t)).map((r) => r.id);
}

export function cleanRegions(input: unknown): string[] {
  const list = Array.isArray(input) ? input.map((x) => String(x)) : [];
  return [...new Set(list.filter((x) => REGION_IDS.includes(x)))].slice(0, MAX_REGIONS);
}

export interface LocationResult { score: number; regions: string[]; inScope: boolean; }

/**
 * Decides whether a job is inside the search scope.
 * - Matches one of your own places (city or country): 100.
 * - Matches a region you selected: 85.
 * - Remote and says "worldwide/anywhere": 80. Remote with no place named: 70.
 * - Anything else is out of scope (saved but hidden): 15.
 */
export function classifyLocation(
  job: { location: string; country: string; remote: boolean },
  p: { locations: string[]; remoteOk: boolean },
  selected: string[],
): LocationResult {
  const text = `${job.location} ${job.country}`.trim();
  const lower = text.toLowerCase();
  const regions = jobRegions(text);
  if (!lower) return { score: 50, regions, inScope: true };
  if (p.locations.some((l) => l.trim() && lower.includes(l.toLowerCase().trim()))) return { score: 100, regions, inScope: true };
  if (regions.some((r) => selected.includes(r))) return { score: 85, regions, inScope: true };
  if (job.remote && p.remoteOk) {
    if (regions.includes("worldwide")) return { score: 80, regions, inScope: true };
    if (!regions.length && !/\b(india|asia|latam|latin america|brazil|argentina|colombia|philippines|pakistan|nigeria|africa|china|japan|singapore|indonesia)\b/i.test(text)) return { score: 70, regions, inScope: true };
  }
  return { score: 15, regions, inScope: false };
}
