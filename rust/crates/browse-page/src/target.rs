//! Turning a snapshot ref or a Playwright-style selector into an element handle in the right frame.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value;

/// Non-fatal target-absence outcomes used by `wait_for`: `Missing` means no element matches right now (keep polling
/// for `visible`/`attached`, satisfied for `hidden`/`detached`); `DetachedFrame` means a captured ref's iframe is gone
/// (satisfied for `hidden`/`detached`, fatal for `visible`/`attached`); `Stale` is a snapshot ref whose element
/// changed or went away (like `Missing` for `wait_for`; page tools can answer it with a fresh snapshot). Every other
/// error propagates.
#[derive(Debug)]
pub(crate) enum TargetGone {
    Missing(String),
    DetachedFrame(String),
    Stale(String),
}

impl std::fmt::Display for TargetGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TargetGone::Missing(message) | TargetGone::DetachedFrame(message) | TargetGone::Stale(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for TargetGone {}

fn missing(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(TargetGone::Missing(message.into()))
}

fn stale(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(TargetGone::Stale(message.into()))
}

/// Whether an error is a snapshot ref that no longer matches the element it was taken from.
pub(crate) fn is_stale_ref(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<TargetGone>(), Some(TargetGone::Stale(_)))
}

/// An element an action couldn't use: several match, it's covered, hidden or disabled past the timeout, or a ref
/// is unknown after a page change. Shows its message as is; it only marks the error as one about the target.
#[derive(Debug)]
pub(crate) struct TargetMiss(String);

impl std::fmt::Display for TargetMiss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TargetMiss {}

pub(crate) fn miss(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(TargetMiss(message.into()))
}

/// Whether an error is about the target of a call (no match, several matches, covered, hidden, stale), which the
/// page's outline helps with.
pub(crate) fn is_target_miss(error: &anyhow::Error) -> bool {
    error.downcast_ref::<TargetGone>().is_some() || error.downcast_ref::<TargetMiss>().is_some()
}

fn detached_frame(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(TargetGone::DetachedFrame(message.into()))
}

use crate::page::{Element, ElementOr, TabPage, v};
use crate::state::PageTab;

/// How long an action waits for a ref that no longer matches its element before failing: long enough for a brief
/// "Saving…" label or a re-mount, far shorter than the action timeout.
const STALE_GRACE: Duration = Duration::from_millis(3_000);
const POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub enum Spec {
    Ref(String),
    Selector(String),
}

impl Spec {
    pub fn from_args(args: &Value) -> Option<Spec> {
        if let Some(r) = args.get("ref").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            return Some(Spec::Ref(r.trim().to_string()));
        }
        args.get("selector").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(|s| Spec::Selector(s.to_string()))
    }

    pub fn label(&self) -> String {
        match self {
            Spec::Ref(r) => r.clone(),
            Spec::Selector(s) => s.clone(),
        }
    }
}

/// The ARIA roles getByRole knows; refs with these roles are checked against their role and name.
pub fn aria_role(role: &str) -> bool {
    matches!(
        role,
        "button" | "checkbox" | "combobox" | "link" | "listbox" | "menuitem" | "menuitemcheckbox" | "menuitemradio" | "option" | "radio" | "searchbox" | "slider" | "spinbutton" | "switch" | "tab" | "textbox" | "treeitem"
    )
}

/// A compact-snapshot ref ("e12", "@e12").
pub fn is_compact_ref(id: &str) -> bool {
    let id = id.strip_prefix('@').unwrap_or(id);
    id.len() > 1 && id.starts_with('e') && id[1..].chars().all(|c| c.is_ascii_digit())
}

/// An aria-snapshot ref ("a5", "f2a5"): the frame sequence and Playwright's own ref ("e5", "f2e5").
pub fn parse_aria_ref(id: &str) -> Option<(u32, String)> {
    let id = id.strip_prefix('@').unwrap_or(id);
    let (seq, rest) = if let Some(rest) = id.strip_prefix('f') {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            return None;
        }
        (digits.parse().ok()?, &rest[digits.len()..])
    } else {
        (0, id)
    };
    let number = rest.strip_prefix('a')?;
    if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let playwright = if seq == 0 { format!("e{number}") } else { format!("f{seq}e{number}") };
    Some((seq, playwright))
}

/// Playwright-style selectors with a few conveniences: `label=`, `placeholder=`, `alt=`, `title=` and `testid=`
/// become Playwright's internal engines (case-insensitive substring unless the value is quoted with a `s` suffix).
pub fn normalize_selector(selector: &str) -> String {
    selector
        .split(" >> ")
        .map(|part| {
            let trimmed = part.trim();
            let quote = |value: &str, exact_default: bool| -> String {
                let value = value.trim();
                if value.starts_with('"') {
                    value.to_string()
                } else {
                    format!("{}{}", serde_json::to_string(value).unwrap(), if exact_default { "s" } else { "i" })
                }
            };
            if let Some(value) = trimmed.strip_prefix("label=") {
                format!("internal:label={}", quote(value, false))
            } else if let Some(value) = trimmed.strip_prefix("placeholder=") {
                format!("internal:attr=[placeholder={}]", quote(value, false))
            } else if let Some(value) = trimmed.strip_prefix("alt=") {
                format!("internal:attr=[alt={}]", quote(value, false))
            } else if let Some(value) = trimmed.strip_prefix("title=") {
                format!("internal:attr=[title={}]", quote(value, false))
            } else if let Some(value) = trimmed.strip_prefix("testid=") {
                format!("internal:testid=[data-testid={}]", quote(value, true))
            } else {
                part.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" >> ")
}

/// Splits a selector at `internal:control=enter-frame` (or the shorthand `>> frame >>`) into per-frame parts.
pub fn frame_parts(selector: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for piece in selector.split(">>") {
        let trimmed = piece.trim();
        if trimmed == "internal:control=enter-frame" || trimmed == "frame" {
            parts.push(current.iter().map(|p| p.trim()).collect::<Vec<_>>().join(" >> "));
            current.clear();
        } else {
            current.push(piece);
        }
    }
    parts.push(current.iter().map(|p| p.trim()).collect::<Vec<_>>().join(" >> "));
    parts
}

/// Whether a query failed because of the selector itself (parse errors from the selector engines).
fn is_selector_error(message: &str) -> bool {
    ["not a valid selector", "Unknown engine", "Malformed", "SyntaxError", "Unexpected token", "Unexpected end", "Unsupported", "Invalid selector", "Error while parsing selector", "Expected "]
        .iter()
        .any(|needle| message.contains(needle))
}

pub struct Resolved {
    pub element: Element,
    /// How the element reads in results: `button "Save"`.
    pub label: String,
}

#[derive(Clone, Copy)]
pub struct ResolveOptions {
    pub timeout: Duration,
    /// An action: a ref that stops matching fails after the stale grace instead of waiting the whole timeout.
    pub act: bool,
}

fn selector_error(selector: &str, status: &str) -> Option<anyhow::Error> {
    let rest = status.strip_prefix("multiple:")?;
    let (count, previews) = rest.split_once(':').unwrap_or((rest, ""));
    let shown: Vec<String> = previews.lines().map(|line| format!("  {line}")).collect();
    Some(miss(format!(
        "Selector {selector:?} matches {count} elements; it must match one. Make it more specific (a role and name, an id, or `>> nth=0` for the first):\n{}",
        shown.join("\n")
    )))
}

/// Resolves a ref or selector, waiting for it to appear.
pub async fn resolve(page: &Arc<TabPage>, tab_state: &PageTab, spec: &Spec, options: ResolveOptions) -> Result<Resolved> {
    let element = match spec {
        Spec::Ref(id) => resolve_ref(page, tab_state, id, options).await?,
        Spec::Selector(selector) => resolve_selector(page, tab_state, selector, options).await?,
    };
    let label = page.call_element(&element, "describe", vec![], false).await.ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
    Ok(Resolved { element, label })
}

async fn resolve_ref(page: &Arc<TabPage>, tab_state: &PageTab, id: &str, options: ResolveOptions) -> Result<Element> {
    let normalized = id.strip_prefix('@').unwrap_or(id).to_string();
    if let Some((seq, playwright_ref)) = parse_aria_ref(&normalized) {
        return resolve_aria_ref(page, tab_state, &normalized, seq, &playwright_ref, options).await;
    }
    if !is_compact_ref(&normalized) {
        bail!("Unknown snapshot ref: {id}; refs look like e12 (snapshot) or a12 / f1a3 (aria snapshot). Pass CSS or Playwright selectors as `selector`.");
    }
    let target = {
        let refs = tab_state.refs.lock().unwrap();
        if refs.tab != Some(page.tab()) {
            if let Some(tab) = refs.tab {
                bail!("Snapshot ref {id} belongs to tab {tab}; call snapshot on this tab, or pass tab: {tab}");
            }
            return Err(miss(format!("Unknown snapshot ref: {id}; call snapshot to get current refs")));
        }
        if refs.document != page.frame(&page.main_frame()).map(|f| f.generation) {
            return Err(miss("Snapshot refs are stale after a page change; call snapshot again"));
        }
        refs.selectors.get(&normalized).cloned().ok_or_else(|| miss(format!("Unknown snapshot ref: {id}; call snapshot to get current refs")))?
    };
    let frame = match &target.frame {
        Some((frame, generation)) => {
            let current = page.frame(frame).map(|f| f.generation);
            if current != Some(*generation) {
                return Err(detached_frame(format!("Snapshot ref {id} was captured in an iframe that has navigated or detached; call snapshot again")));
            }
            frame.clone()
        }
        None => page.main_frame(),
    };
    let role = (aria_role(&target.role) || target.clickable).then(|| target.role.clone());
    let name = if role.is_some() { target.name.clone() } else { None };
    let injected = target.selector.contains(" >> ");
    let started = Instant::now();
    let mut first_miss: Option<Instant> = None;
    let mut hidden;
    loop {
        page.ensure_no_dialog().await?;
        let result = page
            .call_element_result(&frame, "refResolve", vec![v(&normalized), v(&role), v(&name), v(&target.selector)], injected)
            .await?;
        match result {
            ElementOr::Element(element) => return Ok(element),
            ElementOr::Status(status) if status.starts_with("multiple:") => {
                let rest = &status["multiple:".len()..];
                let (count, previews) = rest.split_once(':').unwrap_or((rest, ""));
                let shown: Vec<String> = previews.lines().map(|line| format!("  {line}")).collect();
                return Err(miss(format!(
                    "Ref {id} ({} {:?}) now matches {count} elements, so browse can't tell which one it was; call snapshot again for fresh refs, or use a more specific selector:\n{}",
                    target.role,
                    target.name.clone().unwrap_or_default(),
                    shown.join("\n")
                )));
            }
            ElementOr::Status(status) if status == "hidden" => {
                hidden = true;
                first_miss = None;
            }
            ElementOr::Status(_) => {
                hidden = false;
                let first = *first_miss.get_or_insert_with(Instant::now);
                if options.act && first.elapsed() >= STALE_GRACE {
                    let message = page
                        .call_value(&frame, "refStale", vec![v(&normalized), v(&target.role), v(&target.name), v(&target.selector)], injected)
                        .await?;
                    return Err(stale(message.as_str().unwrap_or("the ref is stale; call snapshot again")));
                }
            }
        }
        if started.elapsed() >= options.timeout {
            if hidden {
                return Err(missing(format!("Ref {id} ({} {:?}) is hidden (waited {} ms for it to become visible)", target.role, target.name.clone().unwrap_or_default(), options.timeout.as_millis())));
            }
            let message = page
                .call_value(&frame, "refStale", vec![v(&normalized), v(&target.role), v(&target.name), v(&target.selector)], injected)
                .await?;
            return Err(stale(message.as_str().unwrap_or("the ref is stale; call snapshot again")));
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn resolve_aria_ref(page: &Arc<TabPage>, tab_state: &PageTab, id: &str, seq: u32, playwright_ref: &str, options: ResolveOptions) -> Result<Element> {
    {
        let refs = tab_state.refs.lock().unwrap();
        let aria = refs.aria.as_ref().ok_or_else(|| anyhow!("Unknown aria snapshot ref: {id}; call snapshot with mode \"aria\" first"))?;
        if aria.tab != page.tab() {
            bail!("Aria ref {id} belongs to tab {}; call snapshot on this tab", aria.tab);
        }
        let main_generation = page.frame(&page.main_frame()).map(|f| f.generation).unwrap_or(0);
        if aria.main_generation != main_generation {
            bail!("Aria snapshot refs are stale after a page change; call snapshot again");
        }
        if !aria.ids.contains(id) {
            bail!("Unknown aria snapshot ref: {id}; the last aria snapshot has no such ref. Call snapshot with mode \"aria\" again for current refs");
        }
    }
    let frame = page.frame_by_seq(seq).ok_or_else(|| detached_frame(format!("Aria ref {id} was captured in an iframe that is gone; call snapshot again")))?;
    let deadline = Instant::now() + options.timeout.min(if options.act { STALE_GRACE } else { options.timeout });
    loop {
        page.ensure_no_dialog().await?;
        match page.call_element_result(&frame, "ariaRef", vec![v(playwright_ref)], true).await? {
            ElementOr::Element(element) => return Ok(element),
            ElementOr::Status(_) => {}
        }
        if Instant::now() >= deadline {
            return Err(stale(format!("Aria ref {id} no longer matches an element (the page re-rendered it); call snapshot again")));
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn resolve_selector(page: &Arc<TabPage>, tab_state: &PageTab, selector: &str, options: ResolveOptions) -> Result<Element> {
    let parts = frame_parts(selector);
    let deadline = Instant::now() + options.timeout;
    let mut frame = page.main_frame();
    for (index, part) in parts.iter().enumerate() {
        let last = index == parts.len() - 1;
        let part = normalize_selector(if part.is_empty() { if last { "html" } else { "iframe" } } else { part });
        let element = wait_query(page, &frame, &part, selector, deadline, options.timeout, Some(tab_state), last && options.act).await?;
        if last {
            return Ok(element);
        }
        let remaining = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(200));
        frame = page.content_frame(&element, remaining).await.map_err(|error| {
            let text = error.to_string();
            let message = format!("{part:?} in {selector:?}: {text}");
            if text.contains("not attached yet") || text.contains("document is not available") {
                missing(message)
            } else {
                anyhow!(message)
            }
        })?;
    }
    unreachable!("frame_parts returns at least one part")
}

/// The frame a selector's frame-entering parts lead to, and the selector left for that frame.
pub async fn selector_frame(page: &Arc<TabPage>, selector: &str, timeout: Duration) -> Result<(String, String)> {
    let parts = frame_parts(selector);
    let deadline = Instant::now() + timeout;
    let mut frame = page.main_frame();
    for part in &parts[..parts.len() - 1] {
        let part = normalize_selector(if part.is_empty() { "iframe" } else { part });
        let element = wait_query(page, &frame, &part, selector, deadline, timeout, None, false).await?;
        let remaining = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(200));
        frame = page.content_frame(&element, remaining).await?;
    }
    Ok((frame, parts.last().cloned().unwrap_or_default()))
}

/// Like [`selector_frame`], but looks once without waiting: `None` when an iframe on the way isn't on the page (or its
/// document isn't attached), so reads like `count()` or `isVisible()` can answer "nothing matches" at once.
pub async fn selector_frame_now(page: &Arc<TabPage>, selector: &str) -> Result<Option<(String, String)>> {
    let parts = frame_parts(selector);
    let mut frame = page.main_frame();
    for part in &parts[..parts.len() - 1] {
        let part = normalize_selector(if part.is_empty() { "iframe" } else { part });
        page.ensure_no_dialog().await?;
        let element = match page.call_element_result(&frame, "query", vec![v(&part), v(true)], true).await {
            Ok(ElementOr::Element(element)) => element,
            Ok(ElementOr::Status(status)) => match selector_error(selector, &status) {
                Some(error) => return Err(error),
                None => return Ok(None),
            },
            Err(error) => {
                let message = error.to_string();
                if is_selector_error(&message) {
                    bail!("Invalid selector {selector:?}: {message}");
                }
                if crate::page::is_stale(&error) || message.contains("navigated or re-rendered") || message.contains("navigated away or was removed") {
                    return Ok(None);
                }
                return Err(error);
            }
        };
        frame = match page.content_frame(&element, Duration::from_millis(200)).await {
            Ok(frame) => frame,
            Err(error) => {
                let text = error.to_string();
                if text.contains("not attached yet") || text.contains("document is not available") {
                    return Ok(None);
                }
                return Err(error);
            }
        };
    }
    Ok(Some((frame, parts.last().cloned().unwrap_or_default())))
}

async fn wait_query(
    page: &Arc<TabPage>,
    frame: &str,
    part: &str,
    full: &str,
    deadline: Instant,
    timeout: Duration,
    tab_state: Option<&PageTab>,
    act: bool,
) -> Result<Element> {
    let mut first_clickable_hint: Option<Instant> = None;
    loop {
        page.ensure_no_dialog().await?;
        match page.call_element_result(frame, "query", vec![v(part), v(true)], true).await {
            Ok(ElementOr::Element(element)) => return Ok(element),
            Ok(ElementOr::Status(status)) => {
                if let Some(error) = selector_error(full, &status) {
                    return Err(error);
                }
                if act && let Some(grace) = crate::actions::stuck_grace(page) && let Some(hint) = missing_clickable_hint(page, frame, part, tab_state) {
                    let first = *first_clickable_hint.get_or_insert_with(Instant::now);
                    if first.elapsed() >= grace {
                        return Err(missing(format!("No element matches selector {full:?} (waited {} ms): {hint}", first.elapsed().as_millis())));
                    }
                } else {
                    first_clickable_hint = None;
                }
            }
            Err(error) => {
                first_clickable_hint = None;
                let message = error.to_string();
                if crate::page::is_stale(&error)
                    || message.contains("navigated or re-rendered")
                    || message.contains("navigated away or was removed")
                {
                    // Keep waiting through a navigation or frame swap.
                } else if is_selector_error(&message) {
                    bail!("Invalid selector {full:?}: {message}");
                } else {
                    return Err(error);
                }
            }
        }
        if Instant::now() >= deadline {
            if let Some(hint) = missing_clickable_hint(page, frame, part, tab_state) {
                return Err(missing(format!("No element matches selector {full:?} (waited {} ms): {hint}", timeout.as_millis())));
            }
            let mut hint = near_misses(page, frame, part, tab_state).await;
            if wants_iframe_hint(*frame == page.main_frame(), full, timeout) {
                hint += &tokio::time::timeout(Duration::from_secs(2), inside_iframes(page, frame, part)).await.unwrap_or_default();
            }
            return Err(missing(format!("No element matches selector {full:?} (waited {} ms){hint}", timeout.as_millis())));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Whether a no-match failure is worth probing the page's iframes for: a selector without frame parts that missed in
/// the page, reported after a real wait. A zero-timeout lookup is a poll (wait_for's state checks), not a failure to
/// report, and must stay cheap.
fn wants_iframe_hint(in_main_frame: bool, full: &str, timeout: Duration) -> bool {
    in_main_frame && !timeout.is_zero() && frame_parts(full).len() == 1
}

/// For a selector that matched nothing in the page: the iframes (directly in it, a few at most) where it does match,
/// as a suffix for the no-match error saying how to reach into them. Empty when it matches in none. The caller bounds it.
async fn inside_iframes(page: &Arc<TabPage>, main: &str, part: &str) -> String {
    let mut found: Vec<String> = Vec::new();
    for child in page.frames().into_iter().filter(|f| f.parent.as_deref() == Some(main)).take(8) {
        let query = page.call_element_result(&child.id, "query", vec![v(part), v(false)], true);
        let Ok(Ok(ElementOr::Element(_))) = tokio::time::timeout(Duration::from_secs(1), query).await else { continue };
        let described = async {
            let owner = page.frame_owner(&child.id).await?;
            page.call_element(&owner, "frameSelector", vec![], true).await
        };
        if let Ok(Ok(Value::String(selector))) = tokio::time::timeout(Duration::from_secs(1), described).await {
            found.push(selector);
        }
        if found.len() == 2 {
            break;
        }
    }
    let Some(first) = found.first() else { return String::new() };
    // Each is checked to match only its iframe, and a bare `frame` is never one (it would read as entering a frame).
    let places = found.join(" and ");
    format!(".\nIt matches inside {places}, which a selector doesn't enter by itself: chain it as `{first} >> frame >> {part}`, use a ref from snapshot, or snapshot with within: `{first}`")
}

enum AskedName {
    Exact(String),
    Insensitive(String),
    Regex(regex_lite::Regex, String),
}

enum MissingTarget {
    Role { role: String, name: AskedName },
    Text { text: AskedName },
}

fn split_selector_parts(selector: &str) -> Vec<&str> {
    let bytes = selector.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut quoted: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quoted {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quoted = None;
            }
        } else if b == b'"' || b == b'\'' {
            quoted = Some(b);
        } else if selector[i..].starts_with(" >> ") {
            parts.push(&selector[start..i]);
            i += 4;
            start = i;
            continue;
        }
        i += 1;
    }
    parts.push(&selector[start..]);
    parts
}

fn parse_asked_name(source: &str) -> Option<AskedName> {
    let raw = source.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with('/') && let Some(end) = raw.rfind('/') && end > 0 {
        let pattern = &raw[1..end];
        let flags = &raw[end + 1..];
        if flags.chars().all(|c| c.is_ascii_alphabetic()) {
            let prefix = if flags.contains('i') { "(?i)" } else { "" };
            let regex = regex_lite::Regex::new(&format!("{prefix}{pattern}")).ok()?;
            return Some(AskedName::Regex(regex, raw.to_string()));
        }
    }
    let (body, exact) = if let Some(rest) = raw.strip_suffix('s') && (rest.starts_with('"') && rest.ends_with('"') || rest.starts_with('\'') && rest.ends_with('\'')) {
        (rest, true)
    } else if let Some(rest) = raw.strip_suffix('i') && (rest.starts_with('"') && rest.ends_with('"') || rest.starts_with('\'') && rest.ends_with('\'')) {
        (rest, false)
    } else {
        (raw, false)
    };
    let text = if body.starts_with('"') && body.ends_with('"') && body.len() >= 2 {
        serde_json::from_str::<String>(body).ok()?
    } else if body.starts_with('\'') && body.ends_with('\'') && body.len() >= 2 {
        body[1..body.len() - 1].replace("\\'", "'").replace("\\\\", "\\")
    } else {
        body.to_string()
    };
    Some(if exact { AskedName::Exact(text) } else { AskedName::Insensitive(text) })
}

fn parse_missing_target(selector: &str) -> Option<MissingTarget> {
    let last = split_selector_parts(selector)
        .into_iter()
        .map(str::trim)
        .filter(|part| !part.starts_with("nth=") && !part.starts_with("visible="))
        .last()?;
    if let Some(body) = last.strip_prefix("internal:role=").or_else(|| last.strip_prefix("role=")) {
        let role_len = body.bytes().take_while(|b| b.is_ascii_alphabetic() || *b == b'-').count();
        if role_len == 0 {
            return None;
        }
        let role = body[..role_len].to_ascii_lowercase();
        let rest = &body[role_len..];
        let name_start = rest.find("[name=")? + "[name=".len();
        let after = &rest[name_start..];
        // Find the closing `]` outside quotes or regexes.
        let bytes = after.as_bytes();
        let mut quoted: Option<u8> = None;
        let mut in_regex = false;
        let mut end = None;
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quoted {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == q {
                    quoted = None;
                }
            } else if in_regex {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'/' {
                    in_regex = false;
                }
            } else if b == b'"' || b == b'\'' {
                quoted = Some(b);
            } else if i == 0 && b == b'/' {
                in_regex = true;
            } else if b == b']' {
                end = Some(i);
                break;
            }
            i += 1;
        }
        let raw_name = &after[..end?];
        return Some(MissingTarget::Role { role, name: parse_asked_name(raw_name)? });
    }
    if let Some(body) = last.strip_prefix("internal:text=").or_else(|| last.strip_prefix("text=")) {
        return Some(MissingTarget::Text { text: parse_asked_name(body)? });
    }
    None
}

fn normalized_name(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn same_asked_name(asked: &AskedName, candidate: &str) -> bool {
    match asked {
        AskedName::Exact(text) => normalized_name(text) == normalized_name(candidate),
        AskedName::Insensitive(text) => normalized_name(text).to_lowercase() == normalized_name(candidate).to_lowercase(),
        AskedName::Regex(regex, _) => regex.is_match(candidate),
    }
}

fn clickable_hint_from_refs(
    part: &str,
    frame: &str,
    main_frame: &str,
    tab: browse_core::TabId,
    main_generation: Option<u64>,
    refs: &crate::state::RefRegistry,
) -> Option<String> {
    let target = parse_missing_target(part)?;
    if refs.tab != Some(tab) || refs.document != main_generation {
        return None;
    }
    let latest = refs.latest.as_ref()?;
    let asked = match &target {
        MissingTarget::Role { name, .. } => name,
        MissingTarget::Text { text } => text,
    };
    let entry = latest.entries.iter().find(|entry| {
        if !entry.clickable {
            return false;
        }
        let Some(id) = entry.ref_id.as_deref() else { return false };
        let Some(stored) = refs.selectors.get(id) else { return false };
        let in_frame = match &stored.frame {
            None => frame == main_frame,
            Some((owner, _)) => owner == frame,
        };
        if !in_frame {
            return false;
        }
        [entry.identity_name.as_deref(), entry.name.as_deref()]
            .into_iter()
            .flatten()
            .any(|name| same_asked_name(asked, name))
    })?;
    let id = entry.ref_id.as_deref()?;
    let shown = match asked {
        AskedName::Exact(text) | AskedName::Insensitive(text) => format!("{text:?}"),
        AskedName::Regex(_, source) => source.clone(),
    };
    let missing = match &target {
        MissingTarget::Role { role, .. } => format!("no {role} named {shown}"),
        MissingTarget::Text { .. } => format!("no text {shown}"),
    };
    let trimmed = entry.prefix.trim();
    let line = trimmed.strip_prefix("- ").unwrap_or(trimmed);
    Some(format!("{missing}; the snapshot has {line} [ref={id}]: use ref({id:?})"))
}

fn missing_clickable_hint(page: &Arc<TabPage>, frame: &str, part: &str, tab_state: Option<&PageTab>) -> Option<String> {
    let tab_state = tab_state?;
    let main_frame = page.main_frame();
    let main_generation = page.frame(&main_frame).map(|f| f.generation);
    let refs = tab_state.refs.lock().unwrap();
    clickable_hint_from_refs(part, frame, &main_frame, page.tab(), main_generation, &refs)
}

#[derive(Deserialize)]
struct NearMisses {
    role: Option<String>,
    items: Vec<NearMiss>,
}

#[derive(Deserialize)]
struct NearMiss {
    role: String,
    name: String,
    #[serde(rename = "ref")]
    ref_id: Option<String>,
}

/// What the frame has instead of the selector's match, as a suffix for the no-match error: the closest elements of
/// the selector's role (or with its name), with their snapshot refs while those are current. Empty when the selector
/// has no role or text to compare, or the lookup fails.
async fn near_misses(page: &Arc<TabPage>, frame: &str, part: &str, tab_state: Option<&PageTab>) -> String {
    let lookup = page.call_value(frame, "nearMisses", vec![v(part)], true);
    let Ok(Ok(value)) = tokio::time::timeout(Duration::from_secs(2), lookup).await else { return String::new() };
    let Ok(Some(found)) = serde_json::from_value::<Option<NearMisses>>(value) else { return String::new() };
    let current_ref = |id: &str| -> bool {
        let Some(tab_state) = tab_state else { return false };
        let refs = tab_state.refs.lock().unwrap();
        if refs.tab != Some(page.tab()) || refs.document != page.frame(&page.main_frame()).map(|f| f.generation) {
            return false;
        }
        match refs.selectors.get(id).map(|target| &target.frame) {
            Some(None) => frame == page.main_frame(),
            Some(Some((owner, generation))) => owner == frame && page.frame(owner).map(|f| f.generation) == Some(*generation),
            None => false,
        }
    };
    format_near_misses(&found, if frame == page.main_frame() { "page" } else { "frame" }, current_ref)
}

fn format_near_misses(found: &NearMisses, place: &str, current_ref: impl Fn(&str) -> bool) -> String {
    let lines: Vec<String> = found
        .items
        .iter()
        .map(|item| {
            let name = if item.name.is_empty() { String::new() } else { format!(" {:?}", truncate(&item.name, 80)) };
            let reference = item.ref_id.as_deref().filter(|id| current_ref(id)).map(|id| format!(" [ref={id}]")).unwrap_or_default();
            format!("  - {}{name}{reference}", item.role)
        })
        .collect();
    let same_role = found.role.as_ref().is_some_and(|role| found.items.iter().all(|item| &item.role == role));
    match (&found.role, lines.is_empty()) {
        (Some(role), true) => format!(".\nThe {place} has no {role}."),
        (None, true) => format!(".\nNo element in the {place} has a similar name."),
        (Some(role), false) if !same_role => format!(".\nThe {place} has no {role}. Elements with a similar name:\n{}", lines.join("\n")),
        _ => format!(".\nClosest elements in the {place}:\n{}", lines.join("\n")),
    }
}

/// Whether an input call was cut off in a way that's worth one more try: the page re-rendered under it, or another
/// extension's UI (an autofill menu) took the debugger and browse is back.
pub(crate) fn is_input_interrupt(error: &anyhow::Error) -> bool {
    crate::page::is_stale(error) || crate::page::is_reattached_interrupt(error)
}

/// Whether `error` says the element's iframe went missing, as a cross-origin iframe does for a moment when browse
/// attaches to the page again.
fn lost_frame(error: &anyhow::Error) -> bool {
    error.chain().any(|e| {
        matches!(e.downcast_ref::<TargetGone>(), Some(TargetGone::DetachedFrame(_)))
            || e.downcast_ref::<crate::page::FrameUnavailable>().is_some()
    })
}

/// How long a retry waits for a snapshot ref's iframe to come back after browse attached to the page again.
const FRAME_BACK: Duration = Duration::from_secs(3);

/// Whether an input call that failed (and typed nothing) should go once more. Another extension's popup taking the
/// debugger can make browse attach again (`attachment` is the page's attachment when the call started), which drops
/// cross-origin iframes until Chrome announces them again: wait for a snapshot ref's iframe to be back first.
pub(crate) async fn retry_after_interrupt(page: &Arc<TabPage>, tab_state: &PageTab, spec: &Spec, error: &anyhow::Error, attachment: u64) -> bool {
    let reattached = page.attachment() != attachment;
    if !is_input_interrupt(error) && !(reattached && lost_frame(error)) {
        return false;
    }
    if reattached && let Spec::Ref(id) = spec {
        let normalized = id.strip_prefix('@').unwrap_or(id);
        let frame = tab_state.refs.lock().unwrap().selectors.get(normalized).and_then(|target| target.frame.clone());
        if let Some((frame, generation)) = frame {
            let deadline = Instant::now() + FRAME_BACK;
            while page.frame(&frame).map(|f| f.generation) != Some(generation) && Instant::now() < deadline {
                let _ = page.refresh_frames().await;
                tokio::time::sleep(POLL).await;
            }
        }
    }
    true
}

/// The error for an input call that still failed, having typed nothing, after another extension's popup made browse
/// attach to the page again: says so and what to do, instead of an error about browse's own internals.
pub(crate) fn interrupt_error(page: &TabPage, label: &str, error: anyhow::Error, attachment: u64) -> anyhow::Error {
    if page.attachment() == attachment || !(is_input_interrupt(&error) || lost_frame(&error)) {
        return error;
    }
    anyhow!(
        "Another extension's popup (an autofill menu, for example) took over the page while browse was filling {label}, and browse couldn't get back to the field, so nothing was typed. Call snapshot again for fresh refs, then retry. ({error})"
    )
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max { text.to_string() } else { format!("{}...", text.chars().take(max).collect::<String>()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_parse() {
        assert!(is_compact_ref("e12"));
        assert!(is_compact_ref("@e1"));
        assert!(!is_compact_ref("e"));
        assert_eq!(parse_aria_ref("a5"), Some((0, "e5".into())));
        assert_eq!(parse_aria_ref("f2a5"), Some((2, "f2e5".into())));
        assert_eq!(parse_aria_ref("e5"), None);
        assert_eq!(parse_aria_ref("fa5"), None);
    }

    #[test]
    fn selector_aliases() {
        assert_eq!(normalize_selector("label=Email"), "internal:label=\"Email\"i");
        assert_eq!(normalize_selector("form >> placeholder=\"Search\"s"), "form >> internal:attr=[placeholder=\"Search\"s]");
        assert_eq!(normalize_selector("testid=save"), "internal:testid=[data-testid=\"save\"s]");
        assert_eq!(normalize_selector("role=button[name=\"Save\"]"), "role=button[name=\"Save\"]");
    }

    #[test]
    fn frame_parts_split() {
        assert_eq!(frame_parts("button"), vec!["button"]);
        assert_eq!(frame_parts("iframe[title=Pay] >> internal:control=enter-frame >> role=button"), vec!["iframe[title=Pay]", "role=button"]);
        assert_eq!(frame_parts("#a >> frame >> #b >> frame >> text=Hi"), vec!["#a", "#b", "text=Hi"]);
    }

    #[test]
    fn only_a_real_miss_in_the_page_probes_iframes() {
        let wait = Duration::from_millis(10_000);
        assert!(wants_iframe_hint(true, ".cm-content", wait));
        assert!(!wants_iframe_hint(true, ".cm-content", Duration::ZERO), "a zero-timeout poll (wait_for state) stays cheap");
        assert!(!wants_iframe_hint(false, ".cm-content", wait), "a miss inside an iframe");
        assert!(!wants_iframe_hint(true, "iframe >> frame >> .cm-content", wait), "already enters a frame");
        // The suggested chain for a <frame> is css=frame, never a bare frame that reads as entering one.
        assert_eq!(frame_parts("css=frame >> nth=1 >> frame >> #b"), vec!["css=frame >> nth=1", "#b"]);
    }

    #[test]
    fn target_gone_distinguishes_missing_detached_and_fatal() {
        let err = selector_error("button", "multiple:2:a\nb").unwrap();
        assert!(err.downcast_ref::<TargetGone>().is_none());
        let miss = missing("No element matches");
        assert!(matches!(miss.downcast_ref::<TargetGone>(), Some(TargetGone::Missing(_))));
        let gone = detached_frame("iframe is gone");
        assert!(matches!(gone.downcast_ref::<TargetGone>(), Some(TargetGone::DetachedFrame(_))));
        assert!(is_stale_ref(&stale("ref e1 is stale")));
        assert!(!is_stale_ref(&miss) && !is_stale_ref(&gone) && !is_stale_ref(&err));
        // Several matches is about the target too, unlike an error from elsewhere.
        assert!(is_target_miss(&miss) && is_target_miss(&gone) && is_target_miss(&err) && is_target_miss(&super::miss("covered")));
        assert!(!is_target_miss(&anyhow!("the browser went away")));
        assert_eq!(super::miss("Selector \"a\" matches 2 elements").to_string(), "Selector \"a\" matches 2 elements");
    }

    #[test]
    fn lost_frame_matches_only_typed_errors() {
        for raw in ["The frame is gone", "The iframe's document is not available"] {
            let proto = anyhow::Error::new(browse_core::DriverError::Protocol(raw.into()));
            assert!(!lost_frame(&proto), "{raw}");
            let typed = anyhow::Error::new(crate::page::FrameUnavailable(raw)).context("outer");
            assert!(lost_frame(&typed), "{raw}");
        }
        assert!(lost_frame(&detached_frame("iframe is gone").context("outer")));
    }

    #[test]
    fn clickable_hint_points_missing_get_by_role_at_snapshot_ref() {
        use crate::snapshot::RenderedEntry;
        use crate::state::{Baseline, RefRegistry, RefTarget};

        let mut refs = RefRegistry { tab: Some(1), document: Some(7), ..Default::default() };
        refs.selectors.insert("e3".into(), RefTarget {
            selector: "#add-shoes".into(),
            role: "link".into(),
            name: Some("Add Shoes".into()),
            clickable: true,
            frame: None,
        });
        refs.selectors.insert("e4".into(), RefTarget {
            selector: "button.ui-dialog-titlebar-close".into(),
            role: "button".into(),
            name: Some("Close".into()),
            clickable: true,
            frame: None,
        });
        refs.selectors.insert("e5".into(), RefTarget {
            selector: "#save".into(),
            role: "button".into(),
            name: Some("Save".into()),
            clickable: false,
            frame: None,
        });
        refs.latest = Some(Baseline {
            tab: 1,
            document: 7,
            signature: String::new(),
            entries: vec![
                RenderedEntry {
                    prefix: "- clickable \"Add Shoes\"".into(),
                    name: Some("Add Shoes".into()),
                    selector: Some("#add-shoes".into()),
                    role: Some("link".into()),
                    identity_name: Some("Add Shoes".into()),
                    ref_id: Some("e3".into()),
                    clickable: true,
                    ..Default::default()
                },
                RenderedEntry {
                    prefix: "  - button \"Close\"".into(),
                    name: Some("Close".into()),
                    selector: Some("button.ui-dialog-titlebar-close".into()),
                    role: Some("button".into()),
                    identity_name: Some("Close".into()),
                    ref_id: Some("e4".into()),
                    clickable: true,
                    ..Default::default()
                },
                RenderedEntry {
                    prefix: "- button \"Save\"".into(),
                    name: Some("Save".into()),
                    selector: Some("#save".into()),
                    role: Some("button".into()),
                    identity_name: Some("Save".into()),
                    ref_id: Some("e5".into()),
                    clickable: false,
                    ..Default::default()
                },
            ],
        });

        let hint = clickable_hint_from_refs("internal:role=link[name=\"Add Shoes\"i]", "main", "main", 1, Some(7), &refs).unwrap();
        assert_eq!(hint, "no link named \"Add Shoes\"; the snapshot has clickable \"Add Shoes\" [ref=e3]: use ref(\"e3\")");

        let hint = clickable_hint_from_refs("role=button[name=\"add shoes\"] >> nth=0", "main", "main", 1, Some(7), &refs).unwrap();
        assert!(hint.contains("clickable \"Add Shoes\" [ref=e3]"), "{hint}");

        let hint = clickable_hint_from_refs("internal:role=button[name=\"Close\"i]", "main", "main", 1, Some(7), &refs).unwrap();
        assert_eq!(hint, "no button named \"Close\"; the snapshot has button \"Close\" [ref=e4]: use ref(\"e4\")");

        let hint = clickable_hint_from_refs("internal:text=\"Add Shoes\"i", "main", "main", 1, Some(7), &refs).unwrap();
        assert_eq!(hint, "no text \"Add Shoes\"; the snapshot has clickable \"Add Shoes\" [ref=e3]: use ref(\"e3\")");

        // Exact case mismatch, non-clickable controls, and unknown names return None.
        assert_eq!(clickable_hint_from_refs("internal:role=link[name=\"add shoes\"s]", "main", "main", 1, Some(7), &refs), None);
        assert_eq!(clickable_hint_from_refs("internal:role=button[name=\"Save\"i]", "main", "main", 1, Some(7), &refs), None);
        assert_eq!(clickable_hint_from_refs("internal:role=link[name=\"Remove\"i]", "main", "main", 1, Some(7), &refs), None);
    }
}
