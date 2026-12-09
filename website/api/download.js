// Sends visitors straight to the newest Voxi DMG. GitHub's API allows only 60
// unauthenticated requests an hour per IP, so the lookup happens here, not in
// the browser, and Vercel's CDN caches the answer for everyone.
//   GET /download          -> 302 to the DMG (or the releases page if unknown)
//   GET /download?info=1   -> {"version": "0.1.4"}

const RELEASES_PAGE = "https://github.com/ruck-syu/Voxi/releases/latest";
const DMG = /^Voxi_[\w.-]+\.dmg$/;
// Five minutes fresh at the CDN, then served stale for a day while it refreshes.
const CACHED = "public, max-age=0, s-maxage=300, stale-while-revalidate=86400";
// A failed lookup is retried after a minute instead of pinning the fallback.
const FALLBACK = "public, max-age=0, s-maxage=60";

export async function latestDmg({ env = process.env, fetch = globalThis.fetch } = {}) {
  const repo = /^[\w-]+\/[\w.-]+$/.test(env.COMMAND_REQUESTS_REPO ?? "") ? env.COMMAND_REQUESTS_REPO : "ruck-syu/Voxi";
  const headers = { Accept: "application/vnd.github+json", "User-Agent": "voxi-website" };
  // Optional: any token raises the limit to 5,000 an hour. Never logged.
  if (env.GITHUB_TOKEN_COMMAND_REQUESTS) headers.Authorization = `Bearer ${env.GITHUB_TOKEN_COMMAND_REQUESTS}`;
  try {
    const res = await fetch(`https://api.github.com/repos/${repo}/releases/latest`, { headers });
    if (!res.ok) return null;
    const release = await res.json();
    const asset = release.assets?.find((a) => DMG.test(a.name ?? ""));
    const url = asset?.browser_download_url;
    if (typeof url !== "string" || !url.startsWith(`https://github.com/${repo}/releases/download/`)) return null;
    return { url, version: String(release.tag_name ?? "").replace(/^v/, "") };
  } catch {
    return null;
  }
}

export function createHandler(options) {
  return async function handler(req, res) {
    const found = await latestDmg(options);
    res.setHeader("Cache-Control", found ? CACHED : FALLBACK);
    if (req.query?.info !== undefined) {
      return res.status(found ? 200 : 503).json({ version: found?.version ?? null });
    }
    res.setHeader("Location", found?.url ?? RELEASES_PAGE);
    return res.status(302).end();
  };
}

export default createHandler();
