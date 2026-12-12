use crate::time::Day;

pub fn without_snapshot(model: &str) -> &str {
    match model.rsplit_once('-') {
        Some((base, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => model,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Agent {
    Claude,
    Codex,
    Antigravity,
}

impl Agent {
    pub const ALL: [Agent; 3] = [Agent::Claude, Agent::Codex, Agent::Antigravity];

    /// Also the `--<id>` flag and the JSON `agent` value.
    pub fn as_str(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Antigravity => "antigravity",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "Claude Code",
            Agent::Codex => "Codex",
            Agent::Antigravity => "Antigravity",
        }
    }

    pub fn parse(id: &str) -> Option<Agent> {
        Agent::ALL.into_iter().find(|a| a.as_str() == id)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum ServiceTier {
    #[default]
    Standard,
    Fast,
    Ultrafast,
}

impl ServiceTier {
    /// Codex calls the premium tier both `fast` and `priority`.
    pub fn from_name(name: &str) -> Self {
        match name {
            "fast" | "priority" => ServiceTier::Fast,
            "ultrafast" => ServiceTier::Ultrafast,
            _ => ServiceTier::Standard,
        }
    }
}

#[derive(Default)]
pub struct Tokens {
    /// Excludes cache reads, which Codex logs count as input.
    pub input: u64,
    /// Includes reasoning tokens, which bill at the output rate.
    pub output: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub cache_read: u64,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_write_5m + self.cache_write_1h + self.cache_read
    }
}

pub struct UsageRow {
    pub agent: Agent,
    pub at_ms: i64,
    pub date: Day,
    pub session_id: String,
    pub project: String,
    pub model: String,
    pub tokens: Tokens,
}
