//! OpenAI Responses SSE -> Anthropic Messages SSE translation
//! (issue #627 phase 3, step 3).
//!
//! Two layers, deliberately separable so each can be tested without the other:
//!
//! 1. [`FrameDecoder`] is byte-level. It tolerates arbitrary network
//!    fragmentation (including one byte at a time), several frames in one
//!    read, CRLF or LF or bare CR, comment/heartbeat lines, and a final frame
//!    with no trailing blank line.
//! 2. [`StreamTranslator`] is semantic. It maps Responses events onto a valid
//!    Anthropic event sequence with monotonic content-block indices.
//!
//! The invariant that shapes the whole design: **never emit a malformed
//! Anthropic block.** A `content_block_start` for a tool call cannot be sent
//! until the call's id and name are both known, so argument deltas that arrive
//! first are buffered rather than forwarded into a block that does not exist
//! yet. Downstream, a half-formed tool block is worse than a late one -- it
//! makes the client fail to parse a turn it could otherwise have used.
//!
//! Nothing here talks to the network or sees credentials; step 5 wires it into
//! [`crate::codex_bridge`].

use std::collections::HashMap;

use kernal_api::hash::Sha256Hasher as Sha256;

use crate::cache_health::TokenUsage;
use crate::codex_translate;

crate::wire_enum::wire_enum! {
    /// The `type` of one Responses API stream event.
    pub(crate) enum ResponsesEventType {
        Completed = "response.completed",
        ContentPartAdded = "response.content_part.added",
        ContentPartDone = "response.content_part.done",
        Created = "response.created",
        Failed = "response.failed",
        FunctionCallArgumentsDelta = "response.function_call_arguments.delta",
        FunctionCallArgumentsDone = "response.function_call_arguments.done",
        InProgress = "response.in_progress",
        Incomplete = "response.incomplete",
        OutputItemAdded = "response.output_item.added",
        OutputItemDone = "response.output_item.done",
        OutputTextAnnotationAdded = "response.output_text.annotation.added",
        OutputTextDelta = "response.output_text.delta",
        OutputTextDone = "response.output_text.done",
        ReasoningSummaryPartAdded = "response.reasoning_summary_part.added",
        ReasoningSummaryPartDone = "response.reasoning_summary_part.done",
        ReasoningSummaryTextDelta = "response.reasoning_summary_text.delta",
        ReasoningSummaryTextDone = "response.reasoning_summary_text.done",
        ReasoningTextDelta = "response.reasoning_text.delta",
        RefusalDelta = "response.refusal.delta",
        RefusalDone = "response.refusal.done",
        Error = "error",
    }
}

/// One decoded SSE frame. `event` is absent when the producer sent only data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Decode and remove the longest prefix of `pending` that is valid UTF-8,
/// replacing truly invalid bytes with U+FFFD. An incomplete sequence at the
/// very end stays in `pending` for the next read.
fn take_complete_utf8(pending: &mut Vec<u8>) -> String {
    let mut text = String::new();
    loop {
        match std::str::from_utf8(pending) {
            Ok(valid) => {
                text.push_str(valid);
                pending.clear();
                return text;
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                text.push_str(std::str::from_utf8(&pending[..valid_up_to]).unwrap_or_default());
                match error.error_len() {
                    // Invalid bytes: replace them and keep decoding.
                    Some(len) => {
                        text.push('\u{FFFD}');
                        pending.drain(..valid_up_to + len);
                    }
                    // An incomplete sequence at the end: wait for more bytes.
                    None => {
                        pending.drain(..valid_up_to);
                        return text;
                    }
                }
            }
        }
    }
}

/// Byte-level SSE framing.
///
/// Line terminators are normalised to `\n` on ingest (the SSE spec treats
/// CRLF, LF, and a bare CR alike). A `\r` at the very end of a read is held
/// back until the next one so a CRLF split across two TCP segments is not
/// mistaken for a bare CR followed by a blank line.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buffer: String,
    pending_cr: bool,
    /// The incomplete UTF-8 tail of the last read, held for the next one so
    /// a character split across TCP reads is not replaced with U+FFFD (#1915).
    pending_bytes: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed bytes; return every frame that is now complete.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseFrame> {
        self.pending_bytes.extend_from_slice(bytes);
        let text = take_complete_utf8(&mut self.pending_bytes);
        self.absorb(&text, false);
        self.drain(false)
    }

    /// Flush at end of stream. A producer that closes without a trailing blank
    /// line still has one frame's worth of buffered data, and dropping it would
    /// silently truncate the turn.
    pub fn finish(&mut self) -> Vec<SseFrame> {
        if !self.pending_bytes.is_empty() {
            let tail =
                String::from_utf8_lossy(&std::mem::take(&mut self.pending_bytes)).into_owned();
            self.absorb(&tail, true);
        }
        if self.pending_cr {
            self.buffer.push('\n');
            self.pending_cr = false;
        }
        self.drain(true)
    }

    fn absorb(&mut self, text: &str, _final_chunk: bool) {
        for character in text.chars() {
            match character {
                '\r' => {
                    if self.pending_cr {
                        // Two CRs in a row: the first was a line on its own.
                        self.buffer.push('\n');
                    }
                    self.pending_cr = true;
                }
                '\n' => {
                    // Either the LF of a CRLF pair or a bare LF; one newline
                    // either way.
                    self.pending_cr = false;
                    self.buffer.push('\n');
                }
                other => {
                    if self.pending_cr {
                        self.buffer.push('\n');
                        self.pending_cr = false;
                    }
                    self.buffer.push(other);
                }
            }
        }
    }

    fn drain(&mut self, flush: bool) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        while let Some(position) = self.buffer.find("\n\n") {
            let raw: String = self.buffer.drain(..position + 2).collect();
            if let Some(frame) = parse_frame(&raw) {
                frames.push(frame);
            }
        }
        if flush {
            let remainder: String = std::mem::take(&mut self.buffer);
            if let Some(frame) = parse_frame(&remainder) {
                frames.push(frame);
            }
        }
        frames
    }
}

fn parse_frame(raw: &str) -> Option<SseFrame> {
    let mut event = None;
    let mut data_lines: Vec<&str> = Vec::new();
    for line in raw.split('\n') {
        if line.is_empty() {
            continue;
        }
        // A line beginning with a colon is a comment. Heartbeats arrive this
        // way and must not be mistaken for data.
        if line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => event = Some(value.to_string()),
            "data" => data_lines.push(value),
            _ => {}
        }
    }
    if event.is_none() && data_lines.is_empty() {
        return None;
    }
    Some(SseFrame {
        event,
        data: data_lines.join("\n"),
    })
}

// ---------------------------------------------------------------------------
// Semantic translation
// ---------------------------------------------------------------------------

/// One in-flight upstream function call.
#[derive(Debug, Default)]
struct CallState {
    index: Option<u32>,
    call_id: Option<String>,
    /// `true` when `call_id` came from fallback `item.id` rather than
    /// `item.call_id`, so a later `call_id` can replace it (#3277).
    call_id_provisional: bool,
    name: Option<String>,
    /// Everything received so far, whether buffered or already emitted.
    arguments: String,
    /// Non-empty `arguments` seeded on `response.output_item.added`, plus how
    /// much of that seed has already been echoed back by subsequent deltas, so
    /// single- or multi-chunk delta replays of the seed never double-append (#3278).
    seeded_arguments: Option<String>,
    seeded_delta_seen: usize,
    /// How much of `arguments` has been forwarded downstream.
    emitted: usize,
    closed: bool,
}

/// The thinking block currently being assembled from one reasoning item.
#[derive(Debug)]
struct ThinkingState {
    index: u32,
    parts: usize,
    signature: Option<String>,
}

#[path = "codex_sse_error.rs"]
mod error;
pub(crate) use error::CONTEXT_LENGTH_EXCEEDED_MESSAGE;
pub use error::{Category, ErrorCode, InBandFailure, ProviderKind};

#[derive(Debug, Default, serde::Deserialize)]
struct SearchSource {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

crate::wire_enum::wire_enum! {
    /// An `output_text` annotation's `type`.
    enum AnnotationKind {
        UrlCitation = "url_citation",
    }
}

crate::wire_enum::wire_enum! {
    /// The output item types the search view reads.
    enum SearchItemKind {
        Message = "message",
        WebSearchCall = "web_search_call",
    }
}

crate::wire_enum::wire_enum! {
    /// A `web_search_call` status. Only `completed` counts as done.
    enum SearchStatus {
        Completed = "completed",
    }
}

#[derive(Debug, Default, serde::Deserialize)]
struct SearchAnnotation {
    #[serde(rename = "type", default)]
    kind: AnnotationKind,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct SearchPart {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    annotations: Option<Vec<SearchAnnotation>>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct SearchAction {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    queries: Option<Vec<String>>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    sources: Option<Vec<SearchSource>>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct SearchItem {
    #[serde(rename = "type", default)]
    kind: SearchItemKind,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    status: Option<SearchStatus>,
    #[serde(default)]
    action: Option<SearchAction>,
    #[serde(default)]
    content: Option<Vec<SearchPart>>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct SearchResponse {
    #[serde(default)]
    output: Option<Vec<SearchItem>>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct SearchEvent {
    #[serde(default)]
    output_index: Option<u64>,
    #[serde(default)]
    item: Option<SearchItem>,
    #[serde(default)]
    annotation: Option<SearchAnnotation>,
    #[serde(default)]
    part: Option<SearchPart>,
    #[serde(default)]
    annotations: Option<Vec<SearchAnnotation>>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    delta: Option<String>,
    #[serde(default)]
    response: Option<SearchResponse>,
}

#[derive(Debug, Default)]
struct SearchCall {
    id: String,
    query: String,
    completed: bool,
    urls: Vec<String>,
}

/// Sources can arrive on the call, but their titles often only arrive on the
/// following message. Collect through response.completed before closing results.
#[derive(Debug, Default)]
struct WebSearch {
    only: bool,
    calls: Vec<SearchCall>,
    citations: Vec<String>,
    titles: HashMap<String, String>,
    answer: String,
}

impl WebSearch {
    fn link(&mut self, url_raw: Option<&str>, title: Option<&str>) -> Option<String> {
        let raw = url_raw?.trim();
        let url = url::Url::parse(raw).ok()?;
        if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
            return None;
        }
        if let Some(title) = title.filter(|s| !s.is_empty()) {
            self.titles.insert(raw.to_owned(), title.to_owned());
        }
        Some(raw.to_owned())
    }

    fn annotation(&mut self, annotation: &SearchAnnotation) {
        if annotation.kind == AnnotationKind::UrlCitation {
            if let Some(url) = self.link(annotation.url.as_deref(), annotation.title.as_deref()) {
                self.citations.push(url);
            }
        }
    }

    fn annotations(&mut self, annotations: Option<&[SearchAnnotation]>) {
        for annotation in annotations.into_iter().flatten() {
            self.annotation(annotation);
        }
    }

    fn item(&mut self, item: &SearchItem, index: u64) {
        if item.kind == SearchItemKind::Message {
            for part in item.content.as_deref().into_iter().flatten() {
                self.annotations(part.annotations.as_deref());
            }
            return;
        }
        if item.kind != SearchItemKind::WebSearchCall {
            return;
        }
        let id = item.id.clone().unwrap_or_else(|| format!("ws_{index}"));
        let urls: Vec<_> = item
            .action
            .as_ref()
            .and_then(|action| action.sources.as_deref())
            .into_iter()
            .flatten()
            .filter_map(|s| self.link(s.url.as_deref(), s.title.as_deref()))
            .collect();
        let slot = self
            .calls
            .iter()
            .position(|c| c.id == id)
            .unwrap_or_else(|| {
                self.calls.push(SearchCall {
                    id,
                    ..Default::default()
                });
                self.calls.len() - 1
            });
        let call = &mut self.calls[slot];
        if let Some(status) = &item.status {
            call.completed = *status == SearchStatus::Completed;
        }
        if let Some(action) = item.action.as_ref() {
            if let Some(query) = action
                .query
                .as_deref()
                .or_else(|| {
                    action
                        .queries
                        .as_deref()
                        .and_then(|q| q.first())
                        .map(String::as_str)
                })
                .or(action.url.as_deref())
            {
                call.query = query.to_owned();
            }
        }
        call.urls.extend(urls);
    }

    fn observe(&mut self, kind: &ResponsesEventType, data: &str) -> bool {
        if self.only
            && matches!(
                kind,
                ResponsesEventType::RefusalDelta | ResponsesEventType::RefusalDone
            )
        {
            return true;
        }
        let relevant = matches!(
            kind,
            ResponsesEventType::OutputItemAdded
                | ResponsesEventType::OutputItemDone
                | ResponsesEventType::OutputTextAnnotationAdded
                | ResponsesEventType::ContentPartDone
                | ResponsesEventType::OutputTextDone
                | ResponsesEventType::Completed
                | ResponsesEventType::Incomplete
        ) || (self.only && *kind == ResponsesEventType::OutputTextDelta);
        if !relevant {
            return false;
        }
        let Ok(event) = serde_json::from_str::<SearchEvent>(data) else {
            return false;
        };
        match kind {
            ResponsesEventType::OutputItemAdded | ResponsesEventType::OutputItemDone => {
                if let Some(item) = event.item.as_ref() {
                    self.item(item, event.output_index.unwrap_or_default());
                    if self.only
                        && item.kind == SearchItemKind::Message
                        && *kind == ResponsesEventType::OutputItemDone
                    {
                        if self.answer.is_empty() {
                            self.answer = item
                                .content
                                .as_deref()
                                .into_iter()
                                .flatten()
                                .filter_map(|p| p.text.as_deref())
                                .collect();
                        }
                        return true;
                    }
                }
            }
            ResponsesEventType::OutputTextAnnotationAdded => {
                if let Some(annotation) = event.annotation.as_ref() {
                    self.annotation(annotation);
                }
            }
            ResponsesEventType::ContentPartDone => {
                if let Some(part) = event.part.as_ref() {
                    self.annotations(part.annotations.as_deref());
                }
            }
            ResponsesEventType::OutputTextDone => {
                self.annotations(event.annotations.as_deref());
                if self.only && self.answer.is_empty() {
                    if let Some(text) = event.text {
                        self.answer = text;
                    }
                }
            }
            ResponsesEventType::OutputTextDelta if self.only => {
                if let Some(delta) = event.delta.as_deref() {
                    self.answer.push_str(delta);
                }
                return true;
            }
            ResponsesEventType::Completed | ResponsesEventType::Incomplete => {
                for (index, item) in event
                    .response
                    .as_ref()
                    .and_then(|r| r.output.as_deref())
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    self.item(item, index as u64);
                }
            }
            _ => {}
        }
        false
    }
}

/// Responses events -> Anthropic events.
///
/// Emits complete SSE frames as strings so the caller can write and flush each
/// one, which is what makes a turn render progressively.
#[derive(Debug)]
pub struct StreamTranslator {
    model: String,
    message_id: String,
    started: bool,
    finished: bool,
    next_index: u32,
    text_indices: HashMap<(i64, i64), u32>,
    open_blocks: Vec<u32>,
    calls: Vec<CallState>,
    search: WebSearch,
    /// Upstream events do not all carry the same identifier, so a call is
    /// reachable by output index, call id, or item id.
    aliases: HashMap<String, usize>,
    thinking: Option<ThinkingState>,
    saw_tool_call: bool,
    has_text_delta: bool,
    has_refusal_delta: bool,
    input_tokens: u64,
    saw_input_tokens: bool,
    output_tokens: u64,
    cached_tokens: u64,
    stop_reason: Option<String>,
    /// Shortened tool name -> original, so the client sees what it sent.
    tool_names: HashMap<String, String>,
    /// Classification for a provider error delivered after HTTP 200 committed.
    /// The bridge reads this into its operator log but never forwards raw
    /// upstream detail to the harness.
    in_band_failure: Option<InBandFailure>,
    /// Set by every terminal upstream `response.failed` / `error` frame. This
    /// distinguishes a provider-declared failure from an EOF transport fault
    /// even for classifications that need no operator diagnostic.
    in_band_provider_failure: bool,
    /// Set when the stream ended in a drained account or dead credentials --
    /// the two failures a user must act on personally.
    terminal_account_failure: bool,
    authentication_failure: bool,
}

impl StreamTranslator {
    pub fn new(model: impl Into<String>, message_id: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            message_id: message_id.into(),
            started: false,
            finished: false,
            next_index: 0,
            text_indices: HashMap::new(),
            open_blocks: Vec::new(),
            calls: Vec::new(),
            search: WebSearch::default(),
            aliases: HashMap::new(),
            thinking: None,
            saw_tool_call: false,
            has_text_delta: false,
            has_refusal_delta: false,
            input_tokens: 0,
            saw_input_tokens: false,
            output_tokens: 0,
            cached_tokens: 0,
            stop_reason: None,
            tool_names: HashMap::new(),
            in_band_failure: None,
            in_band_provider_failure: false,
            terminal_account_failure: false,
            authentication_failure: false,
        }
    }

    pub fn for_request(
        request: &codex_translate::ResponsesRequest,
        message_id: &str,
        tool_names: HashMap<String, String>,
    ) -> Self {
        let mut translator = Self::new(&request.model, message_id);
        translator.tool_names = tool_names;
        translator.search.only = matches!(request.tools.as_deref(), Some([tool]) if tool.kind == codex_translate::ResponsesToolKind::WebSearch);
        translator
    }

    /// Terminal Responses usage in the provider's native accounting
    /// convention. It is intentionally aggregate-only so callers can track
    /// cache health without retaining stream content.
    pub fn terminal_usage(&self) -> Option<TokenUsage> {
        self.saw_input_tokens.then_some(TokenUsage {
            input_tokens: self.input_tokens,
            cached_input_tokens: self.cached_tokens,
            output_tokens: self.output_tokens,
        })
    }

    /// Translate one upstream frame into zero or more Anthropic frames.
    #[expect(
        clippy::too_many_lines,
        reason = "complexity ratchet baseline (zackees/ci.yml#229); split this function"
    )]
    pub fn push(&mut self, frame: &SseFrame) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        // Ignore non-JSON sentinels (`[DONE]`). Search-only text/refusals are
        // buffered until we know whether the provider actually ran a search.
        #[derive(serde::Deserialize)]
        struct SseEventEnvelope {
            #[serde(flatten)]
            fields: serde_json::Map<String, serde_json::Value>,
        }
        let Ok(envelope) = serde_json::from_str::<SseEventEnvelope>(&frame.data) else {
            return Vec::new();
        };
        let value = serde_json::Value::Object(envelope.fields);
        let kind = &ResponsesEventType::from(
            value["type"]
                .as_str()
                .or(frame.event.as_deref())
                .unwrap_or(""),
        );
        if self.search.observe(kind, &frame.data) {
            return Vec::new();
        }
        let mut out = Vec::new();
        match kind {
            ResponsesEventType::Created | ResponsesEventType::InProgress => {
                self.ensure_started(&mut out)
            }

            ResponsesEventType::OutputTextDelta | ResponsesEventType::RefusalDelta => {
                self.ensure_started(&mut out);
                self.finalize_thinking(&mut out);
                if *kind == ResponsesEventType::RefusalDelta {
                    self.has_refusal_delta = true;
                } else {
                    self.has_text_delta = true;
                }
                let key = text_key(&value);
                let index = self.ensure_text_block(key, &mut out);
                if let Some(delta) = value.get("delta").and_then(serde_json::Value::as_str) {
                    out.push(text_delta_frame(index, delta));
                }
            }
            ResponsesEventType::ContentPartDone
            | ResponsesEventType::OutputTextDone
            | ResponsesEventType::RefusalDone => {
                self.handle_text_part_done(kind, &value, &mut out);
            }

            // --- reasoning -------------------------------------------------
            ResponsesEventType::ReasoningSummaryPartAdded => {
                self.ensure_started(&mut out);
                if let Some(state) = self.thinking.as_mut() {
                    // Several summary parts belong to ONE thinking block; only
                    // the item's `done` carries the signature that closes it.
                    if state.parts > 0 {
                        let index = state.index;
                        state.parts += 1;
                        out.push(thinking_delta_frame(index, "\n\n"));
                    } else {
                        state.parts += 1;
                    }
                }
            }
            ResponsesEventType::ReasoningSummaryTextDelta
            | ResponsesEventType::ReasoningTextDelta => {
                self.ensure_started(&mut out);
                let index = self.ensure_thinking_block(&mut out);
                if let Some(delta) = value.get("delta").and_then(serde_json::Value::as_str) {
                    out.push(thinking_delta_frame(index, delta));
                }
            }

            ResponsesEventType::OutputItemAdded => self.handle_output_item_added(&value, &mut out),

            ResponsesEventType::FunctionCallArgumentsDelta => {
                self.ensure_started(&mut out);
                self.finalize_thinking(&mut out);
                let slot = self.slot_for(&value, &serde_json::Value::Null);
                if let Some(delta) = value.get("delta").and_then(serde_json::Value::as_str) {
                    let call = &mut self.calls[slot];
                    let mut append = delta;
                    if let Some(seed) = call.seeded_arguments.as_deref() {
                        let remaining_seed = &seed[call.seeded_delta_seen..];
                        if let Some(rest) = delta.strip_prefix(remaining_seed) {
                            call.seeded_arguments = None;
                            call.seeded_delta_seen = 0;
                            append = rest;
                        } else if remaining_seed.starts_with(delta) {
                            call.seeded_delta_seen += delta.len();
                            if call.seeded_delta_seen == seed.len() {
                                call.seeded_arguments = None;
                                call.seeded_delta_seen = 0;
                            }
                            append = "";
                        } else {
                            call.seeded_arguments = None;
                            call.seeded_delta_seen = 0;
                        }
                    }
                    if !append.is_empty() {
                        call.arguments.push_str(append);
                    }
                }
                self.flush_call_arguments(slot, &mut out);
            }
            ResponsesEventType::FunctionCallArgumentsDone => {
                let slot = self.slot_for(&value, &serde_json::Value::Null);
                if let Some(arguments) = value.get("arguments").and_then(serde_json::Value::as_str)
                {
                    // The terminal value is absolute. Adopt it only when it
                    // extends what we already have, so a stream that sent both
                    // deltas and a final value cannot double-count.
                    if arguments.starts_with(self.calls[slot].arguments.as_str()) {
                        self.calls[slot].arguments = arguments.to_string();
                    }
                }
                self.flush_call_arguments(slot, &mut out);
            }

            ResponsesEventType::OutputItemDone => {
                let Some(item) = value.get("item") else {
                    return out;
                };
                match item.get("type").and_then(serde_json::Value::as_str) {
                    Some("function_call") => {
                        let slot = self.slot_for(&value, item);
                        merge_identity(&mut self.calls[slot], item);
                        if let Some(arguments) =
                            item.get("arguments").and_then(serde_json::Value::as_str)
                        {
                            if arguments.starts_with(self.calls[slot].arguments.as_str()) {
                                self.calls[slot].arguments = arguments.to_string();
                            }
                        }
                        self.open_call(slot, &mut out);
                        self.flush_call_arguments(slot, &mut out);
                        if let Some(index) = self.calls[slot].index {
                            self.close_block(index, &mut out);
                            self.calls[slot].closed = true;
                        }
                    }
                    Some("reasoning") => {
                        let signature = item
                            .get("encrypted_content")
                            .and_then(serde_json::Value::as_str)
                            .filter(|value| !value.is_empty())
                            .map(str::to_string);
                        if signature.is_some() && self.thinking.is_none() {
                            // A signature with no summary text still has to
                            // reach the client: it is the round-trip carrier.
                            self.ensure_thinking_block(&mut out);
                        }
                        if let Some(state) = self.thinking.as_mut() {
                            state.signature = signature;
                        }
                        self.finalize_thinking(&mut out);
                    }
                    Some("message") if !self.has_text_delta => {
                        // Fallback for a stream that never sent text deltas.
                        if let Some(text) = message_item_text(item) {
                            let index = self.ensure_text_block((0, 0), &mut out);
                            out.push(text_delta_frame(index, &text));
                            self.close_block(index, &mut out);
                        }
                    }
                    _ => {}
                }
            }

            ResponsesEventType::Completed | ResponsesEventType::Incomplete => {
                self.absorb_usage(&value);
                if self.stop_reason.is_none() {
                    self.stop_reason = Some(map_stop_reason(kind, &value, self.saw_tool_call));
                }
                out.extend(self.finish());
            }
            ResponsesEventType::Failed | ResponsesEventType::Error => out.extend(self.fail(&value)),
            _ => {}
        }
        out
    }

    /// Close the turn: shut any open blocks, then message_delta/stop.
    pub fn finish(&mut self) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.ensure_started(&mut out);
        self.finalize_thinking(&mut out);
        for slot in 0..self.calls.len() {
            self.flush_call_arguments(slot, &mut out);
        }
        for index in std::mem::take(&mut self.open_blocks) {
            out.push(content_block_stop_frame(index));
        }
        self.finish_search(&mut out);
        let stop_reason = self.stop_reason.clone().unwrap_or_else(|| {
            if self.saw_tool_call {
                "tool_use".to_string()
            } else {
                "end_turn".to_string()
            }
        });
        // Anthropic's input_tokens excludes cached tokens; the Responses usage
        // includes them. Subtracting keeps clients from double-counting.
        let input_tokens = self.input_tokens.saturating_sub(self.cached_tokens);
        let mut usage = serde_json::json!({
            "input_tokens": input_tokens,
            "output_tokens": self.output_tokens,
        });
        if self.cached_tokens > 0 {
            usage["cache_read_input_tokens"] = serde_json::json!(self.cached_tokens);
        }
        out.push(anthropic_frame(
            "message_delta",
            serde_json::json!({
                "type": "message_delta",
                "delta": {"stop_reason": stop_reason, "stop_sequence": null},
                "usage": usage,
            }),
        ));
        out.push(anthropic_frame(
            "message_stop",
            serde_json::json!({"type": "message_stop"}),
        ));
        self.finished = true;
        out
    }

    fn finish_search(&mut self, out: &mut Vec<String>) {
        use serde_json::json;
        let mut search = std::mem::take(&mut self.search);
        if search.only && search.calls.is_empty() {
            // A text-only completion is not evidence that a search ran.
            search.calls.push(SearchCall {
                id: self.message_id.clone(),
                ..Default::default()
            });
        }
        let mut seen = std::collections::HashSet::new();
        if let Some(last) = search.calls.iter_mut().rev().find(|call| call.completed) {
            // Message citations have no call ID. Append only previously unseen
            // links to the final successful call, after its own sources.
            last.urls.extend(search.citations);
        } else {
            search.answer.clear();
        }
        for call in search.calls {
            let id = sanitize_tool_id(&format!("srvtoolu_{}", call.id));
            let content = if call.completed {
                serde_json::Value::Array(call.urls.into_iter().filter(|url|seen.insert(url.clone())).map(|url| {
                    let title = search.titles.get(&url).unwrap_or(&url);
                    json!({"type":"web_search_result", "url":url,"title":title, "encrypted_content":"", "page_age":null})
                }).collect())
            } else {
                json!({"type":"web_search_tool_result_error", "error_code":"unavailable"})
            };
            let index = self.allocate_index();
            out.push(anthropic_frame("content_block_start", json!({
                "type":"content_block_start", "index":index,
                "content_block":{"type":"server_tool_use","name":"web_search","id":id,"input":{}}
            })));
            out.push(anthropic_frame("content_block_delta",json!({
                "type":"content_block_delta", "index":index,
                "delta":{"type":"input_json_delta","partial_json":json!({"query":call.query}).to_string()}
            })));
            out.push(content_block_stop_frame(index));
            let index = self.allocate_index();
            out.push(anthropic_frame("content_block_start",json!({
                "type":"content_block_start", "index":index,
                "content_block":{"type":"web_search_tool_result","tool_use_id":id,"content":content}
            })));
            out.push(content_block_stop_frame(index));
        }
        if !search.answer.is_empty() {
            let index = self.ensure_text_block((-1, -1), out);
            out.push(text_delta_frame(index, &search.answer));
            self.close_block(index, out);
        }
    }

    /// Terminate with a sanitized error.
    ///
    /// The upstream body is never echoed: it can carry account identifiers and
    /// key fragments, and this frame is written straight to the harness.
    pub fn fail(&mut self, upstream: &serde_json::Value) -> Vec<String> {
        if self.finished {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.finalize_thinking(&mut out);
        for index in std::mem::take(&mut self.open_blocks) {
            out.push(content_block_stop_frame(index));
        }
        let failure = InBandFailure::from_upstream(upstream);
        self.in_band_provider_failure = true;
        let kind = failure.kind;
        self.in_band_failure = Some(failure.clone());
        if matches!(
            kind,
            ProviderKind::BillingError | ProviderKind::AuthenticationError
        ) {
            self.terminal_account_failure = true;
        }
        if kind == ProviderKind::AuthenticationError {
            self.authentication_failure = true;
        }
        out.push(anthropic_frame(
            "error",
            serde_json::json!({
                "type": "error",
                "error": {
                    "type": kind,
                    // Synthesized from the classification, never echoed. The
                    // upstream body can quote account identifiers and key
                    // fragments, so it is read to classify and then dropped
                    // (#630). What was wrong before was not the redaction --
                    // it was that the body was never *read*, so every failure
                    // collapsed onto one constant and an out-of-credits
                    // condition could not be reported as one.
                    "message": failure.client_message(),
                },
            }),
        ));
        self.finished = true;
        out
    }

    /// Whether the stream ended in a failure the user must act on personally
    /// -- a drained account or dead credentials. The bridge uses this to
    /// surface a quota failure that arrived *inside* a 200 SSE stream, which
    /// otherwise produces HTTP 200 and no diagnostic anywhere.
    pub fn terminal_account_failure(&self) -> bool {
        self.terminal_account_failure
    }

    pub fn authentication_failure(&self) -> bool {
        self.authentication_failure
    }

    /// Whether an upstream terminal error event was translated.
    pub fn has_in_band_provider_failure(&self) -> bool {
        self.in_band_provider_failure
    }

    /// Return a redacted error classification for bridge diagnostics.
    pub fn in_band_failure(&self) -> Option<&InBandFailure> {
        self.in_band_failure.as_ref()
    }

    /// Terminate with a sanitized error and no upstream detail.
    pub fn fail_opaque(&mut self) -> Vec<String> {
        self.fail(&serde_json::Value::Null)
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    fn ensure_started(&mut self, out: &mut Vec<String>) {
        if self.started {
            return;
        }
        self.started = true;
        out.push(anthropic_frame(
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {"input_tokens": 0, "output_tokens": 0},
                },
            }),
        ));
    }

    fn handle_text_part_done(
        &mut self,
        kind: &ResponsesEventType,
        value: &serde_json::Value,
        out: &mut Vec<String>,
    ) {
        if *kind == ResponsesEventType::RefusalDone && !self.has_refusal_delta {
            if let Some(refusal) = value
                .get("refusal")
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty())
            {
                self.ensure_started(out);
                self.finalize_thinking(out);
                let index = self.ensure_text_block(text_key(value), out);
                out.push(text_delta_frame(index, refusal));
            }
        }
        if let Some(index) = self.text_indices.get(&text_key(value)).copied() {
            self.close_block(index, out);
        }
    }

    fn handle_output_item_added(&mut self, value: &serde_json::Value, out: &mut Vec<String>) {
        self.ensure_started(out);
        let Some(item) = value.get("item") else {
            return;
        };
        match item.get("type").and_then(serde_json::Value::as_str) {
            Some("function_call") => {
                self.finalize_thinking(out);
                let slot = self.slot_for(value, item);
                merge_identity(&mut self.calls[slot], item);
                if let Some(seed) = item.get("arguments").and_then(serde_json::Value::as_str) {
                    if !seed.is_empty()
                        && (self.calls[slot].arguments.is_empty()
                            || seed.starts_with(self.calls[slot].arguments.as_str()))
                    {
                        self.calls[slot].arguments = seed.to_string();
                        self.calls[slot].seeded_arguments = Some(seed.to_string());
                        self.calls[slot].seeded_delta_seen = 0;
                    }
                }
                self.open_call(slot, out);
                self.flush_call_arguments(slot, out);
            }
            Some("reasoning") => {
                // Close any previous item so an unterminated block
                // cannot leak into this one.
                self.finalize_thinking(out);
            }
            _ => {}
        }
    }

    fn ensure_text_block(&mut self, key: (i64, i64), out: &mut Vec<String>) -> u32 {
        if let Some(index) = self.text_indices.get(&key) {
            return *index;
        }
        let index = self.allocate_index();
        self.text_indices.insert(key, index);
        self.open_blocks.push(index);
        out.push(anthropic_frame(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {"type": "text", "text": ""},
            }),
        ));
        index
    }

    fn ensure_thinking_block(&mut self, out: &mut Vec<String>) -> u32 {
        if let Some(state) = self.thinking.as_ref() {
            return state.index;
        }
        let index = self.allocate_index();
        self.open_blocks.push(index);
        self.thinking = Some(ThinkingState {
            index,
            parts: 1,
            signature: None,
        });
        out.push(anthropic_frame(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {"type": "thinking", "thinking": ""},
            }),
        ));
        index
    }

    /// Close the open thinking block, emitting its signature exactly once.
    ///
    /// The signature is the reasoning item's `encrypted_content` verbatim --
    /// that is what the client echoes back so the next turn can carry the
    /// reasoning forward under `store: false`.
    fn finalize_thinking(&mut self, out: &mut Vec<String>) {
        let Some(state) = self.thinking.take() else {
            return;
        };
        if let Some(signature) = state.signature.as_deref() {
            out.push(anthropic_frame(
                "content_block_delta",
                serde_json::json!({
                    "type": "content_block_delta",
                    "index": state.index,
                    "delta": {"type": "signature_delta", "signature": signature},
                }),
            ));
        }
        self.close_block(state.index, out);
    }

    /// Resolve the slot for a call, registering every identifier the event
    /// carries so a later event can find it by any of them.
    fn slot_for(&mut self, event: &serde_json::Value, item: &serde_json::Value) -> usize {
        let mut keys = Vec::new();
        if let Some(index) = event
            .get("output_index")
            .and_then(serde_json::Value::as_i64)
        {
            keys.push(format!("output:{index}"));
        }
        for source in [event, item] {
            for field in ["call_id", "item_id", "id"] {
                if let Some(value) = source.get(field).and_then(serde_json::Value::as_str) {
                    if !value.is_empty() {
                        let prefix = if field == "call_id" { "call" } else { "item" };
                        keys.push(format!("{prefix}:{value}"));
                    }
                }
            }
        }
        let slot = keys
            .iter()
            .find_map(|key| self.aliases.get(key).copied())
            .unwrap_or_else(|| {
                self.calls.push(CallState::default());
                self.calls.len() - 1
            });
        for key in keys {
            self.aliases.insert(key, slot);
        }
        slot
    }

    /// Open a tool block once -- and only once -- its id and name are known.
    fn open_call(&mut self, slot: usize, out: &mut Vec<String>) {
        let call = &self.calls[slot];
        if call.index.is_some() || call.closed {
            return;
        }
        let (Some(call_id), Some(name)) = (call.call_id.clone(), call.name.clone()) else {
            return;
        };
        // Restore the client's original tool name if we shortened it.
        let name = self.tool_names.get(&name).cloned().unwrap_or(name);
        let index = self.allocate_index();
        self.calls[slot].index = Some(index);
        self.saw_tool_call = true;
        self.open_blocks.push(index);
        out.push(anthropic_frame(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {
                    "type": "tool_use",
                    "id": sanitize_tool_id(&call_id),
                    "name": name,
                    "input": {},
                },
            }),
        ));
    }

    /// Forward whatever argument text has not been sent yet.
    fn flush_call_arguments(&mut self, slot: usize, out: &mut Vec<String>) {
        let Some(index) = self.calls[slot].index else {
            return;
        };
        let call = &mut self.calls[slot];
        if call.emitted >= call.arguments.len() {
            return;
        }
        let pending = call.arguments[call.emitted..].to_string();
        call.emitted = call.arguments.len();
        out.push(anthropic_frame(
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta",
                "index": index,
                "delta": {"type": "input_json_delta", "partial_json": pending},
            }),
        ));
    }

    fn close_block(&mut self, index: u32, out: &mut Vec<String>) {
        if let Some(position) = self.open_blocks.iter().position(|open| *open == index) {
            self.open_blocks.remove(position);
            self.text_indices.retain(|_, open_idx| *open_idx != index);
            out.push(content_block_stop_frame(index));
        }
    }

    fn allocate_index(&mut self) -> u32 {
        let index = self.next_index;
        self.next_index += 1;
        index
    }

    fn absorb_usage(&mut self, value: &serde_json::Value) {
        let Some(usage) = value.pointer("/response/usage") else {
            return;
        };
        if let Some(input) = usage
            .get("input_tokens")
            .and_then(serde_json::Value::as_u64)
        {
            self.input_tokens = input;
            self.saw_input_tokens = true;
        }
        if let Some(output) = usage
            .get("output_tokens")
            .and_then(serde_json::Value::as_u64)
        {
            self.output_tokens = output;
        }
        if let Some(cached) = usage
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(serde_json::Value::as_u64)
        {
            self.cached_tokens = cached;
        }
    }
}

fn text_key(value: &serde_json::Value) -> (i64, i64) {
    (
        value
            .get("output_index")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0),
        value
            .get("content_index")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0),
    )
}

fn message_item_text(item: &serde_json::Value) -> Option<String> {
    let parts = item.get("content")?.as_array()?;
    let text: String = parts
        .iter()
        .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
        .collect();
    (!text.is_empty()).then_some(text)
}

/// True for a byte legal in a client `tool_use.id`.
///
/// clud's own Anthropic-facing routes accept `^[a-zA-Z0-9_-]+$` for this
/// field; that is the invariant enforced here and by the tests in this
/// module, not a claim about every downstream Anthropic client.
fn is_legal_tool_id_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// Rewrite an upstream `call_id` into a client-legal `tool_use.id`.
///
/// Must be injective (distinct upstream ids never collapse onto one id --
/// see #1535, where two ids differing only in punctuation both sanitized to
/// `a_b`) and idempotent (a client echoes this id back on a later turn as
/// part of the tool_use/tool_result pair, and the request direction passes
/// it straight through rather than re-encoding, so re-running this function
/// on its own output must be a no-op).
///
/// An id already legal and within the length cap passes through unchanged
/// (mod `shorten_identifier`), which keeps the common case byte-identical
/// and is what makes the second application above a no-op. An id with
/// illegal bytes, or an empty id, is masked byte-for-byte (illegal -> `_`)
/// for readability and then disambiguated with a hash of the *original*
/// bytes, since the mask alone is not injective (`a.b`, `a/b`, and `a:b`
/// all mask to `a_b`). The masked-and-hashed form is itself always legal
/// and within the length cap, so it takes the fast path -- and is therefore
/// a fixed point -- on any later application.
pub(crate) fn sanitize_tool_id(id: &str) -> String {
    if !id.is_empty() && id.bytes().all(is_legal_tool_id_byte) {
        return codex_translate::shorten_identifier(id);
    }
    let masked: String = id
        .bytes()
        .map(|byte| {
            if is_legal_tool_id_byte(byte) {
                byte as char
            } else {
                '_'
            }
        })
        .collect();
    let digest = Sha256::digest(id.as_bytes());
    let suffix: String = digest
        .as_bytes()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    // `masked` is pure ASCII (every byte maps to an ASCII char above), so
    // byte and char boundaries coincide and this slice never panics.
    let keep = codex_translate::MAX_IDENTIFIER_LEN.saturating_sub(suffix.len() + 1);
    let boundary = keep.min(masked.len());
    format!("{}_{}", &masked[..boundary], suffix)
}

fn map_stop_reason(
    kind: &ResponsesEventType,
    value: &serde_json::Value,
    saw_tool_call: bool,
) -> String {
    let raw = value
        .pointer("/response/stop_reason")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            value
                .pointer("/response/incomplete_details/reason")
                .and_then(serde_json::Value::as_str)
        })
        .unwrap_or("");
    // #3278: an incomplete response (token cutoff or content filter) must NOT
    // report `tool_use` and hand the harness truncated JSON to execute.
    if *kind == ResponsesEventType::Incomplete {
        return match raw {
            "content_filter" | "refusal" => "refusal",
            "model_context_window_exceeded" => "model_context_window_exceeded",
            _ => "max_tokens",
        }
        .to_string();
    }
    // A completed turn that produced a tool call is a tool_use turn regardless
    // of what the transport called it.
    if saw_tool_call {
        return "tool_use".to_string();
    }
    match raw {
        "max_tokens" | "max_output_tokens" => "max_tokens",
        "content_filter" => "refusal",
        "end_turn"
        | "stop_sequence"
        | "pause_turn"
        | "refusal"
        | "model_context_window_exceeded" => raw,
        // "", "stop", "completed", "tool_use", "tool_calls", "function_call"
        // and anything unrecognised.
        _ => "end_turn",
    }
    .to_string()
}

fn merge_identity(call: &mut CallState, item: &serde_json::Value) {
    // `call_id` is the identifier a follow-up tool_result must quote; `id` is
    // the item's own handle. Prefer `call_id` even if `id` arrived provisionally
    // on an earlier `output_item.added` event (#3277).
    if let Some(call_id) = item
        .get("call_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
    {
        if call.call_id.is_none() || call.call_id_provisional {
            call.call_id = Some(call_id.to_string());
            call.call_id_provisional = false;
        }
    } else if call.call_id.is_none() {
        if let Some(item_id) = item
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
        {
            call.call_id = Some(item_id.to_string());
            call.call_id_provisional = true;
        }
    }
    if call.name.is_none() {
        if let Some(name) = item.get("name").and_then(serde_json::Value::as_str) {
            if !name.is_empty() {
                call.name = Some(name.to_string());
            }
        }
    }
}

fn text_delta_frame(index: u32, text: &str) -> String {
    anthropic_frame(
        "content_block_delta",
        serde_json::json!({
            "type": "content_block_delta",
            "index": index,
            "delta": {"type": "text_delta", "text": text},
        }),
    )
}

fn thinking_delta_frame(index: u32, text: &str) -> String {
    anthropic_frame(
        "content_block_delta",
        serde_json::json!({
            "type": "content_block_delta",
            "index": index,
            "delta": {"type": "thinking_delta", "thinking": text},
        }),
    )
}

fn content_block_stop_frame(index: u32) -> String {
    anthropic_frame(
        "content_block_stop",
        serde_json::json!({"type": "content_block_stop", "index": index}),
    )
}

pub(crate) fn anthropic_frame(event: &str, body: serde_json::Value) -> String {
    format!("event: {event}\ndata: {body}\n\n")
}

#[cfg(test)]
#[path = "codex_sse_tests.rs"]
mod tests;
