//! What a finished Grok turn used (RESEARCH_PLAN §5.13).

use rosetta_adapter_support::adapter::NormalizeCtx;
use rosetta_core::rows::{Ms, SessionUsageRow, TokenSnapshot, UsageScope};
use rosetta_core::{IngestOp, ModelUsageTotal, SessionUsageTotals, fold, ids};
use serde_json::Value;

use crate::normalize::{GrokState, drift, event_id, number};
use crate::raw::updates::UpdateLine;
use crate::spec;

/// Whether another session made this turn. A resumed subagent's file opens
/// with copies of the earlier one's turns, under its own session id and at the
/// time of the resume. Only the event id, `<session id>-<n>`, still names the
/// maker, whose own file holds the usage (ARCHITECTURE §4.1.3, counting rule 2).
pub(crate) fn is_copy(line: &UpdateLine) -> bool {
    event_id(line)
        .ok()
        .and_then(|id| id.rsplit_once('-'))
        .is_some_and(|(maker, _)| maker != line.params.session_id)
}

/// The usage of one completed prompt that ran from `since` to `ts`.
/// `turn_completed` totals every main-loop model call of the prompt — per
/// completed turn, not a running counter — with one `modelUsage` entry per
/// served model, so each model prices at its own rate. The prompt's main
/// model rides on its response row; any other model, or a prompt without a
/// row, is a sample of its own.
pub(crate) fn turn_usage(
    ctx: &NormalizeCtx,
    state: &GrokState,
    prompt_id: &str,
    usage: &Value,
    since: Ms,
    ts: Ms,
    ops: &mut Vec<IngestOp>,
) {
    let mut entries: Vec<(Option<String>, &Value)> = match usage["modelUsage"].as_object() {
        Some(models) if !models.is_empty() => models
            .iter()
            .map(|(model, entry)| (Some(model.clone()), entry))
            .collect(),
        _ => vec![(state.current_model.clone(), usage)],
    };
    // The current model's entry first, so it is the one on the response row.
    entries.sort_by_key(|(model, _)| model.as_deref() != state.current_model.as_deref());
    let mut used = Vec::new();
    for (model, entry) in entries {
        let (tokens, clamped) = grok_snapshot(entry);
        if clamped {
            ops.push(drift(
                ctx,
                spec::UPDATES,
                "turn_completed",
                "usage_subset_exceeds_total",
                &["usage".to_owned()],
                Some(ts),
            ));
        }
        if !tokens.is_empty() {
            used.push((model, tokens));
        }
    }

    // `numTurns` counts the session's own calls. When there are more, the
    // turn took finished subagents in, and their own files say the same calls
    // again. It is then a counter over the whole tree for as long as it ran:
    // the store adds only what nothing beneath it recorded.
    let own = number(usage, "numTurns");
    if own.is_some() && number(usage, "modelCalls") > own {
        ops.push(IngestOp::SessionUsageTotals(SessionUsageTotals {
            session_id: ctx.session_id.clone(),
            since,
            ts,
            models: used
                .into_iter()
                .map(|(model, tokens)| reading(model, &tokens, own))
                .collect(),
        }));
        return;
    }

    let mut target = state
        .responses
        .get(prompt_id)
        .map(|target| target.timeline_id.clone());
    for (model, tokens) in used {
        match target.take() {
            Some(response) => ops.push(IngestOp::Usage {
                identity: None,
                session_id: ctx.session_id.clone(),
                response,
                ts,
                model,
                tokens,
            }),
            None => ops.push(IngestOp::SessionUsage(SessionUsageRow {
                identity: None,
                session_id: ctx.session_id.clone(),
                key: ids::usage_id(
                    &ctx.session_id,
                    &format!("turn:{prompt_id}:{}", model.as_deref().unwrap_or("")),
                ),
                ts,
                model,
                tokens,
            })),
        }
    }
}

fn reading(
    model: Option<String>,
    tokens: &TokenSnapshot,
    own_requests: Option<i64>,
) -> ModelUsageTotal {
    ModelUsageTotal {
        model: model.unwrap_or_else(|| "unknown".to_owned()),
        input: tokens.input.unwrap_or(0),
        output: tokens.output.unwrap_or(0) + tokens.thinking.unwrap_or(0),
        thinking: tokens.thinking,
        cache_read: tokens.cache_read.unwrap_or(0),
        cache_write: tokens.cache_write.unwrap_or(0),
        web_searches: 0,
        estimated_pico_usd: None,
        billed_pico_usd: tokens.billed_pico_usd,
        own_requests,
    }
}

/// ACP `inputTokens` is the full prompt (uncached + cache reads + cache
/// writes) and `outputTokens` includes `reasoningTokens`. `costUsdTicks` is
/// xAI's own charge at 10¹⁰ ticks per USD (100 pico-USD per tick); the CLI
/// removes it when the turn's cost is partial. A turn with more than one model
/// call is a total over `modelCalls` requests.
fn grok_snapshot(usage: &Value) -> (TokenSnapshot, bool) {
    let calls = number(usage, "modelCalls");
    let cache_read = number(usage, "cachedReadTokens");
    let cache_write = number(usage, "cacheCreationTokens");
    let (input, input_clamped) =
        fold::exclusive_remainder(number(usage, "inputTokens"), &[cache_read, cache_write]);
    let (output, thinking, output_clamped) = fold::split_subset(
        number(usage, "outputTokens"),
        number(usage, "reasoningTokens"),
    );
    let tokens = TokenSnapshot {
        input,
        output,
        cache_read,
        cache_write,
        thinking,
        billed_pico_usd: number(usage, "costUsdTicks")
            .filter(|ticks| *ticks > 0)
            .and_then(|ticks| ticks.checked_mul(100)),
        scope: if calls == Some(1) {
            UsageScope::Request
        } else {
            UsageScope::Aggregate
        },
        requests: calls.filter(|calls| *calls > 1),
        ..TokenSnapshot::default()
    };
    (tokens, input_clamped || output_clamped)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_multi_call_turn_is_an_aggregate_of_its_model_calls() {
        let turn = serde_json::json!({
            "inputTokens": 900_000, "cachedReadTokens": 850_000, "cacheCreationTokens": 0,
            "outputTokens": 3_000, "reasoningTokens": 1_000, "modelCalls": 3
        });
        let (tokens, clamped) = super::grok_snapshot(&turn);
        assert!(!clamped);
        assert_eq!(tokens.scope, rosetta_core::UsageScope::Aggregate);
        assert_eq!(tokens.requests, Some(3));
        let mut single = turn.clone();
        single["modelCalls"] = serde_json::json!(1);
        let (tokens, _) = super::grok_snapshot(&single);
        assert_eq!(tokens.scope, rosetta_core::UsageScope::Request);
        assert_eq!(tokens.requests, None);
    }
}
