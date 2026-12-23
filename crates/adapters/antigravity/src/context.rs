//! What a conversation's context window holds, by part.
//!
//! The agent says it itself. Every model call leaves a row in the
//! `gen_metadata` table of the conversation's own store, and the newest row
//! divides the prompt of its call by what it is made of. The division is the
//! agent's estimate, bytes over three; the model's own counts stand beside
//! it, and the reading closes on those.
//!
//! The same row holds the whole prompt as text. Only the numbers and names in
//! [`field`] are decoded, and everything else is stepped over by its length.
//! A division that does not add up, or that has a part unknown here, is the
//! work of a version this file does not know, and is not shown.

use rosetta_adapter_support::context::{
    ContextAnswer, ContextRecord, ContextSource, DatabaseContext,
};
use rosetta_core::context::{
    ContextEntry, ContextEntryKind, ContextItem, ContextPart, ContextPartId, ContextReading,
    ContextUnavailable::{self, Uncounted, Unreadable},
};

use crate::bound::conversation_db_owner;
use crate::raw::conversation::GenMetadataRow;
use crate::raw::cortex::{ChatModelMetadata, GeneratorMetadata};
use crate::raw::wire::{Field, WireValue, read_fields};

pub static SOURCE: ContextSource = ContextSource {
    session_of: |path| conversation_db_owner(path).map(str::to_owned),
    record: ContextRecord::Database(DatabaseContext { sql: SQL, read }),
};

/// The newest call, and the first for its two counts, each by its key.
const SQL: &str = "SELECT idx, data FROM gen_metadata
WHERE idx IN (0, (SELECT MAX(idx) FROM gen_metadata))
ORDER BY idx";

/// Which field of which message holds what, by the names the program's own
/// definitions give them (`exa.cortex_pb`, read in `agy` 1.5.25). The stores
/// of 1.1.20, 1.4.12 and 1.5.25 have them so.
mod field {
    /// `CortexStepGeneratorMetadata.chat_model`: a row's model call.
    pub const CHAT_MODEL: u32 = 1;
    /// `ChatModelMetadata.chat_start_metadata`. The prompt's text stands
    /// beside it, in 1, 2, 8 and 16.
    pub const CHAT_START: u32 = 9;
    /// `ChatStartMetadata.context_window_metadata`.
    pub const WINDOW: u32 = 10;
    /// `ContextWindowMetadata.estimated_tokens_used`: the whole prompt.
    pub const ESTIMATE: u32 = 1;
    /// `ContextWindowMetadata.token_breakdown`: in the newest row alone. The
    /// agent takes it out of a row when it writes the next.
    pub const BREAKDOWN: u32 = 3;
    /// `ContextWindowMetadata.max_context_tokens`: where the agent makes
    /// room, so where a conversation's window ends.
    pub const LIMIT: u32 = 4;
    /// `TokenBreakdown.groups`.
    pub const GROUPS: u32 = 1;
    /// `TopLevelTokenGroup.type`, a number of [`super::kind`].
    pub const GROUP_KIND: u32 = 2;
    /// `TopLevelTokenGroup.children`, each a `TokenGroup`.
    pub const GROUP_PIECES: u32 = 5;
    /// `TokenGroup.name`.
    pub const NAME: u32 = 1;
    /// `TokenGroup.children`: an MCP server's tools.
    pub const TOOLS: u32 = 2;
    /// `TokenGroup.num_tokens`.
    pub const TOKENS: u32 = 3;
}

/// `TokenType`: what a group is made of. The stores read so far have 1 to 7,
/// and the definitions the rest.
mod kind {
    pub const SYSTEM_PROMPT: u64 = 1;
    pub const TOOLS: u64 = 2;
    pub const RULES: u64 = 3;
    /// The prompt's section on the servers and, in a group of its own, the
    /// servers whose tools are loaded up front.
    pub const MCP_TOOLS: u64 = 4;
    pub const SKILLS: u64 = 5;
    pub const SUBAGENTS: u64 = 6;
    pub const CHAT_MESSAGES: u64 = 7;
    pub const WORKFLOWS: u64 = 8;
    pub const PLUGINS: u64 = 9;
    pub const FLOWS: u64 = 10;
}

const SYSTEM: [(u64, &str); 6] = [
    (kind::TOOLS, "builtin-tools"),
    (kind::SYSTEM_PROMPT, "system-prompt"),
    (kind::SUBAGENTS, "subagents"),
    (kind::WORKFLOWS, "workflows"),
    (kind::PLUGINS, "plugins"),
    (kind::FLOWS, "flows"),
];

const REPLIES: &str = "replies";
const CONVERSATION: [&str; 4] = ["tool-results", REPLIES, "your-messages", "system-messages"];

fn read(rows: &[String]) -> ContextAnswer {
    let (Some(first), Some(newest)) = (rows.first(), rows.last()) else {
        return Err(Uncounted);
    };
    let call = Call::read(newest)?;
    let divided: u64 = (kind::SYSTEM_PROMPT..=kind::FLOWS)
        .map(|kind| call.estimate_of(kind))
        .sum();
    let messages = call.estimate_of(kind::CHAT_MESSAGES);
    let around = divided - messages;
    // A kind not known here is missing from the sum. And no prompt is its
    // messages alone, as 1.1.20 has it at a conversation's first call.
    if divided != call.estimate || around == 0 || call.limit == 0 {
        return Err(Unreadable);
    }

    // The text around the messages is the same in every call, so it keeps the
    // rate the first call measured. A later call's own rate goes by what was
    // said since, and the fixed text would seem to grow with it. Where the
    // first estimate leaves that text out (1.1.20), its rate is far too high.
    let measured = Call::read(first)
        .ok()
        .filter(|first| first.estimate > 0)
        .map(|first| portion(around, first.prompt, first.estimate))
        .filter(|tokens| *tokens <= call.prompt)
        .unwrap_or_else(|| portion(around, call.prompt, call.estimate));

    let mut fixed = Shares {
        count: measured,
        of: around,
        seen: 0,
    };
    let system: Vec<_> = SYSTEM
        .iter()
        .map(|(kind, name)| section(name, fixed.next(call.estimate_of(*kind))))
        .filter(|entry| entry.tokens != Some(0))
        .collect();
    let skills = fixed.next(call.estimate_of(kind::SKILLS));
    let rules = fixed.next(call.estimate_of(kind::RULES));
    let servers = servers(&call, &mut fixed);
    // The rest is the servers' and the prompt's own section on them.
    let mcp = measured - sum(&system) - skills - rules;
    let said = Shares {
        count: call.prompt - measured,
        of: messages,
        seen: 0,
    };

    Ok(ContextReading {
        used_tokens: call.prompt + call.wrote,
        window_tokens: call.limit,
        compacts_at_tokens: None,
        parts: vec![
            part(ContextPartId::System, sum(&system), system),
            part(ContextPartId::Mcp, mcp, servers),
            part(ContextPartId::Skills, skills, Vec::new()),
            part(ContextPartId::Instructions, rules, Vec::new()),
            part(
                ContextPartId::Conversation,
                call.prompt - measured + call.wrote,
                conversation(&call, said),
            ),
        ],
    })
}

/// The servers whose tools are loaded up front. The prompt's section on the
/// servers holds no tools, and names no server.
fn servers(call: &Call, fixed: &mut Shares) -> Vec<ContextEntry> {
    call.pieces(kind::MCP_TOOLS)
        .filter(|piece| !piece.tools.is_empty())
        .map(|piece| {
            let tools = piece.tools.iter().map(|tool| ContextItem {
                name: tool.name.clone(),
                tokens: Some(fixed.next(tool.tokens)),
                about: None,
                path: None,
            });
            let holds: Vec<_> = tools.collect();
            ContextEntry {
                kind: ContextEntryKind::Server,
                tokens: Some(holds.iter().filter_map(|tool| tool.tokens).sum()),
                holds: Some(holds),
                ..section(&piece.name, 0)
            }
        })
        .collect()
}

/// The messages by who wrote them, with the newest answer among the replies.
/// Empty where a message's name does not say.
fn conversation(call: &Call, mut said: Shares) -> Vec<ContextEntry> {
    let messages: Option<Vec<_>> = call
        .pieces(kind::CHAT_MESSAGES)
        .map(|message| Some((row_of(&message.name)?, message.tokens)))
        .collect();
    let Some(messages) = messages.filter(|_| said.of > 0) else {
        return Vec::new();
    };
    CONVERSATION
        .iter()
        .map(|row| {
            let of_row = messages.iter().filter(|(of, _)| of == row);
            let tokens = said.next(of_row.map(|(_, tokens)| tokens).sum());
            section(row, tokens + if *row == REPLIES { call.wrote } else { 0 })
        })
        .filter(|entry| entry.tokens != Some(0))
        .collect()
}

/// The row a message counts in, from its name: the step it came from and the
/// step's type, "12: RUN_COMMAND". The agent's own `/context` sorts the types
/// so. `None`: a name of another form, as 1.1.20 gives some.
fn row_of(message: &str) -> Option<&'static str> {
    let (step, kind) = message.split_once(": ")?;
    step.parse::<u32>().ok()?;
    Some(match kind {
        "USER_INPUT" => "your-messages",
        "PLANNER_RESPONSE" | "CHECKPOINT" => REPLIES,
        "SYSTEM_MESSAGE" | "FINISH" | "UNSPECIFIED" => "system-messages",
        _ => "tool-results",
    })
}

fn section(name: &str, tokens: u64) -> ContextEntry {
    ContextEntry {
        kind: ContextEntryKind::Section,
        name: name.to_owned(),
        scope: None,
        tokens: Some(tokens),
        state: None,
        holds: None,
    }
}

/// With no tokens the part holds nothing, and has no figure.
fn part(id: ContextPartId, tokens: u64, entries: Vec<ContextEntry>) -> ContextPart {
    ContextPart {
        id,
        tokens: (tokens > 0).then_some(tokens),
        count: None,
        entries,
    }
}

fn sum(entries: &[ContextEntry]) -> u64 {
    entries.iter().filter_map(|entry| entry.tokens).sum()
}

/// Shares a count out over estimates, one after another, so that the shares
/// add up to it.
struct Shares {
    count: u64,
    of: u64,
    seen: u64,
}

impl Shares {
    fn next(&mut self, estimate: u64) -> u64 {
        let before = portion(self.seen, self.count, self.of);
        self.seen += estimate;
        portion(self.seen, self.count, self.of) - before
    }
}

/// As much of `count` as `part` is of `of`. None of them is above what
/// [`tokens`] lets through, so the product fits.
fn portion(part: u64, count: u64, of: u64) -> u64 {
    part * count / of
}

/// A number of tokens. A negative `int32` is written as a number above every
/// `i32`, and no window holds that many.
fn tokens(value: u64) -> Option<u64> {
    (value <= i32::MAX as u64).then_some(value)
}

/// One model call, as its row keeps it.
struct Call {
    /// What the model counted: the prompt, and its answer.
    prompt: u64,
    wrote: u64,
    /// What the agent makes of the same prompt.
    estimate: u64,
    limit: u64,
    /// The pieces of each group, by the group's kind.
    groups: Vec<(u64, Vec<Piece>)>,
}

/// A message, a section of the prompt, a tool, or a server with its tools.
struct Piece {
    name: String,
    tokens: u64,
    tools: Vec<Piece>,
}

impl Call {
    fn read(row: &str) -> Result<Self, ContextUnavailable> {
        let row: GenMetadataRow = serde_json::from_str(row).map_err(|_| Unreadable)?;
        let data = row.data.and_then(|data| data.bytes()).ok_or(Unreadable)?;
        let call = GeneratorMetadata::decode(&data).map_err(|_| Unreadable)?;
        let (prompt, wrote) = call.chat_model.and_then(counted).ok_or(Uncounted)?;
        Self::estimated(&data, prompt, wrote).ok_or(Unreadable)
    }

    fn estimated(data: &[u8], prompt: u64, wrote: u64) -> Option<Self> {
        let window = Message::read(data)?
            .inside(field::CHAT_MODEL)?
            .inside(field::CHAT_START)?
            .inside(field::WINDOW)?;
        let groups = match window.inside(field::BREAKDOWN) {
            Some(breakdown) => breakdown.each(field::GROUPS, |group| {
                let pieces = group.each(field::GROUP_PIECES, Piece::read)?;
                Some((group.count(field::GROUP_KIND)?, pieces))
            })?,
            None => Vec::new(),
        };
        Some(Self {
            prompt,
            wrote,
            estimate: window.count(field::ESTIMATE)?,
            limit: window.count(field::LIMIT)?,
            groups,
        })
    }

    fn pieces(&self, kind: u64) -> impl Iterator<Item = &Piece> {
        let groups = self.groups.iter().filter(move |(of, _)| *of == kind);
        groups.flat_map(|(_, pieces)| pieces)
    }

    fn estimate_of(&self, kind: u64) -> u64 {
        self.pieces(kind).map(|piece| piece.tokens).sum()
    }
}

/// The prompt as the model counted it, and its answer. A call that was tried
/// again has the sum of its tries in `usage`, and the window holds the last.
fn counted(chat: ChatModelMetadata) -> Option<(u64, u64)> {
    let tries = chat.retry_infos.into_iter().filter_map(|one| one.usage);
    let mut counts = chat.usage.into_iter().chain(tries);
    let usage = counts.rfind(|usage| !usage.is_empty())?;
    let prompt = usage
        .input_tokens
        .saturating_add(usage.cache_write_tokens)
        .saturating_add(usage.cache_read_tokens);
    Some((tokens(prompt)?, tokens(usage.output_tokens)?))
}

impl Piece {
    /// `None`: its tools do not add up to it.
    fn read(message: Message<'_>) -> Option<Self> {
        let tools = message.each(field::TOOLS, Self::alone)?;
        let piece = Self::alone(message)?;
        let held: u64 = tools.iter().map(|tool| tool.tokens).sum();
        (tools.is_empty() || held == piece.tokens).then_some(Self { tools, ..piece })
    }

    fn alone(message: Message<'_>) -> Option<Self> {
        Some(Self {
            name: match message.last(field::NAME) {
                Some(name) => name.as_str()?.to_owned(),
                None => String::new(),
            },
            tokens: message.count(field::TOKENS)?,
            tools: Vec::new(),
        })
    }
}

/// A framed message, of which only what is asked for is decoded.
struct Message<'a>(Vec<Field<'a>>);

impl<'a> Message<'a> {
    fn read(bytes: &'a [u8]) -> Option<Self> {
        read_fields(bytes).ok().map(Self)
    }

    fn all(&self, number: u32) -> impl DoubleEndedIterator<Item = WireValue<'a>> {
        let fields = self.0.iter().filter(move |field| field.number == number);
        fields.map(|field| field.value)
    }

    fn last(&self, number: u32) -> Option<WireValue<'a>> {
        self.all(number).next_back()
    }

    fn inside(&self, number: u32) -> Option<Self> {
        Self::read(self.last(number)?.as_bytes()?)
    }

    fn each<T>(&self, number: u32, read: impl Fn(Self) -> Option<T>) -> Option<Vec<T>> {
        self.all(number)
            .map(|value| read(Self::read(value.as_bytes()?)?))
            .collect()
    }

    /// Protobuf writes no zero, so a count that is not there is 0.
    fn count(&self, number: u32) -> Option<u64> {
        match self.last(number) {
            Some(value) => tokens(value.as_u64()?),
            None => Some(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rosetta_capture::{InPlaceOutcome, audit_statement, open_in_place};
    use tempfile::TempDir;

    use super::*;
    use crate::raw::wire::encode::{field_bytes, field_str, field_varint, message};

    /// Stands wherever a row keeps text.
    const TEXT: &str = "nobody reads this";

    fn piece(name: &str, tokens: u64) -> Vec<u8> {
        message(&[field_str(1, name), field_varint(3, tokens)])
    }

    fn server(name: &str, tokens: u64, tools: &[Vec<u8>]) -> Vec<u8> {
        let tools: Vec<_> = tools.iter().map(|tool| field_bytes(2, tool)).collect();
        message(&[piece(name, tokens), message(&tools)])
    }

    fn group(kind: u64, pieces: &[Vec<u8>]) -> Vec<u8> {
        let pieces: Vec<_> = pieces.iter().map(|piece| field_bytes(5, piece)).collect();
        message(&[
            field_str(1, "a group"),
            field_varint(2, kind),
            message(&pieces),
        ])
    }

    fn messages(sent: &[(&str, u64)]) -> Vec<u8> {
        let pieces: Vec<_> = sent.iter().map(|(name, n)| piece(name, *n)).collect();
        group(7, &pieces)
    }

    /// The window's record, with no groups as the agent leaves it once it has
    /// written a later call.
    fn window(estimate: u64, limit: u64, groups: &[Vec<u8>]) -> Vec<u8> {
        let groups: Vec<_> = groups.iter().map(|group| field_bytes(1, group)).collect();
        let breakdown = message(&[message(&groups), field_varint(2, estimate)]);
        message(&[
            field_varint(1, estimate),
            if groups.is_empty() {
                Vec::new()
            } else {
                field_bytes(3, &breakdown)
            },
            field_varint(4, limit),
        ])
    }

    /// A row's `data`: what the model counted in each try (the prompt, how
    /// much of it was cached, the answer) and the window's record.
    fn call(tries: &[(u64, u64, u64)], window: &[u8]) -> Vec<u8> {
        let usage = |(prompt, cached, wrote): (u64, u64, u64)| {
            message(&[
                field_varint(2, prompt - cached),
                field_varint(3, wrote),
                field_varint(5, cached),
            ])
        };
        let all = tries.iter().fold((0, 0, 0), |all, one| {
            (all.0 + one.0, all.1 + one.1, all.2 + one.2)
        });
        let tries: Vec<_> = tries
            .iter()
            .map(|one| field_bytes(17, &field_bytes(2, &usage(*one))))
            .collect();
        let chat = message(&[
            field_str(1, TEXT),
            field_str(2, TEXT),
            field_bytes(4, &usage(all)),
            field_str(8, TEXT),
            field_bytes(9, &field_bytes(10, window)),
            field_str(16, TEXT),
            message(&tries),
        ]);
        message(&[field_bytes(1, &chat), field_str(9, TEXT)])
    }

    /// What stands around the messages of each call here: 9,800 by the
    /// agent's estimate.
    fn around() -> Vec<Vec<u8>> {
        vec![
            group(1, &[piece("identity", 1_000), piece("artifacts", 2_000)]),
            group(2, &[piece("run_command", 2_000), piece("view_file", 3_000)]),
            group(3, &[piece("user_rules", 200)]),
            group(4, &[piece("mcp_servers", 300)]),
            group(5, &[piece("skills", 900)]),
            group(6, &[piece("subagents", 400)]),
        ]
    }

    fn with(mut groups: Vec<Vec<u8>>, group: Vec<u8>) -> Vec<Vec<u8>> {
        groups.push(group);
        groups
    }

    /// The first call, once there is a later one. The model counted 0.7 of
    /// what the agent made of it.
    fn first() -> Vec<u8> {
        call(&[(7_000, 0, 100)], &window(10_000, 512_000, &[]))
    }

    fn later_messages() -> Vec<u8> {
        messages(&[
            ("0: USER_INPUT", 200),
            ("1: PLANNER_RESPONSE", 400),
            ("2: RUN_COMMAND", 3_000),
            ("3: VIEW_FILE", 1_300),
            ("4: SYSTEM_MESSAGE", 100),
        ])
    }

    fn newest() -> Vec<u8> {
        let groups = with(around(), later_messages());
        call(&[(12_860, 12_000, 140)], &window(14_800, 512_000, &groups))
    }

    /// A conversation's own store, held open by its writer as in a running
    /// session.
    struct Store {
        _dir: TempDir,
        db: PathBuf,
        writer: rusqlite::Connection,
    }

    impl Store {
        fn new(calls: &[Vec<u8>]) -> Self {
            let dir = TempDir::new().unwrap();
            let db = dir.path().join("a-conversation.db");
            let writer = rusqlite::Connection::open(&db).unwrap();
            writer.pragma_update(None, "journal_mode", "WAL").unwrap();
            writer
                .execute_batch(
                    "CREATE TABLE `gen_metadata` (`idx` integer,`data` blob,
                     `size` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));",
                )
                .unwrap();
            let store = Self {
                _dir: dir,
                db,
                writer,
            };
            calls.iter().for_each(|call| store.write(call));
            store
        }

        fn write(&self, call: &[u8]) {
            let sql = "INSERT INTO gen_metadata (idx, data)
                       SELECT COUNT(*), ?1 FROM gen_metadata";
            self.writer.execute(sql, [call]).unwrap();
        }

        fn ask(&self) -> ContextAnswer {
            let ContextRecord::Database(database) = &SOURCE.record else {
                panic!("the window is read from a database");
            };
            let InPlaceOutcome::Ready(reader) = open_in_place(&self.db).unwrap() else {
                panic!("the store is there");
            };
            let rows = reader.read(|txn| txn.query_rows(database.sql, None));
            (database.read)(&rows.unwrap().expect("nobody holds the store"))
        }
    }

    fn ask(calls: &[Vec<u8>]) -> ContextAnswer {
        Store::new(calls).ask()
    }

    /// A reading's figures, a line for the total and one for each part.
    fn lines(answer: ContextAnswer) -> Vec<String> {
        let reading = answer.expect("a reading");
        assert_eq!(reading.compacts_at_tokens, None);
        assert_closes(&reading);
        let figure = |tokens: Option<u64>| tokens.map_or("none".to_owned(), |n| n.to_string());
        let total = format!("{} of {}", reading.used_tokens, reading.window_tokens);
        let parts = reading.parts.iter().map(|part| {
            let rows: String = part
                .entries
                .iter()
                .map(|row| format!(" · {} {}", row.name, figure(row.tokens)))
                .collect();
            format!("{:?} {}{rows}", part.id, figure(part.tokens))
        });
        std::iter::once(total).chain(parts).collect()
    }

    fn assert_closes(reading: &ContextReading) {
        let parts: u64 = reading.parts.iter().filter_map(|part| part.tokens).sum();
        assert_eq!(parts, reading.used_tokens, "{reading:?}");
        for part in &reading.parts {
            let rows = sum(&part.entries);
            let whole = part.entries.is_empty() || part.id == ContextPartId::Mcp;
            assert!(
                rows == part.tokens.unwrap_or(0) || whole && rows <= part.tokens.unwrap_or(0),
                "{part:?}"
            );
        }
    }

    #[test]
    fn the_parts_close_on_the_models_own_count() {
        let middle = call(&[(9_000, 7_000, 60)], &window(12_500, 512_000, &[]));
        let answer = ask(&[first(), middle, newest()]);
        let wire = serde_json::to_string(answer.as_ref().unwrap()).unwrap();
        assert!(!wire.contains(TEXT));
        assert_eq!(
            lines(answer),
            [
                "13000 of 512000",
                // 0.7 of the estimates, as the first call measured them.
                "System 5880 · builtin-tools 3500 · system-prompt 2100 · subagents 280",
                "Mcp 210",
                "Skills 630",
                "Instructions 140",
                // What is left: 6,000 over the messages' 5,000, and the 140
                // of the newest answer.
                "Conversation 6140 · tool-results 5160 · replies 620 · your-messages 240 \
                 · system-messages 120",
            ]
        );
    }

    #[test]
    fn an_open_conversation_is_read_as_it_grows() {
        let groups = with(around(), messages(&[("0: USER_INPUT", 200)]));
        let alone = call(&[(7_000, 0, 100)], &window(10_000, 512_000, &groups));
        let store = Store::new(&[alone]);
        let after_one = lines(store.ask());
        assert_eq!(after_one[0], "7100 of 512000");
        assert_eq!(
            after_one[5],
            "Conversation 240 · replies 100 · your-messages 140"
        );
        store.write(&newest());
        assert_eq!(lines(store.ask())[0], "13000 of 512000");
    }

    /// 1.1.20 and its neighbours: the first estimate is of the message alone.
    #[test]
    fn a_first_estimate_without_the_prompt_scales_every_part_the_same() {
        let first = call(&[(7_000, 0, 100)], &window(200, 512_000, &[]));
        let lines = lines(ask(&[first, newest()]));
        // 9,800 of 14,800, of a prompt of 12,860.
        assert!(lines[1].starts_with("System 7298 "), "{}", lines[1]);
        assert!(lines[5].starts_with("Conversation 4485 "), "{}", lines[5]);
    }

    #[test]
    fn a_call_that_was_tried_again_counts_its_last_try() {
        let groups = with(around(), later_messages());
        let window = window(14_800, 512_000, &groups);
        let twice = call(&[(12_700, 0, 300), (12_860, 12_000, 140)], &window);
        assert_eq!(
            lines(ask(&[first(), twice])),
            lines(ask(&[first(), newest()]))
        );
        // A last try that failed before it was counted leaves the one before.
        let failed = call(&[(12_860, 12_000, 140), (0, 0, 0)], &window);
        assert_eq!(
            lines(ask(&[first(), failed])),
            lines(ask(&[first(), newest()]))
        );
    }

    #[test]
    fn servers_loaded_up_front_are_named_with_their_tools() {
        let boards = [piece("list_boards", 400), piece("read_board", 600)];
        let loaded = group(
            4,
            &[
                server("boards", 1_000, &boards),
                server("mail", 200, &[piece("send", 200)]),
            ],
        );
        let groups = with(with(around(), loaded), messages(&[("0: USER_INPUT", 200)]));
        let answer = ask(&[call(&[(5_600, 0, 1)], &window(11_200, 512_000, &groups))]).unwrap();
        assert_closes(&answer);
        let mcp = &answer.parts[1];
        // The prompt's own section on the servers is in the part alone.
        assert_eq!((mcp.tokens, mcp.entries.len()), (Some(750), 2));
        let boards = &mcp.entries[0];
        assert_eq!(boards.kind, ContextEntryKind::Server);
        assert_eq!((boards.name.as_str(), boards.tokens), ("boards", Some(500)));
        let tools = boards.holds.as_ref().unwrap();
        let tools: Vec<_> = tools
            .iter()
            .map(|tool| (tool.name.as_str(), tool.tokens))
            .collect();
        assert_eq!(
            tools,
            [("list_boards", Some(200)), ("read_board", Some(300))]
        );
    }

    #[test]
    fn messages_named_in_another_way_have_no_rows() {
        for name in ["Message 0 (CHAT_MESSAGE_SOURCE_USER)", "first: USER_INPUT"] {
            let sent = messages(&[(name, 200)]);
            let window = window(10_000, 512_000, &with(around(), sent));
            let lines = lines(ask(&[call(&[(7_000, 0, 100)], &window)]));
            assert_eq!(lines[5], "Conversation 240", "{name}");
        }
    }

    #[test]
    fn no_count_yet_is_not_a_window() {
        assert_eq!(ask(&[]), Err(Uncounted));
        let groups = with(around(), later_messages());
        let uncounted = call(&[], &window(14_800, 512_000, &groups));
        assert_eq!(ask(&[first(), uncounted]), Err(Uncounted));
    }

    #[test]
    fn a_layout_not_known_here_is_not_read() {
        let asked = |estimate, limit, groups: &[Vec<u8>]| {
            ask(&[
                first(),
                call(&[(12_860, 0, 140)], &window(estimate, limit, groups)),
            ])
        };
        let known = with(around(), later_messages());
        assert!(asked(14_800, 512_000, &known).is_ok());

        let negative = (-1_i64) as u64;
        let another_kind = with(known.clone(), group(11, &[piece("new", 100)]));
        let below_zero = messages(&[("0: USER_INPUT", 5_000), ("1: FINISH", negative)]);
        let boards = server("boards", 100, &[piece("list_boards", 90)]);
        let not_its_sum = with(known.clone(), group(4, &[boards]));
        for (what, answer) in [
            ("no division", asked(14_800, 512_000, &[])),
            (
                "the message alone",
                asked(5_000, 512_000, &[later_messages()]),
            ),
            ("another total", asked(14_801, 512_000, &known)),
            ("no limit", asked(14_800, 0, &known)),
            ("a limit below zero", asked(14_800, negative, &known)),
            (
                "a kind it does not know",
                asked(14_900, 512_000, &another_kind),
            ),
            (
                "a piece below zero",
                asked(14_800, 512_000, &with(around(), below_zero)),
            ),
            (
                "a server that is not its sum",
                asked(14_900, 512_000, &not_its_sum),
            ),
        ] {
            assert_eq!(answer, Err(Unreadable), "{what}");
        }
        let torn = &newest()[..200];
        assert_eq!(ask(&[first(), torn.to_vec()]), Err(Unreadable));
    }

    /// Any program of the same user can write the store.
    #[test]
    fn whatever_a_row_says_it_adds_up_or_is_not_shown() {
        let row = |data: &[u8]| {
            let data = crate::raw::base64::encode(data);
            serde_json::json!({"idx": 0, "data": {"$base64": data}}).to_string()
        };
        let (first, newest) = (row(&first()), newest());
        for at in 0..newest.len() {
            for mask in [0x01, 0x08, 0x40, 0x80, 0xFF] {
                let mut changed = newest.clone();
                changed[at] ^= mask;
                for rows in [[&first, &row(&changed)], [&row(&changed), &row(&newest)]] {
                    if let Ok(reading) = read(&rows.map(String::clone)) {
                        assert_closes(&reading);
                    }
                }
            }
        }
    }

    #[test]
    fn two_rows_are_read_by_their_key_and_nothing_else_of_the_store() {
        let store = Store::new(&[first(), first(), first(), newest()]);
        let InPlaceOutcome::Ready(reader) = open_in_place(&store.db).unwrap() else {
            panic!("the store is there");
        };
        reader
            .read(|txn| txn.query_rows(SQL, None))
            .unwrap()
            .unwrap();
        let stats = reader.stats();
        assert_eq!((stats.rows, stats.fullscan_steps), (2, 0));
        let columns: Vec<_> = audit_statement(&store.db, SQL)
            .unwrap()
            .read_columns
            .into_iter()
            .collect();
        // The empty name is the table's, asked for no column.
        let of = |column: &str| ("gen_metadata".to_owned(), column.to_owned());
        assert_eq!(columns, [of(""), of("data"), of("idx")]);
    }

    #[test]
    fn every_field_read_is_the_one_the_ground_truth_declares() {
        const CANONICAL: &str =
            include_str!("../../../../groundtruth/antigravity/groundtruth.json");
        let canonical: serde_json::Value = serde_json::from_str(CANONICAL).unwrap();
        let streams = canonical["streams"].as_array().unwrap();
        let store = streams
            .iter()
            .find(|stream| stream["id"] == crate::spec::CONVERSATION_DB)
            .unwrap();
        let messages = &store["facets"][0]["record_types"];
        for (message, name, number) in [
            (
                "CortexStepGeneratorMetadata",
                "chat_model",
                field::CHAT_MODEL,
            ),
            (
                "ChatModelMetadata",
                "chat_start_metadata",
                field::CHAT_START,
            ),
            (
                "ChatStartMetadata",
                "context_window_metadata",
                field::WINDOW,
            ),
            (
                "ContextWindowMetadata",
                "estimated_tokens_used",
                field::ESTIMATE,
            ),
            ("ContextWindowMetadata", "token_breakdown", field::BREAKDOWN),
            ("ContextWindowMetadata", "max_context_tokens", field::LIMIT),
            ("TokenBreakdown", "groups", field::GROUPS),
            ("TopLevelTokenGroup", "type", field::GROUP_KIND),
            ("TopLevelTokenGroup", "children", field::GROUP_PIECES),
            ("TokenGroup", "name", field::NAME),
            ("TokenGroup", "children", field::TOOLS),
            ("TokenGroup", "num_tokens", field::TOKENS),
        ] {
            let declared = &messages[format!("exa.cortex_pb.{message}")]["shape"]["fields"];
            let field = declared.get(format!("{name}#{number}"));
            assert!(field.is_some(), "{message}.{name} is not {number}");
        }
    }

    #[test]
    fn a_conversations_own_store_is_known_by_its_name() {
        let session = SOURCE.session_of;
        assert_eq!(session("conversations/one.db").as_deref(), Some("one"));
        assert_eq!(session("conversations/one.db-wal"), None);
        assert_eq!(session("conversation_summaries.db"), None);
    }
}
