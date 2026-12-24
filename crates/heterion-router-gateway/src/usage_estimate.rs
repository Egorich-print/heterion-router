//! Token estimates for upstreams that report no usage at all.
//!
//! Several upstreams never send a `usage` frame on a streamed response:
//! Ollama Cloud, the `vivanta-*` gateways, `OpenRouter-free` and `Google`.
//! Without a local estimate those calls book zero tokens, so a provider that
//! is being used heavily looks exactly like one that was never called — and
//! the cost of a long mission becomes invisible.
//!
//! The estimate is the same bytes/4 heuristic the Anthropic
//! `/v1/messages/count_tokens` endpoint already uses, so both sides of the
//! gateway agree on what "a token" means here. It is an approximation, and it
//! is only ever used when the upstream said nothing: a provider that reports
//! usage is never re-estimated, so counts are never double booked.

use heterion_router_core::{ChatCompletionRequest, Usage};
use heterion_router_usage::{TokenProvenance, UsageProvenance};
use serde_json::Value;

/// Fill in the counts an upstream left at zero.
///
/// A provider that reports its own usage is never touched: each field is only
/// filled when the upstream said nothing about it. That keeps the counts
/// honest in both directions — a real zero is not overwritten, and a missing
/// count does not read as "free".
///
/// Answers whether anything was filled; [`fill_missing_with_provenance`] is the
/// same pass and also says which counts are reports and which are estimates.
pub fn fill_missing(usage: &mut Usage, prompt_estimate: u32, output_bytes: usize) -> bool {
    let filled = usage.prompt_tokens == 0 || usage.completion_tokens == 0;
    fill_missing_with_provenance(usage, prompt_estimate, output_bytes, 0);
    filled
}

/// [`fill_missing`], also answering where each booked count came from.
///
/// The provenance is read *before* the fill: a count that is already there came
/// from the upstream's own payload, and a zero is exactly what the fill is
/// about to replace. `cache_read` is passed in because the cache breakdown
/// travels on the same payload but never through [`Usage`] — no estimate
/// produces one, so its provenance is [reported or unknown][cache_read_provenance]
/// and nothing else.
///
/// The numbers this books are byte-for-byte what [`fill_missing`] books; only
/// the label is new.
pub fn fill_missing_with_provenance(
    usage: &mut Usage,
    prompt_estimate: u32,
    output_bytes: usize,
    cache_read: u32,
) -> UsageProvenance {
    let input = if usage.prompt_tokens == 0 {
        TokenProvenance::Estimated
    } else {
        TokenProvenance::Reported
    };
    let output = if usage.completion_tokens == 0 {
        TokenProvenance::Estimated
    } else {
        TokenProvenance::Reported
    };
    let mut filled = false;
    if usage.prompt_tokens == 0 {
        usage.prompt_tokens = prompt_estimate.max(1);
        filled = true;
    }
    if usage.completion_tokens == 0 {
        usage.completion_tokens = estimate_output_tokens(output_bytes);
        filled = true;
    }
    if filled {
        usage.total_tokens = usage.prompt_tokens.saturating_add(usage.completion_tokens);
    }
    UsageProvenance {
        input,
        output,
        cache_read: cache_read_provenance(cache_read),
    }
}

/// Where a cache-read count came from.
///
/// Only an upstream usage payload carries one, so a positive count is a report
/// — and a zero is no evidence at all. A provider with no cache simply never
/// sends the breakdown, so 0 there means "not published", not "nothing
/// cached"; labelling it reported would fake a source that does not exist.
pub fn cache_read_provenance(cache_read: u32) -> TokenProvenance {
    if cache_read > 0 {
        TokenProvenance::Reported
    } else {
        TokenProvenance::Unknown
    }
}

/// Provenance of a streamed row.
///
/// Same rule as the non-streaming fill, looked at from the other side: a
/// non-zero count can only have come from the terminal usage frame, a count
/// the gateway synthesised is an estimate, and a zero that the frame itself
/// carried is no evidence — the parser collapses "the field was absent" into
/// 0, so a 0 there cannot be told apart from a count the upstream never
/// sent. The cache count follows [`cache_read_provenance`].
///
/// `usage` is the row about to be booked, i.e. what the stream's own
/// `synthesize_missing_usage` pass left in place; there is no need to know
/// which path filled it.
pub fn stream_provenance(usage_reported: bool, usage: &Usage, cache_read: u32) -> UsageProvenance {
    let label = |count: u32| match (usage_reported, count) {
        (true, 0) => TokenProvenance::Unknown,
        (true, _) => TokenProvenance::Reported,
        (false, _) => TokenProvenance::Estimated,
    };
    UsageProvenance {
        input: label(usage.prompt_tokens),
        output: label(usage.completion_tokens),
        cache_read: cache_read_provenance(cache_read),
    }
}

/// Bytes of assistant text in a response payload.
///
/// The content is a plain string for most providers and an array of parts for
/// the multimodal ones, so both shapes have to be measured.
pub fn value_text_bytes(value: Option<&Value>) -> usize {
    let Some(value) = value else { return 0 };
    match value {
        Value::String(text) => text.len(),
        Value::Array(parts) => parts
            .iter()
            .map(|part| match part.get("text").and_then(Value::as_str) {
                Some(text) => text.len(),
                None => part.to_string().len(),
            })
            .sum(),
        Value::Null => 0,
        other => other.to_string().len(),
    }
}

/// Rough prompt size in tokens: bytes / 4 over the flattened turns, the tool
/// calls riding on them and the tool definitions, plus four tokens of framing
/// per turn. Floored at one so even an empty body reports a positive count.
pub fn estimate_prompt_tokens(request: &ChatCompletionRequest) -> u32 {
    let mut bytes = 0usize;
    for message in &request.messages {
        bytes += message.role.len() + message.text().len() + 16;
        if let Some(calls) = &message.tool_calls {
            bytes += calls.to_string().len();
        }
        if let Some(id) = &message.tool_call_id {
            bytes += id.len();
        }
    }
    if let Some(tools) = &request.tools {
        bytes += tools.to_string().len();
    }
    if let Some(format) = &request.response_format {
        bytes += format.to_string().len();
    }
    bytes_to_tokens(bytes)
}

/// Rough completion size in tokens for text the gateway has already seen.
///
/// `bytes` is counted rather than kept as a string: the estimate only needs the
/// size, and a long stream would otherwise double the memory the response
/// costs.
pub fn estimate_output_tokens(bytes: usize) -> u32 {
    bytes_to_tokens(bytes)
}

/// Bytes / 4, floored at one.
fn bytes_to_tokens(bytes: usize) -> u32 {
    (bytes / 4 + 1) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use heterion_router_core::{ChatCompletionRequest, ChatMessage};

    fn request_with(text: &str) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![ChatMessage::plain("user", text)],
            ..Default::default()
        }
    }

    #[test]
    fn an_empty_request_still_reports_one_token() {
        let request = ChatCompletionRequest {
            model: "m".to_string(),
            ..Default::default()
        };
        assert_eq!(estimate_prompt_tokens(&request), 1);
    }

    #[test]
    fn prompt_estimate_grows_with_the_request() {
        let small = estimate_prompt_tokens(&request_with("hi"));
        let large = estimate_prompt_tokens(&request_with(&"x".repeat(4000)));
        assert!(large > small, "{large} !> {small}");
    }

    #[test]
    fn output_estimate_grows_with_the_bytes() {
        assert_eq!(estimate_output_tokens(0), 1);
        assert_eq!(estimate_output_tokens(4), 2);
        assert!(estimate_output_tokens(4000) > estimate_output_tokens(400));
    }

    #[test]
    fn fill_missing_only_touches_the_fields_the_upstream_left_at_zero() {
        let mut usage = Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
        };
        assert!(fill_missing(&mut usage, 100, 40));
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 11);
        assert_eq!(usage.total_tokens, 111);

        // A provider that reported its own counts keeps them.
        let mut reported = Usage {
            prompt_tokens: 7,
            completion_tokens: 9,
            total_tokens: 16,
        };
        assert!(!fill_missing(&mut reported, 100, 40));
        assert_eq!(
            reported,
            Usage {
                prompt_tokens: 7,
                completion_tokens: 9,
                total_tokens: 16
            }
        );
    }

    /// The row must say which counts the upstream published and which ones the
    /// gateway made up: an estimate that reads as a report is a billing lie.
    #[test]
    fn a_fill_labels_each_count_with_the_evidence_it_had() {
        let mut usage = Usage::default();
        let provenance = fill_missing_with_provenance(&mut usage, 100, 40, 0);
        assert_eq!(usage.prompt_tokens, 100);
        assert_eq!(usage.completion_tokens, 11);
        assert_eq!(provenance.input, TokenProvenance::Estimated, "prompt");
        assert_eq!(provenance.output, TokenProvenance::Estimated, "completion");
        // No estimate ever invents a cache hit.
        assert_eq!(
            provenance.cache_read,
            TokenProvenance::Unknown,
            "cache_read"
        );

        let mut reported = Usage {
            prompt_tokens: 7,
            completion_tokens: 9,
            total_tokens: 16,
        };
        let provenance = fill_missing_with_provenance(&mut reported, 100, 40, 20);
        assert_eq!(
            reported,
            Usage {
                prompt_tokens: 7,
                completion_tokens: 9,
                total_tokens: 16
            },
            "a reported count is never rewritten"
        );
        assert_eq!(provenance.input, TokenProvenance::Reported, "prompt");
        assert_eq!(provenance.output, TokenProvenance::Reported, "completion");
        assert_eq!(
            provenance.cache_read,
            TokenProvenance::Reported,
            "cache_read"
        );
    }

    /// Half a usage frame is the common case: a provider that reports prompt
    /// tokens and nothing else must not have its one real number dragged down
    /// with the estimate, nor the estimate passed off as its report.
    #[test]
    fn a_half_reported_frame_labels_each_half_honestly() {
        let mut usage = Usage {
            prompt_tokens: 7,
            completion_tokens: 0,
            total_tokens: 7,
        };
        let provenance = fill_missing_with_provenance(&mut usage, 100, 40, 0);
        assert_eq!(provenance.input, TokenProvenance::Reported);
        assert_eq!(provenance.output, TokenProvenance::Estimated);
        assert_eq!(usage.completion_tokens, 11);
        assert_eq!(provenance.cache_read, TokenProvenance::Unknown);
    }

    /// The helper exists to describe the existing fill, not to change it: for
    /// every shape of incoming usage the numbers must be identical to what
    /// [`fill_missing`] books today.
    #[test]
    fn the_provenance_fill_books_exactly_what_fill_missing_booked() {
        for (prompt, completion) in [(0u32, 0u32), (7, 0), (0, 9), (7, 9)] {
            let mut without = Usage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                total_tokens: prompt.saturating_add(completion),
            };
            let mut with = Usage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                total_tokens: prompt.saturating_add(completion),
            };
            let filled = fill_missing(&mut without, 100, 40);
            fill_missing_with_provenance(&mut with, 100, 40, 0);
            assert_eq!(
                without, with,
                "numbers changed for ({prompt}, {completion})"
            );
            assert_eq!(
                filled,
                prompt == 0 || completion == 0,
                "the bool answer changed for ({prompt}, {completion})"
            );
        }
    }

    /// A stream either carried a usage frame or it did not; that is the whole
    /// evidence, and it decides every count on the row.
    #[test]
    fn a_stream_row_is_labelled_by_whether_a_usage_frame_arrived() {
        // What the synthesizer books when no frame ever arrived.
        let synthesized = Usage {
            prompt_tokens: 100,
            completion_tokens: 11,
            total_tokens: 111,
        };
        let silent = stream_provenance(false, &synthesized, 0);
        assert_eq!(silent.input, TokenProvenance::Estimated);
        assert_eq!(silent.output, TokenProvenance::Estimated);
        assert_eq!(silent.cache_read, TokenProvenance::Unknown);

        let reported = Usage {
            prompt_tokens: 11,
            completion_tokens: 5,
            total_tokens: 16,
        };
        let reported = stream_provenance(true, &reported, 200);
        assert_eq!(reported.input, TokenProvenance::Reported);
        assert_eq!(reported.output, TokenProvenance::Reported);
        assert_eq!(reported.cache_read, TokenProvenance::Reported);
    }

    /// A usage frame that carries zeros is indistinguishable from one that
    /// carried no such field, so the row must not present the zero as a
    /// report.
    #[test]
    fn an_empty_usage_frame_is_unknown_not_a_reported_zero() {
        let empty = stream_provenance(true, &Usage::default(), 0);
        assert_eq!(empty.input, TokenProvenance::Unknown);
        assert_eq!(empty.output, TokenProvenance::Unknown);
        assert_eq!(empty.cache_read, TokenProvenance::Unknown);
    }

    /// A zero cache count is not a report: a provider that has no cache never
    /// sends the breakdown, so absence must stay unknown.
    #[test]
    fn a_zero_cache_count_is_unproven_not_reported() {
        assert_eq!(cache_read_provenance(0), TokenProvenance::Unknown);
        assert_eq!(cache_read_provenance(1), TokenProvenance::Reported);
    }

    #[test]
    fn text_bytes_cover_both_content_shapes() {
        assert_eq!(value_text_bytes(None), 0);
        assert_eq!(
            value_text_bytes(Some(&Value::String("hello".to_string()))),
            5
        );
        let parts = serde_json::json!([
            {"type": "text", "text": "abc"},
            {"type": "text", "text": "de"}
        ]);
        assert_eq!(value_text_bytes(Some(&parts)), 5);
    }
}
