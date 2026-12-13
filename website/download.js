// Keep the static platform picker when the browser withholds CPU information.
const ua = navigator.userAgent;
const hints = navigator.userAgentData;
const mobile = hints?.mobile || /Android|Mobile|iPhone|iPad|CrOS/.test(ua)
  || (navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1);
const platform = hints?.platform || (/Windows NT/.test(ua) ? "Windows"
  : /Macintosh/.test(ua) ? "macOS" : /Linux/.test(ua) ? "Linux" : "");

if (!mobile && ["macOS", "Windows", "Linux"].includes(platform)) {
  let cpu;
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

  if (cpu) {
    // Pin the same verified release as the six non-JS links on both homepages.
    const version = "1.0.5";
    const file = {
      macOS: `codex-mixin-${version}-${cpu}-apple-darwin.dmg`,
      Windows: `codex-mixin-${version}-windows-${cpu}-setup.exe`,
      Linux: `codex-mixin-app-${version}-${cpu}-unknown-linux-gnu.tar.gz`,
    }[platform];
    for (const link of document.querySelectorAll("[data-download]")) {
      link.href = `https://github.com/Edward-lyz/codex-mixin/releases/download/v${version}/${file}`;
    }
    const label = document.querySelector("[data-platform]");
    if (label) {
      const chip = platform === "macOS"
        ? (cpu === "aarch64" ? "Apple silicon" : "Intel")
        : (cpu === "aarch64" ? "ARM64" : "x64");
      label.textContent = `${platform} · ${chip} · v${version}`;
    }
  }
}
