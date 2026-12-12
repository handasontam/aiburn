# aiburn

Fast, fully local usage and cost for **Claude Code**, **Codex** and **Antigravity**, in one table. See how much you're burning on your coding agents: it scans gigabytes of logs in under a second, and nothing leaves your machine.

```
$ aiburn
aiburn · Claude Code + Codex + Antigravity usage

Date        Agent        Models         Input  Output  Cache    Cost
──────────  ───────────  ─────────────  ─────  ──────  ─────  ──────
2026-11-20  claude       opus-5         2.81K    222K  24.4M  $25.81
            codex        gpt-6.2-sol    64.0K   2.42K   500K   $0.39
2026-11-21  claude       opus-5           127   84.8K  22.3M  $17.87
            antigravity  gemini-4-neon  41.0K   9.80K  3.10M   $0.74
──────────  ───────────  ─────────────  ─────  ──────  ─────  ──────
Date        Agent        Models         Input  Output  Cache    Cost
TOTAL                                    108K    319K  50.3M  $44.81

$26.21 ┤██
       │██
       │██ ▅▅
       │██ ██
       │██ ██
       │██ ██
       │██ ██
       │██ ██
       └──────
        Nov 20

Claude Code       $43.68   47.0M tokens
Codex              $0.39   566K tokens
Antigravity        $0.74   3.15M tokens
Total             $44.81

Scanned 217 files in 64ms
```

## Run it

```sh
uvx aiburn                 # prebuilt binary for macOS / Linux, no install
uv tool install aiburn     # keep it as `aiburn`
cargo install --git https://github.com/handasontam/aiburn
```

## Usage

```
aiburn [command] [options]

Commands:
  daily      Per-day usage and cost (default)
  monthly    Per-month usage and cost
  session    Per-session usage and cost

Options:
  --since <YYYY-MM-DD>   Only include usage on/after this date
  --until <YYYY-MM-DD>   Only include usage on/before this date
  --claude               Only Claude Code (agent flags combine)
  --codex                Only Codex
  --antigravity          Only Antigravity
  --all                  Show every session (session view; default: top 25)
  --exact                Full token counts instead of K/M/B/T
  --json                 Emit JSON instead of a table
  -h, --help             Show this help
  -v, --version          Show version
```

With `--json`, an empty report has `"groups": []`. Check `warnings.unreadableFiles` for missing files and `warnings.unpricedTokens` and `warnings.unpricedModels` for usage excluded from cost.

## What it reads

Only the logs your agents already write, read in place. No network calls, no account.

- **Claude Code**: `~/.claude/projects` (also `~/.config/claude` and `$CLAUDE_CONFIG_DIR`)
- **Codex**: `~/.codex/sessions` and `~/.codex/archived_sessions`, plus `service_tier` in `~/.codex/config.toml` (or `$CODEX_HOME`)
- **Antigravity**: the SQLite databases in `~/.gemini/antigravity*/conversations` (and `~/.config/antigravity`), opened read-only. Like any SQLite reader, this creates `-shm`/`-wal` side files if Antigravity isn't running.

A file that can't be read is counted in a footer warning rather than silently shrinking the total.

## Cost

Costs are recomputed from token counts with a pinned public price table, including cache and long-context tiers and date-aware model aliases, checked daily against [models.dev](https://models.dev). Fast, Priority and Ultrafast usage gets its own `-fast` or `-ultrafast` row at the premium rate. Claude Code figures match ccusage's to the cent. Models without a known price are listed in the footer.

## Acknowledgements

Inspired by [ccusage](https://github.com/ccusage/ccusage) by [@ryoppippi](https://github.com/ryoppippi) and contributors, a broader tool that covers many more agents. aiburn is a smaller reimplementation focused on three; its Antigravity reader follows ccusage's reverse-engineered schema. ccusage is MIT licensed.

## License

MIT
