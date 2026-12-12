//! Runs step batches against one page over CDP, with Playwright's locators and actionability
//! checks from its injected script.
use super::cdp::{self, Event};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{sync::broadcast, time::Instant};

const INJECTED: &str = include_str!("injected/injectedScriptSource.js");
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const NAVIGATION_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TIMEOUT: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(100);
/// How long an input action may take to start a navigation that the step then waits for.
const NAVIGATION_GRACE: Duration = Duration::from_millis(150);
/// Longest string a step returns; longer values are cut and marked `truncated`.
pub const MAX_VALUE: usize = 256 << 10;
const REDACTED: &str = "[REDACTED]";

#[derive(Deserialize, Debug, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct Locator {
    css: Option<String>,
    role: Option<String>,
    name: Option<String>,
    text: Option<String>,
    label: Option<String>,
    placeholder: Option<String>,
    test_id: Option<String>,
    /// Matches whole strings case-sensitively instead of substrings case-insensitively.
    #[serde(default)]
    exact: bool,
    /// Picks one match; negative counts from the end.
    nth: Option<i32>,
}

/// Playwright's selector for the locator.
fn selector(locator: &Locator) -> Result<String> {
    let text = |value: &str| {
        format!(
            "{}{}",
            serde_json::to_string(value).expect("string"),
            if locator.exact { "s" } else { "i" }
        )
    };
    let attribute = |value: &str, exact: bool| {
        format!(
            "\"{}\"{}",
            value.replace('\\', "\\\\").replace('"', "\\\""),
            if exact { "s" } else { "i" }
        )
    };
    let kinds = [
        locator.css.as_ref().map(|css| format!("css={css}")),
        locator.role.as_ref().map(|role| match &locator.name {
            Some(name) => format!(
                "internal:role={role}[name={}]",
                attribute(name, locator.exact)
            ),
            None => format!("internal:role={role}"),
        }),
        locator
            .text
            .as_ref()
            .map(|value| format!("internal:text={}", text(value))),
        locator
            .label
            .as_ref()
            .map(|value| format!("internal:label={}", text(value))),
        locator.placeholder.as_ref().map(|value| {
            format!(
                "internal:attr=[placeholder={}]",
                attribute(value, locator.exact)
            )
        }),
        locator
            .test_id
            .as_ref()
            .map(|value| format!("internal:testid=[data-testid={}]", attribute(value, true))),
    ];
    let mut kinds = kinds.into_iter().flatten();
    let selector = kinds
        .next()
        .context("Locator needs one of css, role, text, label, placeholder, test_id")?;
    ensure!(kinds.next().is_none(), "Locator takes only one kind");
    ensure!(
        locator.name.is_none() || locator.role.is_some(),
        "Locator name needs a role"
    );
    if let Some(role) = &locator.role {
        ensure!(
            !role.is_empty() && role.bytes().all(|c| c.is_ascii_alphabetic()),
            "Invalid role"
        );
    }
    Ok(match locator.nth {
        Some(nth) => format!("{selector} >> nth={nth}"),
        None => selector,
    })
}

#[derive(Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Attached,
    Detached,
    #[default]
    Visible,
    Hidden,
}

#[derive(Deserialize, Debug, Clone, Copy, Default)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    #[default]
    Html,
    Markdown,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    Goto {
        url: String,
        timeout_ms: Option<u64>,
    },
    Click {
        locator: Locator,
        timeout_ms: Option<u64>,
    },
    Fill {
        locator: Locator,
        value: String,
        #[serde(default)]
        sensitive: bool,
        timeout_ms: Option<u64>,
    },
    Press {
        locator: Option<Locator>,
        key: String,
        timeout_ms: Option<u64>,
    },
    Select {
        locator: Locator,
        values: Vec<String>,
        timeout_ms: Option<u64>,
    },
    Check {
        locator: Locator,
        #[serde(default = "yes")]
        checked: bool,
        timeout_ms: Option<u64>,
    },
    WaitFor {
        locator: Option<Locator>,
        #[serde(default)]
        state: State,
        url: Option<String>,
        timeout_ms: Option<u64>,
    },
    Text {
        locator: Locator,
        timeout_ms: Option<u64>,
    },
    Attribute {
        locator: Locator,
        name: String,
        timeout_ms: Option<u64>,
    },
    Count {
        locator: Locator,
    },
    Content {
        #[serde(default)]
        format: Format,
    },
    Evaluate {
        expression: String,
    },
}

fn yes() -> bool {
    true
}

impl Step {
    pub fn op(&self) -> &'static str {
        match self {
            Self::Goto { .. } => "goto",
            Self::Click { .. } => "click",
            Self::Fill { .. } => "fill",
            Self::Press { .. } => "press",
            Self::Select { .. } => "select",
            Self::Check { .. } => "check",
            Self::WaitFor { .. } => "wait_for",
            Self::Text { .. } => "text",
            Self::Attribute { .. } => "attribute",
            Self::Count { .. } => "count",
            Self::Content { .. } => "content",
            Self::Evaluate { .. } => "evaluate",
        }
    }

    /// The value to scrub from every later result of the session.
    pub fn secret(&self) -> Option<&str> {
        match self {
            Self::Fill {
                value,
                sensitive: true,
                ..
            } if !value.is_empty() => Some(value),
            _ => None,
        }
    }

    fn timeout(&self) -> Duration {
        let (timeout_ms, default) = match self {
            Self::Goto { timeout_ms, .. } => (*timeout_ms, NAVIGATION_TIMEOUT),
            Self::Click { timeout_ms, .. }
            | Self::Fill { timeout_ms, .. }
            | Self::Press { timeout_ms, .. }
            | Self::Select { timeout_ms, .. }
            | Self::Check { timeout_ms, .. }
            | Self::WaitFor { timeout_ms, .. }
            | Self::Text { timeout_ms, .. }
            | Self::Attribute { timeout_ms, .. } => (*timeout_ms, DEFAULT_TIMEOUT),
            Self::Count { .. } | Self::Content { .. } | Self::Evaluate { .. } => {
                (None, DEFAULT_TIMEOUT)
            }
        };
        timeout_ms
            .map_or(default, Duration::from_millis)
            .min(MAX_TIMEOUT)
    }
}

/// Checks a batch before running any of it.
pub fn validate(steps: &[Step]) -> Result<()> {
    for (index, step) in steps.iter().enumerate() {
        let locator = match step {
            Step::Goto { url, .. } => {
                ensure!(
                    url.starts_with("http://") || url.starts_with("https://"),
                    "Step {index}: goto needs an http(s) URL"
                );
                None
            }
            Step::WaitFor { locator, url, .. } => {
                ensure!(
                    locator.is_some() != url.is_some(),
                    "Step {index}: wait_for takes a locator or a url"
                );
                locator.as_ref()
            }
            Step::Press { locator, key, .. } => {
                Key::parse(key).with_context(|| format!("Step {index}"))?;
                locator.as_ref()
            }
            Step::Click { locator, .. }
            | Step::Fill { locator, .. }
            | Step::Select { locator, .. }
            | Step::Check { locator, .. }
            | Step::Text { locator, .. }
            | Step::Attribute { locator, .. }
            | Step::Count { locator } => Some(locator),
            Step::Content { .. } | Step::Evaluate { .. } => None,
        };
        if let Some(locator) = locator {
            selector(locator).with_context(|| format!("Step {index}"))?;
        }
    }
    Ok(())
}

#[derive(Serialize, Debug, Default)]
pub struct StepResult {
    pub op: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One key press: `Enter`, `a`, or with modifiers such as `Control+a`.
struct Key {
    key: String,
    code: String,
    key_code: u32,
    text: Option<String>,
    modifiers: u32,
}

impl Key {
    fn parse(value: &str) -> Result<Self> {
        let mut parts: Vec<&str> = value.split('+').collect();
        // `+` itself, alone or after modifiers.
        if value.ends_with("++") || value == "+" {
            parts.pop();
            parts.pop();
            parts.push("+");
        }
        let key = parts
            .pop()
            .filter(|key| !key.is_empty())
            .context("Empty key")?;
        let mut modifiers = 0;
        for modifier in parts {
            modifiers |= match modifier {
                "Alt" => 1,
                "Control" => 2,
                "Meta" => 4,
                "Shift" => 8,
                _ => bail!("Unknown modifier {modifier:?}"),
            };
        }
        let named = [
            ("Enter", 13, Some("\r")),
            ("Tab", 9, None),
            ("Escape", 27, None),
            ("Backspace", 8, None),
            ("Delete", 46, None),
            ("Space", 32, Some(" ")),
            ("ArrowUp", 38, None),
            ("ArrowDown", 40, None),
            ("ArrowLeft", 37, None),
            ("ArrowRight", 39, None),
            ("Home", 36, None),
            ("End", 35, None),
            ("PageUp", 33, None),
            ("PageDown", 34, None),
        ];
        let text_allowed = modifiers & !8 == 0;
        if let Some((name, key_code, text)) = named.iter().find(|(name, ..)| *name == key) {
            return Ok(Self {
                key: if *name == "Space" { " " } else { name }.to_owned(),
                code: (*name).to_owned(),
                key_code: *key_code,
                text: text.filter(|_| text_allowed).map(str::to_owned),
                modifiers,
            });
        }
        let mut chars = key.chars();
        let (Some(char), None) = (chars.next(), chars.next()) else {
            bail!("Unknown key {key:?}");
        };
        ensure!(!char.is_control(), "Unknown key {key:?}");
        let upper = char.to_ascii_uppercase();
        let code = if upper.is_ascii_alphabetic() {
            format!("Key{upper}")
        } else if char.is_ascii_digit() {
            format!("Digit{char}")
        } else {
            String::new()
        };
        Ok(Self {
            key: key.to_owned(),
            code,
            key_code: if upper.is_ascii_alphanumeric() {
                upper as u32
            } else {
                0
            },
            text: text_allowed.then(|| key.to_owned()),
            modifiers,
        })
    }
}

/// Matches a URL against a glob: `**` spans anything, `*` anything but `/`.
fn glob(pattern: &str, url: &str) -> bool {
    fn matches(pattern: &[u8], value: &[u8]) -> bool {
        match pattern {
            [] => value.is_empty(),
            [b'*', b'*', rest @ ..] => (0..=value.len()).any(|skip| matches(rest, &value[skip..])),
            [b'*', rest @ ..] => {
                let span = value.iter().position(|&c| c == b'/').unwrap_or(value.len());
                (0..=span).any(|skip| matches(rest, &value[skip..]))
            }
            [c, rest @ ..] => value.first() == Some(c) && matches(rest, &value[1..]),
        }
    }
    matches(pattern.as_bytes(), url.as_bytes())
}

/// The forms a filled secret can take in page text, URLs and markup: as typed, percent-encoded
/// (URLs, form bodies) and HTML- or JSON-escaped. Longest first, so a form containing another is
/// replaced whole.
pub fn secret_forms(secret: &str) -> Vec<String> {
    /// Percent-encodes all but alphanumerics and `kept`.
    fn percent(secret: &str, kept: &[u8], space: &str, upper: bool) -> String {
        let mut out = String::new();
        for byte in secret.bytes() {
            if byte.is_ascii_alphanumeric() || kept.contains(&byte) {
                out.push(byte as char);
            } else if byte == b' ' {
                out.push_str(space);
            } else if upper {
                out.push_str(&format!("%{byte:02X}"));
            } else {
                out.push_str(&format!("%{byte:02x}"));
            }
        }
        out
    }
    // Form bodies, encodeURIComponent and RFC 3986 unreserved.
    const FORM: &[u8] = b"*-._";
    const COMPONENT: &[u8] = b"-_.!~*'()";
    const UNRESERVED: &[u8] = b"-_.~";
    let html = |apostrophe: &str| {
        secret
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', apostrophe)
    };
    let json = serde_json::to_string(secret).expect("string");
    let mut forms = vec![
        secret.to_owned(),
        percent(secret, FORM, "+", true),
        percent(secret, COMPONENT, "%20", true),
        percent(secret, UNRESERVED, "%20", true),
        percent(secret, UNRESERVED, "%20", false),
        html("&#39;"),
        html("&#x27;"),
        html("&apos;"),
        json[1..json.len() - 1].to_owned(),
    ];
    forms.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    forms.dedup();
    forms
}

/// Cuts strings over [`MAX_VALUE`] bytes and replaces session secrets, given as
/// [`secret_forms`].
pub fn scrub(value: &mut Value, secrets: &[String]) -> bool {
    match value {
        Value::String(string) => {
            for secret in secrets {
                if string.contains(secret.as_str()) {
                    *string = string.replace(secret.as_str(), REDACTED);
                }
            }
            if string.len() > MAX_VALUE {
                let mut end = MAX_VALUE;
                while !string.is_char_boundary(end) {
                    end -= 1;
                }
                string.truncate(end);
                return true;
            }
            false
        }
        Value::Array(values) => values
            .iter_mut()
            .fold(false, |cut, value| scrub(value, secrets) | cut),
        Value::Object(map) => map
            .values_mut()
            .fold(false, |cut, value| scrub(value, secrets) | cut),
        _ => false,
    }
}

pub fn scrub_str(value: &str, secrets: &[String]) -> String {
    let mut value = Value::String(value.to_owned());
    scrub(&mut value, secrets);
    match value {
        Value::String(value) => value,
        _ => unreachable!(),
    }
}

/// A retriable miss: the locator may still resolve before the deadline.
#[derive(Debug)]
struct Retry(String);

impl std::fmt::Display for Retry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Retry {}

fn retry(message: impl Into<String>) -> anyhow::Error {
    Retry(message.into()).into()
}

/// Retries the `async` block until it succeeds, fails for good or the deadline passes.
macro_rules! poll {
    ($page:expr, $deadline:expr, $attempt:expr) => {
        loop {
            let result = $attempt.await;
            match result {
                Ok(value) => break Ok(value),
                Err(error) => {
                    if let Err(error) = $page.again(error, $deadline).await {
                        break Err(error);
                    }
                }
            }
        }
    };
}

/// The session's only page.
pub struct Page {
    client: cdp::Client,
    session: String,
    frame: String,
    events: broadcast::Receiver<Event>,
    /// Injected script instance in the isolated world of the current document.
    injected: Option<String>,
}

impl Page {
    /// Opens the page with request interception enforcing `rules` before anything loads.
    pub async fn open(
        client: cdp::Client,
        rules: std::sync::Arc<super::intercept::Rules>,
        log: std::sync::Arc<super::log::Log>,
    ) -> Result<Self> {
        let events = client.events();
        let paused = client
            .paused()
            .context("Requests are intercepted already")?;
        tokio::spawn(super::intercept::run(paused, client.sender(), rules, log));
        let context = client
            .call(None, "Target.createBrowserContext", json!({}))
            .await?;
        let target = client
            .call(
                None,
                "Target.createTarget",
                json!({"url": "about:blank", "browserContextId": context["browserContextId"]}),
            )
            .await?;
        let frame = target["targetId"]
            .as_str()
            .context("Missing targetId")?
            .to_owned();
        let attached = client
            .call(
                None,
                "Target.attachToTarget",
                json!({"targetId": frame, "flatten": true}),
            )
            .await?;
        let session = attached["sessionId"]
            .as_str()
            .context("Missing sessionId")?
            .to_owned();
        client
            .call(
                Some(&session),
                "Fetch.enable",
                json!({"patterns": [{"urlPattern": "*"}]}),
            )
            .await?;
        for method in ["Page.enable", "Runtime.enable", "DOM.enable"] {
            client.call(Some(&session), method, json!({})).await?;
        }
        client
            .call(
                Some(&session),
                "Page.setLifecycleEventsEnabled",
                json!({"enabled": true}),
            )
            .await?;
        Ok(Self {
            client,
            session,
            frame,
            events,
            injected: None,
        })
    }

    pub fn closed(&self) -> bool {
        self.client.closed()
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.client.call(Some(&self.session), method, params).await
    }

    /// Calls a function on a remote object and returns its JSON value or an object handle.
    async fn call_on(
        &self,
        object: &str,
        function: &str,
        args: Vec<Value>,
        by_value: bool,
    ) -> Result<Value> {
        let result = self
            .call(
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object,
                    "functionDeclaration": function,
                    "arguments": args,
                    "returnByValue": by_value,
                    "awaitPromise": true,
                }),
            )
            .await?;
        evaluated(result, by_value)
    }

    /// Drops the injected script when the document changed since it was installed.
    fn track_navigation(&mut self) -> bool {
        let mut navigated = false;
        loop {
            match self.events.try_recv() {
                Ok(event) => {
                    if matches!(
                        event.method.as_str(),
                        "Runtime.executionContextsCleared" | "Page.frameStartedNavigating"
                    ) {
                        self.injected = None;
                        navigated = true;
                    }
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    self.injected = None;
                }
                Err(_) => return navigated,
            }
        }
    }

    async fn injected(&mut self) -> Result<String> {
        self.track_navigation();
        if let Some(injected) = &self.injected {
            return Ok(injected.clone());
        }
        let world = self
            .call(
                "Page.createIsolatedWorld",
                json!({"frameId": self.frame, "worldName": "obelisk", "grantUniveralAccess": true}),
            )
            .await?;
        let expression = format!(
            "(() => {{ const module = {{}}; {INJECTED}; return new (module.exports.InjectedScript())(globalThis, {{isUnderTest: false, sdkLanguage: \"javascript\", frameSeq: 0, testIdAttributeName: \"data-testid\", stableRafCount: 1, browserName: \"chromium\", shouldPrependErrorPrefix: true, isUtilityWorld: true, customEngines: []}}); }})()"
        );
        let result = self
            .call(
                "Runtime.evaluate",
                json!({"expression": expression, "contextId": world["executionContextId"]}),
            )
            .await?;
        let object = evaluated(result, false)?;
        let object = object
            .as_str()
            .context("Injected script failed")?
            .to_owned();
        self.injected = Some(object.clone());
        Ok(object)
    }

    /// Resolves the locator to its single element now, or a retriable miss.
    async fn element(&mut self, selector: &str) -> Result<(String, String)> {
        let injected = self.injected().await?;
        let count = self
            .call_on(
                &injected,
                "function(selector) { return this.querySelectorAll(this.parseSelector(selector), document).length; }",
                vec![json!({"value": selector})],
                true,
            )
            .await?;
        match count.as_u64() {
            Some(1) => {}
            Some(0) => return Err(retry("No element matches the locator")),
            Some(count) => {
                bail!("Locator matches {count} elements; narrow it or pick one with nth")
            }
            None => bail!("Unexpected match count"),
        }
        let element = self
            .call_on(
                &injected,
                "function(selector) { return this.querySelectorAll(this.parseSelector(selector), document)[0]; }",
                vec![json!({"value": selector})],
                false,
            )
            .await?;
        let element = element.as_str().context("Element vanished")?.to_owned();
        Ok((injected, element))
    }

    /// After a failed attempt: waits to try again, or returns the error when it is final or the
    /// deadline passed.
    async fn again(&mut self, error: anyhow::Error, deadline: Instant) -> Result<()> {
        // A navigation destroys the objects in use; try again in the new document.
        let stale = format!("{error:#}").contains("Cannot find context");
        if !stale && error.downcast_ref::<Retry>().is_none() {
            return Err(error);
        }
        if stale {
            self.injected = None;
        }
        if Instant::now() + POLL > deadline {
            return Err(error.context("Timed out"));
        }
        tokio::time::sleep(POLL).await;
        Ok(())
    }

    /// The element once it is in `states`, such as visible and enabled.
    async fn actionable(
        &mut self,
        locator: &Locator,
        states: &[&str],
        deadline: Instant,
    ) -> Result<(String, String)> {
        let selector = selector(locator)?;
        poll!(self, deadline, async {
            self.actionable_now(&selector, states).await
        })
    }

    async fn checked(&mut self, locator: &Locator, deadline: Instant) -> Result<bool> {
        let (injected, element) = self
            .actionable(locator, &["visible", "enabled"], deadline)
            .await?;
        let result = self
            .act(
                &injected,
                "function(element) { return this.elementState(element, 'checked'); }",
                vec![json!({"objectId": element})],
            )
            .await?;
        result["received"]
            .as_str()
            .map(|received| received == "checked")
            .context("Element is not a checkbox or radio button")
    }

    /// Calls an injected method that answers `done`, a value, or `error:...`.
    async fn act(&self, injected: &str, function: &str, args: Vec<Value>) -> Result<Value> {
        let result = self.call_on(injected, function, args, true).await?;
        match result.as_str() {
            Some("error:notconnected") => Err(retry("Element is not attached")),
            Some(error) if error.starts_with("error:") => bail!("{error}"),
            _ => Ok(result),
        }
    }

    async fn click(&mut self, locator: &Locator, deadline: Instant) -> Result<()> {
        let selector = selector(locator)?;
        let (x, y) = poll!(self, deadline, async {
            let (injected, element) = self
                .actionable_now(&selector, &["visible", "enabled"])
                .await?;
            self.call("DOM.scrollIntoViewIfNeeded", json!({"objectId": element}))
                .await?;
            let quads = self
                .call("DOM.getContentQuads", json!({"objectId": element}))
                .await?;
            let quad: Vec<f64> = quads["quads"][0]
                .as_array()
                .filter(|quad| quad.len() == 8)
                .ok_or_else(|| retry("Element has no box"))?
                .iter()
                .filter_map(Value::as_f64)
                .collect();
            let x = (quad[0] + quad[2] + quad[4] + quad[6]) / 4.0;
            let y = (quad[1] + quad[3] + quad[5] + quad[7]) / 4.0;
            let hit = self
                .call_on(
                    &injected,
                    "function(point, element) { return this.expectHitTarget(point, element); }",
                    vec![
                        json!({"value": {"x": x, "y": y}}),
                        json!({"objectId": element}),
                    ],
                    true,
                )
                .await?;
            if hit != "done" {
                return Err(retry(format!(
                    "Another element would receive the click: {}",
                    hit.get("hitTargetDescription").unwrap_or(&hit)
                )));
            }
            Ok((x, y))
        })?;
        for kind in ["mouseMoved", "mousePressed", "mouseReleased"] {
            self.call(
                "Input.dispatchMouseEvent",
                json!({
                    "type": kind,
                    "x": x,
                    "y": y,
                    "button": if kind == "mouseMoved" { "none" } else { "left" },
                    "clickCount": 1,
                }),
            )
            .await?;
        }
        Ok(())
    }

    /// Like [`Self::actionable`] for one attempt inside a poll.
    async fn actionable_now(
        &mut self,
        selector: &str,
        states: &[&str],
    ) -> Result<(String, String)> {
        let (injected, element) = self.element(selector).await?;
        for state in states {
            let result = self
                .call_on(
                    &injected,
                    "function(element, state) { return this.elementState(element, state, true); }",
                    vec![json!({"objectId": element}), json!({"value": state})],
                    true,
                )
                .await?;
            if result["matches"] != true {
                return Err(retry(format!(
                    "Element is not {state}: {}",
                    result["received"]
                )));
            }
        }
        Ok((injected, element))
    }

    async fn press(&mut self, key: &Key) -> Result<()> {
        let mut down = json!({
            "type": if key.text.is_some() { "keyDown" } else { "rawKeyDown" },
            "key": key.key,
            "code": key.code,
            "windowsVirtualKeyCode": key.key_code,
            "modifiers": key.modifiers,
        });
        if let Some(text) = &key.text {
            down["text"] = text.as_str().into();
            down["unmodifiedText"] = text.as_str().into();
        }
        self.call("Input.dispatchKeyEvent", down).await?;
        self.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": key.key,
                "code": key.code,
                "windowsVirtualKeyCode": key.key_code,
                "modifiers": key.modifiers,
            }),
        )
        .await?;
        Ok(())
    }

    /// Waits for the main frame's load event, failing on a navigation error.
    async fn wait_for_load(&mut self, loader: Option<&str>, deadline: Instant) -> Result<()> {
        loop {
            let event = match tokio::time::timeout_at(deadline, self.events.recv()).await {
                Err(_) => bail!("Timed out waiting for the page to load"),
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    self.injected = None;
                    continue;
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => bail!("Browser connection closed"),
                Ok(Ok(event)) => event,
            };
            match event.method.as_str() {
                "Runtime.executionContextsCleared" | "Page.frameStartedNavigating" => {
                    self.injected = None;
                }
                "Page.lifecycleEvent"
                    if event.params["name"] == "load"
                        && event.params["frameId"] == self.frame.as_str()
                        && loader.is_none_or(|loader| event.params["loaderId"] == loader) =>
                {
                    return Ok(());
                }
                _ => {}
            }
        }
    }

    /// After an input action: waits for the load of a navigation it started.
    async fn settle(&mut self, deadline: Instant) -> Result<()> {
        let grace = Instant::now() + NAVIGATION_GRACE;
        loop {
            let event = match tokio::time::timeout_at(grace.min(deadline), self.events.recv()).await
            {
                Err(_) => return Ok(()),
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {
                    self.injected = None;
                    continue;
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => bail!("Browser connection closed"),
                Ok(Ok(event)) => event,
            };
            if matches!(
                event.method.as_str(),
                "Page.frameStartedNavigating" | "Page.frameStartedLoading"
            ) && event.params["frameId"] == self.frame.as_str()
            {
                self.injected = None;
                let loader = event.params["loaderId"].as_str().map(str::to_owned);
                return self.wait_for_load(loader.as_deref(), deadline).await;
            }
        }
    }

    async fn evaluate(&self, expression: &str) -> Result<Value> {
        let result = self
            .call(
                "Runtime.evaluate",
                json!({"expression": expression, "returnByValue": true, "awaitPromise": true}),
            )
            .await?;
        evaluated(result, true)
    }

    pub async fn url_and_title(&self) -> Result<(String, String)> {
        let value = self.evaluate("[location.href, document.title]").await?;
        Ok((
            value[0].as_str().unwrap_or_default().to_owned(),
            value[1].as_str().unwrap_or_default().to_owned(),
        ))
    }

    pub async fn run(&mut self, step: &Step) -> Result<Option<Value>> {
        let deadline = Instant::now() + step.timeout();
        // Events before the step belong to earlier ones.
        self.track_navigation();
        match step {
            Step::Goto { url, .. } => {
                let result = self
                    .call("Page.navigate", json!({"url": url, "frameId": self.frame}))
                    .await?;
                if let Some(error) = result["errorText"].as_str().filter(|e| !e.is_empty()) {
                    bail!("Navigation failed: {error}");
                }
                // A URL that differs only by its fragment stays in the document: no loader, no load.
                let Some(loader) = result["loaderId"].as_str() else {
                    return Ok(None);
                };
                self.injected = None;
                self.wait_for_load(Some(loader), deadline).await?;
                Ok(None)
            }
            Step::Click { locator, .. } => {
                self.click(locator, deadline).await?;
                self.settle(deadline).await?;
                Ok(None)
            }
            Step::Fill { locator, value, .. } => {
                let (injected, element) = self
                    .actionable(locator, &["visible", "enabled", "editable"], deadline)
                    .await?;
                let result = self
                    .act(
                        &injected,
                        "function(element, value) { return this.fill(element, value); }",
                        vec![json!({"objectId": element}), json!({"value": value})],
                    )
                    .await?;
                if result == "needsinput" {
                    if value.is_empty() {
                        self.press(&Key::parse("Delete")?).await?;
                    } else {
                        self.call("Input.insertText", json!({"text": value}))
                            .await?;
                    }
                }
                Ok(None)
            }
            Step::Press { locator, key, .. } => {
                let key = Key::parse(key)?;
                if let Some(locator) = locator {
                    let (injected, element) = self.actionable(locator, &[], deadline).await?;
                    self.act(
                        &injected,
                        "function(element) { return this.focusNode(element, true); }",
                        vec![json!({"objectId": element})],
                    )
                    .await?;
                }
                self.press(&key).await?;
                self.settle(deadline).await?;
                Ok(None)
            }
            Step::Select {
                locator, values, ..
            } => {
                let (injected, element) = self
                    .actionable(locator, &["visible", "enabled"], deadline)
                    .await?;
                let options: Vec<Value> = values
                    .iter()
                    .map(|value| json!({"valueOrLabel": value}))
                    .collect();
                let selected = self
                    .act(
                        &injected,
                        "function(element, options) { return this.selectOptions(element, options); }",
                        vec![json!({"objectId": element}), json!({"value": options})],
                    )
                    .await?;
                Ok(Some(selected))
            }
            Step::Check {
                locator, checked, ..
            } => {
                if self.checked(locator, deadline).await? != *checked {
                    self.click(locator, deadline).await?;
                    ensure!(
                        self.checked(locator, deadline).await? == *checked,
                        "Clicking did not change the checked state"
                    );
                }
                Ok(None)
            }
            Step::WaitFor {
                locator,
                state,
                url,
                ..
            } => {
                if let Some(pattern) = url {
                    let pattern = pattern.clone();
                    return poll!(self, deadline, async {
                        let (url, _) = self.url_and_title().await?;
                        if glob(&pattern, &url) {
                            Ok(None)
                        } else {
                            Err(retry(format!("URL is {url}")))
                        }
                    });
                }
                let selector = selector(locator.as_ref().context("Missing locator")?)?;
                let state = *state;
                poll!(self, deadline, async {
                    let injected = self.injected().await?;
                    let result = self
                        .call_on(
                            &injected,
                            "function(selector, state) {
                                const elements = this.querySelectorAll(this.parseSelector(selector), document);
                                if (elements.length > 1) return 'many:' + elements.length;
                                if (state === 'attached' || state === 'detached')
                                    return (elements.length === 1) === (state === 'attached');
                                if (elements.length === 0) return state === 'hidden';
                                return this.elementState(elements[0], state, true).matches;
                            }",
                            vec![json!({"value": selector}), json!({"value": format!("{state:?}").to_lowercase()})],
                            true,
                        )
                        .await?;
                    if let Some(many) = result.as_str() {
                        bail!(
                            "Locator matches {} elements; narrow it or pick one with nth",
                            &many[5..]
                        );
                    }
                    if result == true {
                        Ok(None)
                    } else {
                        Err(retry(format!("Element is not {state:?}").to_lowercase()))
                    }
                })
            }
            Step::Text { locator, .. } => {
                let (_, element) = self.actionable(locator, &[], deadline).await?;
                let text = self
                    .call_on(
                        &element,
                        "function() { return this.innerText ?? this.textContent; }",
                        vec![],
                        true,
                    )
                    .await?;
                Ok(Some(text))
            }
            Step::Attribute { locator, name, .. } => {
                let (_, element) = self.actionable(locator, &[], deadline).await?;
                let value = self
                    .call_on(
                        &element,
                        "function(name) { return this.getAttribute(name); }",
                        vec![json!({"value": name})],
                        true,
                    )
                    .await?;
                Ok(Some(value))
            }
            Step::Count { locator } => {
                let selector = selector(locator)?;
                let count = poll!(self, deadline, async {
                    let injected = self.injected().await?;
                    self.call_on(
                            &injected,
                            "function(selector) { return this.querySelectorAll(this.parseSelector(selector), document).length; }",
                            vec![json!({"value": selector})],
                            true,
                        )
                        .await
                })?;
                Ok(Some(count))
            }
            Step::Content { format } => match format {
                Format::Html => Ok(Some(
                    self.evaluate("document.documentElement.outerHTML").await?,
                )),
                Format::Markdown => {
                    let result = self.call("LP.getMarkdown", json!({})).await?;
                    Ok(Some(result["markdown"].clone()))
                }
            },
            Step::Evaluate { expression } => Ok(Some(self.evaluate(expression).await?)),
        }
    }
}

/// The value or object id of a `Runtime.evaluate` or `callFunctionOn` result.
fn evaluated(mut result: Value, by_value: bool) -> Result<Value> {
    if let Some(details) = result.get("exceptionDetails") {
        let message = details["exception"]["description"]
            .as_str()
            .or_else(|| details["text"].as_str())
            .unwrap_or("JavaScript exception");
        // Playwright's errors start with the stack's first line; the rest is noise.
        return Err(anyhow!(
            "{}",
            message.lines().next().unwrap_or(message).to_owned()
        ));
    }
    let remote = result["result"].take();
    if by_value {
        Ok(remote.get("value").cloned().unwrap_or(Value::Null))
    } else {
        Ok(remote.get("objectId").cloned().unwrap_or(Value::Null))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locator(value: Value) -> Locator {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn locators_map_to_playwright_selectors() {
        for (value, expected) in [
            (json!({"css": "table.invoices"}), "css=table.invoices"),
            (
                json!({"role": "button", "name": "Sign \"in\""}),
                r#"internal:role=button[name="Sign \"in\""i]"#,
            ),
            (
                json!({"role": "button", "name": "Sign in", "exact": true}),
                r#"internal:role=button[name="Sign in"s]"#,
            ),
            (json!({"label": "Email"}), r#"internal:label="Email"i"#),
            (json!({"text": "Welcome"}), r#"internal:text="Welcome"i"#),
            (
                json!({"placeholder": "you@example.com"}),
                r#"internal:attr=[placeholder="you@example.com"i]"#,
            ),
            (
                json!({"test_id": "go", "nth": -1}),
                r#"internal:testid=[data-testid="go"s] >> nth=-1"#,
            ),
        ] {
            assert_eq!(selector(&locator(value)).unwrap(), expected);
        }
        for invalid in [
            json!({}),
            json!({"css": "a", "label": "b"}),
            json!({"label": "b", "name": "c"}),
            json!({"role": "button]"}),
        ] {
            assert!(selector(&locator(invalid.clone())).is_err(), "{invalid}");
        }
        assert!(serde_json::from_value::<Locator>(json!({"xpath": "//a"})).is_err());
    }

    #[test]
    fn steps_parse_and_validate() {
        let steps: Vec<Step> = serde_json::from_value(json!([
            {"op": "goto", "url": "https://app.example.com/login"},
            {"op": "fill", "locator": {"label": "Password"}, "value": "hunter2", "sensitive": true},
            {"op": "press", "key": "Control+a"},
            {"op": "wait_for", "url": "**/dashboard"},
            {"op": "check", "locator": {"role": "checkbox"}},
            {"op": "content", "format": "markdown"},
        ]))
        .unwrap();
        validate(&steps).unwrap();
        assert_eq!(steps[1].secret(), Some("hunter2"));
        assert!(matches!(steps[4], Step::Check { checked: true, .. }));
        assert!(
            serde_json::from_value::<Step>(json!({"op": "goto", "url": "x", "extra": 1})).is_err()
        );
        for invalid in [
            json!([{"op": "goto", "url": "file:///etc/passwd"}]),
            json!([{"op": "wait_for"}]),
            json!([{"op": "press", "key": "Hyper+a"}]),
        ] {
            let steps: Vec<Step> = serde_json::from_value(invalid.clone()).unwrap();
            assert!(validate(&steps).is_err(), "{invalid}");
        }
    }

    #[test]
    fn keys_parse() {
        let key = Key::parse("Enter").unwrap();
        assert_eq!((key.key_code, key.text.as_deref()), (13, Some("\r")));
        let key = Key::parse("Control+a").unwrap();
        assert_eq!(
            (key.code.as_str(), key.modifiers, key.text),
            ("KeyA", 2, None)
        );
        let key = Key::parse("Shift++").unwrap();
        assert_eq!((key.key.as_str(), key.modifiers), ("+", 8));
        assert!(Key::parse("Bogus").is_err());
    }

    #[test]
    fn url_globs() {
        assert!(glob("**/dashboard", "https://app.example.com/dashboard"));
        assert!(glob(
            "https://*.example.com/**",
            "https://app.example.com/a/b"
        ));
        assert!(!glob(
            "https://*.example.com/x",
            "https://app.example.com/a/x"
        ));
        assert!(!glob("**/dashboard", "https://app.example.com/dashboard/x"));
    }

    #[test]
    fn results_are_scrubbed_and_capped() {
        let secrets = vec!["hunter2".to_owned()];
        let mut value = json!({"a": ["pw=hunter2"], "b": "x".repeat(MAX_VALUE + 10)});
        assert!(scrub(&mut value, &secrets));
        assert_eq!(value["a"][0], "pw=[REDACTED]");
        assert_eq!(value["b"].as_str().unwrap().len(), MAX_VALUE);
    }

    #[test]
    fn encoded_secrets_are_scrubbed() {
        let secrets = secret_forms("a b&c\"d'é");
        for (shown, scrubbed) in [
            ("?pw=a+b%26c%22d%27%C3%A9&x=1", "?pw=[REDACTED]&x=1"),
            ("/a%20b%26c%22d'%C3%A9/", "/[REDACTED]/"),
            ("/a%20b%26c%22d%27%c3%a9/", "/[REDACTED]/"),
            (
                "<input value=\"a b&amp;c&quot;d&#39;é\">",
                "<input value=\"[REDACTED]\">",
            ),
            ("{\"pw\":\"a b&c\\\"d'é\"}", "{\"pw\":\"[REDACTED]\"}"),
            ("a b&c\"d'é", "[REDACTED]"),
        ] {
            assert_eq!(scrub_str(shown, &secrets), scrubbed, "{shown}");
        }
        assert_eq!(secret_forms("hunter2"), ["hunter2"]);
    }
}
