import { config } from "./config.js";
import { type Db, getSetting } from "./db.js";

export class LlmError extends Error {}

export function geminiKey(db: Db): string | null {
  return (getSetting(db, "gemini_key") ?? process.env.GEMINI_API_KEY ?? "").trim() || null;
}

let discovered: string | null = null;
const TIMEOUT_MS = 25_000; // model list and key check
const GEN_TIMEOUT_MS = 40_000; // one answer from one model

/** Short, safe text from a Google error body (never contains the key). */
async function googleReason(res: Response, key: string): Promise<string> {
  try {
    const d = (await res.json()) as { error?: { message?: string; status?: string } };
    const m = `${d.error?.status ?? ""} ${d.error?.message ?? ""}`.replace(key, "***").replace(/\s+/g, " ").trim();
    return m.slice(0, 220);
  } catch { return ""; }
}

/** Asks Google which models this key can use (newest stable "flash" first) and why, if it cannot. */
export async function checkKey(key: string): Promise<{ ok: boolean; models: string[]; message: string }> {
  let res: Response;
  try { res = await fetch("https://generativelanguage.googleapis.com/v1beta/models?pageSize=200", { headers: { "x-goog-api-key": key }, signal: AbortSignal.timeout(TIMEOUT_MS) }); }
  catch { return { ok: false, models: [], message: "Could not reach Google within 25 seconds. Check the internet connection, VPN or company firewall." }; }
  if (!res.ok) {
    const why = await googleReason(res, key);
    return { ok: false, models: [], message: res.status === 400 || res.status === 403 ? `Google rejected this key (${res.status}). ${why || "Check that it was copied completely."}` : `Google answered ${res.status}. ${why}`.trim() };
  }
  const data = (await res.json()) as { models?: { name: string; supportedGenerationMethods?: string[] }[] };
  const names = (data.models ?? []).filter((m) => m.supportedGenerationMethods?.includes("generateContent")).map((m) => m.name.replace(/^models\//, ""));
  const ok = names.filter((n) => /flash/.test(n) && !/(lite|image|tts|live|audio|thinking|exp|8b|vision|robotics|computer|native)/.test(n));
  const ver = (n: string) => Number((n.match(/(\d+(?:\.\d+)?)/) ?? [])[1] ?? 0);
  const stable = ok.filter((n) => !/preview/.test(n));
  const lite = names.filter((n) => /flash-lite/.test(n) && !/preview/.test(n));
  const rank = (n: string) => (lite.includes(n) ? 2 : /preview/.test(n) ? 1 : 0);
  const models = [...new Set([...stable, ...ok, ...lite])].sort((x, y) => rank(x) - rank(y) || ver(y) - ver(x) || x.length - y.length);
  return models.length ? { ok: true, models, message: "Key accepted by Google." } : { ok: false, models: [], message: "The key works but Google lists no text models for it." };
}

export async function listModels(key: string): Promise<string[]> { return (await checkKey(key)).models; }

export async function discoverModel(key: string): Promise<string | null> {
  return (await listModels(key))[0] ?? null;
}

/** Forget the automatically chosen model (called whenever the key or model is saved). */
export function resetModelChoice(): void { discovered = null; }

/** The model in use: what you typed in Settings always wins, otherwise the automatic choice, otherwise the default. */
export function currentModel(db: Db): string {
  const saved = (getSetting(db, "gemini_model") ?? "").trim();
  return saved || discovered || config.geminiModel;
}

export type Generator = (prompt: string, opts?: { json?: boolean }) => Promise<string>;

/** Calls Google Gemini. Only the prompt text is sent; nothing else leaves your PC. */
export function makeGemini(db: Db): Generator {
  return async (prompt, opts) => {
    const key = geminiKey(db);
    if (!key) throw new LlmError("No Gemini API key set. Add it in Settings.");
    const saved = (getSetting(db, "gemini_model") ?? "").trim();
    const queue: string[] = [saved || discovered || config.geminiModel];
    let triedList = false;
    let lastReason = "";
    const slow: string[] = [];
    for (let step = 0; step < 6 && queue.length; step += 1) {
      const model = queue[0];
      let res: Response | null = null;
      let timedOut = false;
      for (let attempt = 0; attempt < 3; attempt += 1) {
        try {
          res = await fetch(`https://generativelanguage.googleapis.com/v1beta/models/${encodeURIComponent(model)}:generateContent`, {
            method: "POST",
            headers: { "content-type": "application/json", "x-goog-api-key": key },
            signal: AbortSignal.timeout(GEN_TIMEOUT_MS),
            body: JSON.stringify({ contents: [{ role: "user", parts: [{ text: prompt }] }], generationConfig: { temperature: 0.4, ...(opts?.json ? { responseMimeType: "application/json" } : {}) } }),
          });
        } catch (e) {
          const err = e as { name?: string; cause?: { code?: string }; message?: string };
          if (err.name === "TimeoutError" || err.name === "AbortError") { res = null; timedOut = true; break; }
          throw new LlmError(`Could not connect to Google (${err.cause?.code ?? err.message ?? "unknown error"}). Check the internet connection, VPN or company firewall, then try again.`);
        }
        if (res.status === 429 || res.status >= 500) { lastReason = await googleReason(res, key); await new Promise((r) => setTimeout(r, 1500 * (attempt + 1))); res = null; continue; }
        break;
      }
      if (timedOut) { // Google reached, but this model did not answer in time: try the next model once
        slow.push(model); queue.shift();
        if (!triedList) { triedList = true; queue.push(...(await listModels(key)).filter((m) => !slow.includes(m)).slice(0, 3)); }
        continue;
      }
      if (!res) throw new LlmError(`Gemini is busy or your free limit is used up. Try again later.${lastReason ? ` Google said: ${lastReason}` : ""}`);
      if (res.ok) {
        if (!saved || model !== saved) discovered = model;
        const data = (await res.json()) as { candidates?: { content?: { parts?: { text?: string }[] } }[] };
        const text = data.candidates?.[0]?.content?.parts?.map((p) => p.text ?? "").join("") ?? "";
        if (!text) throw new LlmError("Gemini returned an empty answer.");
        return text;
      }
      const reason = await googleReason(res, key);
      const modelProblem = res.status === 404 || (res.status === 400 && /model|not found|not supported/i.test(reason) && !/api key/i.test(reason));
      if (modelProblem) { // this model name does not work for the key: try the models Google says it can use
        queue.shift();
        if (!triedList) { triedList = true; queue.push(...(await listModels(key)).filter((m) => m !== model).slice(0, 4)); }
        lastReason = reason;
        continue;
      }
      throw new LlmError(`Gemini refused the request (${res.status}). ${reason || "Check the API key in Settings."}`);
    }
    if (slow.length) throw new LlmError(`Google is reachable but did not answer in time on: ${slow.join(", ")}. The models are busy or slow right now. Pick a different model in Settings or try again in a few minutes.`);
    throw new LlmError(`Gemini has no model that works for this key. ${lastReason ? `Google said: ${lastReason}` : "Check the key in Settings."}`);
  };
}

export function parseJsonLoose<T>(text: string): T | null {
  const cleaned = text.replace(/^```(?:json)?\s*/i, "").replace(/```\s*$/, "").trim();
  try {
    return JSON.parse(cleaned) as T;
  } catch {
    const m = cleaned.match(/\{[\s\S]*\}/);
    if (!m) return null;
    try {
      return JSON.parse(m[0]) as T;
    } catch {
      return null;
    }
  }
}
