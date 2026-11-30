import { lookup } from "node:dns/promises";
import { isIP } from "node:net";

export function isPrivateAddress(ip: string): boolean {
  if (isIP(ip) === 6) {
    const l = ip.toLowerCase();
    return (
      l === "::1" || l.startsWith("fc") || l.startsWith("fd") || l.startsWith("fe80") ||
      l.startsWith("::ffff:127.") || l.startsWith("::ffff:10.") || l.startsWith("::ffff:192.168.") ||
      l.startsWith("::ffff:169.254.")
    );
  }
  const [a, b] = ip.split(".").map(Number);
  return (
    a === 10 || a === 127 || a === 0 || (a === 169 && b === 254) ||
    (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168) || (a === 100 && b >= 64 && b <= 127)
  );
}

export async function isSafePublicUrl(url: string): Promise<boolean> {
  try {
    const u = new URL(url);
    if (u.protocol !== "https:" && u.protocol !== "http:") return false;
    if (isIP(u.hostname)) return !isPrivateAddress(u.hostname);
    const addrs = await lookup(u.hostname, { all: true });
    return addrs.length > 0 && addrs.every((a) => !isPrivateAddress(a.address));
  } catch {
    return false;
  }
}

export interface PageResult {
  status: number;
  finalUrl: string;
  body: string;
}

/** Fetch a public web page. Refuses private addresses, follows up to 4 redirects, 8 s timeout, 1.5 MB cap. */
export async function fetchPage(url: string, init?: { accept?: string }): Promise<PageResult | null> {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 8000);
  try {
    let current = url;
    for (let hop = 0; hop < 5; hop += 1) {
      if (!(await isSafePublicUrl(current))) return null;
      const res = await fetch(current, {
        signal: ctrl.signal,
        redirect: "manual",
        headers: {
          "user-agent": "Crawlboard/0.1 (personal job search; contact: local user)",
          accept: init?.accept ?? "text/html,application/xhtml+xml",
        },
      });
      if (res.status >= 300 && res.status < 400) {
        const loc = res.headers.get("location");
        if (!loc) return { status: res.status, finalUrl: current, body: "" };
        current = new URL(loc, current).toString();
        continue;
      }
      const buf = await res.arrayBuffer();
      return { status: res.status, finalUrl: current, body: new TextDecoder().decode(buf.slice(0, 1_500_000)) };
    }
    return null;
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
  }
}

/** Fetch JSON from a known public API host. */
export async function fetchJson<T>(url: string): Promise<{ status: number; data: T | null }> {
  const page = await fetchPage(url, { accept: "application/json" });
  if (!page) return { status: 0, data: null };
  try {
    return { status: page.status, data: JSON.parse(page.body) as T };
  } catch {
    return { status: page.status, data: null };
  }
}
