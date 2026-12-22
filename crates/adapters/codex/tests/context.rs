//! What a thread's context window holds (`src/context.rs`), over invented
//! rollout lines in the shapes the ground truth declares for 0.179.0.
//!
//! Every reading a test takes is checked to close: its parts add up to the
//! count, and no row holds more than its own figure.

use std::path::Path;

use rosetta_adapter_codex::CodexAdapter;
use rosetta_adapter_support::adapter::AgentAdapter;
use rosetta_adapter_support::context::{ContextFold, ContextRecord, LINE_HEAD, TranscriptContext};
use rosetta_core::context::{ContextPart, ContextPartId, ContextReading, ContextUnavailable};
use serde_json::{Value, json};

const WINDOW: u64 = 258_400;
/// The folder the agent keeps its data in.
const ROOT: &str = "/home/someone/.codex";

fn source() -> &'static TranscriptContext {
    match &CodexAdapter.context_source().unwrap().record {
        ContextRecord::Transcript(context) => context,
        ContextRecord::Database(_) => panic!("a rollout is a transcript"),
    }
}

/// The writer puts a record's type before its payload, and a payload's before
/// its other fields.
fn line(record: &str, payload: &str) -> String {
    format!(
        r#"{{"timestamp":"2026-12-22T10:00:00.000Z","ordinal":7,"type":"{record}","payload":{payload}}}"#
    )
}

fn typed(kind: &str, fields: &Value) -> String {
    format!(r#"{{"type":"{kind}",{}"#, &fields.to_string()[1..])
}

fn item(kind: &str, fields: Value) -> String {
    line("response_item", &typed(kind, &fields))
}

/// A message of `(label, text)`.
fn message(role: &str, texts: &[(&str, &str)]) -> Value {
    let block = |(_, text): &(&str, &str)| json!({ "type": "input_text", "text": text });
    json!({
        "type": "message",
        "role": role,
        "content": texts.iter().map(block).collect::<Vec<_>>(),
        "internal_chat_message_metadata_passthrough": {
            "turn_id": "turn-1",
            "content_item_kinds": texts.iter().map(|(label, _)| label).collect::<Vec<_>>(),
        },
    })
}

fn said(role: &str, texts: &[(&str, &str)]) -> String {
    line("response_item", &message(role, texts).to_string())
}

fn usage(input: u64, output: u64, reasoned: u64, total: u64) -> Value {
    json!({
        "input_tokens": input, "cached_input_tokens": 0, "cache_write_input_tokens": 0,
        "output_tokens": output, "reasoning_output_tokens": reasoned, "total_tokens": total,
    })
}

fn count(last: &Value, running: u64) -> String {
    let info = json!({
        "last_token_usage": last,
        "total_token_usage": usage(running, 0, 0, running),
        "model_context_window": WINDOW,
    });
    let count = json!({ "info": info, "rate_limits": null });
    line("event_msg", &typed("token_count", &count))
}

/// A text of so many bytes.
fn text(bytes: usize) -> String {
    "words ".repeat(bytes / 6 + 1)[..bytes].to_owned()
}

struct Thread {
    fold: Box<dyn ContextFold>,
    /// Every request's usage so far, by which a count told twice is known.
    running: u64,
}

impl Thread {
    fn new() -> Self {
        Self {
            fold: (source().fold)(Path::new(ROOT)),
            running: 0,
        }
    }

    /// A thread whose first request held 1,000 tokens of tools and
    /// instructions and 100 of the person's, and whose answer was 300, 120 of
    /// them reasoned and the rest a call.
    fn opened() -> Self {
        let mut thread = Self::new();
        thread
            .add(&line(
                "session_meta",
                r#"{"id":"thread-1","history_base":null}"#,
            ))
            .add(&item(
                "additional_tools",
                json!({ "role": "developer", "tools": [] }),
            ))
            .add(&said(
                "developer",
                &[("model.base_instructions", &text(5100))],
            ))
            .add(&said("user", &[("user.text", &text(440))]))
            .add(&item(
                "reasoning",
                json!({ "summary": [], "encrypted_content": "gAAA" }),
            ))
            .add(&call(&text(100)))
            .count(1_100, 300, 120);
        thread
    }

    fn add(&mut self, line: &str) -> &mut Self {
        self.fold.line(line.as_bytes());
        self
    }

    fn count(&mut self, input: u64, output: u64, reasoned: u64) -> &mut Self {
        self.running += input + output;
        let last = usage(input, output, reasoned, input + output);
        self.add(&count(&last, self.running))
    }

    fn read(&self) -> ContextReading {
        let reading = self.fold.answer().unwrap();
        let sum = |tokens: Vec<Option<u64>>| tokens.into_iter().flatten().sum::<u64>();
        let parts = reading.parts.iter().map(|part| part.tokens).collect();
        assert_eq!(sum(parts), reading.used_tokens, "{reading:?}");
        for part in &reading.parts {
            let entries = part.entries.iter().map(|entry| entry.tokens).collect();
            assert!(sum(entries) <= part.tokens.unwrap_or(0), "{part:?}");
            for entry in &part.entries {
                let held = entry.holds.iter().flatten().map(|item| item.tokens);
                assert!(sum(held.collect()) <= entry.tokens.unwrap(), "{entry:?}");
            }
        }
        reading
    }

    /// The figure of a section, 0 where it is not listed.
    fn tokens(&self, name: &str) -> u64 {
        let reading = self.read();
        let mut entries = reading.parts.iter().flat_map(|part| &part.entries);
        let entry = entries.find(|entry| entry.name == name);
        entry.map_or(0, |entry| entry.tokens.unwrap())
    }
}

fn call(input: &str) -> String {
    item(
        "custom_tool_call",
        json!({ "status": "completed", "call_id": "c1", "name": "exec", "input": input }),
    )
}

fn result(output: Value) -> String {
    item(
        "custom_tool_call_output",
        json!({ "call_id": "c1", "output": output }),
    )
}

fn part(reading: &ContextReading, id: ContextPartId) -> &ContextPart {
    reading.parts.iter().find(|part| part.id == id).unwrap()
}

/// A part's entries by name and scope, each with what it holds.
fn outline(reading: &ContextReading, id: ContextPartId) -> Vec<String> {
    let entries = part(reading, id).entries.iter();
    entries
        .map(|entry| {
            let items = entry.holds.iter().flatten().map(|item| match &item.about {
                Some(about) => format!("{} ({about})", item.name),
                None => item.name.clone(),
            });
            let scope = entry.scope.map(|scope| format!("{scope:?} "));
            format!(
                "{}{}: {}",
                scope.unwrap_or_default(),
                entry.name,
                items.collect::<Vec<_>>().join(", ")
            )
        })
        .collect()
}

/// What a part's entries hold by name, each with its file.
fn files(reading: &ContextReading, id: ContextPartId) -> Vec<(&str, Option<&str>)> {
    let entries = part(reading, id).entries.iter();
    entries
        .flat_map(|entry| entry.holds.iter().flatten())
        .map(|item| (&*item.name, item.path.as_deref()))
        .collect()
}

const NAMESPACES: &str = "<tools>
Deferred tool namespaces:
- goals: Keeps the goals of a long task.
- mcp__codex_apps__files: Finds files.
- mcp__codex_apps__mail
- mcp__notes: Everything about notes.
... 3 additional namespaces omitted.
</tools>";

const SKILLS: &str = "<skills_instructions>
## Skills
A skill is a set of instructions in a file.
### Skill roots
- `r0` = `/Users/someone/.codex/skills/.system`
- `r1` = `/Users/someone/.agents/skills`
- `r2` = `/Users/someone/work/app/.agents/skills`
- `r3` = `/Users/someone/.codex/plugins/cache/shop/figures/1.2.0/skills`
### Available skills
- making-skills: Makes a skill: from an example (file: r0/making-skills/SKILL.md)
- find-a-word: Finds a word (or two) (file: r1/find-a-word/SKILL.md)
- release: (file: r2/release/SKILL.md)
- figures:draw: Draws a figure (file: r3/draw/SKILL.md)
- figures:read: Reads a figure (file: r3/read/SKILL.md)
- 2 additional skills omitted from this bounded skills list.
### How to use skills
- Discovery: The list above is what there is.
</skills_instructions>";

#[test]
fn a_first_request_is_divided_by_its_labels() {
    let tools = json!([
        { "type": "namespace", "name": "functions", "description": "Runs things", "tools": [
            { "type": "function", "name": "exec_command", "description": "Runs a command" },
        ] },
        { "type": "namespace", "name": "mcp__calculator", "description": "Counts", "tools": [
            { "type": "function", "name": "add", "description": "\n Adds two numbers \nand says so" },
            { "type": "function", "name": "subtract", "description": "" },
        ] },
    ]);
    let mut thread = Thread::new();
    thread
        .add(&item(
            "additional_tools",
            json!({ "role": "developer", "tools": tools }),
        ))
        .add(&said(
            "developer",
            &[
                ("model.base_instructions", &text(5100)),
                ("permissions.instructions", &text(880)),
                ("host_skills.instructions", SKILLS),
                ("tools.deferred_namespaces", NAMESPACES),
            ],
        ))
        .add(&said(
            "user",
            &[("environments.environment_context", &text(440))],
        ))
        .add(&said("user", &[("user.text", &text(440))]));
    assert_eq!(thread.fold.answer(), Err(ContextUnavailable::Uncounted));

    thread
        .add(&said("assistant", &[("unknown", "Done.")]))
        .count(10_000, 4, 0);

    let reading = thread.read();
    assert_eq!(reading.used_tokens, 10_004);
    assert_eq!(reading.window_tokens, WINDOW);
    assert_eq!(reading.compacts_at_tokens, Some(244_800));
    assert_eq!(
        outline(&reading, ContextPartId::System),
        ["builtin-tools: ", "system-prompt: ", "other-instructions: "]
    );
    assert_eq!(
        outline(&reading, ContextPartId::Mcp),
        [
            "calculator: add (Adds two numbers), subtract",
            "codex_apps: files (Finds files.), mail",
            "notes: ",
        ]
    );
    assert_eq!(
        outline(&reading, ContextPartId::Skills),
        [
            "Agent agent: making-skills (Makes a skill: from an example)",
            "User user: find-a-word (Finds a word (or two))",
            "Project project: release",
            "Plugin figures: draw (Draws a figure), read (Reads a figure)",
        ]
    );
    assert!(
        part(&reading, ContextPartId::Instructions)
            .entries
            .is_empty()
    );
    assert_eq!(part(&reading, ContextPartId::Instructions).tokens, None);
    assert_eq!(
        outline(&reading, ContextPartId::Conversation),
        ["replies: ", "your-messages: "]
    );

    // The request came to more than the lengths say, each piece as much more.
    let more = thread.tokens("system-prompt") as f64 / 1_000.0;
    let near = |tokens: u64, estimate: f64| {
        let wanted = more * estimate;
        assert!((tokens as f64 - wanted).abs() < 2.0, "{tokens}, {wanted}");
    };
    near(thread.tokens("other-instructions"), 300.0);
    near(thread.tokens("your-messages"), 100.0);
    let notes = "- mcp__notes: Everything about notes.\n";
    near(thread.tokens("notes"), notes.len() as f64 / 4.4);
    // A path has more tokens for its length than words have.
    let release = "- release: (file: r2/release/SKILL.md)\n";
    near(thread.tokens("project"), release.len() as f64 / 2.8);
    let about = "Finds a word (or two) ";
    let find = "- find-a-word: (file: r1/find-a-word/SKILL.md)\n";
    near(
        thread.tokens("user"),
        about.len() as f64 / 4.9 + find.len() as f64 / 2.8,
    );
    // The words around the list belong to no source of skills.
    let skills = part(&reading, ContextPartId::Skills);
    let listed: u64 = skills.entries.iter().filter_map(|entry| entry.tokens).sum();
    let mut around = 0.0;
    for line in SKILLS.split_inclusive('\n') {
        if !line.contains("(file: ") {
            let per_token = if line.starts_with("- `r") { 2.8 } else { 4.4 };
            around += line.len() as f64 / per_token;
        }
    }
    near(skills.tokens.unwrap() - listed, around);
}

#[test]
fn what_came_between_two_counts_is_what_the_window_grew_by() {
    let mut thread = Thread::opened();
    assert_eq!(thread.read().used_tokens, 1_400);
    assert_eq!(thread.tokens("system-prompt"), 1_000);
    assert_eq!(thread.tokens("your-messages"), 100);
    assert_eq!(thread.tokens("reasoning"), 120);
    assert_eq!(thread.tokens("tool-calls"), 180);

    // Its length would make another figure of it.
    thread.add(&result(json!(text(9_000))));
    assert_eq!(thread.read().used_tokens, 1_400, "not counted yet");
    thread
        .add(&said("assistant", &[("unknown", &text(300))]))
        .add(&call(&text(100)))
        .count(3_711, 80, 0);
    assert_eq!(thread.read().used_tokens, 3_791);
    assert_eq!(thread.tokens("tool-results"), 2_311);
    assert_eq!(thread.tokens("replies"), 60);
    assert_eq!(thread.tokens("tool-calls"), 200);
    assert_eq!(thread.tokens("system-prompt"), 1_000, "as first measured");

    // Two results share what they came to.
    thread
        .add(&result(
            json!([{ "type": "input_text", "text": text(300) }]),
        ))
        .add(&said("developer", &[("exec.command_sessions", &text(100))]))
        .add(&said("user", &[("user.text", &text(400))]))
        .add(&said("assistant", &[("unknown", &text(300))]))
        .count(3_791 + 1_000, 50, 0);
    assert_eq!(thread.tokens("tool-results"), 2_311 + 500);
    assert_eq!(thread.tokens("your-messages"), 100 + 500);
}

#[test]
fn a_result_that_is_there_before_its_calls_count_goes_into_the_next_request() {
    let mut thread = Thread::new();
    thread
        .add(&item("additional_tools", json!({ "tools": [] })))
        .add(&said("user", &[("user.text", &text(440))]))
        .add(&call(&text(100)))
        .add(&result(json!(text(9_000))))
        .count(100, 30, 0);
    assert_eq!(thread.tokens("your-messages"), 100);
    assert_eq!(thread.tokens("tool-results"), 0);
    thread
        .add(&said("assistant", &[("unknown", "Done.")]))
        .count(1_130, 5, 0);
    assert_eq!(thread.tokens("tool-results"), 1_000);
}

#[test]
fn a_count_told_twice_is_one() {
    let mut thread = Thread::opened();
    let before = thread.read();
    let again = count(&usage(1_100, 300, 120, 1_400), thread.running);
    thread.add(&result(json!(text(90)))).add(&again);
    assert_eq!(thread.read(), before);
    thread.count(1_500, 10, 0);
    assert_eq!(thread.tokens("tool-results"), 100);
    // An event with the account's limits alone.
    let limits = json!({ "info": null, "rate_limits": {} });
    let before = thread.read();
    thread.add(&line("event_msg", &typed("token_count", &limits)));
    assert_eq!(thread.read(), before);
}

/// A compaction whose summary the request `wrote` was answered with.
fn compacted(wrote: &str) -> String {
    let base = text(5100);
    let history = json!([
        { "type": "additional_tools", "role": "developer", "tools": [] },
        message("developer", &[("model.base_instructions", &base)]),
        message("user", &[("user.text", &text(440))]),
        { "type": "compaction", "encrypted_content": text(9_000) },
        message("assistant", &[("unknown", &text(44))]),
    ]);
    let record = json!({
        "message": "",
        "replacement_history": history,
        "retained_context": { "text": "never read" },
        "compaction_response_id": wrote,
        "latest_token_usage_record": { "response_id": "r9", "usage": usage(8_000, 700, 0, 8_700) },
    });
    line("compacted", &record.to_string())
}

#[test]
fn a_compaction_fills_the_window_anew() {
    let mut thread = Thread::opened();
    thread
        .add(&result(json!(text(9_000))))
        .add(&call(&text(100)))
        .count(9_000, 40, 0)
        .add(&compacted("r9"));
    assert_eq!(thread.fold.answer(), Err(ContextUnavailable::Uncounted));

    // Until the next request the agent goes by an estimate of its own.
    let estimate = count(&usage(0, 0, 0, 3_620), thread.running);
    thread.add(&estimate);
    let reading = thread.read();
    assert_eq!(reading.used_tokens, 3_620);
    assert_eq!(
        outline(&reading, ContextPartId::Conversation),
        ["replies: ", "your-messages: ", "summary: "]
    );
    assert_eq!(thread.read(), reading, "and is not taken for a count");
    assert_eq!(thread.tokens("summary"), 1_400);

    thread
        .add(&said("user", &[("user.text", &text(440))]))
        .add(&said("assistant", &[("unknown", "Done.")]))
        .count(1_910, 5, 0);
    assert_eq!(thread.read().used_tokens, 1_915);
    assert_eq!(thread.tokens("system-prompt"), 1_000);
    assert_eq!(thread.tokens("summary"), 700, "what it was written with");
    assert_eq!(thread.tokens("your-messages"), 200);
    assert_eq!(thread.tokens("replies"), 15);
    assert_eq!(thread.tokens("tool-results"), 0);
}

#[test]
fn a_summary_of_no_known_size_takes_what_the_rest_leaves() {
    let mut thread = Thread::new();
    thread
        .add(&compacted("r8"))
        .add(&said("assistant", &[("unknown", "Done.")]))
        .count(1_510, 5, 0);
    assert_eq!(thread.tokens("summary"), 400);
    assert_eq!(thread.tokens("system-prompt"), 1_000);
}

#[test]
fn a_reading_may_begin_at_a_compaction_and_nowhere_else() {
    let fills = |line: &str| (source().fills)(&line.as_bytes()[..line.len().min(LINE_HEAD)]);
    assert!(fills(&compacted("r9")));
    let quoted = r#"{"timestamp":"","type":"compacted","payload":{}}"#;
    for other in [
        said("user", &[("user.text", quoted)]),
        line("event_msg", r#"{"type":"compacted"}"#),
        line("turn_context", "{}"),
        "{".to_owned(),
        String::new(),
    ] {
        assert!(!fills(&other), "{other}");
    }

    let mut whole = Thread::opened();
    let mut from_there = Thread::new();
    for thread in [&mut whole, &mut from_there] {
        thread.running = 10_000;
        thread
            .add(&compacted("r9"))
            .add(&said("assistant", &[("unknown", "Done.")]))
            .count(2_000, 5, 0);
    }
    assert_eq!(whole.read(), from_there.read());
}

#[test]
fn a_copied_history_goes_into_the_request_after_it() {
    let mut thread = Thread::new();
    thread
        .add(&item("additional_tools", json!({ "tools": [] })))
        .add(&said("user", &[("user.text", &text(440))]))
        .add(&item("reasoning", json!({ "encrypted_content": "gAAA" })))
        .add(&call(&text(440)))
        .add(&result(json!(text(880))))
        .add(&said("assistant", &[("unknown", &text(440))]))
        .add(&item(
            "agent_message",
            json!({ "author": "a", "recipient": "b", "content": [
                { "type": "input_text", "text": text(440) },
                { "type": "encrypted_content", "encrypted_content": "gAAA" },
            ] }),
        ))
        .add(&item("reasoning", json!({ "encrypted_content": "gAAA" })))
        .add(&said("assistant", &[("unknown", &text(440))]))
        .count(700, 90, 50);
    assert_eq!(thread.read().used_tokens, 790);
    assert_eq!(thread.tokens("your-messages"), 100);
    assert_eq!(thread.tokens("tool-calls"), 100);
    assert_eq!(thread.tokens("tool-results"), 200);
    // The two that say no length take the hundred that is left.
    assert_eq!(thread.tokens("messages"), 100 + 50);
    assert_eq!(thread.tokens("reasoning"), 50 + 50);
    assert_eq!(thread.tokens("replies"), 100 + 40);
}

#[test]
fn a_picture_takes_what_the_text_beside_it_leaves() {
    let picture = |thread: &mut Thread, input| {
        let content = json!([
            { "type": "input_image", "image_url": "data:image/png;base64,AAAA" },
            { "type": "input_text", "text": text(440) },
        ]);
        let labels = json!({ "content_item_kinds": ["user.image", "user.text"] });
        thread
            .add(&item(
                "message",
                json!({ "role": "user", "content": content,
                    "internal_chat_message_metadata_passthrough": labels }),
            ))
            .add(&said("assistant", &[("unknown", "Done.")]))
            .count(input, 5, 0);
    };
    let mut thread = Thread::opened();
    picture(&mut thread, 1_400 + 1_200);
    assert_eq!(thread.tokens("attachments"), 1_100);
    assert_eq!(thread.tokens("your-messages"), 100 + 100);
    picture(&mut thread, 2_605 + 60);
    assert_eq!(
        thread.tokens("attachments"),
        1_100,
        "nothing is left for it"
    );
    assert_eq!(thread.tokens("your-messages"), 200 + 60);
}

#[test]
fn growth_that_nothing_was_recorded_for_is_said_as_that() {
    let mut thread = Thread::opened();
    thread.count(1_450, 7, 0);
    assert_eq!(thread.tokens("overhead"), 57);
    thread
        .add(&item("a_kind_of_later", json!({ "data": text(90) })))
        .add(&said("assistant", &[("unknown", "Done.")]))
        .count(1_500, 5, 0);
    assert_eq!(thread.tokens("overhead"), 57 + 43);
}

#[test]
fn a_window_that_holds_less_loses_its_reasoning_first() {
    let mut thread = Thread::opened();
    thread.count(1_350, 0, 0);
    assert_eq!(thread.tokens("reasoning"), 70);
    assert_eq!(thread.tokens("tool-calls"), 180);
    thread.count(1_140, 0, 0);
    assert_eq!(thread.tokens("reasoning"), 0);
    assert_eq!(thread.tokens("tool-calls"), 90);
    assert_eq!(thread.tokens("your-messages"), 50);
    assert_eq!(thread.tokens("system-prompt"), 1_000);
    thread.count(900, 0, 0);
    assert_eq!(thread.tokens("system-prompt"), 900);
    assert_eq!(thread.read().used_tokens, 900);
}

#[test]
fn instruction_files_are_told_by_where_they_are() {
    // After a compaction too.
    let file = |head: &str, text: &str| {
        let whole = format!("{head}\n\n<INSTRUCTIONS>\n{text}\n</INSTRUCTIONS>");
        let mut thread = Thread::new();
        thread
            .add(&compacted("r9"))
            .count(2_000, 0, 0)
            .add(&said("user", &[("agents_md.instructions", &whole)]))
            .count(3_000, 0, 0);
        let reading = thread.read();
        let entries = &part(&reading, ContextPartId::Instructions).entries;
        let tokens = entries.iter().map(|entry| entry.tokens.unwrap());
        assert_eq!(tokens.sum::<u64>(), 1_000);
        outline(&reading, ContextPartId::Instructions)
    };
    let yours = format!("User {}: ", Path::new(ROOT).join("AGENTS.md").display());
    let project = "# AGENTS.md instructions for /work/app for one";
    let own = "Be brief.";
    let both = "Be brief.\n\n--- project-doc ---\n\nBuild with make.";
    assert_eq!(
        file(project, both),
        [&*yours, "Project /work/app for one/AGENTS.md: "]
    );
    assert_eq!(
        file(project, own),
        ["Project /work/app for one/AGENTS.md: "]
    );
    assert_eq!(file("# AGENTS.md instructions", own), [yours]);
}

#[test]
fn a_skill_names_its_own_file_and_a_tool_has_none() {
    let list = "### Skill roots
- `r0` = `/home/me/.agents/skills`
- `r1` = `C:/work/app/.agents/skills`
### Available skills
- draft [new]: Drafts it (file: /etc/codex/skills/draft/SKILL.md)
- sort: Sorts (file: r0/older/sort/SKILL.md)
- sort: Sorts better (file: r0/sort/SKILL.md)
- sort [r0]: Sorts better
- figures:draw [r1]: Draws a figure
- print: (file: D:\\skills\\print\\SKILL.md)
- find [r9]: In a folder nobody named
- keep: In one too (file: r9/keep/SKILL.md)
- plain: No file is told
";
    let mut thread = Thread::opened();
    thread
        .add(&said("developer", &[("skills.catalog", list)]))
        .add(&said(
            "developer",
            &[("tools.deferred_namespaces", NAMESPACES)],
        ))
        .count(3_000, 0, 0);
    let reading = thread.read();
    assert_eq!(
        files(&reading, ContextPartId::Skills),
        [
            ("draft", Some("/etc/codex/skills/draft/SKILL.md")),
            ("sort", Some("/home/me/.agents/skills/older/sort/SKILL.md")),
            ("sort", Some("/home/me/.agents/skills/sort/SKILL.md")),
            ("draw", Some("C:/work/app/.agents/skills/draw/SKILL.md")),
            ("print", Some("D:\\skills\\print\\SKILL.md")),
            ("find", None),
            ("keep", None),
            ("plain", None),
        ]
    );
    assert_eq!(
        files(&reading, ContextPartId::Mcp),
        [("files", None), ("mail", None)]
    );
}

#[test]
fn a_later_list_of_skills_adds_to_the_first() {
    let mut thread = Thread::opened();
    thread.add(&said("developer", &[("host_skills.instructions", SKILLS)]));
    let update = "## Host skills update
### Skill roots
These mappings replace earlier mappings for the same aliases.
- `r4` = `/etc/codex/skills`
### Added or updated skills:
- audit [r4]: Looks things over
- figures:trace: Traces a figure (file: r3/trace/SKILL.md)
- find-a-word: Finds a word (file: r1/find-a-word/SKILL.md)
- mine [r9]
- own: Kept elsewhere (file: C:\\Users\\someone\\.codex\\skills\\own\\SKILL.md)
- theirs: Kept there (file: C:\\work\\.codex\\skills\\theirs\\SKILL.md)
- somewhere
";
    thread
        .add(&said("developer", &[("skills.catalog", update)]))
        .count(3_000, 0, 0);
    assert_eq!(
        outline(&thread.read(), ContextPartId::Skills),
        [
            "Agent agent: making-skills (Makes a skill: from an example)",
            "User user: find-a-word (Finds a word (or two)), own (Kept elsewhere)",
            "Project project: release, theirs (Kept there)",
            "Plugin figures: draw (Draws a figure), read (Reads a figure), trace (Traces a figure)",
            "Managed managed: audit (Looks things over)",
            "skills: mine, somewhere",
        ]
    );
}

#[test]
fn a_skill_in_the_agents_own_folder_is_the_persons_wherever_that_folder_is() {
    for home in ["/srv/profiles/work", "/srv/app/.codex"] {
        let list = format!(
            "### Skill roots
- `r0` = `{home}/skills`
### Available skills
- tidy [r0]: Tidies up
- making-skills: Makes a skill (file: r0/.system/making-skills/SKILL.md)
- theirs: Kept there (file: /srv/other/.codex/skills/theirs/SKILL.md)
"
        );
        let mut thread = Thread {
            fold: (source().fold)(Path::new(home)),
            ..Thread::new()
        };
        thread
            .add(&item("additional_tools", json!({ "tools": [] })))
            .add(&said("developer", &[("skills.catalog", &list)]))
            .count(3_000, 0, 0);
        assert_eq!(
            outline(&thread.read(), ContextPartId::Skills),
            [
                "User user: tidy (Tidies up)",
                "Agent agent: making-skills (Makes a skill)",
                "Project project: theirs (Kept there)",
            ],
            "{home}"
        );
    }
}

#[test]
fn a_window_that_cannot_be_told_is_refused() {
    let mut thread = Thread::new();
    assert_eq!(thread.fold.answer(), Err(ContextUnavailable::Uncounted));

    // Before 0.164 no rollout held the tool definitions, and what they came
    // to would be read as something else.
    thread
        .add(&said("user", &[("user.text", "Hello")]))
        .add(&said("assistant", &[("unknown", "Hello.")]))
        .count(9_000, 5, 0);
    assert_eq!(thread.fold.answer(), Err(ContextUnavailable::Unsupported));

    // A thread that was taken back goes on from another rollout's lines, up to
    // its own first compaction.
    let mut thread = Thread::new();
    let base = r#"{"id":"thread-1","history_base":{"thread_id":"thread-0"}}"#;
    thread
        .add(&line("session_meta", base))
        .add(&item("additional_tools", json!({ "tools": [] })))
        .add(&said("assistant", &[("unknown", "Hello.")]))
        .count(9_000, 5, 0);
    assert_eq!(thread.fold.answer(), Err(ContextUnavailable::Unreadable));
    thread
        .add(&compacted("r9"))
        .add(&said("assistant", &[("unknown", "Hello.")]))
        .count(2_000, 5, 0);
    assert_eq!(thread.read().used_tokens, 2_005);
}

#[test]
fn lines_of_no_use_are_passed_over() {
    let mut thread = Thread::opened();
    let before = thread.read();
    for odd in [
        "",
        "{",
        "\u{0}\u{1}",
        &line("world_state", r#"{"full":true,"state":{}}"#),
        &line("response_item", "7"),
        &line(
            "event_msg",
            r#"{"type":"token_count","info":{"last_token_usage":7}}"#,
        ),
        &item(
            "configuration_update",
            json!({ "reasoning": { "effort": "high" } }),
        ),
    ] {
        thread.add(odd);
    }
    thread.fold.line(b"\xff\xfe\"type\":\"response_item\"");
    assert_eq!(thread.read(), before);
    thread.add(&result(json!(text(90)))).count(1_500, 0, 0);
    assert_eq!(thread.tokens("tool-results"), 100);

    // What was in the window is not in there after a compaction, read or not.
    thread
        .add(&line("compacted", r#"{"replacement_history":7}"#))
        .count(900, 5, 0);
    assert_eq!(thread.fold.answer(), Err(ContextUnavailable::Unsupported));
}

#[test]
fn no_text_of_a_conversation_is_answered() {
    const SECRET: &str = "marzipan";
    let secret = format!("this is for {SECRET}\n- {SECRET}: under (file: {SECRET})");
    let mut thread = Thread::opened();
    for label in [
        "model.base_instructions",
        "permissions.instructions",
        "exec.command_sessions",
        "agents_md.instructions",
        "skills.selected_skill_instructions",
        "a.label_of_later",
        "user.text",
        "unknown",
        "",
    ] {
        for role in ["developer", "user", "assistant"] {
            thread.add(&said(role, &[(label, &secret)]));
        }
    }
    thread
        .add(&call(&secret))
        .add(&result(json!(secret)))
        .add(&result(json!([{ "type": "input_text", "text": secret }])))
        .add(&item(
            "function_call",
            json!({ "name": SECRET, "arguments": secret }),
        ))
        .add(&item(
            "agent_message",
            json!({ "author": SECRET, "content": secret }),
        ))
        .add(&item(
            "reasoning",
            json!({ "summary": [{ "type": "summary_text", "text": secret }] }),
        ))
        .add(&item(SECRET, json!({ "text": secret })))
        .count(9_000, 500, 100);
    let answer = serde_json::to_string(&thread.read()).unwrap();
    assert!(!answer.contains(SECRET), "{answer}");
}
