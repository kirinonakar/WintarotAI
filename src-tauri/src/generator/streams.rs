use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;

use super::api::{add_opencode_headers, should_send_bearer_auth};
use super::text::clean_thought_tags;
use super::types::StreamEvent;

const STREAM_READ_TIMEOUT_SECS: u64 = 300;

fn stream_finish_reason(json: &Value) -> Option<String> {
    json["choices"][0]["finish_reason"]
        .as_str()
        .map(|s| s.to_string())
}

fn openrouter_stream_error(json: &Value) -> Option<String> {
    let error = &json["error"];
    if !error.is_object() && json["choices"][0]["finish_reason"].as_str() != Some("error") {
        return None;
    }
    let message = error["message"]
        .as_str()
        .unwrap_or("The provider ended the stream with an error.");
    match error["code"].as_i64() {
        Some(code) => Some(format!("OpenRouter API Error ({code}): {message}")),
        None => Some(format!("OpenRouter API Error: {message}")),
    }
}

fn non_empty_delta_string<'a>(delta: &'a Value, field: &str) -> Option<&'a str> {
    delta
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn delta_reasoning<'a>(delta: &'a Value) -> Option<&'a str> {
    // DeepSeek's native endpoint uses `reasoning_content`. OpenCode Go's
    // OpenAI-compatible gateway may expose the same stream as `reasoning`.
    non_empty_delta_string(delta, "reasoning_content")
        .or_else(|| non_empty_delta_string(delta, "reasoning"))
}

fn close_structured_thinking_before_content(
    full_text: &mut String,
    in_thinking: &mut bool,
    has_structured_thinking: &mut bool,
) {
    if !*has_structured_thinking {
        return;
    }

    if *in_thinking {
        full_text.push_str("\n</think>\n");
    }
    *in_thinking = false;
    *has_structured_thinking = false;
}

fn stream_completion_error(
    stage: &str,
    saw_done: bool,
    finish_reason: Option<&str>,
) -> Option<String> {
    if !saw_done {
        let reason = finish_reason.unwrap_or("disconnected");
        if reason != "stop" && reason != "length" {
            return Some(format!(
                "{} failed: Stream closed abruptly. (reason: {})",
                stage, reason
            ));
        }
    }
    None
}

pub async fn generate_plot_stream(
    api_base: &str,
    provider: &str,
    model_name: &str,
    api_key: &str,
    system_prompt: &str,
    prompt: &str,
    temperature: f32,
    top_p: f32,
    repetition_penalty: f32,
    thinking_level: &str,
    max_tokens: u32,
    opencode_session_id: &str,
    on_event: tauri::ipc::Channel<StreamEvent>,
    stop_flag: Arc<AtomicBool>,
) -> Result<(), String> {
    let client = Client::builder().build().unwrap();
    let url = format!("{}/chat/completions", api_base.trim_end_matches('/'));

    let mut body_map = serde_json::Map::new();
    body_map.insert("model".to_string(), json!(model_name));
    body_map.insert(
        "messages".to_string(),
        json!([
            {"role": "system", "content": system_prompt},
            {"role": "user", "content": prompt}
        ]),
    );
    let mut temp = temperature;
    if model_name.to_ascii_lowercase().contains("kimi") {
        temp = 1.0;
    }
    body_map.insert("temperature".to_string(), json!(temp));
    body_map.insert("top_p".to_string(), json!(top_p));

    if provider == "OpenRouter" {
        body_map.insert("max_completion_tokens".to_string(), json!(max_tokens));
    } else {
        let final_max_tokens = if api_base.contains("googleapis.com") {
            max_tokens.min(8192)
        } else {
            max_tokens.max(16384)
        };
        body_map.insert("max_tokens".to_string(), json!(final_max_tokens));
    }
    body_map.insert("stream".to_string(), json!(true));

    if !api_base.contains("googleapis.com")
        && !api_base.contains("opencode.ai")
        && !api_base.contains("cerebras.ai")
    {
        body_map.insert("repetition_penalty".to_string(), json!(repetition_penalty));
    }

    insert_thinking_params(&mut body_map, provider, model_name, thinking_level);

    let request_body = Value::Object(body_map);

    let mut request = add_opencode_headers(
        client.post(&url).json(&request_body),
        provider,
        opencode_session_id,
    );
    if should_send_bearer_auth(api_key) {
        request = request.bearer_auth(api_key.trim());
    }

    let res = request.send().await.map_err(|e| e.to_string())?;

    let status = res.status();
    if !status.is_success() {
        let err_json: Value = res.json().await.unwrap_or(json!({}));
        let err_msg = err_json["error"]["message"]
            .as_str()
            .or(err_json["message"].as_str())
            .unwrap_or("Unknown API error");
        return Err(format!("API Error ({}): {}", status, err_msg));
    }

    let mut stream = res.bytes_stream().eventsource();
    let mut full_text = String::new();
    let mut in_thinking = false;
    let mut has_structured_thinking = false;
    let mut thinking_tokens: u32 = 0;
    let mut count = 0;
    let read_timeout_duration = Duration::from_secs(STREAM_READ_TIMEOUT_SECS);
    let mut saw_done_marker = false;
    let mut terminal_finish_reason: Option<String> = None;

    loop {
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
        match timeout(read_timeout_duration, stream.next()).await {
            Ok(Some(Ok(evt))) => {
                let data = evt.data;
                if data.trim() == "[DONE]" {
                    saw_done_marker = true;
                    break;
                }

                if let Ok(json) = serde_json::from_str::<Value>(&data) {
                    if provider == "OpenRouter" {
                        if let Some(error) = openrouter_stream_error(&json) {
                            let _ = on_event.send(StreamEvent::full(
                                clean_thought_tags(&full_text),
                                true,
                                Some(error),
                                None,
                            ));
                            return Ok(());
                        }
                    }
                    if let Some(reason) = stream_finish_reason(&json) {
                        terminal_finish_reason = Some(reason);
                    }
                    let delta = &json["choices"][0]["delta"];
                    if let Some(reasoning) = delta_reasoning(delta) {
                        has_structured_thinking = true;
                        if !in_thinking {
                            full_text.push_str("<think>\n");
                            in_thinking = true;
                        }
                        full_text.push_str(reasoning);
                        thinking_tokens += 1;
                        count += 1;
                        if count % 5 == 0 {
                            let _ = on_event.send(StreamEvent::full(
                                clean_thought_tags(&full_text),
                                false,
                                None,
                                Some(format!("💭 Thinking...({} tokens)", thinking_tokens)),
                            ));
                        }
                    }

                    // Some gateways include an empty reasoning field on every
                    // delta. Only a non-empty value above counts as reasoning,
                    // so that metadata cannot mask visible content.
                    if let Some(content) = non_empty_delta_string(delta, "content") {
                        // Structured reasoning fields do not carry a closing
                        // </think> tag. Close the synthetic block before the
                        // first visible answer chunk, otherwise the cleaner
                        // would remove the answer together with the reasoning.
                        close_structured_thinking_before_content(
                            &mut full_text,
                            &mut in_thinking,
                            &mut has_structured_thinking,
                        );

                        // Detect inline <think> tags (Qwen3, GLM, etc.)
                        if content.contains("<think>") && !in_thinking {
                            in_thinking = true;
                        }
                        if in_thinking && content.contains("</think>") {
                            in_thinking = false;
                            // Immediately notify UI that thinking is done
                            let _ = on_event.send(StreamEvent::full(
                                clean_thought_tags(&full_text),
                                false,
                                None,
                                Some("⏳ Generating...".to_string()),
                            ));
                        }
                        full_text.push_str(content);
                        count += 1;
                        if in_thinking {
                            thinking_tokens += 1;
                            if count % 5 == 0 {
                                let _ = on_event.send(StreamEvent::full(
                                    clean_thought_tags(&full_text),
                                    false,
                                    None,
                                    Some(format!("💭 Thinking...({} tokens)", thinking_tokens)),
                                ));
                            }
                        } else if count % 5 == 0 {
                            let _ = on_event.send(StreamEvent::full(
                                clean_thought_tags(&full_text),
                                false,
                                None,
                                Some("⏳ Generating...".to_string()),
                            ));
                        }
                    }
                }
            }
            Ok(None) => break,
            Ok(Some(Err(e))) => {
                let e: eventsource_stream::EventStreamError<reqwest::Error> = e;
                let mut error_msg = e.to_string();
                if error_msg.contains("Failed to parse input at pos 0") {
                    error_msg.push_str("\n\n💡 [Hint] Model mismatch detected. Ensure LM Studio chat template is correctly set for models like Gemma 4.");
                }

                let _ = on_event.send(StreamEvent::full(
                    clean_thought_tags(&full_text),
                    true,
                    Some(error_msg),
                    None,
                ));
                return Ok(());
            }
            Err(_) => {
                let _ = on_event.send(StreamEvent::full(
                    clean_thought_tags(&full_text),
                    true,
                    Some(format!("Read Timeout: Server did not respond for {} minutes during plot generation.", STREAM_READ_TIMEOUT_SECS / 60)),
                    None,
                ));
                return Ok(());
            }
        }
    }

    if in_thinking {
        full_text.push_str("\n</think>\n");
    }

    if !stop_flag.load(Ordering::Relaxed) {
        if let Some(error_msg) = stream_completion_error(
            "Plot generation",
            saw_done_marker,
            terminal_finish_reason.as_deref(),
        ) {
            let _ = on_event.send(StreamEvent::full(
                clean_thought_tags(&full_text),
                true,
                Some(error_msg),
                None,
            ));
            return Ok(());
        }
    }

    let _ = on_event.send(StreamEvent::full(
        clean_thought_tags(&full_text),
        true,
        None,
        None,
    ));

    Ok(())
}

/// Thinking levels ordered from the least to the most reasoning effort.
const THINKING_LEVEL_ORDER: [&str; 7] =
    ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

fn thinking_level_rank(level: &str) -> Option<usize> {
    THINKING_LEVEL_ORDER
        .iter()
        .position(|candidate| *candidate == level)
}

/// Returns the supported level closest to `level`.
///
/// `supported` must be ordered from the lowest to the highest level. When two
/// supported levels are equally close, the higher one wins so that a requested
/// increase is never silently downgraded. If `level` is not a known level it
/// is returned unchanged.
fn closest_supported_level(level: &str, supported: &[&str]) -> String {
    let Some(requested_rank) = thinking_level_rank(level) else {
        return level.to_string();
    };

    supported
        .iter()
        .filter_map(|candidate| {
            thinking_level_rank(candidate).map(|rank| {
                (
                    rank.abs_diff(requested_rank),
                    // Prefer the higher level when two are equally close so
                    // that a requested increase is never silently downgraded.
                    std::cmp::Reverse(rank),
                    *candidate,
                )
            })
        })
        .min()
        .map(|(_, _, candidate)| candidate.to_string())
        .unwrap_or_else(|| level.to_string())
}

fn resolve_supported_level(level: &str, supported: &[&str], supports_none: bool) -> String {
    if level == "none" {
        if supports_none {
            return "none".to_string();
        }
        // The provider cannot disable thinking; use its lowest level instead.
        return supported.first().copied().unwrap_or("none").to_string();
    }
    closest_supported_level(level, supported)
}

fn insert_thinking_params(
    body_map: &mut serde_json::Map<String, Value>,
    provider: &str,
    model_name: &str,
    thinking_level: &str,
) {
    let thinking_level = thinking_level.trim().to_ascii_lowercase();
    let level = match thinking_level.as_str() {
        "" | "default" => return,
        // Keep accepting the old "disable" value stored by previous versions.
        "none" | "disable" | "disabled" => "none",
        "minimal" => "minimal",
        level @ ("low" | "medium" | "high" | "xhigh" | "max") => level,
        // Never forward an unknown level; providers reject unsupported values.
        _ => return,
    };
    let model = model_name.trim().to_ascii_lowercase();

    match provider {
        "OpenRouter" => {
            // OpenRouter normalises efforts per model and reports the
            // supported ones through /api/v1/models.
            let reasoning = if level == "none" {
                json!({ "enabled": false })
            } else {
                json!({ "effort": level })
            };
            body_map.insert("reasoning".to_string(), reasoning);
        }
        "Google" => insert_google_thinking_params(body_map, &model, level),
        "Ollama" | "Ollama Cloud" => {
            // Ollama's OpenAI-compatible API controls reasoning through
            // reasoning_effort, including "none" to disable it. Model
            // metadata (/api/show) is the source of per-model levels.
            body_map.insert("reasoning_effort".to_string(), json!(level));
        }
        "Cerebras" => {
            // Cerebras exposes reasoning_effort only; "thinking" is not part
            // of its OpenAI-compatible schema.
            let effort = match cerebras_thinking_levels(&model) {
                Some((supported, supports_none)) => {
                    resolve_supported_level(level, supported, supports_none)
                }
                // Unknown/new models: forward the requested level unchanged
                // instead of applying stale hard-coded limits.
                None => level.to_string(),
            };
            body_map.insert("reasoning_effort".to_string(), json!(effort));
        }
        "Unsloth Desktop" => insert_unsloth_thinking_params(body_map, &model, level),
        "OpenCode Go" | "Zen" if model.contains("deepseek") => {
            // DeepSeek exposes none/low/high/max; medium and xhigh would be
            // rejected by the native API.
            let effort = resolve_supported_level(level, &["low", "high", "max"], true);
            insert_thinking_flag(body_map, level != "none");
            body_map.insert("reasoning_effort".to_string(), json!(effort));
        }
        _ => {
            // LM Studio and the remaining OpenCode models keep the existing
            // DeepSeek-style flag. Their per-model support still has to be
            // verified against the provider's model metadata.
            insert_thinking_flag(body_map, level != "none");
            if level != "none" {
                body_map.insert("reasoning_effort".to_string(), json!(level));
            }
        }
    }
}

fn insert_thinking_flag(body_map: &mut serde_json::Map<String, Value>, enabled: bool) {
    let flag = if enabled { "enabled" } else { "disabled" };
    body_map.insert("thinking".to_string(), json!({ "type": flag }));
}

fn insert_unsloth_thinking_params(
    body_map: &mut serde_json::Map<String, Value>,
    model: &str,
    level: &str,
) {
    if model.contains("gemma") {
        // Gemma only has thinking on/off. "minimal" is Gemma's off value, so
        // it must not turn thinking on the way a generic effort level would.
        let enabled = !matches!(level, "none" | "minimal");
        body_map.insert("enable_thinking".to_string(), json!(enabled));
        if enabled {
            let effort = closest_supported_level(level, &["low", "medium", "high"]);
            body_map.insert("reasoning_effort".to_string(), json!(effort));
        }
        return;
    }

    let enabled = level != "none";
    body_map.insert("enable_thinking".to_string(), json!(enabled));
    if enabled {
        // Keep the requested effort; Unsloth applies it per loaded model.
        body_map.insert("reasoning_effort".to_string(), json!(level));
    }
}

fn cerebras_thinking_levels(model: &str) -> Option<(&'static [&'static str], bool)> {
    if model.contains("gemma") {
        // Gemma 4 on Cerebras accepts none/low/medium/high.
        return Some((&["low", "medium", "high"], true));
    }
    if model.contains("gpt-oss") {
        // GPT-OSS cannot disable thinking.
        return Some((&["low", "medium", "high"], false));
    }
    None
}

fn google_gemini_levels(model: &str) -> (&'static [&'static str], bool) {
    // Gemini 4 Neon/Hydrogen are the only models that add xhigh.
    if model.contains("neon") || model.contains("hydrogen") {
        return (&["low", "medium", "high", "xhigh"], false);
    }
    if model.contains("gemini-4") {
        return (&["low", "medium", "high"], false);
    }
    // Gemini 3.0 Pro only has low/high; 3.1 Pro and the pro-latest alias
    // support medium, so it must not be clamped to low.
    if model.contains("3.0-pro") || model.contains("3-pro") {
        return (&["low", "high"], false);
    }
    if model.contains("pro") {
        return (&["low", "medium", "high"], false);
    }
    // Gemini 3.8 Flash dropped minimal.
    if model.contains("3.8") && model.contains("flash") {
        return (&["low", "medium", "high"], false);
    }
    // Gemini 2.5 Flash/Flash-Lite are the Google models that can disable
    // thinking entirely.
    if model.contains("2.5") && model.contains("flash") {
        return (&["low", "medium", "high"], true);
    }
    // Gemini 3.5 Flash-Lite, 3.6 Flash, flash-latest aliases and unknown
    // models keep the full range. Google's OpenAI-compatible endpoint maps
    // "minimal" to the model's lowest supported level when needed.
    (&["minimal", "low", "medium", "high"], false)
}

fn insert_google_thinking_params(
    body_map: &mut serde_json::Map<String, Value>,
    model: &str,
    level: &str,
) {
    if model.contains("gemma") {
        // Gemma 4 only supports thinking on ("high") or off ("minimal").
        // The OpenAI-compatible endpoint accepts native ThinkingConfig through
        // extra_body; reasoning_effort is translated to a budget, which Gemma
        // rejects.
        let thinking_level = resolve_supported_level(level, &["minimal", "high"], false);
        body_map.insert(
            "extra_body".to_string(),
            json!({
                "google": {
                    "thinking_config": {
                        "thinking_level": thinking_level
                    }
                }
            }),
        );
        return;
    }

    let (supported, supports_none) = google_gemini_levels(model);
    let effort = resolve_supported_level(level, supported, supports_none);
    body_map.insert("reasoning_effort".to_string(), json!(effort));
}

#[cfg(test)]
mod tests {
    use super::{
        close_structured_thinking_before_content, delta_reasoning, insert_thinking_params,
        non_empty_delta_string, openrouter_stream_error,
    };
    use serde_json::{json, Map};

    #[test]
    fn maps_openrouter_thinking_levels_to_reasoning_parameters() {
        let mut request = Map::new();
        insert_thinking_params(&mut request, "OpenRouter", "openai/gpt-5", "default");
        assert!(request.is_empty());

        for level in ["none", "disable", "disabled"] {
            let mut request = Map::new();
            insert_thinking_params(&mut request, "OpenRouter", "openai/gpt-5", level);
            assert_eq!(json!(request), json!({ "reasoning": { "enabled": false } }));
        }

        for (level, effort) in [
            ("minimal", "minimal"),
            ("low", "low"),
            ("medium", "medium"),
            ("high", "high"),
            ("xhigh", "xhigh"),
            ("max", "max"),
        ] {
            let mut request = Map::new();
            insert_thinking_params(&mut request, "OpenRouter", "openai/gpt-5", level);
            assert_eq!(json!(request), json!({ "reasoning": { "effort": effort } }));
        }
    }

    #[test]
    fn non_google_providers_do_not_blanket_clamp_minimal() {
        for provider in ["LM Studio", "OpenCode Go"] {
            let mut request = Map::new();
            insert_thinking_params(&mut request, provider, "test-model", "none");
            assert_eq!(
                json!(request),
                json!({ "thinking": { "type": "disabled" } })
            );

            let mut request = Map::new();
            insert_thinking_params(&mut request, provider, "test-model", "minimal");
            assert_eq!(
                json!(request),
                json!({
                    "thinking": { "type": "enabled" },
                    "reasoning_effort": "minimal"
                })
            );
        }
    }

    #[test]
    fn ollama_disables_thinking_with_reasoning_effort() {
        let mut request = Map::new();
        insert_thinking_params(&mut request, "Ollama", "gpt-oss:120b", "none");
        assert_eq!(json!(request), json!({ "reasoning_effort": "none" }));

        let mut request = Map::new();
        insert_thinking_params(&mut request, "Ollama Cloud", "deepseek-v4", "minimal");
        assert_eq!(json!(request), json!({ "reasoning_effort": "minimal" }));
    }

    #[test]
    fn cerebras_uses_reasoning_effort_and_model_limits() {
        let mut request = Map::new();
        insert_thinking_params(&mut request, "Cerebras", "gemma-4-31b", "none");
        assert_eq!(json!(request), json!({ "reasoning_effort": "none" }));

        let mut request = Map::new();
        insert_thinking_params(&mut request, "Cerebras", "gpt-oss-120b", "none");
        assert_eq!(json!(request), json!({ "reasoning_effort": "low" }));

        let mut request = Map::new();
        insert_thinking_params(&mut request, "Cerebras", "gpt-oss-120b", "xhigh");
        assert_eq!(json!(request), json!({ "reasoning_effort": "high" }));

        // Unknown Cerebras models are forwarded as-is for future models.
        let mut request = Map::new();
        insert_thinking_params(&mut request, "Cerebras", "zai-glm-4.7", "xhigh");
        assert_eq!(json!(request), json!({ "reasoning_effort": "xhigh" }));
    }

    #[test]
    fn unsloth_gemma_treats_minimal_as_thinking_off() {
        for level in ["none", "minimal"] {
            let mut request = Map::new();
            insert_thinking_params(
                &mut request,
                "Unsloth Desktop",
                "unsloth/gemma-4-31b-it",
                level,
            );
            assert_eq!(json!(request), json!({ "enable_thinking": false }));
        }

        let mut request = Map::new();
        insert_thinking_params(
            &mut request,
            "Unsloth Desktop",
            "unsloth/gemma-4-31b-it",
            "low",
        );
        assert_eq!(
            json!(request),
            json!({ "enable_thinking": true, "reasoning_effort": "low" })
        );

        let mut request = Map::new();
        insert_thinking_params(&mut request, "Unsloth Desktop", "qwen3.5-27b", "minimal");
        assert_eq!(
            json!(request),
            json!({ "enable_thinking": true, "reasoning_effort": "minimal" })
        );
    }

    #[test]
    fn opencode_deepseek_uses_native_reasoning_levels() {
        for (level, effort) in [
            ("none", "none"),
            ("minimal", "low"),
            ("medium", "high"),
            ("xhigh", "max"),
            ("max", "max"),
        ] {
            let mut request = Map::new();
            insert_thinking_params(&mut request, "OpenCode Go", "deepseek-v4-pro", level);
            let thinking_type = if level == "none" {
                "disabled"
            } else {
                "enabled"
            };
            assert_eq!(
                json!(request),
                json!({
                    "thinking": { "type": thinking_type },
                    "reasoning_effort": effort
                })
            );
        }

        let mut request = Map::new();
        insert_thinking_params(&mut request, "Zen", "deepseek-v4-flash", "medium");
        assert_eq!(
            json!(request),
            json!({
                "thinking": { "type": "enabled" },
                "reasoning_effort": "high"
            })
        );
    }

    #[test]
    fn google_gemini_uses_supported_reasoning_efforts() {
        let mut request = Map::new();
        insert_thinking_params(&mut request, "Google", "gemini-flash-latest", "default");
        assert!(request.is_empty());

        for (level, effort) in [
            ("none", "minimal"),
            ("minimal", "minimal"),
            ("low", "low"),
            ("medium", "medium"),
            ("high", "high"),
            ("xhigh", "high"),
            ("max", "high"),
        ] {
            let mut request = Map::new();
            insert_thinking_params(&mut request, "Google", "gemini-flash-latest", level);
            assert_eq!(json!(request), json!({ "reasoning_effort": effort }));
        }

        // Gemini 3.1 Pro and the pro-latest alias support medium; only the
        // levels below low are clamped.
        for (level, effort) in [
            ("none", "low"),
            ("minimal", "low"),
            ("low", "low"),
            ("medium", "medium"),
            ("high", "high"),
            ("xhigh", "high"),
            ("max", "high"),
        ] {
            let mut request = Map::new();
            insert_thinking_params(&mut request, "Google", "gemini-3.1-pro-preview", level);
            assert_eq!(json!(request), json!({ "reasoning_effort": effort }));
        }

        let mut request = Map::new();
        insert_thinking_params(&mut request, "Google", "gemini-pro-latest", "medium");
        assert_eq!(json!(request), json!({ "reasoning_effort": "medium" }));

        // Gemini 3.0 Pro only supports low/high.
        let mut request = Map::new();
        insert_thinking_params(&mut request, "Google", "gemini-3.0-pro-preview", "medium");
        assert_eq!(json!(request), json!({ "reasoning_effort": "high" }));

        let mut request = Map::new();
        insert_thinking_params(&mut request, "Google", "gemini-2.5-flash", "none");
        assert_eq!(json!(request), json!({ "reasoning_effort": "none" }));

        for level in ["xhigh", "max"] {
            let mut request = Map::new();
            insert_thinking_params(&mut request, "Google", "gemini-4-hydrogen", level);
            assert_eq!(json!(request), json!({ "reasoning_effort": "xhigh" }));
        }

        let mut request = Map::new();
        insert_thinking_params(&mut request, "Google", "gemini-4-carbon", "xhigh");
        assert_eq!(json!(request), json!({ "reasoning_effort": "high" }));

        // Gemini 3.6 Flash accepts minimal; 3.8 Flash dropped it.
        let mut request = Map::new();
        insert_thinking_params(&mut request, "Google", "gemini-3.6-flash", "none");
        assert_eq!(json!(request), json!({ "reasoning_effort": "minimal" }));

        let mut request = Map::new();
        insert_thinking_params(&mut request, "Google", "gemini-3.8-flash", "minimal");
        assert_eq!(json!(request), json!({ "reasoning_effort": "low" }));
    }

    #[test]
    fn google_gemma_toggles_thinking_with_native_thinking_config() {
        for model in ["gemma-4-31b-it", "gemma-4-26b-a4b-it"] {
            let mut request = Map::new();
            insert_thinking_params(&mut request, "Google", model, "default");
            assert!(request.is_empty());

            for level in ["none", "minimal", "low"] {
                let mut request = Map::new();
                insert_thinking_params(&mut request, "Google", model, level);
                assert_eq!(
                    json!(request),
                    json!({
                        "extra_body": {
                            "google": {
                                "thinking_config": {
                                    "thinking_level": "minimal"
                                }
                            }
                        }
                    })
                );
            }

            for level in ["medium", "high", "xhigh", "max"] {
                let mut request = Map::new();
                insert_thinking_params(&mut request, "Google", model, level);
                assert_eq!(
                    json!(request),
                    json!({
                        "extra_body": {
                            "google": {
                                "thinking_config": {
                                    "thinking_level": "high"
                                }
                            }
                        }
                    })
                );
            }
        }
    }

    #[test]
    fn detects_openrouter_errors_after_streaming_starts() {
        let chunk = json!({
            "error": { "code": 429, "message": "Rate limited" },
            "choices": [{ "delta": { "content": "" }, "finish_reason": "error" }]
        });
        assert_eq!(
            openrouter_stream_error(&chunk).as_deref(),
            Some("OpenRouter API Error (429): Rate limited")
        );

        let chunk = json!({ "choices": [{ "finish_reason": "error" }] });
        assert!(openrouter_stream_error(&chunk).is_some());

        let chunk = json!({ "choices": [{ "finish_reason": "stop" }] });
        assert_eq!(openrouter_stream_error(&chunk), None);
    }

    #[test]
    fn supports_open_code_go_reasoning_alias() {
        let delta = json!({
            "reasoning": "internal plan",
            "content": "visible answer"
        });

        assert_eq!(delta_reasoning(&delta), Some("internal plan"));
        assert_eq!(
            non_empty_delta_string(&delta, "content"),
            Some("visible answer")
        );
    }

    #[test]
    fn empty_reasoning_metadata_does_not_hide_content() {
        let delta = json!({
            "reasoning_content": "",
            "content": "visible answer"
        });

        assert_eq!(delta_reasoning(&delta), None);
        assert_eq!(
            non_empty_delta_string(&delta, "content"),
            Some("visible answer")
        );
    }

    #[test]
    fn prefers_native_reasoning_content_when_both_fields_exist() {
        let delta = json!({
            "reasoning_content": "native reasoning",
            "reasoning": "gateway reasoning"
        });

        assert_eq!(delta_reasoning(&delta), Some("native reasoning"));
    }

    #[test]
    fn closes_structured_reasoning_before_visible_content() {
        let mut full_text = "<think>\ninternal plan".to_string();
        let mut in_thinking = true;
        let mut has_structured_thinking = true;

        close_structured_thinking_before_content(
            &mut full_text,
            &mut in_thinking,
            &mut has_structured_thinking,
        );
        full_text.push_str("visible answer");

        assert_eq!(super::clean_thought_tags(&full_text), "visible answer");
        assert!(!in_thinking);
        assert!(!has_structured_thinking);
    }
}
