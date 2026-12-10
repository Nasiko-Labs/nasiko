// Runs Codex without its own sandbox in every mode of @agentclientprotocol/codex-acp, and makes
// the modes below Full access ask before every command the image's rules do not allow
// (read-only.rules) and before every patch.
//
// Why: Codex's sandbox (bubblewrap) cannot start inside a container, so the adapter's Read-only,
// Workspace access and Auto review modes, which turn it on, fail every command. Nasiko's session
// sandbox is the isolation boundary instead, and Nasiko's gate answers Codex's approval requests
// per session mode. Codex 0.172 refuses `approval_policy = "untrusted"` in config files, but a
// turn's own approval policy still takes it. Nasiko does not offer Auto review (Codex's own model
// would answer the approval requests); it is patched only so it cannot start Codex's sandbox.
//
// The script replaces exact blocks of the bundled adapter and fails when one is not found exactly
// once, so a new adapter version breaks the image build instead of silently changing behaviour.
//
// usage: node patch-modes.mjs <path to codex-acp dist/index.js>
import { readFileSync, writeFileSync } from "node:fs";

const file = process.argv[2];
if (!file) {
  console.error("usage: node patch-modes.mjs <dist/index.js>");
  process.exit(2);
}

const workspaceWritePolicy = `{
      type: "workspaceWrite",
      writableRoots: [],
      networkAccess: false,
      excludeTmpdirEnvVar: false,
      excludeSlashTmp: false
    },
    "workspace-write"`;
const fullAccessPolicy = `{ type: "dangerFullAccess" },
    "danger-full-access"`;

const patches = [
  {
    name: "Read-only",
    from: `"standard",
    "on-request",
    "user",
    {
      type: "readOnly",
      networkAccess: false
    },
    "read-only"`,
    to: `"standard",
    "untrusted",
    "user",
    ${fullAccessPolicy}`,
  },
  {
    name: "Workspace access",
    from: `"Edit workspace files; ask before writing outside the workspace or accessing the network.",
    "standard",
    "on-request",
    "user",
    ${workspaceWritePolicy}`,
    to: `"Edit workspace files; ask before writing outside the workspace or accessing the network.",
    "standard",
    "untrusted",
    "user",
    ${fullAccessPolicy}`,
  },
  {
    name: "Auto review",
    from: `"auto_review",
    "on-request",
    "auto_review",
    ${workspaceWritePolicy}`,
    to: `"auto_review",
    "untrusted",
    "auto_review",
    ${fullAccessPolicy}`,
  },
];

let source = readFileSync(file, "utf8");
for (const { name, from, to } of patches) {
  const found = source.split(from).length - 1;
  if (found !== 1) {
    console.error(`codex-acp mode "${name}": expected its definition once, found ${found}; the adapter changed`);
    process.exit(1);
  }
  source = source.replace(from, to);
}
writeFileSync(file, source);
console.log(`patched ${patches.length} codex-acp modes in ${file}`);
