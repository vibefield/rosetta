//! Lossless codec between the closed timeline contract and SQLite's bounded
//! message columns. `detail` is produced only from [`MessageDetail`]; native
//! objects and arbitrary JSON cannot enter this module.

use std::error::Error;

use rosetta_core::timeline::{AssetRef, AttachmentRef, CitationRef};
use rosetta_core::{
    CanonicalText, GroupDerivation, GroupKind, MessageDetail, Provenance, ResponseGroup,
    ServiceTier, TimelineBody, TimelineEntry, TimelineGroup, TokenSnapshot, UsageScope,
};
use rusqlite::Row;
use rusqlite::types::Type;

use crate::{StoreError, tool_codec};

crate::columns::column_map! {
    struct Columns {
        detail: "detail",
        kind: "type",
        content: "content",
        response_id: "response_id",
        response_derivation: "response_derivation",
        block_index: "block_index",
        timeline_id: "timeline_id",
        session_id: "session_id",
        ordinal: "ordinal",
        group_id: "group_id",
        group_kind: "group_kind",
        group_derivation: "group_derivation",
        uuid: "uuid",
        parent_uuid: "parent_uuid",
        ts: "ts",
        model: "model",
        effort: "effort",
        parent_tool_native_id: "parent_tool_native_id",
        in_tokens: "in_tokens",
        out_tokens: "out_tokens",
        cache_r_tokens: "cache_r_tokens",
        cache_w_tokens: "cache_w_tokens",
        think_tokens: "think_tokens",
        cache_w1h_tokens: "cache_w1h_tokens",
        web_searches: "web_searches",
        service_tier: "service_tier",
        route: "route",
        billed_pusd: "billed_pusd",
        usage_scope: "usage_scope",
        requests: "requests",
        agent_version: "agent_version",
        src_cursor: "src_cursor",
        src_offset: "src_offset",
    }
}

#[derive(Debug)]
pub(crate) struct EncodedMessage<'a> {
    pub kind: &'static str,
    pub content: Option<&'a str>,
    pub detail: Option<String>,
}

pub(crate) fn encode(entry: &TimelineEntry) -> Result<EncodedMessage<'_>, StoreError> {
    entry
        .validate()
        .map_err(|error| StoreError::ProjectionInvalid {
            message: format!("invalid timeline entry {}: {error}", entry.timeline_id),
        })?;
    let (kind, content, detail) = match &entry.body {
        TimelineBody::User { text, attachments } => {
            let (content, text_member) = optional_text(text.as_ref());
            let detail =
                (!attachments.is_empty() || text_member.is_some()).then(|| MessageDetail::Prose {
                    text_member,
                    attachments: attachments.clone(),
                    citations: Vec::new(),
                });
            ("user", content, detail)
        }
        TimelineBody::Agent {
            text,
            attachments,
            citations,
        } => {
            let (content, text_member) = optional_text(text.as_ref());
            let detail = (!attachments.is_empty()
                || !citations.is_empty()
                || text_member.is_some())
            .then(|| MessageDetail::Prose {
                text_member,
                attachments: attachments.clone(),
                citations: citations.clone(),
            });
            ("agent", content, detail)
        }
        TimelineBody::Thinking { text } => {
            let (content, text_member) = required_text(text);
            let detail = text_member.map(|text_member| MessageDetail::Thinking {
                text_member: Some(text_member),
            });
            ("thinking", Some(content), detail)
        }
        TimelineBody::Collaboration { event } => {
            let (content, body_member) = optional_text(event.body.as_ref());
            let mut stored = event.clone();
            stored.body = None;
            (
                "collaboration",
                content,
                Some(MessageDetail::Collaboration {
                    event: stored,
                    body_member,
                }),
            )
        }
        TimelineBody::ToolUse { .. } => ("tool_use", None, None),
        TimelineBody::Notice { notice } => (
            "notice",
            None,
            Some(MessageDetail::Notice {
                notice: notice.clone(),
            }),
        ),
        TimelineBody::Summary { purpose, text } => {
            let (content, text_member) = required_text(text);
            (
                "summary",
                Some(content),
                Some(MessageDetail::Summary {
                    purpose: *purpose,
                    text_member,
                }),
            )
        }
    };
    Ok(EncodedMessage {
        kind,
        content,
        detail: detail
            .map(|detail| serde_json::to_string(&detail))
            .transpose()?,
    })
}

fn optional_text(text: Option<&CanonicalText>) -> (Option<&str>, Option<AssetRef>) {
    text.map_or((None, None), |text| {
        let (content, member) = required_text(text);
        (Some(content), member)
    })
}

fn required_text(text: &CanonicalText) -> (&str, Option<AssetRef>) {
    match text {
        CanonicalText::Inline { text } => (text, None),
        CanonicalText::Member { asset, preview, .. } => (preview, Some(asset.clone())),
    }
}

fn decode_error(index: usize, error: impl Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, Type::Text, Box::new(error))
}

fn invalid(message: impl Into<String>) -> rusqlite::Error {
    decode_error(
        0,
        std::io::Error::new(std::io::ErrorKind::InvalidData, message.into()),
    )
}

fn parse_detail(
    row: &Row<'_>,
    column: impl rusqlite::RowIndex,
) -> rusqlite::Result<Option<MessageDetail>> {
    row.get::<_, Option<String>>(column)?
        .map(|json| serde_json::from_str(&json).map_err(|error| decode_error(0, error)))
        .transpose()
}

fn text(content: Option<String>, member: Option<AssetRef>) -> Option<CanonicalText> {
    match (content, member) {
        (Some(preview), Some(asset)) => Some(CanonicalText::Member {
            byte_len: asset.byte_len,
            asset,
            preview,
        }),
        (Some(text), None) => Some(CanonicalText::Inline { text }),
        (None, _) => None,
    }
}

fn prose_detail(
    detail: Option<MessageDetail>,
) -> rusqlite::Result<(Option<AssetRef>, Vec<AttachmentRef>, Vec<CitationRef>)> {
    match detail {
        None => Ok((None, Vec::new(), Vec::new())),
        Some(MessageDetail::Prose {
            text_member,
            attachments,
            citations,
        }) => Ok((text_member, attachments, citations)),
        Some(_) => Err(invalid("message detail does not match prose body")),
    }
}

/// A statement-scoped decoder for full message scans. Column positions are
/// resolved against the actual SELECT layout, never the schema's field order.
/// Like [`decode`], this reads stored facts without calculating display costs.
pub(crate) struct Decoder {
    message: Columns<usize>,
    tool: tool_codec::Columns<usize>,
}

impl Decoder {
    pub(crate) fn new(statement: &rusqlite::Statement<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            message: Columns::resolve(statement)?,
            tool: tool_codec::Columns::resolve(statement)?,
        })
    }

    pub(crate) fn decode(&self, row: &Row<'_>) -> rusqlite::Result<TimelineEntry> {
        decode_columns(row, &self.message, &self.tool)
    }
}

/// Read stored facts for search and internal metadata consumers, which do not
/// use USD costs. Transcript responses opt into [`decode_priced`] instead.
pub(crate) fn decode(row: &Row<'_>) -> rusqlite::Result<TimelineEntry> {
    decode_columns(row, &Columns::NAMED, &tool_codec::Columns::NAMED)
}

pub(crate) fn decode_priced(row: &Row<'_>) -> rusqlite::Result<TimelineEntry> {
    let mut entry = decode(row)?;
    entry.cost = crate::pricing::usage_cost(entry.model.as_deref(), entry.at, &entry.usage);
    Ok(entry)
}

fn decode_columns<I: rusqlite::RowIndex + Copy>(
    row: &Row<'_>,
    columns: &Columns<I>,
    tool_columns: &tool_codec::Columns<I>,
) -> rusqlite::Result<TimelineEntry> {
    let kind: String = row.get(columns.kind)?;
    let content: Option<String> = row.get(columns.content)?;
    let detail = parse_detail(row, columns.detail)?;
    let tool = tool_codec::decode_columns(row, tool_columns)?;
    let body = match kind.as_str() {
        "user" => {
            let (member, attachments, citations) = prose_detail(detail)?;
            if !citations.is_empty() {
                return Err(invalid("user prose cannot carry citations"));
            }
            TimelineBody::User {
                text: text(content, member),
                attachments,
            }
        }
        "agent" => {
            let (member, attachments, citations) = prose_detail(detail)?;
            TimelineBody::Agent {
                text: text(content, member),
                attachments,
                citations,
            }
        }
        "thinking" => {
            let member = match detail {
                None => None,
                Some(MessageDetail::Thinking { text_member }) => text_member,
                Some(_) => return Err(invalid("message detail does not match thinking body")),
            };
            TimelineBody::Thinking {
                text: text(content, member)
                    .ok_or_else(|| invalid("thinking row has no canonical text"))?,
            }
        }
        "collaboration" => {
            let (mut event, body_member) = match detail {
                Some(MessageDetail::Collaboration { event, body_member })
                    if event.body.is_none() =>
                {
                    (event, body_member)
                }
                Some(MessageDetail::Collaboration { .. }) => {
                    return Err(invalid("stored collaboration detail duplicates its body"));
                }
                _ => return Err(invalid("message detail does not match collaboration body")),
            };
            event.body = text(content, body_member);
            TimelineBody::Collaboration { event }
        }
        "tool_use" => {
            if detail.is_some() || content.is_some() {
                return Err(invalid("tool row contains prose payload"));
            }
            TimelineBody::ToolUse {
                tool: Box::new(tool.ok_or_else(|| invalid("tool row has no typed interaction"))?),
            }
        }
        "notice" => match detail {
            Some(MessageDetail::Notice { notice }) if content.is_none() => {
                TimelineBody::Notice { notice }
            }
            _ => return Err(invalid("notice row has invalid detail or content")),
        },
        "summary" => match detail {
            Some(MessageDetail::Summary {
                purpose,
                text_member,
            }) => TimelineBody::Summary {
                purpose,
                text: text(content, text_member)
                    .ok_or_else(|| invalid("summary row has no canonical text"))?,
            },
            _ => return Err(invalid("summary row has invalid detail")),
        },
        _ => return Err(invalid(format!("unknown canonical message type {kind:?}"))),
    };
    let response_id: Option<String> = row.get(columns.response_id)?;
    let response_derivation: Option<String> = row.get(columns.response_derivation)?;
    let response = match (response_id, response_derivation) {
        (Some(id), Some(derivation)) => Some(ResponseGroup {
            id,
            derivation: parse_derivation(&derivation)?,
        }),
        (None, None) => None,
        _ => return Err(invalid("response id and derivation disagree")),
    };
    let block_index = row
        .get::<_, Option<i64>>(columns.block_index)?
        .map(u32::try_from)
        .transpose()
        .map_err(|error| decode_error(0, error))?;
    let entry = TimelineEntry {
        timeline_id: row.get(columns.timeline_id)?,
        session_id: row.get(columns.session_id)?,
        ordinal: row.get(columns.ordinal)?,
        group: TimelineGroup {
            id: row.get(columns.group_id)?,
            kind: parse_group_kind(&row.get::<_, String>(columns.group_kind)?)?,
            derivation: parse_derivation(&row.get::<_, String>(columns.group_derivation)?)?,
        },
        response,
        block_index,
        native_id: row.get(columns.uuid)?,
        parent_native_id: row.get(columns.parent_uuid)?,
        at: row.get(columns.ts)?,
        model: row.get(columns.model)?,
        effort: row.get(columns.effort)?,
        body,
        parent_tool_native_id: row.get(columns.parent_tool_native_id)?,
        usage: TokenSnapshot {
            input: row.get(columns.in_tokens)?,
            output: row.get(columns.out_tokens)?,
            cache_read: row.get(columns.cache_r_tokens)?,
            cache_write: row.get(columns.cache_w_tokens)?,
            thinking: row.get(columns.think_tokens)?,
            cache_write_1h: row.get(columns.cache_w1h_tokens)?,
            web_searches: row.get(columns.web_searches)?,
            service_tier: decode_service_tier(row.get(columns.service_tier)?)?,
            route: row.get(columns.route)?,
            billed_pico_usd: row.get(columns.billed_pusd)?,
            scope: decode_message_scope(row.get(columns.usage_scope)?)?,
            requests: row.get(columns.requests)?,
        },
        cost: None,
        provenance: Provenance {
            agent_version: row.get(columns.agent_version)?,
            src_cursor: row.get(columns.src_cursor)?,
            src_offset: row.get(columns.src_offset)?,
        },
    };
    entry
        .validate()
        .map_err(|error| invalid(format!("invalid stored timeline entry: {error}")))?;
    Ok(entry)
}

/// Decode the closed service-tier column; the DDL CHECK admits only the
/// canonical spellings, so anything else is a corrupt projection.
pub(crate) fn decode_service_tier(value: Option<String>) -> rusqlite::Result<Option<ServiceTier>> {
    value
        .map(|value| {
            ServiceTier::parse(&value)
                .ok_or_else(|| invalid(format!("unknown service tier {value:?}")))
        })
        .transpose()
}

/// A message row stores only the exceptional scope; NULL is one request.
pub(crate) fn message_scope_column(scope: UsageScope) -> Option<&'static str> {
    (scope == UsageScope::Aggregate).then_some("aggregate")
}

fn decode_message_scope(value: Option<String>) -> rusqlite::Result<UsageScope> {
    match value.as_deref() {
        None => Ok(UsageScope::Request),
        Some("aggregate") => Ok(UsageScope::Aggregate),
        Some(other) => Err(invalid(format!("unknown usage scope {other:?}"))),
    }
}

pub(crate) const fn group_kind_name(value: GroupKind) -> &'static str {
    match value {
        GroupKind::HumanTurn => "human_turn",
        GroupKind::AgentCycle => "agent_cycle",
        GroupKind::ParentInvocation => "parent_invocation",
        GroupKind::SystemCycle => "system_cycle",
        GroupKind::Synthetic => "synthetic",
    }
}

pub(crate) const fn derivation_name(value: GroupDerivation) -> &'static str {
    match value {
        GroupDerivation::Native => "native",
        GroupDerivation::ParentLinked => "parent_linked",
        GroupDerivation::Ordered => "ordered",
        GroupDerivation::Synthetic => "synthetic",
        GroupDerivation::Copied => "copied",
    }
}

pub(crate) fn parse_group_kind(value: &str) -> rusqlite::Result<GroupKind> {
    match value {
        "human_turn" => Ok(GroupKind::HumanTurn),
        "agent_cycle" => Ok(GroupKind::AgentCycle),
        "parent_invocation" => Ok(GroupKind::ParentInvocation),
        "system_cycle" => Ok(GroupKind::SystemCycle),
        "synthetic" => Ok(GroupKind::Synthetic),
        _ => Err(invalid(format!("invalid group kind {value:?}"))),
    }
}

fn parse_derivation(value: &str) -> rusqlite::Result<GroupDerivation> {
    match value {
        "native" => Ok(GroupDerivation::Native),
        "parent_linked" => Ok(GroupDerivation::ParentLinked),
        "ordered" => Ok(GroupDerivation::Ordered),
        "synthetic" => Ok(GroupDerivation::Synthetic),
        "copied" => Ok(GroupDerivation::Copied),
        _ => Err(invalid(format!("invalid group derivation {value:?}"))),
    }
}
