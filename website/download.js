// Keep the static platform picker when the browser withholds CPU information.
const ua = navigator.userAgent;
const hints = navigator.userAgentData;
const mobile = hints?.mobile || /Android|Mobile|iPhone|iPad|CrOS/.test(ua)
  || (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1);
const platform = hints?.platform || (/Windows NT/.test(ua) ? "Windows"
  : /Macintosh/.test(ua) ? "macOS" : /Linux/.test(ua) ? "Linux" : "");

let cpu;
if (!mobile && ["macOS", "Windows", "Linux"].includes(platform)) {
  if (hints?.getHighEntropyValues) {
    try {
      const { architecture, bitness, wow64 } = await hints.getHighEntropyValues(
        ["architecture", "bitness", "wow64"]
      );
      if (bitness === "64" || wow64) {
        if (architecture === "arm") cpu = "aarch64";
        if (architecture === "x86") cpu = "x86_64";
      }
    } catch {
      // The browser denied access. The original links still work without hints.
    }
  } else if (/\b(aarch64|arm64)\b/i.test(ua)) {
    cpu = "aarch64";
  } else if (platform !== "macOS" && /\b(x86_64|Win64|WOW64|x64)\b/i.test(ua)) {
    // "Intel Mac OS X" is also reported by Apple silicon browsers.
    cpu = "x86_64";
  }
}

const repo = "Edward-lyz/codex-mixin";
const releases = `https://github.com/${repo}/releases/download`;
// Keep this fallback in sync with the no-JS links in index.html and en/index.html.
const fallback = "1.0.5";
const files = new Map();
for (const arch of ["aarch64", "x86_64"]) {
  files.set(`macOS-${arch}`, `codex-mixin-{version}-${arch}-apple-darwin.dmg`);
  files.set(`Windows-${arch}`, `codex-mixin-{version}-windows-${arch}-setup.exe`);
  files.set(`Linux-${arch}`, `codex-mixin-app-{version}-${arch}-unknown-linux-gnu.tar.gz`);
}
const selected = files.get(`${platform}-${cpu}`);
const buttons = document.querySelectorAll("[data-download]");
const label = document.querySelector("[data-platform]");
const chip = platform === "macOS"
  ? (cpu === "aarch64" ? "Apple silicon" : "Intel")
  : (cpu === "aarch64" ? "ARM64" : "x64");
if (selected) {
  const url = `${releases}/v${fallback}/${selected.replace("{version}", fallback)}`;
  for (const link of buttons) link.href = url;
  if (label) label.textContent = `${platform} · ${chip} · v${fallback}`;
}

try {
  // Stop waiting after five seconds; the verified fallback remains usable.
  const response = await fetch(`https://api.github.com/repos/${repo}/releases/latest`, {
    signal: AbortSignal.timeout(5000),
    referrerPolicy: "no-referrer",
  });
  if (!response.ok) throw new Error(`GitHub HTTP ${response.status}`);
  const { tag_name: tag, draft, prerelease, assets } = await response.json();
  if (draft || prerelease || !/^v\d+\.\d+\.\d+$/.test(tag)) {
    throw new Error("Unexpected release tag");
  }

  // A release can become visible while its files are still uploading. Switch as a set.
  const uploaded = new Set();
  for (const asset of assets) {
    if (asset.state === "uploaded" && asset.size > 0) uploaded.add(asset.browser_download_url);
  }
  const links = new Map();
  for (const file of files.values()) {
    const url = `${releases}/${tag}/${file.replace("{version}", tag.slice(1))}`;
    if (!uploaded.has(url)) throw new Error(`Incomplete desktop release ${tag}`);
    links.set(`${releases}/v${fallback}/${file.replace("{version}", fallback)}`, url);
  }
  const targets = document.querySelectorAll(
    "#downloads .packages a[href*='/releases/download/'], [data-download][href*='/releases/download/']"
  );
  for (const link of targets) {
    if (!links.has(link.href)) throw new Error("Unexpected desktop download link");
  }
  for (const link of targets) link.href = links.get(link.href);
  const versionLabel = document.querySelector("[data-version]");
  if (versionLabel) versionLabel.textContent = tag;
  if (selected && label) label.textContent = `${platform} · ${chip} · ${tag}`;
} catch (error) {
  console.warn("Using the bundled desktop release:", error.message);
}
