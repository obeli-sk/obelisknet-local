//! What the LLM integration forwards, shared by the cloud's gateway and `obelisknet-local`: request
//! fields per API, API rules advertising which APIs suit a model (`obelisk_apis` in the model list)
//! and the `default` model. No runtime, so it builds for WASM.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, value::RawValue};

pub const APIS: [&str; 3] = ["openai_chat", "openai_responses", "anthropic_messages"];
const MAX_RULES: usize = 32;
const MAX_PATTERN: usize = 256;
pub const FIELD: &str = "obelisk_apis";
/// The model ID apps request to get the connection's default model.
pub const DEFAULT: &str = "default";
const MODEL_FIELD: &str = "obelisk_model";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub api: String,
    pub pattern: String,
}

/// The cloud's default API rules, as first stored in the integrations database; a connection may replace them.
pub const DEFAULT_RULES: [(&str, &str); 3] = [
    ("anthropic_messages", "(anthropic/)?claude-.*"),
    ("openai_responses", "(openai/)?(gpt-|o[0-9]).*"),
    ("openai_chat", ".*"),
];

/// [`DEFAULT_RULES`] as rules.
pub fn default_rules() -> Vec<Rule> {
    DEFAULT_RULES
        .iter()
        .map(|(api, pattern)| Rule {
            api: (*api).into(),
            pattern: (*pattern).into(),
        })
        .collect()
}

pub struct Rules(Vec<(&'static str, regex::Regex)>);

impl Rules {
    /// Compiles rules, describing the first invalid one.
    pub fn compile(rules: &[Rule]) -> Result<Self, String> {
        if rules.len() > MAX_RULES {
            return Err(format!("At most {MAX_RULES} API rules are allowed"));
        }
        rules
            .iter()
            .enumerate()
            .map(|(index, rule)| {
                let number = index + 1;
                let api = APIS
                    .into_iter()
                    .find(|api| *api == rule.api)
                    .ok_or_else(|| format!("Rule {number}: unknown API `{}`", rule.api))?;
                if rule.pattern.is_empty() || rule.pattern.chars().count() > MAX_PATTERN {
                    return Err(format!(
                        "Rule {number}: pattern must have 1 to {MAX_PATTERN} characters"
                    ));
                }
                let regex = regex::RegexBuilder::new(&format!("^(?:{})$", rule.pattern))
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|_| format!("Rule {number}: invalid pattern"))?;
                Ok((api, regex))
            })
            .collect::<Result<_, _>>()
            .map(Rules)
    }

    /// APIs of every rule matching `model`, in rule order, each once.
    pub fn apis(&self, model: &str) -> Vec<&'static str> {
        let mut apis = Vec::new();
        for (api, regex) in &self.0 {
            if !apis.contains(api) && regex.is_match(model) {
                apis.push(*api);
            }
        }
        apis
    }

    /// Inserts `obelisk_apis` into each matching model of an OpenAI-shaped list, keeping every other byte;
    /// None when the body is not such a list.
    pub fn annotate(&self, body: &[u8]) -> Option<Vec<u8>> {
        #[derive(Deserialize)]
        struct List<'a> {
            #[serde(borrow)]
            data: Vec<&'a RawValue>,
        }
        let list: List = serde_json::from_slice(body).ok()?;
        let mut annotated = Vec::with_capacity(body.len() + list.data.len() * 48);
        let mut copied = 0;
        let matching = list.data.into_iter().filter_map(|entry| {
            let fields: Map<String, Value> = serde_json::from_str(entry.get()).ok()?;
            match fields.get("id") {
                Some(Value::String(id)) if !fields.contains_key(FIELD) => {
                    Some((entry, self.apis(id))).filter(|(_, apis)| !apis.is_empty())
                }
                _ => None,
            }
        });
        for (entry, apis) in matching {
            // The borrowed entry points into `body`, so its address gives the offset just past its `{`.
            let open = entry.get().as_ptr() as usize - body.as_ptr() as usize + 1;
            annotated.extend_from_slice(&body[copied..open]);
            annotated.extend_from_slice(format!("\"{FIELD}\":").as_bytes());
            annotated.extend_from_slice(&serde_json::to_vec(&apis).ok()?);
            annotated.push(b',');
            copied = open;
        }
        annotated.extend_from_slice(&body[copied..]);
        Some(annotated)
    }
}

/// Entry members pickers show as the model's name: OpenAI-shaped lists use `name`, Anthropic-shaped `display_name`.
const NAME_FIELDS: [&str; 2] = ["name", "display_name"];

/// The `default` entry: a copy of the configured model's `listed` entry, or a minimal one, naming the model.
/// Its display name gets a ` (default)` suffix so pickers show which model it is and tell it from the
/// model's own entry; without one it is named after the model ID.
pub fn default_entry(
    model: &str,
    listed: Option<Map<String, Value>>,
    rules: Option<&Rules>,
) -> Value {
    let mut fields =
        listed.unwrap_or_else(|| Map::from_iter([("object".to_owned(), "model".into())]));
    if !fields.contains_key(FIELD)
        && let Some(apis) = rules
            .map(|rules| rules.apis(model))
            .filter(|apis| !apis.is_empty())
    {
        fields.insert(FIELD.to_owned(), apis.into());
    }
    let mut named = false;
    for field in NAME_FIELDS {
        if let Some(Value::String(name)) = fields.get_mut(field) {
            name.push_str(" (default)");
            named = true;
        }
    }
    if !named {
        fields.insert("name".to_owned(), format!("{model} (default)").into());
    }
    fields.insert("id".to_owned(), DEFAULT.into());
    fields.insert(MODEL_FIELD.to_owned(), model.into());
    Value::Object(fields)
}

/// Inserts the `default` entry first into an OpenAI-shaped list, keeping every other byte; None when the
/// body is not such a list.
pub fn insert_default(body: &[u8], model: &str, rules: Option<&Rules>) -> Option<Vec<u8>> {
    #[derive(Deserialize)]
    struct List<'a> {
        #[serde(borrow)]
        data: &'a RawValue,
    }
    let list: List = serde_json::from_slice(body).ok()?;
    let entries: Vec<&RawValue> = serde_json::from_str(list.data.get()).ok()?;
    let listed = entries.iter().find_map(|entry| {
        let fields: Map<String, Value> = serde_json::from_str(entry.get()).ok()?;
        (fields.get("id")?.as_str()? == model).then_some(fields)
    });
    let entry = serde_json::to_vec(&default_entry(model, listed, rules)).ok()?;
    // The borrowed array points into `body`, so its address gives the offset just past its `[`.
    let open = list.data.get().as_ptr() as usize - body.as_ptr() as usize + 1;
    let mut inserted = Vec::with_capacity(body.len() + entry.len() + 1);
    inserted.extend_from_slice(&body[..open]);
    inserted.extend_from_slice(&entry);
    if !entries.is_empty() {
        inserted.push(b',');
    }
    inserted.extend_from_slice(&body[open..]);
    Some(inserted)
}

/// `body` with its top-level `model` string replaced, keeping every other byte; None when it has no such member.
pub fn with_model(body: &[u8], model: &str) -> Option<Vec<u8>> {
    #[derive(Deserialize)]
    struct Request<'a> {
        #[serde(borrow)]
        model: &'a RawValue,
    }
    let request: Request = serde_json::from_slice(body).ok()?;
    let raw = request.model.get();
    // The borrowed value points into `body`, so its address gives its offset.
    let start = raw.as_ptr() as usize - body.as_ptr() as usize;
    let model = serde_json::to_vec(model).ok()?;
    let mut replaced = Vec::with_capacity(body.len() + model.len());
    replaced.extend_from_slice(&body[..start]);
    replaced.extend_from_slice(&model);
    replaced.extend_from_slice(&body[start + raw.len()..]);
    Some(replaced)
}

/// An LLM API the integration forwards: the path under the base URL and the request fields allowed
/// besides `model`. Fields that pick other models or providers (`models`, `provider`, `route`, ...)
/// are never allowed, so the account's connection decides which model runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    ChatCompletions,
    Responses,
    Messages,
}

impl Api {
    pub const ALL: [Api; 3] = [Api::ChatCompletions, Api::Responses, Api::Messages];

    /// The path under the base URL, which includes its version path.
    pub fn path(self) -> &'static str {
        match self {
            Api::ChatCompletions => "/chat/completions",
            Api::Responses => "/responses",
            Api::Messages => "/messages",
        }
    }

    /// The requested output token limit, None when absent.
    pub fn max_output(self, parameters: &std::collections::HashMap<String, Value>) -> Option<u64> {
        let fields: &[&str] = match self {
            Api::ChatCompletions => &["max_completion_tokens", "max_tokens"],
            Api::Responses => &["max_output_tokens"],
            Api::Messages => &["max_tokens"],
        };
        fields
            .iter()
            .find_map(|field| parameters.get(*field)?.as_u64())
    }

    /// Request fields forwarded besides `model`.
    pub fn allows(self, field: &str) -> bool {
        match self {
            Api::ChatCompletions => matches!(
                field,
                "messages"
                    | "tools"
                    | "tool_choice"
                    | "parallel_tool_calls"
                    | "temperature"
                    | "top_p"
                    | "top_k"
                    | "min_p"
                    | "top_a"
                    | "max_tokens"
                    | "max_completion_tokens"
                    | "stop"
                    | "stream"
                    | "stream_options"
                    | "frequency_penalty"
                    | "presence_penalty"
                    | "repetition_penalty"
                    | "seed"
                    | "response_format"
                    | "logit_bias"
                    | "logprobs"
                    | "top_logprobs"
                    | "reasoning"
                    | "reasoning_effort"
                    | "user"
            ),
            Api::Responses => matches!(
                field,
                "input"
                    | "instructions"
                    | "tools"
                    | "tool_choice"
                    | "parallel_tool_calls"
                    | "max_tool_calls"
                    | "temperature"
                    | "top_p"
                    | "top_logprobs"
                    | "max_output_tokens"
                    | "stream"
                    | "stream_options"
                    | "text"
                    | "reasoning"
                    | "include"
                    | "store"
                    | "previous_response_id"
                    | "truncation"
                    | "user"
                    | "safety_identifier"
                    | "prompt_cache_key"
            ),
            Api::Messages => matches!(
                field,
                "messages"
                    | "system"
                    | "max_tokens"
                    | "metadata"
                    | "stop_sequences"
                    | "stream"
                    | "temperature"
                    | "top_p"
                    | "top_k"
                    | "tools"
                    | "tool_choice"
                    | "thinking"
                    | "output_config"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(rules: &[(&str, &str)]) -> Rules {
        let rules: Vec<Rule> = rules
            .iter()
            .map(|(api, pattern)| Rule {
                api: (*api).into(),
                pattern: (*pattern).into(),
            })
            .collect();
        Rules::compile(&rules).unwrap()
    }

    #[test]
    fn annotation_keeps_provider_bytes() {
        let rules = rules(&[
            ("anthropic_messages", "(anthropic/)?claude-.*"),
            ("openai_chat", ".*"),
            ("anthropic_messages", ".*"),
        ]);
        let body = br#"{ "object":"list","data":[ {"id":"anthropic/claude-x","z":1}, {"id":"qwen/q"}, {"name":"no id"}, {"id":"x","obelisk_apis":[]}, 7 ],"has_more":false}"#;
        let annotated = String::from_utf8(rules.annotate(body).unwrap()).unwrap();
        assert_eq!(
            annotated,
            r#"{ "object":"list","data":[ {"obelisk_apis":["anthropic_messages","openai_chat"],"id":"anthropic/claude-x","z":1}, {"obelisk_apis":["openai_chat","anthropic_messages"],"id":"qwen/q"}, {"name":"no id"}, {"id":"x","obelisk_apis":[]}, 7 ],"has_more":false}"#
        );
    }

    #[test]
    fn default_copies_the_listed_model() {
        let rules = rules(&[("openai_chat", ".*")]);
        let body = br#"{"data": [ {"id":"a/x","name":"X","obelisk_apis":["anthropic_messages"]} ],"has_more":true}"#;
        let inserted =
            String::from_utf8(insert_default(body, "a/x", Some(&rules)).unwrap()).unwrap();
        assert_eq!(
            inserted,
            r#"{"data": [{"id":"default","name":"X (default)","obelisk_apis":["anthropic_messages"],"obelisk_model":"a/x"}, {"id":"a/x","name":"X","obelisk_apis":["anthropic_messages"]} ],"has_more":true}"#
        );
        let inserted =
            String::from_utf8(insert_default(br#"{"data":[]}"#, "b/y", Some(&rules)).unwrap())
                .unwrap();
        assert_eq!(
            inserted,
            r#"{"data":[{"id":"default","name":"b/y (default)","obelisk_apis":["openai_chat"],"obelisk_model":"b/y","object":"model"}]}"#
        );
        assert!(insert_default(br#"{"data":{}}"#, "b/y", None).is_none());
    }

    #[test]
    fn model_replacement_keeps_other_bytes() {
        let body = br#"{ "stream":true, "model" : "def\u0061ult", "messages":[{"model":"x"}] }"#;
        let replaced = String::from_utf8(with_model(body, "a/\"q\"").unwrap()).unwrap();
        assert_eq!(
            replaced,
            r#"{ "stream":true, "model" : "a/\"q\"", "messages":[{"model":"x"}] }"#
        );
        assert!(with_model(br#"{"model":"a","model":"b"}"#, "c").is_none());
    }

    #[test]
    fn patterns_match_whole_ids() {
        let rules = rules(&[("openai_responses", "gpt-.*"), ("openai_chat", "gpt")]);
        assert_eq!(rules.apis("gpt-5"), ["openai_responses"]);
        assert!(rules.apis("openai/gpt-5").is_empty());
        assert!(rules.annotate(b"[]").is_none());
    }

    #[test]
    fn default_rules_compile() {
        let rules = Rules::compile(&default_rules()).unwrap();
        assert_eq!(
            rules.apis("anthropic/claude-x"),
            ["anthropic_messages", "openai_chat"]
        );
        assert_eq!(rules.apis("gpt-5"), ["openai_responses", "openai_chat"]);
        assert_eq!(rules.apis("qwen/q"), ["openai_chat"]);
    }

    #[test]
    fn no_api_forwards_fields_that_select_other_models() {
        for api in Api::ALL {
            for field in [
                "model",
                "models",
                "fallbacks",
                "route",
                "preset",
                "provider",
                "plugins",
                "unknown_future_selector",
            ] {
                assert!(!api.allows(field), "{field} on {}", api.path());
            }
        }
        assert!(!Api::Responses.allows("background") && !Api::Messages.allows("mcp_servers"));
        assert!(Api::Responses.allows("input") && !Api::Messages.allows("input"));
        assert!(Api::Messages.allows("system") && !Api::Responses.allows("messages"));
    }
}
