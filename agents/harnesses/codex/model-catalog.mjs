// Builds the model catalog this image's Codex reads (`model_catalog_json`, set in
// /etc/codex/config.toml): Codex's own bundled catalog, plus one catch-all entry.
//
// Codex sends "Model metadata for `<model>` not found. Defaulting to fallback metadata" as a
// warning on every turn whose model is not in its catalog, and codex-acp relays each warning as
// reply text, so every reply from a model Codex does not know (any model the LLM router serves
// under a name outside Codex's list) began with that sentence. Codex matches a model to the
// catalog entry whose slug is the longest prefix of its name, so an entry with an empty slug
// answers for every model no bundled entry does, and a bundled model keeps its own entry.
//
// The catch-all carries what Codex's own fallback would (`model_info_from_slug` in
// codex-rs/models-manager/src/model_info.rs at the image's Codex release, rust-v0.172.0), its base
// instructions (prompt.md) as the model's instruction template included, so the warning is all
// that changes. Codex takes the slug from the model it was asked for, and the entry stays out of
// the model picker (`visibility: none`). Fields the fallback leaves at their defaults are left
// out, as Codex serializes them.
//
// Usage: node model-catalog.mjs <bundled models.json> <prompt.md> <output>
import { readFileSync, writeFileSync } from "node:fs";

const [bundledPath, promptPath, outputPath] = process.argv.slice(2);
if (!outputPath) {
  throw new Error("usage: node model-catalog.mjs <models.json> <prompt.md> <output>");
}

const bundled = JSON.parse(readFileSync(bundledPath, "utf8"));
if (!Array.isArray(bundled.models) || bundled.models.length === 0) {
  throw new Error(`${bundledPath} holds no models`);
}
const baseInstructions = readFileSync(promptPath, "utf8");
if (baseInstructions.trim() === "") {
  throw new Error(`${promptPath} is empty`);
}

const catchAll = {
  slug: "",
  display_name: "Model from the Nasiko LLM router",
  description: null,
  supported_reasoning_levels: [],
  shell_type: "unified_exec",
  visibility: "none",
  supported_in_api: true,
  priority: 99,
  additional_speed_tiers: [],
  service_tiers: [],
  availability_nux: null,
  upgrade: null,
  model_messages: { instructions_template: baseInstructions },
  include_skills_usage_instructions: false,
  include_plugin_usage_instructions: false,
  include_apps_usage_instructions: false,
  default_reasoning_summary: "auto",
  support_verbosity: false,
  default_verbosity: null,
  apply_patch_tool_type: null,
  web_search_tool_type: "text",
  truncation_policy: { mode: "bytes", limit: 10000 },
  supports_image_detail_original: false,
  context_window: 272000,
  max_context_window: 272000,
  effective_context_window_percent: 95,
  experimental_supported_tools: [],
  input_modalities: ["text", "image"],
  supports_search_tool: false,
  supports_experimental_context: false,
  use_responses_lite: false,
  supports_reasoning_effort_updates: false,
  node_repl_auto_review_required: false,
  node_repl_disabled: false,
};

writeFileSync(outputPath, JSON.stringify({ models: [...bundled.models, catchAll] }));
