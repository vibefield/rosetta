//! claude-code corpus: `projects/<slug>/<session-uuid>.jsonl`.
//!
//! SPEC (iron rule 1): `groundtruth/claude-code/groundtruth.json`, stream
//! `transcript`, plus the raw types in
//! `crates/adapters/claude-code/src/raw/transcript.rs`. Every record emitted
//! here is one of the six typed record kinds — `user`, `assistant`,
//! `atis-latch`, `queue-operation`, `last-prompt`, `mode` — carrying exactly
//! the fields those types name. Nothing is invented: a field appears below
//! only because the canonical document observed it.
//!
//! Deliberately NOT generated: `attachment`, `progress`, `system`, `ai-title`,
//! `summary`, `file-history-*`, `bridge-session`. The canonical document lists
//! them, but the adapter has not typed them yet, so they parse as soft
//! `UnknownType` drift. Emitting them would make the self-check assert against
//! its own noise; they become one match arm each the day the adapter types
//! them.

use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::clock::{self, BASE_EPOCH_MS, MS_PER_DAY};
use crate::prng::Rng;
use crate::report::{LineSink, StreamReport};
use crate::{CorpusSpec, project_count, synth};

/// Writer versions stamped per record. A spread of them is realistic (organic
/// corpora span ~40) and keeps version-aware code honest.
const VERSIONS: &[&str] = &["2.1.239", "2.1.240", "2.1.241"];
const MODELS: &[&str] = &[
    "claude-opus-5",
    "claude-sonnet-5",
    "claude-haiku-4-5-20251001",
];
const BRANCHES: &[&str] = &["main", "HEAD", "bench/topic-a", "bench/topic-b"];
const ENTRYPOINTS: &[&str] = &["cli", "sdk-cli"];
const EFFORTS: &[&str] = &["high", "medium", "low"];
const PERMISSION_MODES: &[&str] = &["default", "acceptEdits", "plan", "bypassPermissions"];
const TOOLS: &[&str] = &["Bash", "Read", "Edit", "Write", "Grep", "Glob"];

/// Sessions are dated across this window so time-bucketed queries (heatmaps,
/// contribution graphs) have something to bucket.
const SPREAD_DAYS: u64 = 180;

pub fn generate(spec: &CorpusSpec, counts: &[u64], out_dir: &Path) -> io::Result<StreamReport> {
    let projects = project_count(counts.len());
    let mut report = StreamReport {
        stream: "transcript".to_string(),
        files: 0,
        lines: 0,
        bytes: 0,
    };

    for (index, &budget) in counts.iter().enumerate() {
        let mut rng = Rng::stream(spec.seed, index as u64 + 1);
        let mut session = Session::new(&mut rng, projects);

        let dir = out_dir.join("projects").join(&session.slug);
        fs::create_dir_all(&dir)?;
        let file = fs::File::create(dir.join(format!("{}.jsonl", session.id)))?;

        let mut sink = LineSink::new(BufWriter::with_capacity(256 * 1024, file));
        session.write(&mut sink, &mut rng, budget, spec.tool_ratio)?;
        let (lines, bytes) = sink.finish()?;

        report.files += 1;
        report.lines += lines;
        report.bytes += bytes;
    }
    Ok(report)
}

/// One transcript of a shaped snapshot ([`crate::shape`]), sized in BYTES
/// rather than lines: a root session, or a subagent of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapedTranscript {
    /// The root session's uuid: `sessionId` on every line, the subagent's too.
    pub session_id: String,
    /// A subagent's own id (`agentId`, `isSidechain: true`); `None` for a root.
    pub agent_id: Option<String>,
    pub cwd: String,
    pub seed: u64,
    /// The exact file size to write.
    pub bytes: u64,
    /// The file's mtime; every record is stamped before it.
    pub mtime_ms: i64,
}

/// Write a [`ShapedTranscript`] to `path`, exactly `bytes` long, every record
/// stamped before `mtime_ms` (the caller sets the mtime). Returns the bytes.
///
/// A record's stamp is fixed-width and no draw depends on the clock, so a
/// session's span does not depend on its start: a first pass into a counting
/// sink measures it, and the second starts `span + LEAD_MS` before the mtime.
pub fn write_shaped(transcript: &ShapedTranscript, path: &Path) -> io::Result<u64> {
    let span = {
        let mut rng = Rng::new(transcript.seed);
        let mut session = Session::shaped(&mut rng, transcript, 0);
        let mut sink = LineSink::new(io::sink());
        session.write_bytes(&mut sink, &mut rng, transcript.bytes)?;
        session.clock_ms
    };
    let mut rng = Rng::new(transcript.seed);
    let start = transcript.mtime_ms - span - SHAPED_LEAD_MS;
    let mut session = Session::shaped(&mut rng, transcript, start);
    let file = fs::File::create(path)?;
    let mut sink = LineSink::new(BufWriter::with_capacity(256 * 1024, file));
    session.write_bytes(&mut sink, &mut rng, transcript.bytes)?;
    debug_assert!(session.clock_ms <= transcript.mtime_ms);
    let (_, bytes) = sink.finish()?;
    if bytes != transcript.bytes {
        return Err(io::Error::other(format!(
            "shaped transcript wrote {bytes} bytes, wanted {}",
            transcript.bytes
        )));
    }
    Ok(bytes)
}

/// The last record of a shaped transcript is stamped this long before its mtime.
const SHAPED_LEAD_MS: i64 = 2_000;
/// Full turns (tool rounds included) run while at least this much is left.
const FULL_TURN_HEADROOM: u64 = 96 * 1024;
/// Short turns run while at least this much is left; the closing marker's
/// prompt echo is padded with synthetic words to land the exact size.
const SHORT_TURN_HEADROOM: u64 = 6 * 1024;
/// The smallest byte budget [`write_shaped`] always meets: a latch, one short
/// turn and the leaf marker.
pub const MIN_SHAPED_BYTES: u64 = 6 * 1024;
/// The tool ratio of shaped transcripts (as `CorpusSpec`'s default).
const SHAPED_TOOL_RATIO: f64 = 0.3;

/// Everything a transcript stamps on every line, plus the walking state that
/// makes a session a coherent conversation rather than a bag of records.
struct Session {
    id: String,
    cwd: String,
    slug: String,
    version: &'static str,
    model: &'static str,
    branch: &'static str,
    entrypoint: &'static str,
    effort: &'static str,
    permission_mode: &'static str,
    /// A subagent transcript's own id (`agentId` on every line); `None` for a
    /// main session.
    agent_id: Option<String>,
    clock_ms: i64,
    /// The uuid of the previous timeline record — the `parentUuid` chain.
    parent: Option<String>,
    /// Leaf of the chain, for the closing `last-prompt` record.
    leaf: String,
    turn: u64,
    tool_seq: u64,
    input_tokens: u64,
    cache_read: u64,
    last_prompt: String,
}

impl Session {
    fn new(rng: &mut Rng, projects: u64) -> Self {
        let cwd = synth::project_cwd(rng.below(projects));
        Self {
            id: rng.uuid(4),
            slug: synth::project_slug(&cwd),
            cwd,
            version: rng.pick(VERSIONS),
            model: rng.pick(MODELS),
            branch: rng.pick(BRANCHES),
            entrypoint: rng.pick(ENTRYPOINTS),
            effort: rng.pick(EFFORTS),
            permission_mode: rng.pick(PERMISSION_MODES),
            agent_id: None,
            clock_ms: BASE_EPOCH_MS + rng.below(SPREAD_DAYS * MS_PER_DAY as u64) as i64,
            parent: None,
            leaf: String::new(),
            turn: 0,
            tool_seq: 0,
            input_tokens: rng.range(1_200, 9_000),
            cache_read: 0,
            last_prompt: String::new(),
        }
    }

    /// A shaped session: identity from the plan, style from the seed.
    fn shaped(rng: &mut Rng, transcript: &ShapedTranscript, start_ms: i64) -> Self {
        Self {
            id: transcript.session_id.clone(),
            slug: synth::project_slug(&transcript.cwd),
            cwd: transcript.cwd.clone(),
            version: rng.pick(VERSIONS),
            model: rng.pick(MODELS),
            branch: rng.pick(BRANCHES),
            entrypoint: rng.pick(ENTRYPOINTS),
            effort: rng.pick(EFFORTS),
            permission_mode: rng.pick(PERMISSION_MODES),
            agent_id: transcript.agent_id.clone(),
            clock_ms: start_ms,
            parent: None,
            leaf: String::new(),
            turn: 0,
            tool_seq: 0,
            input_tokens: rng.range(1_200, 9_000),
            cache_read: 0,
            last_prompt: String::new(),
        }
    }

    /// Emit exactly `target` bytes (>= [`MIN_SHAPED_BYTES`]): a latch, one
    /// short turn, full turns while there is room, short turns, then the
    /// `last-prompt` marker, its prompt echo padded to the exact size.
    fn write_bytes<W: Write>(
        &mut self,
        sink: &mut LineSink<W>,
        rng: &mut Rng,
        target: u64,
    ) -> io::Result<()> {
        sink.write(&self.atis_latch(rng))?;
        self.short_turn(sink, rng)?;
        while sink.bytes() + FULL_TURN_HEADROOM < target {
            self.full_turn(sink, rng)?;
        }
        while sink.bytes() + SHORT_TURN_HEADROOM < target {
            self.short_turn(sink, rng)?;
        }
        let base = serde_json::to_string(&self.last_prompt()).map_err(io::Error::other)?;
        let have = sink.bytes() + base.len() as u64 + 1;
        if have > target {
            return Err(io::Error::other(format!(
                "a {target}-byte transcript cannot hold its closing marker ({have} bytes)"
            )));
        }
        let mut marker = self.last_prompt();
        marker["lastPrompt"] = json!(format!(
            "{}{}",
            self.last_prompt,
            synth_padding((target - have) as usize)
        ));
        sink.write(&marker)
    }

    fn full_turn<W: Write>(&mut self, sink: &mut LineSink<W>, rng: &mut Rng) -> io::Result<()> {
        let prompt_id = rng.uuid(4);
        sink.write(&self.user_prompt(rng, &prompt_id))?;
        if rng.chance(SHAPED_TOOL_RATIO) {
            let mut round = 0;
            while round < 4 && (round == 0 || rng.chance(0.45)) {
                let (record, tool_id) = self.assistant_tool_use(rng);
                let call_uuid = self.leaf.clone();
                sink.write(&record)?;
                sink.write(&self.tool_result(rng, &prompt_id, &tool_id, &call_uuid))?;
                round += 1;
            }
        }
        sink.write(&self.assistant_text(rng))?;
        self.turn += 1;
        if rng.chance(0.05) {
            sink.write(&self.queue_operation(rng, "enqueue"))?;
            sink.write(&self.queue_operation(rng, "dequeue"))?;
        }
        Ok(())
    }

    fn short_turn<W: Write>(&mut self, sink: &mut LineSink<W>, rng: &mut Rng) -> io::Result<()> {
        let prompt_id = rng.uuid(4);
        sink.write(&self.user_prompt_sized(rng, &prompt_id, 4, 24))?;
        let text = synth::text(rng, "assistant response", self.turn, 8, 40);
        let reply = self.assistant(
            rng,
            vec![json!({ "type": "text", "text": text })],
            "end_turn",
        );
        sink.write(&reply)?;
        self.turn += 1;
        Ok(())
    }

    /// Emit exactly `budget` lines (>= [`crate::Agent::min_session_lines`]).
    ///
    /// Shape: an `atis-latch` header, alternating user/assistant turns — a
    /// share of them driving tool round-trips — and a `last-prompt` leaf
    /// marker. The budget is spent greedily and the remainder, which can only
    /// ever be one line, becomes a standalone `mode` record.
    fn write<W: Write>(
        &mut self,
        sink: &mut LineSink<W>,
        rng: &mut Rng,
        budget: u64,
        tool_ratio: f64,
    ) -> io::Result<()> {
        sink.write(&self.atis_latch(rng))?;
        // One line reserved for the header, one for the trailing marker.
        let mut body = budget - 2;

        while body >= 2 {
            let prompt_id = rng.uuid(4);
            sink.write(&self.user_prompt(rng, &prompt_id))?;
            body -= 1;

            if rng.chance(tool_ratio) {
                let mut round = 0;
                // A round is assistant(tool_use) + user(tool_result); the
                // closing assistant text still has to fit after it.
                while body >= 3 && round < 4 && (round == 0 || rng.chance(0.45)) {
                    let (record, tool_id) = self.assistant_tool_use(rng);
                    let call_uuid = self.leaf.clone();
                    sink.write(&record)?;
                    sink.write(&self.tool_result(rng, &prompt_id, &tool_id, &call_uuid))?;
                    body -= 2;
                    round += 1;
                }
            }

            sink.write(&self.assistant_text(rng))?;
            body -= 1;
            self.turn += 1;

            if body >= 2 && rng.chance(0.05) {
                sink.write(&self.queue_operation(rng, "enqueue"))?;
                sink.write(&self.queue_operation(rng, "dequeue"))?;
                body -= 2;
            }
        }

        while body > 0 {
            sink.write(&self.mode(rng))?;
            body -= 1;
        }
        sink.write(&self.last_prompt())?;
        Ok(())
    }

    /// Advance the session clock by a plausible think/act gap.
    fn tick(&mut self, rng: &mut Rng) -> String {
        self.clock_ms += rng.range(180, 9_000) as i64;
        clock::iso8601(self.clock_ms)
    }

    /// Mint the next timeline uuid and walk the parent chain onto it.
    fn link(&mut self, rng: &mut Rng) -> (Value, String) {
        let parent = match &self.parent {
            Some(uuid) => Value::String(uuid.clone()),
            None => Value::Null,
        };
        let uuid = rng.uuid(4);
        self.parent = Some(uuid.clone());
        self.leaf = uuid.clone();
        (parent, uuid)
    }

    /// Fields every `user`/`assistant` line carries (canonical: required on
    /// 100% of observed records).
    fn envelope(&self, timestamp: &str) -> Vec<(&'static str, Value)> {
        let mut fields = vec![
            ("timestamp", json!(timestamp)),
            ("isSidechain", json!(self.agent_id.is_some())),
            ("userType", json!("external")),
            ("entrypoint", json!(self.entrypoint)),
            ("cwd", json!(self.cwd)),
            ("sessionId", json!(self.id)),
            ("version", json!(self.version)),
            ("gitBranch", json!(self.branch)),
        ];
        if let Some(agent) = &self.agent_id {
            fields.push(("agentId", json!(agent)));
        }
        fields
    }

    fn record(&self, base: Value, timestamp: &str) -> Value {
        let mut object = base;
        let map = object.as_object_mut().expect("record is an object");
        for (key, value) in self.envelope(timestamp) {
            map.insert(key.to_string(), value);
        }
        object
    }

    fn atis_latch(&self, rng: &mut Rng) -> Value {
        json!({ "type": "atis-latch", "atis": rng.hex(40), "sessionId": self.id })
    }

    fn user_prompt(&mut self, rng: &mut Rng, prompt_id: &str) -> Value {
        self.user_prompt_sized(rng, prompt_id, 6, 120)
    }

    fn user_prompt_sized(&mut self, rng: &mut Rng, prompt_id: &str, min: u64, max: u64) -> Value {
        let timestamp = self.tick(rng);
        let (parent, uuid) = self.link(rng);
        let prompt = synth::text(rng, "prompt", self.turn, min, max);
        self.last_prompt = prompt.clone();
        self.record(
            json!({
                "type": "user",
                "parentUuid": parent,
                "uuid": uuid,
                "promptId": prompt_id,
                "promptSource": if self.entrypoint == "cli" { "cli" } else { "sdk" },
                "permissionMode": self.permission_mode,
                "message": { "role": "user", "content": prompt },
            }),
            &timestamp,
        )
    }

    fn assistant_text(&mut self, rng: &mut Rng) -> Value {
        let mut blocks = Vec::new();
        if rng.chance(0.22) {
            blocks.push(json!({
                "type": "thinking",
                "thinking": synth::text(rng, "reasoning", self.turn, 20, 220),
                "signature": rng.hex(96),
            }));
        }
        blocks.push(json!({
            "type": "text",
            "text": synth::text(rng, "assistant response", self.turn, 15, 300),
        }));
        self.assistant(rng, blocks, "end_turn")
    }

    /// Returns the record and the `tool_use` id its result must reference.
    fn assistant_tool_use(&mut self, rng: &mut Rng) -> (Value, String) {
        let tool = *rng.pick(TOOLS);
        self.tool_seq += 1;
        let tool_id = format!("toolu_synth_{}_{:04}", &self.id[..8], self.tool_seq);

        let mut blocks = Vec::new();
        if rng.chance(0.5) {
            blocks.push(json!({
                "type": "text",
                "text": synth::text(rng, "tool preamble", self.turn, 8, 60),
            }));
        }
        blocks.push(json!({
            "type": "tool_use",
            "id": tool_id,
            "name": tool,
            "input": self.tool_input(rng, tool),
        }));
        (self.assistant(rng, blocks, "tool_use"), tool_id)
    }

    fn assistant(&mut self, rng: &mut Rng, blocks: Vec<Value>, stop_reason: &str) -> Value {
        let timestamp = self.tick(rng);
        let (parent, uuid) = self.link(rng);
        // Context grows across a session; cache reads dominate once it is warm.
        let fresh = rng.range(40, 900);
        let cache_creation = if self.cache_read == 0 {
            self.input_tokens
        } else {
            rng.range(0, 600)
        };
        self.cache_read += cache_creation;
        self.input_tokens += fresh;
        let output = rng.range(24, 1_400);

        self.record(
            json!({
                "type": "assistant",
                "parentUuid": parent,
                "uuid": uuid,
                "effort": self.effort,
                "requestId": format!("req_synth_{}", rng.hex(24)),
                "message": {
                    "id": format!("msg_synth_{}", rng.hex(24)),
                    "type": "message",
                    "role": "assistant",
                    "model": self.model,
                    "content": blocks,
                    "stop_reason": stop_reason,
                    "stop_sequence": Value::Null,
                    "stop_details": Value::Null,
                    "usage": {
                        "input_tokens": fresh,
                        "cache_creation_input_tokens": cache_creation,
                        "cache_read_input_tokens": self.cache_read,
                        "output_tokens": output,
                        "output_tokens_details": { "thinking_tokens": rng.below(output / 2) },
                        "server_tool_use": {
                            "web_search_requests": 0,
                            "web_fetch_requests": 0,
                        },
                        "service_tier": "standard",
                        "cache_creation": {
                            "ephemeral_1h_input_tokens": 0,
                            "ephemeral_5m_input_tokens": cache_creation,
                        },
                        "inference_geo": "",
                        "iterations": [],
                        "speed": "standard",
                    },
                },
            }),
            &timestamp,
        )
    }

    fn tool_result(
        &mut self,
        rng: &mut Rng,
        prompt_id: &str,
        tool_id: &str,
        call_uuid: &str,
    ) -> Value {
        let timestamp = self.tick(rng);
        let (parent, uuid) = self.link(rng);
        let is_error = rng.chance(0.06);
        let body = if is_error {
            format!("synthetic tool failure {}: exit status 1", rng.below(64))
        } else {
            synth::text(rng, "tool output", self.tool_seq, 5, 400)
        };
        let (stdout, stderr) = if is_error {
            (String::new(), body.clone())
        } else {
            (body.clone(), String::new())
        };
        self.record(
            json!({
                "type": "user",
                "parentUuid": parent,
                "uuid": uuid,
                "promptId": prompt_id,
                "sourceToolAssistantUUID": call_uuid,
                "sourceToolUseID": tool_id,
                "message": {
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": tool_id,
                        "content": body,
                        "is_error": is_error,
                    }],
                },
                // Tool-dependent and deliberately unshaped — narrowing this per
                // tool is a known spaghetti production bug.
                "toolUseResult": {
                    "stdout": stdout,
                    "stderr": stderr,
                    "interrupted": false,
                    "isImage": false,
                },
            }),
            &timestamp,
        )
    }

    fn tool_input(&self, rng: &mut Rng, tool: &str) -> Value {
        match tool {
            "Bash" => json!({
                "command": synth::shell_command(rng, &self.cwd),
                "description": synth::text(rng, "command purpose", self.turn, 3, 12),
            }),
            "Read" => json!({ "file_path": synth::workspace_file(rng, &self.cwd) }),
            "Write" => json!({
                "file_path": synth::workspace_file(rng, &self.cwd),
                "content": synth::text(rng, "file body", self.turn, 20, 400),
            }),
            "Edit" => json!({
                "file_path": synth::workspace_file(rng, &self.cwd),
                "old_string": synth::text(rng, "before", self.turn, 5, 60),
                "new_string": synth::text(rng, "after", self.turn, 5, 60),
            }),
            "Grep" => json!({
                "pattern": format!("synthetic-{}", rng.below(1_000)),
                "path": self.cwd,
                "output_mode": "content",
            }),
            _ => json!({ "pattern": "**/*.rs", "path": self.cwd }),
        }
    }

    fn queue_operation(&mut self, rng: &mut Rng, operation: &str) -> Value {
        let timestamp = self.tick(rng);
        let mut record = json!({
            "type": "queue-operation",
            "operation": operation,
            "timestamp": timestamp,
            "sessionId": self.id,
        });
        if operation == "enqueue" {
            record["content"] = json!(synth::text(rng, "queued prompt", self.turn, 4, 30));
        }
        record
    }

    fn mode(&self, rng: &mut Rng) -> Value {
        json!({
            "type": "mode",
            "mode": rng.pick(PERMISSION_MODES),
            "sessionId": self.id,
        })
    }

    fn last_prompt(&self) -> Value {
        json!({
            "type": "last-prompt",
            "lastPrompt": self.last_prompt,
            "leafUuid": self.leaf,
            "sessionId": self.id,
        })
    }
}

/// How many of a conversation's opening `user` and `assistant` records a
/// subagent transcript added by [`add_subagents`] is built from.
const SUBAGENT_RECORDS: usize = 6;

/// Give every `every`th conversation under `claude_root` (the directory that
/// holds `projects/`) one subagent transcript, as a history whose children
/// arrive after its first import has them: `projects/<slug>/<session>/
/// subagents/agent-<id>.jsonl`, the subagent stream of the layout.
///
/// Conversations are counted in path order (project folder, then file name),
/// so the same tree, `every` and `seed` add the same files byte for byte. A
/// subagent is built from its parent's first records: each is marked
/// `isSidechain` with the subagent's own `agentId`, keeps the parent's
/// `sessionId` (the link a reader follows to the root), and gets uuids,
/// message ids and request ids of its own, chained in order. A conversation
/// with no `user` or `assistant` record gets none. Returns how many were
/// written.
pub fn add_subagents(claude_root: &Path, every: usize, seed: u64) -> io::Result<usize> {
    if every == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "every must be at least 1",
        ));
    }
    let projects = claude_root.join("projects");
    let mut seen = 0usize;
    let mut made = 0usize;
    for folder in sorted_entries(&projects)? {
        if !folder.is_dir() {
            continue;
        }
        for transcript in sorted_entries(&folder)? {
            if !transcript.is_file() || transcript.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            seen += 1;
            if !seen.is_multiple_of(every) {
                continue;
            }
            let mut rng = Rng::stream(seed, seen as u64);
            let Some((session, agent, text)) = subagent_from(&transcript, &mut rng)? else {
                continue;
            };
            let dir = folder.join(&session).join("subagents");
            fs::create_dir_all(&dir)?;
            fs::write(dir.join(format!("agent-{agent}.jsonl")), text)?;
            made += 1;
        }
    }
    Ok(made)
}

/// The subagent transcript built from `transcript`'s opening records: its
/// parent's session id, its own agent id and its bytes.
fn subagent_from(transcript: &Path, rng: &mut Rng) -> io::Result<Option<(String, String, String)>> {
    let text = fs::read_to_string(transcript)?;
    let records: Vec<Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| matches!(record["type"].as_str(), Some("user" | "assistant")))
        .take(SUBAGENT_RECORDS)
        .collect();
    let Some(first) = records.first() else {
        return Ok(None);
    };
    let session = match first["sessionId"].as_str() {
        Some(id) => id.to_owned(),
        None => match transcript.file_stem() {
            Some(stem) => stem.to_string_lossy().into_owned(),
            None => return Ok(None),
        },
    };
    let agent = format!("a{}", rng.hex(16));
    let mut renamed = std::collections::BTreeMap::new();
    let mut parent = Value::Null;
    let mut out = String::new();
    for mut record in records {
        let uuid = rng.uuid(4);
        if let Some(old) = record["uuid"].as_str() {
            renamed.insert(old.to_owned(), uuid.clone());
        }
        let map = record.as_object_mut().expect("record is an object");
        map.insert("uuid".into(), json!(uuid));
        map.insert("parentUuid".into(), parent);
        map.insert("isSidechain".into(), json!(true));
        map.insert("agentId".into(), json!(agent));
        map.insert("sessionId".into(), json!(session));
        if let Some(call) = map
            .get("sourceToolAssistantUUID")
            .and_then(Value::as_str)
            .and_then(|old| renamed.get(old))
        {
            map.insert("sourceToolAssistantUUID".into(), json!(call));
        }
        if map.get("type").and_then(Value::as_str) == Some("assistant") {
            map.insert(
                "requestId".into(),
                json!(format!("req_synth_{}", rng.hex(24))),
            );
            if let Some(message) = map.get_mut("message").and_then(Value::as_object_mut) {
                message.insert("id".into(), json!(format!("msg_synth_{}", rng.hex(24))));
            }
        }
        parent = json!(uuid);
        out.push_str(&serde_json::to_string(&record).map_err(io::Error::other)?);
        out.push('\n');
    }
    Ok(Some((session, agent, out)))
}

/// The entries of `dir`, in path order.
fn sorted_entries(dir: &Path) -> io::Result<Vec<std::path::PathBuf>> {
    let mut entries = fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort();
    Ok(entries)
}

/// How much of a transcript's end [`append_assistant_line`] reads first; it
/// reads further back, doubling, until it finds what it needs.
const APPEND_TAIL_BYTES: u64 = 64 * 1024;

/// Append one assistant reply holding `text` to `transcript`, as the agent
/// would write it while a reader watches: a clone of the file's last
/// `assistant` record with a new `uuid`, `requestId` and `message.id`, one
/// text block, chained onto the file's last timeline record (`parentUuid`)
/// and stamped one second after it. The line is written whole, in one write.
///
/// Only the file's end is read, so a large transcript costs no more than a
/// small one. Nothing here reads a clock or draws at random: the new ids are
/// derived from the record it chains onto and from `text`, so the same file
/// and `text` give the same line, and two different texts two different ids.
pub fn append_assistant_line(transcript: &Path, text: &str) -> io::Result<()> {
    let (leaf, template) = tail_records(transcript)?;
    let leaf_uuid = leaf["uuid"].as_str().unwrap_or_default().to_owned();
    let mut digest = Sha256::new();
    digest.update(leaf_uuid.as_bytes());
    digest.update([0]);
    digest.update(text.as_bytes());
    let digest = digest.finalize();
    let mut rng = Rng::new(u64::from_be_bytes(
        digest[..8]
            .try_into()
            .expect("a digest is longer than 8 bytes"),
    ));

    let mut record = template;
    let map = record.as_object_mut().expect("record is an object");
    map.insert("uuid".into(), json!(rng.uuid(4)));
    map.insert("parentUuid".into(), json!(leaf_uuid));
    if let Some(stamp) = leaf["timestamp"].as_str().and_then(parse_iso8601) {
        map.insert("timestamp".into(), json!(clock::iso8601(stamp + 1_000)));
    }
    map.insert(
        "requestId".into(),
        json!(format!("req_synth_{}", rng.hex(24))),
    );
    let message = map
        .get_mut("message")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| io::Error::other("the last assistant record has no message"))?;
    message.insert("id".into(), json!(format!("msg_synth_{}", rng.hex(24))));
    message.insert("content".into(), json!([{ "type": "text", "text": text }]));
    message.insert("stop_reason".into(), json!("end_turn"));

    let mut line = serde_json::to_string(&record).map_err(io::Error::other)?;
    line.push('\n');
    fs::OpenOptions::new()
        .append(true)
        .open(transcript)?
        .write_all(line.as_bytes())
}

/// The last record that carries a `uuid` (the chain's leaf) and the last
/// `assistant` record, read from the end of `transcript`.
fn tail_records(transcript: &Path) -> io::Result<(Value, Value)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(transcript)?;
    let len = file.metadata()?.len();
    let mut window = APPEND_TAIL_BYTES.min(len);
    loop {
        let start = len - window;
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::with_capacity(window as usize);
        (&mut file).take(window).read_to_end(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes);
        let mut lines: Vec<&str> = text.lines().collect();
        if start > 0 && !lines.is_empty() {
            // The window's first line may begin inside a record.
            lines.remove(0);
        }
        let mut leaf = None;
        let mut template = None;
        for line in lines.iter().rev() {
            let Ok(record) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if leaf.is_none() && record["uuid"].is_string() {
                leaf = Some(record.clone());
            }
            if template.is_none() && record["type"] == "assistant" && record["message"].is_object()
            {
                template = Some(record);
            }
            if leaf.is_some() && template.is_some() {
                break;
            }
        }
        if let (Some(leaf), Some(template)) = (leaf, template) {
            return Ok((leaf, template));
        }
        if start == 0 {
            return Err(io::Error::other(format!(
                "{} holds no assistant record to clone",
                transcript.display()
            )));
        }
        window = (window * 2).min(len);
    }
}

/// Milliseconds since the epoch of a `YYYY-MM-DDTHH:MM:SS[.fff]Z` stamp, the
/// form [`clock::iso8601`] writes; `None` for anything else.
pub(crate) fn parse_iso8601(stamp: &str) -> Option<i64> {
    let bytes = stamp.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[10] != b'T' || !stamp.ends_with('Z') {
        return None;
    }
    let number = |range: std::ops::Range<usize>| stamp.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    let milli = match stamp.get(19..stamp.len() - 1)? {
        "" => 0,
        fraction => {
            let digits = fraction.strip_prefix('.')?;
            let padded = format!("{digits:0<3}");
            padded.get(..3)?.parse::<i64>().ok()?
        }
    };
    // Howard Hinnant's `days_from_civil`, the inverse of the clock's.
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * MS_PER_DAY + ((hour * 60 + minute) * 60 + second) * 1_000 + milli)
}

/// Exactly `len` bytes of plain ASCII words (no JSON escaping), each piece
/// led by a space so it reads as more of the echoed prompt.
fn synth_padding(len: usize) -> String {
    const PIECE: &str = " synthetic padding";
    let mut out = PIECE.repeat(len / PIECE.len() + 1);
    out.truncate(len);
    out
}

#[cfg(test)]
mod tests {
    use super::{Session, parse_iso8601};
    use crate::clock::{BASE_EPOCH_MS, MS_PER_DAY, iso8601};
    use crate::prng::Rng;
    use crate::report::LineSink;
    use serde_json::Value;

    fn session_lines(budget: u64, seed: u64, tool_ratio: f64) -> Vec<Value> {
        let mut rng = Rng::new(seed);
        let mut session = Session::new(&mut rng, 4);
        let mut buffer = Vec::new();
        let mut sink = LineSink::new(&mut buffer);
        session
            .write(&mut sink, &mut rng, budget, tool_ratio)
            .unwrap();
        sink.finish().unwrap();
        String::from_utf8(buffer)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn spends_the_budget_exactly() {
        for budget in [4u64, 5, 6, 7, 11, 64, 501] {
            for seed in [1u64, 2, 3] {
                assert_eq!(session_lines(budget, seed, 0.3).len() as u64, budget);
            }
        }
    }

    #[test]
    fn opens_with_a_latch_and_closes_on_the_leaf() {
        let lines = session_lines(40, 5, 0.5);
        assert_eq!(lines[0]["type"], "atis-latch");
        let last = lines.last().unwrap();
        assert_eq!(last["type"], "last-prompt");
        let leaf = last["leafUuid"].as_str().unwrap();
        let final_turn = lines
            .iter()
            .rev()
            .find(|line| line["uuid"].is_string())
            .unwrap();
        assert_eq!(final_turn["uuid"], leaf);
    }

    #[test]
    fn the_parent_chain_is_unbroken() {
        let lines = session_lines(200, 11, 0.4);
        let mut previous: Option<String> = None;
        for line in &lines {
            let Some(uuid) = line["uuid"].as_str() else {
                continue; // marker records sit outside the chain
            };
            match &previous {
                None => assert!(line["parentUuid"].is_null(), "session must open on null"),
                Some(parent) => assert_eq!(line["parentUuid"], Value::String(parent.clone())),
            }
            previous = Some(uuid.to_string());
        }
        assert!(previous.is_some());
    }

    #[test]
    fn every_tool_use_has_its_result() {
        let lines = session_lines(400, 21, 1.0);
        let mut calls = Vec::new();
        let mut results = Vec::new();
        for line in &lines {
            let Some(blocks) = line["message"]["content"].as_array() else {
                continue;
            };
            for block in blocks {
                match block["type"].as_str() {
                    Some("tool_use") => calls.push(block["id"].as_str().unwrap().to_string()),
                    Some("tool_result") => {
                        results.push(block["tool_use_id"].as_str().unwrap().to_string())
                    }
                    _ => {}
                }
            }
        }
        assert!(!calls.is_empty());
        assert_eq!(calls, results);
    }

    #[test]
    fn the_tool_ratio_is_honoured() {
        assert_eq!(tool_use_blocks(&session_lines(600, 33, 0.0)), 0);
        assert!(tool_use_blocks(&session_lines(600, 33, 1.0)) > 20);
    }

    #[test]
    fn timestamps_advance_monotonically() {
        let lines = session_lines(300, 44, 0.3);
        let stamps: Vec<&str> = lines
            .iter()
            .filter_map(|line| line["timestamp"].as_str())
            .collect();
        assert!(stamps.len() > 10);
        assert!(stamps.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn a_stamp_reads_back_to_the_milliseconds_it_was_written_from() {
        for ms in [
            BASE_EPOCH_MS,
            BASE_EPOCH_MS + 13 * 3_600_000 + 7 * 60_000 + 42_000 + 375,
            BASE_EPOCH_MS + 789 * MS_PER_DAY + 999,
            0,
            -MS_PER_DAY - 1,
        ] {
            assert_eq!(parse_iso8601(&iso8601(ms)), Some(ms), "{}", iso8601(ms));
        }
        assert_eq!(
            parse_iso8601("2026-01-01T00:00:01Z"),
            Some(BASE_EPOCH_MS + 1_000)
        );
        assert_eq!(
            parse_iso8601("2026-01-01T00:00:00.5Z"),
            Some(BASE_EPOCH_MS + 500)
        );
        for bad in [
            "",
            "2026-01-01",
            "2026-01-01T00:00:00.000",
            "not a stamp at all!",
        ] {
            assert_eq!(parse_iso8601(bad), None, "{bad}");
        }
    }

    fn tool_use_blocks(lines: &[Value]) -> usize {
        lines
            .iter()
            .filter_map(|line| line["message"]["content"].as_array())
            .flatten()
            .filter(|block| block["type"] == "tool_use")
            .count()
    }
}
