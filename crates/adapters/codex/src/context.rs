//! What a thread's context window holds, by part.
//!
//! The agent never says it, but its rollout lets it be told: every piece of a
//! request is recorded with a label, and after each answer the model's own
//! count of the request. What was recorded between two counts is what the
//! window grew by, so its figure needs no tokenizer. Only pieces that came
//! between the same two counts share what they grew it by, after their
//! length.
//!
//! A compaction's record holds all of the history that goes on from it, so
//! nothing before it is in the window.
//!
//! What is kept of a line is lengths, and names and paths from the lists of
//! tools, skills and instruction files. The labels and the tool definitions
//! are in the rollouts of 0.164 and later
//! (`groundtruth/codex/sources/0.179.0.writer.json`).

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::iter;
use std::path::{Path, PathBuf};

use rosetta_adapter_support::context::{
    ContextAnswer, ContextFold, ContextRecord, ContextSource, LINE_HEAD, TranscriptContext,
};
use rosetta_core::context::{
    ContextEntry, ContextEntryKind, ContextItem, ContextPart, ContextPartId, ContextReading,
    ContextScope, ContextUnavailable,
};
use rosetta_core::ids::has_drive_root;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Value;

pub static SOURCE: ContextSource = ContextSource {
    session_of: |path| crate::storage::named_path(path)?.session,
    record: ContextRecord::Transcript(TranscriptContext {
        fills: |head| types(&String::from_utf8_lossy(head)).next() == Some("compacted"),
        fold: |home| Box::new(Window::new(home)),
    }),
};

/// How many bytes of a text come to one token, by what the text is. The
/// pieces of one request share its exact count, so only their proportions rest
/// on these: over the first requests of 102 threads of 0.164 to 0.179 they put
/// at most 2.5% of the tokens on a wrong row, and 0.5% in the median.
mod bytes_per_token {
    pub const DEFINITIONS: f64 = 4.65;
    pub const SYSTEM_PROMPT: f64 = 5.1;
    pub const PATH: f64 = 2.8;
    /// What a skill's author says of it.
    pub const PROSE: f64 = 4.9;
    pub const TEXT: f64 = 4.4;
}

/// The sections, each at its place in [`Window::rows`].
#[derive(Clone, Copy)]
enum Section {
    BuiltinTools,
    SystemPrompt,
    OtherInstructions,
    ToolResults,
    ToolCalls,
    Reasoning,
    Replies,
    YourMessages,
    /// What the agents of one session write to each other.
    Messages,
    Attachments,
    /// What a compaction wrote of the conversation before it.
    Summary,
    /// What a count holds beyond the pieces recorded for it.
    Overhead,
}

const SECTIONS: [(ContextPartId, &str); 12] = [
    (ContextPartId::System, "builtin-tools"),
    (ContextPartId::System, "system-prompt"),
    (ContextPartId::System, "other-instructions"),
    (ContextPartId::Conversation, "tool-results"),
    (ContextPartId::Conversation, "tool-calls"),
    (ContextPartId::Conversation, "reasoning"),
    (ContextPartId::Conversation, "replies"),
    (ContextPartId::Conversation, "your-messages"),
    (ContextPartId::Conversation, "messages"),
    (ContextPartId::Conversation, "attachments"),
    (ContextPartId::Conversation, "summary"),
    (ContextPartId::Conversation, "overhead"),
];

impl From<Section> for usize {
    fn from(section: Section) -> Self {
        section as Self
    }
}

type Entry = (ContextEntryKind, String, Option<ContextScope>);

/// One figure: a section, a server or one of its tools, a skill, a file.
#[derive(Clone)]
struct Row {
    part: ContextPartId,
    /// `None`: words of the part that belong to none of its entries.
    entry: Option<Entry>,
    /// One thing the entry holds.
    item: Option<ContextItem>,
    tokens: u64,
}

/// Something that is in the window and not counted yet.
#[derive(Clone, Copy)]
struct Piece {
    row: usize,
    /// An estimate after its length. `None`: a picture or an encrypted text,
    /// whose length says nothing.
    tokens: Option<f64>,
    by_model: bool,
}

#[derive(Clone)]
struct Window {
    /// The folder the agent keeps its data in.
    home: PathBuf,
    rows: Vec<Row>,
    /// Recorded since the last count, oldest first.
    pending: Vec<Piece>,
    size: u64,
    /// The thread's running total at the last count.
    counted: Option<Usage>,
    /// The agent's own estimate of the whole, between a compaction and the
    /// next count.
    guess: Option<u64>,
    /// Whether the tool definitions were recorded.
    defined: bool,
    /// Whether the window begins in another rollout, which this one goes on
    /// from.
    based: bool,
    /// The folders a list of skills writes by a short name.
    roots: BTreeMap<String, String>,
}

impl Window {
    fn new(home: &Path) -> Self {
        let section = |(part, name): (ContextPartId, &str)| Row {
            part,
            entry: Some((ContextEntryKind::Section, name.to_owned(), None)),
            item: None,
            tokens: 0,
        };
        Self {
            home: home.to_owned(),
            rows: SECTIONS.map(section).into(),
            pending: Vec::new(),
            size: 0,
            counted: None,
            guess: None,
            defined: false,
            based: false,
            roots: BTreeMap::new(),
        }
    }
}

impl ContextFold for Window {
    fn line(&mut self, line: &[u8]) {
        let head = String::from_utf8_lossy(&line[..line.len().min(LINE_HEAD)]);
        let mut types = types(&head);
        match (types.next(), types.next()) {
            (Some("response_item"), _) => {
                if let Some(item) = payload(line) {
                    self.item(&item);
                }
            }
            (Some("event_msg"), Some("token_count")) => {
                if let Some(TokenCount { info: Some(info) }) = payload(line) {
                    self.count(&info);
                }
            }
            // One that cannot be read leaves nothing to go on from either.
            (Some("compacted"), _) => self.compacted(&payload(line).unwrap_or_default()),
            (Some("session_meta"), _) => {
                let meta: Option<SessionMeta> = payload(line);
                self.based |= meta.is_some_and(|meta| meta.history_base.is_some());
            }
            _ => {}
        }
    }

    fn answer(&self) -> ContextAnswer {
        let mut window = Cow::Borrowed(self);
        if let Some(guess) = self.guess {
            window.to_mut().settle(guess, 0, 0);
        }
        if self.based {
            Err(ContextUnavailable::Unreadable)
        } else if window.used() == 0 || self.size == 0 {
            Err(ContextUnavailable::Uncounted)
        } else if !self.defined {
            Err(ContextUnavailable::Unsupported)
        } else {
            Ok(window.reading())
        }
    }
}

/// What goes into the window.
impl Window {
    fn compacted(&mut self, compacted: &Compacted<'_>) {
        *self = Self {
            size: self.size,
            counted: self.counted,
            ..Self::new(&self.home)
        };
        for item in compacted.replacement_history.iter().flatten() {
            self.item(item);
        }
        // The summary is encrypted, and is what the request that wrote it was
        // answered with.
        let summary = self
            .pending
            .iter_mut()
            .rfind(|piece| piece.row == Section::Summary as usize);
        if let (Some(summary), Some(last)) = (summary, &compacted.latest_token_usage_record)
            && compacted.compaction_response_id.as_ref() == Some(&last.response_id)
        {
            summary.tokens = Some(last.usage.output_tokens as f64);
        }
        // Whoever wrote it, all of it goes into the next request.
        for piece in &mut self.pending {
            piece.by_model = false;
        }
    }

    fn item(&mut self, item: &Item<'_>) {
        let (section, words) = match &*item.kind {
            "message" => return self.message(item),
            "additional_tools" => {
                self.defined = true;
                return item.tools.iter().for_each(|tool| self.definition(tool));
            }
            // How the model is asked from here on, which is no text.
            "configuration_update" => return,
            "reasoning" => (Section::Reasoning, None),
            "agent_message" => (Section::Messages, item.content.as_ref()),
            "compaction" | "context_compaction" => (Section::Summary, None),
            kind if kind.ends_with("_output") => (Section::ToolResults, item.output.as_ref()),
            kind if kind.ends_with("_call") => (
                Section::ToolCalls,
                item.arguments.as_ref().or(item.input.as_ref()),
            ),
            _ => (Section::Overhead, None),
        };
        let by_model = matches!(section, Section::Reasoning | Section::ToolCalls);
        for text in words.map_or(vec![None], Words::texts) {
            let tokens = text.map(|text| text.len() as f64 / bytes_per_token::TEXT);
            self.push(section, tokens, by_model);
        }
    }

    fn message(&mut self, item: &Item<'_>) {
        let labels = item
            .metadata
            .iter()
            .flat_map(|data| &data.content_item_kinds);
        let labels = labels.map(String::as_str).chain(iter::repeat(""));
        let texts = item.content.iter().flat_map(Words::texts);
        for (text, label) in texts.zip(labels) {
            self.text(&item.role, label, text);
        }
    }

    /// One text of a message, by its label, or by its author where the label
    /// is none of these.
    fn text(&mut self, role: &str, label: &str, text: Option<&str>) {
        let words = text.unwrap_or_default();
        let section = match (label, role) {
            ("skills.instructions" | "host_skills.instructions" | "skills.catalog", _) => {
                return self.skills(words);
            }
            ("tools.deferred_namespaces", _) => return self.namespaces(words),
            ("agents_md.instructions", _) => return self.files(words),
            ("model.base_instructions" | "model.instructions", _) => Section::SystemPrompt,
            ("exec.command_sessions", _) => Section::ToolResults,
            ("skills.selected_skill_instructions" | "user.image", _) => Section::Attachments,
            (_, "assistant") => Section::Replies,
            ("", "user") => Section::YourMessages,
            _ if label.starts_with("user.") => Section::YourMessages,
            _ => Section::OtherInstructions,
        };
        let per_token = match section {
            Section::SystemPrompt => bytes_per_token::SYSTEM_PROMPT,
            _ => bytes_per_token::TEXT,
        };
        let tokens = text.map(|text| text.len() as f64 / per_token);
        self.push(section, tokens, role == "assistant");
    }

    /// The definition of a tool, or of a namespace of them. A server's are
    /// told apart, and the agent's own are one figure.
    fn definition(&mut self, tool: &Value) {
        let size = |tool: &Value| tool.to_string().len() as f64 / bytes_per_token::DEFINITIONS;
        let word = |tool: &Value, key: &str| tool[key].as_str().unwrap_or_default().to_owned();
        let name = word(tool, "name");
        let Some((server, own)) = server_of(&name) else {
            return self.push(Section::BuiltinTools, Some(size(tool)), false);
        };
        let mut rest = size(tool);
        for one in tool["tools"].as_array().into_iter().flatten() {
            let (name, about) = (word(one, "name"), word(one, "description"));
            let row = self.server(server, Some(held(&name, &about)));
            self.push(row, Some(size(one)), false);
            rest -= size(one);
        }
        let about = word(tool, "description");
        let row = self.server(server, own.map(|name| held(name, &about)));
        self.push(row, Some(rest), false);
    }

    /// The namespaces of tools that are loaded when they are needed, a line
    /// for each: `- mcp__server: what it does`.
    fn namespaces(&mut self, text: &str) {
        for line in text.split_inclusive('\n') {
            let Some(entry) = line.trim_end().strip_prefix("- ") else {
                continue;
            };
            let (name, about) = entry.split_once(": ").unwrap_or((entry, ""));
            let row = match server_of(name) {
                Some((server, own)) => self.server(server, own.map(|name| held(name, about))),
                None => Section::BuiltinTools.into(),
            };
            let tokens = line.len() as f64 / bytes_per_token::TEXT;
            self.push(row, Some(tokens), false);
        }
    }

    /// The list of skills: the folders they are in, a line for each skill, and
    /// how to use them.
    fn skills(&mut self, text: &str) {
        let mut listed = false;
        let mut around = 0.0;
        for line in text.split_inclusive('\n') {
            let words = line.trim_end();
            if words.starts_with("### ") {
                listed = matches!(
                    words,
                    "### Available skills" | "### Added or updated skills:"
                );
            }
            match words.strip_prefix("- ") {
                Some(skill) if listed && !skill.ends_with("from this bounded skills list.") => {
                    let (row, about) = self.skill(skill);
                    let place = line.len() - about;
                    let tokens = about as f64 / bytes_per_token::PROSE
                        + place as f64 / bytes_per_token::PATH;
                    self.push(row, Some(tokens), false);
                }
                entry => {
                    let mut per_token = bytes_per_token::TEXT;
                    if let Some((name, folder)) = entry.and_then(root) {
                        self.roots.insert(name.to_owned(), folder.to_owned());
                        per_token = bytes_per_token::PATH;
                    }
                    around += line.len() as f64 / per_token;
                }
            }
        }
        let row = self.row(ContextPartId::Skills, None, None);
        self.push(row, Some(around), false);
    }

    /// `plugin:name: what it does (file: r0/name/SKILL.md)`, or that same
    /// file as `plugin:name [r0]: what it does`, where `r0` is a folder's
    /// short name. Answers the skill's row, and the length of what it says it
    /// does.
    fn skill(&mut self, line: &str) -> (usize, usize) {
        let (head, said) = line.split_once(": ").unwrap_or((line, ""));
        let (head, short) = head.split_once(" [").unwrap_or((head, ""));
        let (about, file) = said.rsplit_once("(file: ").unwrap_or((said, ""));
        let (plugin, name) = match head.split_once(':') {
            Some((plugin, name)) => (Some(plugin), name),
            None => (None, head),
        };
        let path = short
            .strip_suffix(']')
            .and_then(|short| self.whole(&format!("{short}/{name}/SKILL.md")))
            .or_else(|| self.whole(file.trim_end_matches(')')));
        let (source, scope) = match plugin {
            Some(plugin) => (plugin, Some(ContextScope::Plugin)),
            None => scope_of(path.as_deref().unwrap_or_default(), &self.home),
        };
        let entry = (ContextEntryKind::Skills, source.to_owned(), scope);
        let skill = ContextItem {
            path,
            ..held(name, about)
        };
        let row = self.row(ContextPartId::Skills, Some(entry), Some(skill));
        (row, about.len())
    }

    /// The absolute path of one that may begin with a folder's short name.
    /// `None`: no folder goes by that name.
    fn whole(&self, path: &str) -> Option<String> {
        let below = path
            .split_once('/')
            .and_then(|(short, rest)| Some(format!("{}/{rest}", self.roots.get(short)?)));
        let path = below.unwrap_or_else(|| path.to_owned());
        (path.starts_with('/') || has_drive_root(&path)).then_some(path)
    }

    /// The instruction files, which the agent joins into one text: the
    /// person's own, then the project's below a line that says so. Of where
    /// they were read from it names only the folder the session works in.
    fn files(&mut self, text: &str) {
        let head = text.lines().next().unwrap_or_default();
        let folder = head.strip_prefix("# AGENTS.md instructions for ");
        let (own, project) = match (text.split_once("\n--- project-doc ---\n"), folder) {
            (Some(both), _) => both,
            (None, Some(_)) => ("", text),
            (None, None) => (text, ""),
        };
        let own_path = self.home.join("AGENTS.md").display().to_string();
        let folder = folder.map_or_else(String::new, |folder| format!("{folder}/"));
        for (text, path, scope) in [
            (own, own_path, ContextScope::User),
            (project, format!("{folder}AGENTS.md"), ContextScope::Project),
        ] {
            if text.is_empty() {
                continue;
            }
            let entry = (ContextEntryKind::File, path, Some(scope));
            let row = self.row(ContextPartId::Instructions, Some(entry), None);
            let tokens = text.len() as f64 / bytes_per_token::TEXT;
            self.push(row, Some(tokens), false);
        }
    }

    fn server(&mut self, name: &str, item: Option<ContextItem>) -> usize {
        let entry = (ContextEntryKind::Server, name.to_owned(), None);
        self.row(ContextPartId::Mcp, Some(entry), item)
    }

    fn row(
        &mut self,
        part: ContextPartId,
        entry: Option<Entry>,
        item: Option<ContextItem>,
    ) -> usize {
        let same = |row: &Row| {
            row.part == part
                && row.entry == entry
                && row.item.as_ref().map(which) == item.as_ref().map(which)
        };
        if let Some(at) = self.rows.iter().position(same) {
            return at;
        }
        self.rows.push(Row {
            part,
            entry,
            item,
            tokens: 0,
        });
        self.rows.len() - 1
    }

    fn push(&mut self, row: impl Into<usize>, tokens: Option<f64>, by_model: bool) {
        self.pending.push(Piece {
            row: row.into(),
            tokens,
            by_model,
        });
    }
}

/// What the model counted.
impl Window {
    fn count(&mut self, info: &TokenInfo) {
        self.size = info.model_context_window.unwrap_or(self.size);
        let last = info.last_token_usage;
        if last.input_tokens + last.output_tokens == 0 {
            self.guess = (last.total_tokens > 0).then_some(last.total_tokens);
        } else if self.counted != Some(info.total_token_usage) {
            self.guess = None;
            self.counted = Some(info.total_token_usage);
            self.settle(
                last.input_tokens,
                last.output_tokens,
                last.reasoning_output_tokens,
            );
        }
    }

    /// Shares a count out: `input` tokens of a request, and `output` of its
    /// answer, `reasoned` of them out of sight.
    fn settle(&mut self, input: u64, output: u64, reasoned: u64) {
        // A tool may be done before the count of its call is written, and
        // what it gave goes into the next request.
        let answered = self.pending.iter().rposition(|piece| piece.by_model);
        let later = match answered {
            Some(last) => self.pending.split_off(last + 1),
            None => Vec::new(),
        };
        let asked = self.pending.iter().rposition(|piece| !piece.by_model);
        let mut answer = self.pending.split_off(asked.map_or(0, |last| last + 1));
        let asked = std::mem::replace(&mut self.pending, later);

        let used = self.used();
        self.shrink(used.saturating_sub(input));
        self.share(input.saturating_sub(used), &asked);
        let reasoned = reasoned.min(output);
        self.rows[Section::Reasoning as usize].tokens += reasoned;
        answer.retain(|piece| piece.row != Section::Reasoning as usize);
        self.share(output - reasoned, &answer);
    }

    fn used(&self) -> u64 {
        self.rows.iter().map(|row| row.tokens).sum()
    }

    /// Shares `total` among `pieces` by their estimates. One that has none
    /// takes what the others leave.
    fn share(&mut self, total: u64, pieces: &[Piece]) {
        let known: f64 = pieces.iter().filter_map(|piece| piece.tokens).sum();
        let unknown = pieces.iter().filter(|piece| piece.tokens.is_none()).count();
        let left = (total as f64 - known).max(0.0) / unknown.max(1) as f64;
        let whole: f64 = pieces
            .iter()
            .map(|piece| piece.tokens.unwrap_or(left))
            .sum();
        if whole == 0.0 {
            self.rows[Section::Overhead as usize].tokens += total;
            return;
        }
        let (mut seen, mut given) = (0.0, 0);
        for piece in pieces {
            seen += piece.tokens.unwrap_or(left);
            let upto = (total as f64 * (seen / whole)).round() as u64;
            self.rows[piece.row].tokens += upto - given;
            given = upto;
        }
    }

    /// The window holds `by` tokens less than it did, with no compaction. A
    /// model drops what it reasoned once it has answered. Nobody says what
    /// else would go, so the conversation gives as a whole, and then the rest.
    fn shrink(&mut self, by: u64) {
        let reasoned = &mut self.rows[Section::Reasoning as usize].tokens;
        let dropped = by.min(*reasoned);
        *reasoned -= dropped;
        let mut by = by - dropped;
        for all in [false, true] {
            let gives = |row: &Row| all || row.part == ContextPartId::Conversation;
            let rows = self.rows.iter().filter(|row| gives(row));
            let held: u64 = rows.map(|row| row.tokens).sum();
            let kept = held.saturating_sub(by);
            by -= held - kept;
            let (mut seen, mut left) = (0, 0);
            for row in self.rows.iter_mut().filter(|row| gives(row)) {
                seen += row.tokens;
                let upto = seen * kept / held.max(1);
                row.tokens = upto - left;
                left = upto;
            }
        }
    }

    fn reading(&self) -> ContextReading {
        ContextReading {
            used_tokens: self.used(),
            window_tokens: self.size,
            // The agent makes room at 90% of the model's own window, and
            // reports 95% of that as the window.
            compacts_at_tokens: Some(self.size * 18 / 19),
            parts: [
                ContextPartId::System,
                ContextPartId::Mcp,
                ContextPartId::Skills,
                ContextPartId::Instructions,
                ContextPartId::Conversation,
            ]
            .map(|id| self.part(id))
            .into(),
        }
    }

    fn part(&self, id: ContextPartId) -> ContextPart {
        let mut entries: Vec<ContextEntry> = Vec::new();
        let mut tokens = 0;
        for row in self.rows.iter().filter(|row| row.part == id) {
            tokens += row.tokens;
            let Some((kind, name, scope)) = &row.entry else {
                continue;
            };
            if *kind == ContextEntryKind::Section && row.tokens == 0 {
                continue;
            }
            let same = |entry: &ContextEntry| entry.name == *name && entry.scope == *scope;
            let at = entries.iter().position(same).unwrap_or_else(|| {
                entries.push(ContextEntry {
                    kind: *kind,
                    name: name.clone(),
                    scope: *scope,
                    tokens: Some(0),
                    state: None,
                    holds: None,
                });
                entries.len() - 1
            });
            let entry = &mut entries[at];
            entry.tokens = entry.tokens.map(|sum| sum + row.tokens);
            if let Some(item) = &row.item {
                entry.holds.get_or_insert_default().push(ContextItem {
                    tokens: Some(row.tokens),
                    ..item.clone()
                });
            }
        }
        ContextPart {
            id,
            tokens: (tokens > 0 || !entries.is_empty()).then_some(tokens),
            count: None,
            entries,
        }
    }
}

/// `mcp__server`, or `mcp__server__tool`.
fn server_of(name: &str) -> Option<(&str, Option<&str>)> {
    let name = name.strip_prefix("mcp__")?;
    Some(match name.split_once("__") {
        Some((server, tool)) => (server, Some(tool)),
        None => (name, None),
    })
}

/// A tool or a skill, with the first line of what its author says of it.
fn held(name: &str, about: &str) -> ContextItem {
    let line = about.trim_start().lines().next();
    ContextItem {
        name: name.to_owned(),
        tokens: None,
        about: line.map(|line| line.trim_end().to_owned()),
        path: None,
    }
}

/// What tells it from the entry's others: two folders may each have a skill
/// of one name.
fn which(item: &ContextItem) -> (&str, Option<&str>) {
    (&item.name, item.path.as_deref())
}

/// `` `r0` = `/folder` ``
fn root(line: &str) -> Option<(&str, &str)> {
    line.strip_prefix('`')?
        .strip_suffix('`')?
        .split_once("` = `")
}

/// Whose a skill is that no plugin brought, from where it lies, and the word
/// for it. A project keeps its own in the folders a person's home has, and
/// `home`, the agent's data folder, may be anywhere.
fn scope_of(path: &str, home: &Path) -> (&'static str, Option<ContextScope>) {
    let path = path.replace('\\', "/");
    let mut own = ["/.agents/skills/", "/.codex/skills/"].iter();
    let folder = own.find_map(|own| Some(path.split_once(own)?.0));
    if path.contains("/skills/.system/") {
        ("agent", Some(ContextScope::Agent))
    } else if path.starts_with("/etc/") {
        ("managed", Some(ContextScope::Managed))
    } else if Path::new(&path).starts_with(home.join("skills")) {
        ("user", Some(ContextScope::User))
    } else if let Some(folder) = folder {
        let names: Vec<_> = folder.split('/').collect();
        match names[..] {
            [_, "Users" | "home", _] | ["", "root"] => ("user", Some(ContextScope::User)),
            _ => ("project", Some(ContextScope::Project)),
        }
    } else {
        ("skills", None)
    }
}

/// The record's type, then its payload's: the writer puts each before all
/// else of its object but the time.
fn types(head: &str) -> impl Iterator<Item = &str> {
    head.split("\"type\":\"")
        .skip(1)
        .filter_map(|rest| Some(rest.split_once('"')?.0))
}

fn payload<'a, T: Deserialize<'a>>(line: &'a [u8]) -> Option<T> {
    let record: Record<T> = serde_json::from_slice(line).ok()?;
    Some(record.payload)
}

#[derive(Deserialize)]
struct Record<T> {
    payload: T,
}

#[derive(Deserialize)]
struct SessionMeta {
    history_base: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct TokenCount {
    info: Option<TokenInfo>,
}

#[derive(Deserialize)]
struct TokenInfo {
    last_token_usage: Usage,
    total_token_usage: Usage,
    model_context_window: Option<u64>,
}

#[derive(Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Usage {
    input_tokens: u64,
    output_tokens: u64,
    reasoning_output_tokens: u64,
    total_tokens: u64,
}

#[derive(Default, Deserialize)]
struct Compacted<'a> {
    #[serde(borrow)]
    replacement_history: Option<Vec<Item<'a>>>,
    compaction_response_id: Option<String>,
    latest_token_usage_record: Option<TokenUsageRecord>,
}

#[derive(Deserialize)]
struct TokenUsageRecord {
    response_id: String,
    usage: Usage,
}

/// An item of the model's input, or of its answer.
#[derive(Deserialize)]
struct Item<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow, default)]
    role: Cow<'a, str>,
    #[serde(borrow)]
    content: Option<Words<'a>>,
    #[serde(borrow)]
    output: Option<Words<'a>>,
    #[serde(borrow)]
    arguments: Option<Words<'a>>,
    #[serde(borrow)]
    input: Option<Words<'a>>,
    #[serde(default)]
    tools: Vec<Value>,
    #[serde(rename = "internal_chat_message_metadata_passthrough")]
    metadata: Option<Metadata>,
}

#[derive(Deserialize)]
struct Metadata {
    /// A label for each of the item's texts.
    #[serde(default)]
    content_item_kinds: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Words<'a> {
    Text(#[serde(borrow)] Cow<'a, str>),
    Blocks(#[serde(borrow)] Vec<Block<'a>>),
    Other(IgnoredAny),
}

#[derive(Deserialize)]
struct Block<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow, default)]
    text: Cow<'a, str>,
}

impl Words<'_> {
    /// `None` stands for a picture, a sound or an encrypted text.
    fn texts(&self) -> Vec<Option<&str>> {
        match self {
            Self::Text(text) => vec![Some(&**text)],
            Self::Blocks(blocks) => blocks
                .iter()
                .map(|block| block.kind.ends_with("text").then_some(&*block.text))
                .collect(),
            Self::Other(IgnoredAny) => vec![None],
        }
    }
}
