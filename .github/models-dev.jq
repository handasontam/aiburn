# Flattens models.dev's v2 provider files into the TSV
# `pricing::tests::matches_models_dev` reads: one row per model aiburn should
# price plus a `-fast` / `-ultrafast` row per premium tier, as provider, model,
# input, output, cache read, cache write, then the long-context tier's size,
# input, output and cache read (empty if none).
# v2 because v1's api.json publishes list prices and leaves out promotions;
# here every dated price and multiplier is resolved at today, Pacific time.
# Only tool-calling, text-only models: embeddings, image and audio models never
# show up in agent logs. OpenAI and Google models older than Codex (2025-04-16)
# can't be in agent logs either, nor can the cyber models (Daybreak included)
# Codex doesn't offer, robotics models, Google's open-weight Gemma models, or
# moving aliases such as `chat-latest`.
def today: now - 8 * 3600 | strftime("%Y-%m-%d");
def active: .when.date // {} | (.gte // "") <= today and today < (.lt // "9999");
# Later prices replace the base ones; context tiers are read separately.
def current: reduce (.overrides[]? | select(.when.context | not) | select(active)) as $o (.; . * $o);
def context_tier: [.overrides[]? | select(.when.context)] | first;
# A factor is one number for everything below it, or an object that spells out
# what it scales and leaves the rest alone.
def factor($path):
  if type == "number" then . elif . == null then 1 else .[$path[0]] | factor($path[1:]) end;

.id as $p
| .models[]
| select(.type == "chat" and .capabilities.tools.supported and .modalities.output == ["text"])
| select($p == "anthropic" or .release_date >= "2025-04-16")
| select(.id | test("^gpt-daybreak-|-cyber$|^chat-latest$") | not)
| select($p != "google" or (.id | test("^gemini-(?!robotics-).*(?<!-latest)$")))
| .id as $id
| (.cost.text.input | current) as $in
| (.cost.text.output | current) as $out
| ($in | context_tier) as $lc_in
| ($out | context_tier) as $lc_out
# Batch and regional prices never apply to agent logs.
| [.cost.multipliers[]? | select(.when | keys - ["date", "service_tier"] == []) | select(active)] as $m
| ({anthropic: "fast", openai: "priority"}[$p]) as $fast
| (["", null], ["-fast", $fast], ["-ultrafast", "ultrafast"]) as [$suffix, $tier]
| select($suffix == "" or ($tier != null and any($m[]; .when.service_tier.equals == $tier)))
| [$m[] | select(.when.service_tier == null or .when.service_tier.equals == $tier) | .factor] as $f
| def scaled($path): if . == null then . else reduce $f[] as $x (.; . * ($x | factor(["text"] + $path))) end;
  [$p, $id + $suffix,
   ($in.price | scaled(["input", "price"])),
   ($out.price | scaled(["output", "price"])),
   ($in.cache.read | scaled(["input", "cache", "read"])),
   ($in.cache.write | if type == "object" then .["5m"] else . end | scaled(["input", "cache", "write"])),
   $lc_in.when.context.gt,
   ($lc_in.price | scaled(["input", "price"])),
   ($lc_out.price | scaled(["output", "price"])),
   ($lc_in.cache.read | scaled(["input", "cache", "read"]))]
| @tsv
