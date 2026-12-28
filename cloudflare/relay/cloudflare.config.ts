import { bindings, defineConfig, exports, triggers } from "cf/config";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";

// A path route leaves the existing website and DNS configuration untouched.
const name = "codex-mixin-relay";
export default defineConfig({
  worker: {
    name,
    compatibilityDate: "2026-12-17",
    entrypoint: "src/index.js",
    workersDev: false,
    observability: {
      enabled: false,
      logs: { enabled: false },
      traces: { enabled: false },
      issues: { enabled: false },
    },
    exports: { Relay: exports.durableObject({ storage: "sqlite" }) },
    env: {
      ROOMS: bindings.durableObject({ worker: name, exportName: "Relay" }),
      SOURCE_SHA256: bindings.text(
        createHash("sha256").update(readFileSync("src/index.js")).digest("hex"),
      ),
    },
    triggers: [
      triggers.fetch({
        pattern: "mixin.edwardlyz.top/_mixin/*",
        zone: "edwardlyz.top",
      }),
    ],
  },
});
