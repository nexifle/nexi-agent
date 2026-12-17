#!/usr/bin/env bash
# Seed a scratch config.toml that exercises every B1 model-settings field.
#
# Intentionally uses the legacy nested-header format (plus redundant
# `enabled = true`) so QA step 4 verifies backward-compatible load and step 6
# verifies pruning of `enabled = true` and migration of the changed model to the
# canonical strict TOML 1.0 inline/dotted layout on save. (Step 10a seeds the
# canonical mixed-`models` layout directly.)
#
# usage: seed-config.sh CONFIG_PATH BASE_URL [PROVIDER] [MODEL]
#
#   CONFIG_PATH  where to write, e.g. "$NEXI_QA_HOME/.config/nexi-agent/config.toml"
#   BASE_URL     provider base URL, e.g. http://127.0.0.1:PORT/v1
#   PROVIDER     provider key (default qa-mock)
#   MODEL        model id with the full settings table (default mock-model-2)
#
# The key is referenced through api_key_env = NEXI_QA_KEY, so no secret is
# written by this script; export NEXI_QA_KEY in the app's environment instead.
# The file is written atomically enough for QA and chmod 600, matching what
# Config::save produces.
set -euo pipefail

CONFIG="${1:?usage: seed-config.sh CONFIG_PATH BASE_URL [PROVIDER] [MODEL]}"
BASE_URL="${2:?usage: seed-config.sh CONFIG_PATH BASE_URL [PROVIDER] [MODEL]}"
PROVIDER="${3:-qa-mock}"
MODEL="${4:-mock-model-2}"

mkdir -p "$(dirname -- "$CONFIG")"
tmp="$CONFIG.seed.$$"
cat >"$tmp" <<EOF
default_model = "$PROVIDER/$MODEL"

[providers.$PROVIDER]
name = "QA Mock Provider"
api = "chat-completions"
base_url = "$BASE_URL"
api_key_env = "NEXI_QA_KEY"
models = ["mock-model-1", "$MODEL"]

[providers.$PROVIDER.settings.$MODEL]
display_name = "Mock Two"
enabled = true
context_window = 8192
max_input_tokens = 4096
max_output_tokens = 4096
default_output_tokens = 512
input_modalities = ["text", "image"]
output_modalities = ["text"]
pricing = { input_per_million = 1.5, output_per_million = 3.0, cache_read_per_million = 0.15 }

[providers.$PROVIDER.settings.$MODEL.thinking]
support = "enabled"
default_effort = "high"
efforts = ["off", "low", "medium", "high"]
format = "thinking-budget"

[providers.$PROVIDER.settings.$MODEL.thinking.mapping]
high = 2048

[providers.$PROVIDER.settings.$MODEL.capabilities]
tool_calling = "enabled"

[providers.$PROVIDER.settings.$MODEL.advanced]
temperature = 0.7

[providers.$PROVIDER.settings.$MODEL.advanced.extra_params]
flag = true
EOF
mv "$tmp" "$CONFIG"
chmod 600 "$CONFIG"
echo "seeded $CONFIG"
