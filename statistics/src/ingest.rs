//! Bounded JSONL decoding. Raw values and file names never cross this boundary.
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{value::RawValue, Value};
use sha2::{Digest, Sha256};
use std::io::{self, BufRead, BufReader, Read};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

#[cfg(test)]
mod tests;

pub const FORMAT: i64 = 1;
pub type Id = [u8; 16];
pub type Millis = i64;
pub const UNKNOWN_ACCOUNT: Id = [0; 16];

pub struct Keys(Hmac<Sha256>);

impl Keys {
    pub fn new(secret: [u8; 32]) -> Self {
        Self(Hmac::new_from_slice(&secret).expect("fixed key length"))
    }

    pub fn id(&self, domain: &str, value: &[u8]) -> Id {
        let mut mac = self.0.clone();
        mac.update(domain.as_bytes());
        mac.update(&[0]);
        mac.update(value);
        let mut id = [0; 16];
        id.copy_from_slice(&mac.finalize().into_bytes()[..16]);
        id
    }

    fn key(&self, domain: &str, value: &Value) -> Option<Id> {
        text(value).map(|s| self.id(domain, s.as_bytes()))
    }

    // Use the same purpose-specific digest as the existing live provider. Only
    // the keyed pseudonym is stored in statistics, never the portable digest.
    pub fn account(&self, digest: &[u8; 32]) -> Id {
        self.id("account", digest)
    }

    fn log_account(&self, value: &Value) -> Option<Id> {
        let mut h = Sha256::new();
        h.update(b"codex-usage/account/v1\0");
        h.update(text(value)?.as_bytes());
        Some(self.account(&h.finalize().into()))
    }
}

#[derive(Deserialize)]
struct Envelope<'a> {
    timestamp: &'a str,
    ordinal: Option<u64>,
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow)]
    payload: &'a RawValue,
}

#[derive(Deserialize)]
struct EventType<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
}

pub fn stream<'a, R: Read + 'a>(reader: R, compressed: bool) -> io::Result<Box<dyn BufRead + 'a>> {
    let source: Box<dyn Read + 'a> = if compressed {
        let mut decoder = zstd::stream::read::Decoder::new(reader)?;
        decoder.window_log_max(26)?;
        Box::new(decoder)
    } else {
        Box::new(reader)
    };
    Ok(Box::new(BufReader::with_capacity(64 * 1024, source)))
}

// Ignore unneeded records even if a tool emitted many megabytes on one line.
// A short read without LF is never a commit point, even for a valid JSON prefix.
pub struct Row<'a> {
    bytes: &'a [u8],
    consumed: u64,
    oversized: bool,
}

// In canonical rollouts the type precedes the payload. Avoid allocating
// multi-megabyte images or replacement histories unrelated to usage.
fn irrelevant(prefix: &[u8]) -> bool {
    let Some(rest) = prefix.strip_prefix(b"{\"timestamp\":\"") else {
        return false;
    };
    let Some(end) = rest.iter().position(|b| *b == b'"') else {
        return false;
    };
    let mut tail = &rest[end + 1..];
    if let Some(number) = tail.strip_prefix(b",\"ordinal\":") {
        let digits = number.iter().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return false;
        }
        tail = &number[digits..];
    }
    tail.starts_with(b",\"type\":\"response_item\",")
        || tail.starts_with(b",\"type\":\"compacted\",")
}

pub fn read_row<'a, R: BufRead + ?Sized>(
    input: &mut R,
    buf: &'a mut Vec<u8>,
) -> io::Result<Option<Row<'a>>> {
    const MAX: usize = 4 * 1024 * 1024;
    buf.clear();
    let mut consumed = 0;
    let mut skip = false;
    loop {
        let bytes = input.fill_buf()?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let eol = bytes.iter().position(|b| *b == b'\n');
        let n = eol.map_or(bytes.len(), |i| i + 1);
        if !skip {
            buf.extend_from_slice(&bytes[..n.min(MAX - buf.len())]);
            skip = irrelevant(buf);
        }
        consumed += n as u64;
        input.consume(n);
        if eol.is_some() {
            return Ok(Some(Row {
                bytes: buf,
                consumed,
                oversized: !skip && consumed > MAX as u64,
            }));
        }
    }
}

fn text(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|v| !v.is_empty())
}
fn nonnegative(v: &Value) -> Option<i64> {
    v.as_i64().filter(|v| (0..=1_000_000_000_000).contains(v))
}
fn epoch(v: &Value) -> Option<Millis> {
    let n = v.as_i64()?;
    (0..=253_402_300_799).contains(&n).then(|| n * 1000)
}
fn fixed(v: &Value, choices: &[&str]) -> Option<String> {
    let s = text(v)?;
    choices.contains(&s).then(|| s.to_owned())
}

fn model(v: &Value) -> Option<String> {
    let s = text(v)?;
    if s.len() > 48 {
        return None;
    }
    let rest = s.strip_prefix("gpt-").or_else(|| s.strip_prefix('o'))?;
    let mut parts = rest.split('-');
    let first = parts.next()?;
    let number = first.strip_suffix('o').unwrap_or(first);
    if number.is_empty()
        || !number
            .split('.')
            .all(|v| !v.is_empty() && v.len() <= 2 && v.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    parts
        .all(|suffix| {
            matches!(
                suffix,
                "codex"
                    | "mini"
                    | "nano"
                    | "max"
                    | "spark"
                    | "pro"
                    | "astra"
                    | "terra"
                    | "luna"
                    | "sol"
                    | "latest"
                    | "preview"
            ) || (matches!(suffix.len(), 2 | 4) && suffix.bytes().all(|b| b.is_ascii_digit()))
        })
        .then(|| s.to_owned())
}

fn version(v: &Value) -> Option<String> {
    let s = text(v)?;
    let (core, suffix) = s.split_once('-').unwrap_or((s, ""));
    if s.len() > 32
        || core.split('.').count() != 3
        || !core.split('.').all(|part| part.parse::<u32>().is_ok())
    {
        return None;
    }
    if !suffix.is_empty() {
        let mut parts = suffix.split('.');
        if !matches!(parts.next(), Some("alpha" | "beta" | "rc"))
            || !parts.all(|part| part.parse::<u32>().is_ok())
        {
            return None;
        }
    }
    Some(s.to_owned())
}

pub fn plan(s: &str) -> Option<&'static str> {
    // JSONL and live readings can spell the same plan differently.
    let s = if s == "pro_lite" { "prolite" } else { s };
    [
        "free",
        "go",
        "plus",
        "pro",
        "prolite",
        "team",
        "business",
        "enterprise",
        "edu",
        "education",
        "business_chatgpt",
        "enterprise_cbp",
    ]
    .into_iter()
    .find(|p| *p == s)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    #[default]
    Unknown,
    Settings,
    Turn,
    Response,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attribute {
    pub value: Option<String>,
    pub source: Origin,
}

impl Attribute {
    fn set(&mut self, value: Option<String>, source: Origin) {
        *self = Self { value, source };
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conditions {
    pub model: Attribute,
    pub effort: Attribute,
    pub tier: Attribute,
    pub persistent: Option<bool>,
    pub mode_source: Origin,
    pub runtime_version: Attribute,
}

impl Conditions {
    fn refresh_defaults(&mut self, next: &Self) {
        for (field, default) in [
            (&mut self.model, &next.model),
            (&mut self.effort, &next.effort),
            (&mut self.tier, &next.tier),
            (&mut self.runtime_version, &next.runtime_version),
        ] {
            if field.source != Origin::Turn {
                field.clone_from(default);
            }
        }
        if self.mode_source != Origin::Turn {
            self.mode_source = next.mode_source;
            self.persistent = next.persistent;
        }
    }

    fn apply(&mut self, v: &Value, source: Origin) {
        if v.get("model").is_some() {
            self.model.set(model(&v["model"]), source);
        }
        let effort = v.get("effort").or_else(|| v.get("reasoning_effort"));
        if let Some(e) = effort {
            self.effort.set(
                fixed(
                    e,
                    &[
                        "none",
                        "minimal",
                        "low",
                        "medium",
                        "high",
                        "xhigh",
                        "max",
                        "ultra",
                        "persistent",
                    ],
                ),
                source,
            );
            // Persistent is an explicit effort choice on these versions.
            self.persistent = self.effort.value.as_deref().map(|s| s == "persistent");
            self.mode_source = source;
        }
        if let Some(p) = v.get("persistent").or_else(|| v.get("is_persistent")) {
            self.persistent = p.as_bool();
            self.mode_source = source;
        }
        if let Some(t) = v.get("service_tier") {
            self.tier.set(
                fixed(
                    t,
                    &[
                        "priority", "fast", "default", "standard", "flex", "auto", "scale",
                    ],
                ),
                source,
            );
        }
        if let Some(cli) = v.get("cli_version") {
            self.runtime_version.set(version(cli), source);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    User,
    Subagent,
    Guardian,
    Other,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Auth {
    ChatGpt,
    ApiKey,
    #[default]
    Unknown,
}

fn auth(v: &Value) -> Option<Auth> {
    Some(
        match v.get("auth_mode").or_else(|| v.get("auth_type"))?.as_str() {
            Some("chatgpt" | "ChatGPT" | "chatgptAuthTokens") => Auth::ChatGpt,
            Some("api_key" | "apikey" | "apiKey" | "ApiKey") => Auth::ApiKey,
            _ => Auth::Unknown,
        },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Charge {
    Included,
    Free,
    Separate,
    Unknown,
}

impl Auth {
    pub fn charge(self, role: Role) -> Charge {
        match (self, role) {
            (Auth::ApiKey, _) => Charge::Separate,
            (Auth::Unknown, _) => Charge::Unknown,
            (_, Role::Guardian) => Charge::Free,
            (_, Role::Unknown) => Charge::Unknown,
            _ => Charge::Included,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub thread: Id,
    pub account: Id,
    pub root: Option<Id>,
    pub parent: Option<Id>,
    pub fork: Option<Id>,
    pub history_base: Option<Id>,
    pub role: Role,
    pub source: Option<String>,
    pub originator: Option<String>,
    pub cli: Option<String>,
    pub auth: Auth,
    pub scoped: bool,
    pub own_start: u64,
}

impl Session {
    fn decode(keys: &Keys, v: &Value) -> Option<Self> {
        let sub = &v["source"]["subagent"];
        let role = match text(&v["thread_source"]) {
            Some("guardian_review") => Role::Guardian,
            Some("user") => Role::User,
            Some("subagent") => Role::Subagent,
            Some("memory_consolidation") => Role::Other,
            _ if text(&sub["other"]) == Some("guardian") => Role::Guardian,
            _ if sub.get("thread_spawn").is_some() => Role::Subagent,
            _ => Role::Unknown,
        };
        Some(Self {
            thread: keys.key("thread", &v["id"])?,
            account: keys
                .log_account(&v["creator_account_id"])
                .or_else(|| keys.log_account(&v["account_id"]))
                .unwrap_or_default(),
            root: keys.key("thread", &v["session_id"]),
            parent: keys
                .key("thread", &v["parent_thread_id"])
                .or_else(|| keys.key("thread", &sub["thread_spawn"]["parent_thread_id"])),
            fork: keys.key("thread", &v["forked_from_id"]),
            history_base: keys.key("thread", &v["history_base"]["thread_id"]),
            role,
            auth: auth(v).unwrap_or_default(),
            scoped: v["account_scoped"].as_bool() == Some(true)
                && text(&v["creator_user_id"]).is_some()
                && text(&v["creator_account_id"]).is_some(),
            own_start: v["subagent_history_start_ordinal"].as_u64().unwrap_or(0),
            source: if sub.is_object() {
                Some("subagent".into())
            } else {
                fixed(
                    &v["source"],
                    &[
                        "vscode",
                        "cli",
                        "exec",
                        "appServer",
                        "app_server",
                        "mcp",
                        "unknown",
                    ],
                )
            },
            originator: fixed(
                &v["originator"],
                &[
                    "codex_cli_rs",
                    "codex_exec",
                    "codex_vscode",
                    "codex_desktop",
                    "Codex Desktop",
                    "Codex",
                    "codex_app_server",
                    "codex-tui",
                    "codex_cli",
                ],
            ),
            cli: version(&v["cli_version"]),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub input: Option<i64>,
    pub cached: Option<i64>,
    pub write: Option<i64>,
    pub output: i64,
    pub reasoning: Option<i64>,
    pub total: Option<i64>,
}

impl Tokens {
    fn parse(v: &Value) -> Option<Self> {
        let opt = |key: &str| match v.get(key) {
            Some(value) if !value.is_null() => nonnegative(value).map(Some),
            _ => Some(None),
        };
        let t = Self {
            input: opt("input_tokens")?,
            cached: opt("cached_input_tokens")?,
            write: opt("cache_write_input_tokens")?,
            output: nonnegative(&v["output_tokens"])?,
            reasoning: opt("reasoning_output_tokens")?,
            total: opt("total_tokens")?,
        };
        if t.cached.zip(t.input).is_some_and(|(c, i)| c > i)
            || t.reasoning.is_some_and(|r| r > t.output)
        {
            return None;
        }
        Some(t)
    }

    pub fn new_input(&self) -> Option<i64> {
        Some(self.input? - self.cached?)
    }
    pub fn cached_fraction(&self) -> Option<f64> {
        let input = self.input?;
        let cached = self.cached?;
        (input > 0).then(|| cached as f64 / input as f64)
    }
    fn follows(&self, previous: Self, delta: Self) -> bool {
        let check = |a: Option<i64>, b: Option<i64>, d: Option<i64>| match (a, b, d) {
            (Some(x), Some(y), Some(z)) => x - y == z,
            (None, None, None) => true,
            _ => false,
        };
        self.output - previous.output == delta.output
            && check(self.input, previous.input, delta.input)
            && check(self.cached, previous.cached, delta.cached)
            && check(self.write, previous.write, delta.write)
            && check(self.reasoning, previous.reasoning, delta.reasoning)
            && check(self.total, previous.total, delta.total)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Match {
    Replay,
    Conflict,
}

pub fn reconcile(old: &Tokens, new: &Tokens) -> Match {
    if old == new {
        Match::Replay
    } else {
        Match::Conflict
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Continuity {
    First,
    Continuous,
    Inherited,
    Jump,
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    pub forwarded: bool,
    pub id: Id,
    pub thread: Id,
    pub turn: Option<Id>,
    pub account: Id,
    pub at: Millis,
    pub tokens: Tokens,
    pub cumulative: Option<i64>,
    pub continuity: Continuity,
    pub conditions: Conditions,
    pub role: Role,
    pub auth: Auth,
}

impl Response {
    pub fn charge(&self) -> Charge {
        self.auth.charge(self.role)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quota {
    pub account: Id,
    /// Time of the log echo. The original server snapshot may be older.
    pub at: Millis,
    pub plan: Option<&'static str>,
    pub minutes: i64,
    pub used: f64,
    pub reset: Option<Millis>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Issue {
    Malformed,
    Oversized,
    MissingId,
    InvalidUsage,
    MissingSession,
    InheritedCopy,
    InvalidWindow,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Session(Millis, Session),
    Context {
        at: Millis,
        thread: Id,
        turn: Option<Id>,
        conditions: Conditions,
    },
    Response(Response),
    Modern {
        at: Millis,
        thread: Id,
    },
    PlanEcho {
        at: Millis,
        account: Id,
        id: Id,
        role: Role,
    },
    Quota(Quota),
    Legacy {
        at: Millis,
        thread: Id,
        tokens: Tokens,
    },
    Timing {
        at: Millis,
        thread: Id,
        turn: Option<Id>,
        id: Option<Id>,
        kind: &'static str,
        start: Option<Millis>,
        end: Option<Millis>,
        duration: Option<i64>,
        ttft: Option<i64>,
    },
    Problem(Option<Millis>, Id, Issue),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Checkpoint {
    pub offset: u64,
    pub errors: u64,
    #[serde(default)]
    pub(crate) undated_error: bool,
    session: Option<Session>,
    turn: Option<Id>,
    settings: Conditions,
    context: Conditions,
    turn_auth: Option<Auth>,
    turn_account: Option<Id>,
    ordinal: u64,
    copied: bool,
    cumulative: Option<Tokens>,
    previous_legacy: Option<Tokens>,
    has_responses: bool,
    pending: Option<(Id, Millis, Tokens)>,
}

impl Checkpoint {
    pub fn accept(&mut self, keys: &Keys, row: Row<'_>, emit: &mut impl FnMut(Event)) {
        self.offset += row.consumed;
        self.ordinal += 1;
        let mut at = None;
        if let Err(issue) = self.decode(keys, row, &mut at, emit) {
            self.errors += 1;
            self.undated_error |= at.is_none();
            self.previous_legacy = None;
            self.pending = None;
            emit(Event::Problem(
                at,
                self.session.as_ref().map_or(UNKNOWN_ACCOUNT, |s| s.account),
                issue,
            ));
        }
    }

    fn decode(
        &mut self,
        keys: &Keys,
        row: Row<'_>,
        at: &mut Option<Millis>,
        emit: &mut impl FnMut(Event),
    ) -> Result<(), Issue> {
        if irrelevant(row.bytes) {
            return Ok(());
        }
        if row.oversized {
            return Err(Issue::Oversized);
        }
        let line: Envelope = serde_json::from_slice(row.bytes).map_err(|_| Issue::Malformed)?;
        let kind = if line.kind == "event_msg" {
            serde_json::from_str::<EventType>(line.payload.get())
                .map_err(|_| Issue::Malformed)?
                .kind
        } else {
            line.kind
        };
        if !matches!(
            kind,
            "session_meta"
                | "turn_context"
                | "thread_settings_applied"
                | "task_started"
                | "turn_started"
                | "raw_response_completed"
                | "token_usage_record"
                | "token_count"
                | "item_completed"
                | "task_complete"
                | "turn_complete"
                | "turn_aborted"
        ) {
            return Ok(());
        }
        let ts = OffsetDateTime::parse(line.timestamp, &Rfc3339).map_err(|_| Issue::Malformed)?;
        let timestamp = (ts.unix_timestamp_nanos() / 1_000_000) as i64;
        *at = Some(timestamp);
        let value: Value =
            serde_json::from_str(line.payload.get()).map_err(|_| Issue::Malformed)?;
        let v = &value;
        if kind == "session_meta" {
            // Only the first metadata record owns a rollout. Older forks may
            // physically copy their parent's metadata and prefix.
            if let Some(owner) = &self.session {
                self.copied = keys.key("thread", &v["id"]) != Some(owner.thread);
                self.pending = None;
                self.context = Conditions::default();
                self.settings = Conditions::default();
                self.turn = None;
                self.turn_auth = None;
                self.turn_account = None;
                return Ok(());
            }
            let session = Session::decode(keys, v).ok_or(Issue::MissingSession)?;
            emit(Event::Session(timestamp, session.clone()));
            self.session = Some(session);
            return Ok(());
        }

        let s = self.session.as_ref().ok_or(Issue::MissingSession)?;
        let thread = s.thread;
        if let Some(id) = keys.key("thread", &v["thread_id"]) {
            self.copied = id != thread;
        }
        if self.copied || line.ordinal.unwrap_or(self.ordinal - 1) < s.own_start {
            // Forked/copied history does not belong to this thread. A parent's
            // usage record can also be encountered in the parent's own file.
            if kind == "token_usage_record" {
                emit(Event::Problem(*at, s.account, Issue::InheritedCopy));
            }
            return Ok(());
        }
        let forwarded = kind == "raw_response_completed" && v["guardian"].is_object();
        let turn = if forwarded {
            keys.key("turn", &v["guardian"]["parent_turn_id"])
        } else {
            keys.key("turn", &v["turn_id"])
        };
        // A creator ID without account scoping does not identify who
        // resumed the session. Keep these historical rows unassigned.
        let scope = if s.scoped { s.account } else { UNKNOWN_ACCOUNT };
        let account = keys
            .log_account(&v["account_id"])
            .or(self.turn_account.filter(|_| {
                (turn.is_none() && !forwarded) || (turn.is_some() && turn == self.turn)
            }))
            .unwrap_or(scope);
        match kind {
            "task_started" | "turn_started" => {
                self.turn = turn;
                self.context = self.settings.clone();
                self.turn_auth = auth(v);
                self.turn_account = keys.log_account(&v["account_id"]);
                self.pending = None;
                emit(Event::Timing {
                    at: timestamp,
                    thread,
                    turn,
                    id: None,
                    kind: "started",
                    start: epoch(&v["started_at"]),
                    end: None,
                    duration: None,
                    ttft: None,
                });
            }
            "thread_settings_applied" | "turn_context" => {
                if kind == "turn_context" {
                    if self.turn != turn {
                        self.turn_auth = None;
                        self.turn_account = None;
                        self.pending = None;
                    }
                    self.turn = turn;
                    self.turn_auth = auth(v).or(self.turn_auth);
                    self.turn_account = keys.log_account(&v["account_id"]).or(self.turn_account);
                    self.context = self.settings.clone();
                    self.context.apply(v, Origin::Turn);
                } else {
                    let settings = &v["thread_settings"];
                    self.settings = Conditions::default();
                    self.settings.apply(settings, Origin::Settings);
                    // A frozen turn can be followed by a newer thread
                    // snapshot, notably during compaction.
                    self.context.refresh_defaults(&self.settings);
                }
                emit(Event::Context {
                    at: timestamp,
                    thread,
                    turn: self.turn,
                    conditions: self.context.clone(),
                });
            }
            "raw_response_completed" if v["guardian"].is_object() => {
                // Newer clients also persist review usage on the parent. This
                // alternate representation has the same response ID, not the
                // parent's response settings or authentication.
                let id = keys
                    .key("response", &v["response_id"])
                    .ok_or(Issue::MissingId)?;
                let tokens = Tokens::parse(&v["token_usage"]).ok_or(Issue::InvalidUsage)?;
                let mut conditions = Conditions::default();
                conditions.apply(&v["guardian"], Origin::Response);
                emit(Event::Response(Response {
                    id,
                    at: timestamp,
                    thread,
                    turn,
                    account,
                    tokens,
                    forwarded: true,
                    cumulative: None,
                    continuity: Continuity::Unknown,
                    conditions,
                    role: Role::Guardian,
                    auth: auth(v).unwrap_or_default(),
                }));
            }
            "raw_response_completed" => {}
            "token_usage_record" => {
                if !self.has_responses {
                    self.has_responses = true;
                    emit(Event::Modern {
                        at: timestamp,
                        thread,
                    });
                }
                self.pending = None;
                let id = keys
                    .key("response", &v["response_id"])
                    .ok_or(Issue::MissingId)?;
                let tokens = Tokens::parse(&v["usage"]).ok_or(Issue::InvalidUsage)?;
                let total = Tokens::parse(&v["thread_token_usage"]);
                let continuity = match (self.cumulative, total) {
                    (_, None) => Continuity::Unknown,
                    (Some(before), Some(now)) if now.follows(before, tokens) => {
                        Continuity::Continuous
                    }
                    (None, Some(now)) if now == tokens => Continuity::First,
                    (None, Some(now))
                        if (s.history_base.is_some() || s.fork.is_some())
                            && now.output >= tokens.output =>
                    {
                        Continuity::Inherited
                    }
                    _ => Continuity::Jump,
                };
                self.cumulative = total;
                let same_turn = turn.is_none() || turn == self.turn;
                let mut conditions = if same_turn {
                    self.context.clone()
                } else {
                    Conditions::default()
                };
                conditions.apply(v, Origin::Response);
                let evidence = auth(v).or(if same_turn { self.turn_auth } else { None });
                let auth = evidence.unwrap_or_default();
                if evidence.is_none()
                    && s.scoped
                    && account == s.account
                    && same_turn
                    && self.turn.is_some()
                {
                    self.pending = Some((id, timestamp, tokens));
                }
                emit(Event::Response(Response {
                    id,
                    at: timestamp,
                    thread,
                    turn: turn.or(self.turn),
                    account,
                    tokens,
                    forwarded: false,
                    cumulative: total.and_then(|v| v.total),
                    continuity,
                    conditions,
                    role: s.role,
                    auth,
                }));
            }
            "token_count" => {
                let info = &v["info"];
                let total = Tokens::parse(&info["total_token_usage"]);
                let last = Tokens::parse(&info["last_token_usage"]);
                if !self.has_responses {
                    if let (Some(previous), Some(now), Some(tokens)) =
                        (self.previous_legacy, total, last)
                    {
                        if now.follows(previous, tokens) && previous != now {
                            emit(Event::Legacy {
                                at: timestamp,
                                thread,
                                tokens,
                            });
                        }
                    }
                }
                self.previous_legacy = total;
                let pending = self.pending.take();
                let r = &v["rate_limits"];
                if text(&r["limit_id"]) != Some("codex") {
                    return Ok(());
                }
                let plan = text(&r["plan_type"]).and_then(plan);
                let mut valid = false;
                for name in ["primary", "secondary"] {
                    let w = &r[name];
                    if w.is_null() {
                        continue;
                    }
                    let (Some(minutes @ (300 | 10080)), Some(used)) = (
                        w["window_minutes"].as_i64(),
                        w["used_percent"]
                            .as_f64()
                            .filter(|n| n.is_finite() && *n >= 0.0),
                    ) else {
                        emit(Event::Problem(*at, s.account, Issue::InvalidWindow));
                        continue;
                    };
                    valid |= epoch(&w["resets_at"]).is_some_and(|reset| {
                        reset > timestamp && reset <= timestamp + minutes * 60_000 + 120_000
                    });
                    emit(Event::Quota(Quota {
                        account,
                        at: timestamp,
                        plan,
                        minutes,
                        used,
                        reset: epoch(&w["resets_at"]),
                    }));
                }
                // Creation metadata alone is insufficient on a resumed thread.
                // A matching usage echo and plan window provides local evidence.
                if let Some((id, when, tokens)) = pending {
                    if valid
                        && account == s.account
                        && (turn.is_none() || turn == self.turn)
                        && plan.is_some()
                        && last == Some(tokens)
                        && (0..=30_000).contains(&(timestamp - when))
                    {
                        emit(Event::PlanEcho {
                            at: when,
                            account: s.account,
                            id,
                            role: s.role,
                        });
                    }
                }
            }
            _ => {
                let item = &v["item"];
                let (kind, start, end, duration, ttft) = if kind == "item_completed" {
                    let item_kind = match text(&item["type"]) {
                        Some("CommandExecution" | "command_execution") => "command",
                        Some("McpToolCall" | "mcp_tool_call") => "mcp",
                        Some("Reasoning" | "reasoning") => "reasoning",
                        Some("ContextCompaction" | "context_compaction") => "compaction",
                        Some("AgentMessage" | "agent_message") => "message",
                        Some("WebSearch" | "web_search") => "search",
                        Some("FileChange" | "file_change") => "edit",
                        _ => "other",
                    };
                    let ms = |key: &str| v[key].as_i64().filter(|x| *x >= 0);
                    (
                        item_kind,
                        ms("started_at_ms"),
                        ms("completed_at_ms"),
                        None,
                        None,
                    )
                } else {
                    (
                        if kind == "turn_aborted" {
                            "aborted"
                        } else {
                            "turn"
                        },
                        epoch(&v["started_at"]),
                        epoch(&v["completed_at"]),
                        nonnegative(&v["duration_ms"]),
                        nonnegative(&v["time_to_first_token_ms"]),
                    )
                };
                let timing_turn = turn.or(self.turn);
                if kind == "turn" || kind == "aborted" {
                    self.turn_auth = None;
                    self.turn_account = None;
                    self.pending = None;
                    self.turn = None;
                    self.context = self.settings.clone();
                }
                emit(Event::Timing {
                    at: timestamp,
                    thread,
                    turn: timing_turn,
                    id: keys.key("item", &item["id"]),
                    kind,
                    start,
                    end,
                    duration,
                    ttft,
                });
            }
        }
        Ok(())
    }
}
