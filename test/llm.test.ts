import { afterEach, expect, it, vi } from "vitest";
import { discoverModel } from "../src/llm.js";
afterEach(() => vi.unstubAllGlobals());
it("picks the newest stable flash model that can generate text", async () => {
  const models = ["gemini-2.0-flash", "gemini-2.5-flash", "gemini-2.5-flash-lite", "gemini-2.5-flash-image", "gemini-3-flash-preview", "gemini-2.5-pro"].map((n) => ({ name: `models/${n}`, supportedGenerationMethods: ["generateContent"] }));
  vi.stubGlobal("fetch", async () => ({ ok: true, json: async () => ({ models }) }));
  expect(await discoverModel("k")).toBe("gemini-2.5-flash");
});
it("returns null when the list call fails", async () => {
  vi.stubGlobal("fetch", async () => ({ ok: false }));
  expect(await discoverModel("k")).toBeNull();
});

import { checkKey } from "../src/llm.js";
it("explains why a key is rejected and lists models when it works", async () => {
  vi.stubGlobal("fetch", async () => ({ ok: false, status: 400, json: async () => ({ error: { status: "INVALID_ARGUMENT", message: "API key not valid." } }) }));
  const bad = await checkKey("k");
  expect(bad.ok).toBe(false); expect(bad.message).toContain("rejected");
  vi.stubGlobal("fetch", async () => ({ ok: true, status: 200, json: async () => ({ models: [{ name: "models/gemini-3.8-flash", supportedGenerationMethods: ["generateContent"] }, { name: "models/gemini-3.5-flash", supportedGenerationMethods: ["generateContent"] }] }) }));
  const good = await checkKey("k");
  expect(good.ok).toBe(true); expect(good.models[0]).toBe("gemini-3.8-flash");
});

import { makeGemini } from "../src/llm.js";
import { openDb } from "../src/db.js";
it("tries another model when one does not answer in time", async () => {
  process.env.DATA_DIR = (await import("node:fs")).mkdtempSync((await import("node:path")).join((await import("node:os")).tmpdir(), "fxl-"));
  const db = openDb(":memory:");
  db.prepare("INSERT INTO settings (k, v) VALUES ('gemini_key','k')").run();
  let calls = 0;
  vi.stubGlobal("fetch", async (url: string) => {
    if (String(url).includes("generateContent")) { calls += 1; if (calls === 1) { const e = new Error("t"); e.name = "TimeoutError"; throw e; } return { ok: true, status: 200, json: async () => ({ candidates: [{ content: { parts: [{ text: "OK" }] } }] }) }; }
    return { ok: true, status: 200, json: async () => ({ models: [{ name: "models/gemini-3.5-flash", supportedGenerationMethods: ["generateContent"] }] }) };
  });
  expect(await makeGemini(db)("hi")).toBe("OK");
  expect(calls).toBe(2);
});
