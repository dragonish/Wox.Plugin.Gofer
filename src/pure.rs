//! Pure logic for the Gofer plugin: address normalization, MCP response
//! parsing, mail models and new-mail detection. Nothing in this module
//! talks to Wox, so it can be unit tested on the host.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::Value;
use wox_plugin::{
    WidgetAction, WidgetColor, WidgetEmptyState, WidgetItem, WidgetMetric, WidgetSnapshot,
    WidgetTextSpan,
};

/// A normalized Gofer address derived from the user's setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoferAddress {
    /// Base URL without a trailing slash, e.g. `http://192.168.1.10:42235`.
    pub base_url: String,
    /// MCP endpoint, e.g. `http://192.168.1.10:42235/mcp`.
    pub mcp_url: String,
    /// Host (with port when explicitly given) used for the network
    /// permission grant, e.g. `192.168.1.10:42235`.
    pub host_grant: String,
}

/// Normalize whatever the user typed into the Gofer address setting.
///
/// Accepts a bare host (`192.168.1.10:42235`, scheme defaults to http),
/// a base URL with or without a trailing slash, a base URL with a path
/// prefix (reverse proxy), and the full MCP endpoint ending in `/mcp`.
pub fn normalize_address(input: &str) -> Result<GoferAddress, String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("address is empty".to_string());
    }
    if raw.contains('?') || raw.contains('#') {
        return Err("address must not contain a query or fragment".to_string());
    }

    let (scheme, rest) = match raw.split_once("://") {
        Some((scheme, rest)) => {
            let scheme = scheme.to_ascii_lowercase();
            if scheme != "http" && scheme != "https" {
                return Err(format!("unsupported scheme: {scheme}"));
            }
            (scheme, rest)
        }
        None => ("http".to_string(), raw),
    };

    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err("address has no host".to_string());
    }
    if authority.contains('@') {
        return Err("address must not contain credentials".to_string());
    }
    if authority.chars().any(char::is_whitespace) {
        return Err("address contains whitespace".to_string());
    }

    // Validate an explicit port when present (IPv6 literals are bracketed).
    let host_grant = authority.to_ascii_lowercase();
    if let Some(port) = explicit_port(authority) {
        match port.parse::<u32>() {
            Ok(value) if (1..=65535).contains(&value) => {}
            _ => return Err(format!("invalid port: {port}")),
        }
    }

    let mut path = path.trim_end_matches('/').to_string();
    if let Some(stripped) = path.strip_suffix("/mcp") {
        path = stripped.trim_end_matches('/').to_string();
    }

    let base_url = format!("{scheme}://{authority}{path}");
    Ok(GoferAddress {
        mcp_url: format!("{base_url}/mcp"),
        base_url,
        host_grant,
    })
}

fn explicit_port(authority: &str) -> Option<&str> {
    if let Some(rest) = authority.strip_prefix('[') {
        // [::1] or [::1]:8080
        let end = rest.find(']')?;
        return rest[end + 1..].strip_prefix(':');
    }
    authority.rsplit_once(':').map(|(_, port)| port)
}

/// Deep link to one message in the Gofer web UI:
/// `GET /folder/{folder_id}/{email_id}` renders the full mailbox layout
/// with that message selected.
pub fn message_url(address: &GoferAddress, folder_id: &str, message_id: &str) -> String {
    let folder = if folder_id.trim().is_empty() {
        "inbox"
    } else {
        folder_id.trim()
    };
    format!(
        "{}/folder/{}/{}",
        address.base_url,
        percent_encode_segment(folder),
        percent_encode_segment(message_id.trim())
    )
}

fn percent_encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Why an MCP call failed, in terms the UI can explain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpError {
    /// Address or token setting is empty.
    NotConfigured,
    /// HTTP 401/403: the token was rejected.
    Auth(String),
    /// Wox blocked the request because the host is not approved yet.
    PermissionBlocked { host: String, detail: String },
    /// Transport-level failure (offline, timeout, DNS, refused, ...).
    Network(String),
    /// Non-success HTTP status that is not an auth failure.
    Http { status: i32, detail: String },
    /// The tool itself reported an error (including missing scopes).
    Tool(String),
    /// The response was not the JSON-RPC shape we expect.
    Protocol(String),
}

impl McpError {
    /// True when the error text says the token lacks a scope, e.g.
    /// `this token does not allow it: it needs the "mail.organize" scope`.
    pub fn is_missing_scope(&self) -> bool {
        matches!(self, McpError::Tool(detail) if detail.contains("scope"))
    }

    /// True when Gofer refused the token because a managed-mode administrator
    /// has not allowed AI access for the account, e.g.
    /// `invalid token: the administrator doesn't allow AI access for this account`.
    pub fn is_ai_access_disabled(&self) -> bool {
        matches!(self, McpError::Auth(detail) if {
            let detail = detail.to_ascii_lowercase();
            detail.contains("administrator") && detail.contains("ai access")
        })
    }

    /// True when `list_messages` failed because the server does not know the
    /// tool or its virtual "all" folder, so callers may fall back to
    /// `search_messages` on older Gofer versions.
    pub fn is_list_messages_unsupported(&self) -> bool {
        matches!(self, McpError::Tool(detail) if {
            let detail = detail.to_ascii_lowercase();
            detail.contains("no folder with that id")
                || detail.contains("unknown folder")
                || detail.contains("unknown account or folder")
                || detail.contains("unknown tool")
        })
    }
}

/// Extract the tool result payload from a JSON-RPC response body.
///
/// Prefers `structuredContent`; falls back to parsing the first text
/// content block as JSON.
pub fn parse_tool_result(body: &str) -> Result<Value, McpError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|err| McpError::Protocol(format!("invalid JSON response: {err}")))?;

    if let Some(error) = root.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown JSON-RPC error");
        return Err(McpError::Tool(message.to_string()));
    }

    let result = root
        .get("result")
        .ok_or_else(|| McpError::Protocol("response has no result".to_string()))?;

    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(McpError::Tool(
            content_text(result).unwrap_or_else(|| "tool reported an error".to_string()),
        ));
    }

    if let Some(structured) = result.get("structuredContent") {
        if !structured.is_null() {
            return Ok(structured.clone());
        }
    }

    match content_text(result) {
        Some(text) => serde_json::from_str(&text)
            .map_err(|err| McpError::Protocol(format!("invalid tool result JSON: {err}"))),
        None => Err(McpError::Protocol(
            "tool result has no structured content".to_string(),
        )),
    }
}

fn content_text(result: &Value) -> Option<String> {
    result
        .get("content")?
        .as_array()?
        .iter()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("text"))
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Build one JSON-RPC request body.
pub fn json_rpc_request(id: u64, method: &str, params: Value) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
    .to_string()
}

/// Build a JSON-RPC notification body (no id, no response expected).
pub fn json_rpc_notification(method: &str) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
    })
    .to_string()
}

// ---- Gofer MCP tool payloads (shapes from mcp_tools_read.go) ----

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Address {
    pub name: String,
    pub email: String,
}

impl Address {
    pub fn label(&self) -> String {
        if self.name.trim().is_empty() {
            self.email.clone()
        } else if self.email.trim().is_empty() {
            self.name.clone()
        } else {
            format!("{} <{}>", self.name, self.email)
        }
    }
}

/// Format addresses as display labels separated by commas.
pub fn format_address_list(addresses: &[Address]) -> String {
    addresses
        .iter()
        .map(Address::label)
        .filter(|label| !label.trim().is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Extract non-empty email addresses in their original order.
pub fn email_addresses(addresses: &[Address]) -> Vec<String> {
    addresses
        .iter()
        .map(|address| address.email.trim().to_string())
        .filter(|email| !email.is_empty())
        .collect()
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MessageSummary {
    pub id: String,
    pub account_id: String,
    pub folder_id: String,
    pub location: String,
    /// RFC 3339 with the user's offset.
    pub date: String,
    pub from: Address,
    pub to: Vec<Address>,
    pub subject: String,
    pub preview: String,
    pub read: bool,
    pub starred: bool,
    pub has_attachments: bool,
    pub tags: Vec<String>,
    pub thread_id: String,
    pub thread_count: i64,
    pub draft: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct MessagePage {
    pub messages: Vec<MessageSummary>,
    pub total: i64,
    pub next_offset: Option<i64>,
}

/// `read_message` result: the summary fields are flattened into the
/// same object, plus the body.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FullMessage {
    #[serde(flatten)]
    pub summary: MessageSummary,
    pub cc: Vec<Address>,
    pub format: String,
    pub body: String,
    pub truncated: bool,
}

/// Prepare a message body for Wox's Markdown renderer according to the
/// `format` reported by Gofer.
///
/// Markdown bodies pass through unchanged. Plain-text bodies are escaped with
/// line breaks preserved, and HTML bodies are converted to Markdown so the
/// original links and complete content stay intact.
pub fn prepare_body(format: &str, body: &str) -> String {
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
    let normalized_format = format.trim().to_ascii_lowercase();
    let base_format = normalized_format
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();
    match base_format {
        "text" | "plain" | "plaintext" | "text/plain" => plain_text_to_markdown(&normalized),
        "html" | "text/html" => html_to_markdown(&normalized),
        _ => normalized,
    }
}

fn html_to_markdown(html: &str) -> String {
    let converter = htmd::HtmlToMarkdown::builder()
        .skip_tags(vec!["script", "style", "noscript", "head"])
        .build();
    match converter.convert(html) {
        Ok(markdown) => tidy_markdown(&markdown),
        Err(_) => plain_text_to_markdown(html),
    }
}

fn tidy_markdown(markdown: &str) -> String {
    let lines: Vec<&str> = markdown
        .lines()
        .map(|line| {
            let trimmed = line.trim_start();
            if trimmed.trim().is_empty() {
                ""
            } else {
                trimmed
            }
        })
        .collect();
    let mut cleaned = String::with_capacity(markdown.len());
    let mut first = true;
    let mut last_blank = false;
    for line in lines {
        if line.is_empty() {
            if !first && !last_blank {
                cleaned.push('\n');
            }
            last_blank = true;
            continue;
        }
        if !first && !cleaned.ends_with('\n') {
            cleaned.push('\n');
        }
        cleaned.push_str(line);
        cleaned.push('\n');
        first = false;
        last_blank = false;
    }
    cleaned.trim_end_matches('\n').to_string()
}

fn plain_text_to_markdown(text: &str) -> String {
    let mut out = String::new();
    let lines: Vec<&str> = text.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        let line = line.trim();
        if !line.is_empty() {
            out.push_str(&plain_text_line_to_markdown(line));
        }
        if index + 1 < lines.len() {
            out.push('\n');
            if !line.is_empty() {
                // CommonMark hard line break keeps the original plain-text layout.
                out.insert(out.len() - 1, ' ');
                out.insert(out.len() - 1, ' ');
            }
        }
    }
    out.trim_end().to_string()
}

fn plain_text_line_to_markdown(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some((start, end)) = find_plain_url(rest) {
        out.push_str(&escape_markdown_text(&rest[..start]));
        let url = &rest[start..end];
        out.push_str(&format!("<{}>", sanitize_markdown_url(url)));
        rest = &rest[end..];
    }
    out.push_str(&escape_markdown_text(rest));
    out
}

fn find_plain_url(text: &str) -> Option<(usize, usize)> {
    let http = text.find("http://");
    let https = text.find("https://");
    let start = match (http, https) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    let mut end = text[start..]
        .find(char::is_whitespace)
        .map(|offset| start + offset)
        .unwrap_or(text.len());
    while end > start {
        let last = text[..end].chars().next_back()?;
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?') {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    Some((start, end))
}

fn sanitize_markdown_url(url: &str) -> String {
    url.replace('<', "%3C").replace('>', "%3E")
}

fn escape_markdown_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(
            ch,
            '\\' | '`'
                | '*'
                | '_'
                | '{'
                | '}'
                | '['
                | ']'
                | '<'
                | '>'
                | '#'
                | '+'
                | '-'
                | '.'
                | '!'
                | '|'
                | '~'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct UnreadFolder {
    pub folder_id: String,
    pub path: String,
    pub unread: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct UnreadAccount {
    pub account_id: String,
    pub name: String,
    pub unread: i64,
    pub folders: Vec<UnreadFolder>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct UnreadSummary {
    pub unread: i64,
    pub accounts: Vec<UnreadAccount>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub email: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AccountList {
    pub accounts: Vec<Account>,
}

/// `2026-12-14T21:03:44+08:00` -> `2026-12-14 21:03`.
/// Anything unrecognized is returned unchanged.
pub fn format_date(rfc3339: &str) -> String {
    let bytes = rfc3339.as_bytes();
    if bytes.len() >= 16 && bytes.get(10) == Some(&b'T') {
        format!("{} {}", &rfc3339[..10], &rfc3339[11..16])
    } else {
        rfc3339.to_string()
    }
}

/// Outcome of comparing the current unread list with what we have seen.
#[derive(Debug, PartialEq, Eq)]
pub struct PollPlan {
    /// Messages to notify about, newest first, capped.
    pub notify: Vec<String>,
    /// True when this poll only established the baseline.
    pub baseline: bool,
}

/// Decide which unread messages are new.
///
/// On the first successful poll (`baseline_done == false`) nothing is
/// notified; the caller records every current unread id as seen.
/// Afterwards, ids that were not seen before are new. Notification is
/// capped so a bulk import cannot flood the attention inbox; the caller
/// still records every current id as seen.
pub fn plan_poll(
    baseline_done: bool,
    seen: &HashSet<String>,
    current_unread_ids: &[String],
    notify_cap: usize,
) -> PollPlan {
    if !baseline_done {
        return PollPlan {
            notify: Vec::new(),
            baseline: true,
        };
    }
    let mut notify = Vec::new();
    let mut counted = HashSet::new();
    for id in current_unread_ids {
        if !seen.contains(id) && counted.insert(id.clone()) {
            notify.push(id.clone());
            if notify.len() >= notify_cap {
                break;
            }
        }
    }
    PollPlan {
        notify,
        baseline: false,
    }
}

/// Parse a boolean setting value; empty means the default.
pub fn parse_bool_setting(value: &str, default: bool) -> bool {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => true,
        "false" | "0" | "no" | "off" => false,
        _ => default,
    }
}

/// Action triggered by default when a mail item is activated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DefaultMessageAction {
    #[default]
    OpenInGofer,
    OpenInWindow,
    MarkReadUnread,
}

/// Parse the default message action setting, falling back to Open in Gofer.
pub fn parse_default_message_action(value: &str) -> DefaultMessageAction {
    match value.trim().to_ascii_lowercase().as_str() {
        "view_in_window" => DefaultMessageAction::OpenInWindow,
        "mark_read_unread" => DefaultMessageAction::MarkReadUnread,
        _ => DefaultMessageAction::OpenInGofer,
    }
}

/// Parse the poll interval setting, clamped to the alarm minimum.
pub fn parse_interval_seconds(value: &str) -> u64 {
    value.trim().parse::<u64>().unwrap_or(60).clamp(30, 86_400)
}

/// Default number of messages shown by list/search queries.
pub const DEFAULT_QUERY_LIMIT: usize = 25;
/// Upper bound for the visible query limit.
pub const MAX_QUERY_LIMIT: usize = 100;
/// Default number of unread messages fetched by each poll.
pub const DEFAULT_POLL_LIMIT: usize = 100;
/// Upper bound for the poll fetch limit.
pub const MAX_POLL_LIMIT: usize = 1000;

/// Parse the visible query limit, falling back to 25 and clamped to 1..=100.
pub fn parse_query_limit(value: &str) -> usize {
    value
        .trim()
        .parse::<usize>()
        .unwrap_or(DEFAULT_QUERY_LIMIT)
        .clamp(1, MAX_QUERY_LIMIT)
}

/// Parse the poll fetch limit, falling back to 100 and clamped to 1..=1000.
/// The poll must fetch at least as many messages as a query can show so
/// visible messages always enter the seen set.
pub fn parse_poll_limit(value: &str, query_limit: usize) -> usize {
    let query_limit = query_limit.clamp(1, MAX_QUERY_LIMIT);
    value
        .trim()
        .parse::<usize>()
        .unwrap_or(DEFAULT_POLL_LIMIT)
        .clamp(1, MAX_POLL_LIMIT)
        .max(query_limit)
}

/// Default trigger keyword, matching the first entry in `plugin.json`.
pub const DEFAULT_TRIGGER_KEYWORD: &str = "mail";

/// Pick the trigger keyword to embed in attention actions, falling back
/// to the plugin's default before any query has been observed.
pub fn resolve_trigger_keyword(stored: Option<&str>) -> String {
    stored
        .map(str::trim)
        .filter(|keyword| !keyword.is_empty())
        .unwrap_or(DEFAULT_TRIGGER_KEYWORD)
        .to_string()
}

/// Build the query used by attention actions to open one message.
pub fn open_message_query(trigger_keyword: &str, message_id: &str) -> String {
    format!("{} open {}", trigger_keyword.trim(), message_id)
}

/// A resolved `mail` query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryIntent {
    All,
    Unread,
    Search(String),
    Open(String),
    InvalidArgument(ArgumentError),
}

/// Missing command arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgumentError {
    MissingKeyword,
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Resolve a query from Wox's declared commands and QueryHint keyword, with a
/// legacy plain-text fallback. The `open <id>` text form is the internal route
/// used by attention items and older queries.
pub fn resolve_query_intent(
    command: &str,
    search: &str,
    hint_keyword: Option<&str>,
) -> QueryIntent {
    let raw_command = command.trim();
    let command_lower = raw_command.to_ascii_lowercase();
    match command_lower.as_str() {
        "all" => QueryIntent::All,
        "unread" => QueryIntent::Unread,
        "search" => {
            let keyword = non_empty(hint_keyword).or_else(|| non_empty(Some(search)));
            match keyword {
                Some(keyword) => QueryIntent::Search(keyword),
                None => QueryIntent::InvalidArgument(ArgumentError::MissingKeyword),
            }
        }
        "" => {
            if let Some(keyword) = non_empty(hint_keyword) {
                return QueryIntent::Search(keyword);
            }
            let text = search.trim();
            if text.is_empty() {
                return QueryIntent::All;
            }
            if let Some(rest) = text.strip_prefix("open ") {
                let id = rest.trim();
                if !id.is_empty() && !id.contains(char::is_whitespace) {
                    return QueryIntent::Open(id.to_string());
                }
            }
            QueryIntent::Search(text.to_string())
        }
        _ => {
            let text = search.trim();
            if text.is_empty() {
                QueryIntent::Search(raw_command.to_string())
            } else {
                QueryIntent::Search(text.to_string())
            }
        }
    }
}

// ---- standalone reader window (WoxView document) ----

/// Localized labels used by the reader window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderLabels {
    pub open_in_gofer: String,
    pub open_conversation_in_gofer: String,
    pub copy_subject: String,
    pub copy_sender_email: String,
    pub copy_recipient_email: String,
    pub mark_read: String,
    pub mark_unread: String,
    pub mark_thread_read: String,
    pub mark_thread_unread: String,
    pub refresh: String,
    pub truncated: String,
    pub empty_body: String,
    pub unread: String,
    pub thread_count: String,
    pub attachments: String,
    pub starred: String,
}

/// One message rendered in a standalone WoxView reader window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderMessage {
    pub id: String,
    pub folder_id: String,
    pub subject: String,
    pub from: String,
    pub sender_email: String,
    pub to_line: String,
    pub cc_line: String,
    pub recipient_emails: Vec<String>,
    pub date: String,
    pub account: String,
    pub body: String,
    pub read: bool,
    pub starred: bool,
    pub has_attachments: bool,
    pub thread_count: i64,
    pub truncated: bool,
}

/// Build the WoxView JSON tree for one message reader window.
pub fn build_reader_document(message: &ReaderMessage, labels: &ReaderLabels) -> String {
    let mut children = vec![serde_json::json!({
        "type": "text",
        "key": "subject",
        "props": {
            "text": message.subject,
            "selectable": true,
            "style": {"fontSize": "$fontTitle", "fontWeight": "bold"}
        }
    })];

    let meta = [
        message.from.as_str(),
        message.account.as_str(),
        message.date.as_str(),
    ]
    .into_iter()
    .filter(|part| !part.trim().is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    if !meta.is_empty() {
        children.push(serde_json::json!({
            "type": "text",
            "key": "meta",
            "props": {
                "text": meta,
                "selectable": true,
                "style": {"color": "$textSecondary"}
            }
        }));
    }
    if !message.to_line.trim().is_empty() {
        children.push(serde_json::json!({
            "type": "text",
            "key": "to",
            "props": {
                "text": message.to_line,
                "selectable": true,
                "style": {"color": "$textSecondary"}
            }
        }));
    }
    if !message.cc_line.trim().is_empty() {
        children.push(serde_json::json!({
            "type": "text",
            "key": "cc",
            "props": {
                "text": message.cc_line,
                "selectable": true,
                "style": {"color": "$textSecondary"}
            }
        }));
    }

    let has_conversation = message.thread_count > 1;
    let open_label = if has_conversation {
        &labels.open_conversation_in_gofer
    } else {
        &labels.open_in_gofer
    };

    let mut tags = Vec::new();
    if !message.read {
        tags.push(serde_json::json!({
            "type": "tag",
            "props": {"text": labels.unread}
        }));
    }
    if has_conversation {
        tags.push(serde_json::json!({
            "type": "tag",
            "props": {"text": labels.thread_count.replace("{count}", &message.thread_count.to_string())}
        }));
    }
    if message.has_attachments {
        tags.push(serde_json::json!({
            "type": "tag",
            "props": {"text": labels.attachments}
        }));
    }
    if message.starred {
        tags.push(serde_json::json!({
            "type": "tag",
            "props": {"text": labels.starred}
        }));
    }
    if !tags.is_empty() {
        children.push(serde_json::json!({
            "type": "row",
            "key": "tags",
            "props": {"style": {"gap": 6, "alignItems": "center"}},
            "children": tags
        }));
    }

    let mark_label = if message.read {
        &labels.mark_unread
    } else {
        &labels.mark_read
    };
    let mut toolbar = vec![
        serde_json::json!({
            "type": "button",
            "key": "open_gofer",
            "props": {
                "label": open_label,
                "variant": "primary",
                "onPress": {"$handler": "open_gofer"}
            }
        }),
        serde_json::json!({
            "type": "button",
            "key": "toggle_read",
            "props": {
                "label": mark_label,
                "onPress": {"$handler": "toggle_read"}
            }
        }),
    ];
    if has_conversation {
        let mark_thread_label = if message.read {
            &labels.mark_thread_unread
        } else {
            &labels.mark_thread_read
        };
        toolbar.push(serde_json::json!({
            "type": "button",
            "key": "toggle_thread_read",
            "props": {
                "label": mark_thread_label,
                "onPress": {"$handler": "toggle_thread_read"}
            }
        }));
    }
    toolbar.extend([
        serde_json::json!({
            "type": "button",
            "key": "copy_subject",
            "props": {
                "label": labels.copy_subject,
                "onPress": {"$handler": "copy_subject"}
            }
        }),
        serde_json::json!({
            "type": "button",
            "key": "copy_sender_email",
            "props": {
                "label": labels.copy_sender_email,
                "onPress": {"$handler": "copy_sender_email"}
            }
        }),
        serde_json::json!({
            "type": "button",
            "key": "copy_recipient_email",
            "props": {
                "label": labels.copy_recipient_email,
                "onPress": {"$handler": "copy_recipient_email"}
            }
        }),
        serde_json::json!({
            "type": "button",
            "key": "refresh",
            "props": {
                "label": labels.refresh,
                "onPress": {"$handler": "refresh"}
            }
        }),
    ]);
    children.push(serde_json::json!({
        "type": "row",
        "key": "toolbar",
        "props": {"wrap": true, "style": {"gap": 8, "alignItems": "center"}},
        "children": toolbar
    }));
    children.push(serde_json::json!({"type": "divider"}));

    let body = if message.body.trim().is_empty() {
        labels.empty_body.clone()
    } else {
        message.body.clone()
    };
    children.push(serde_json::json!({
        "type": "scroll",
        "key": "body_scroll",
        "props": {"style": {"flex": 1, "gap": 12}},
        "children": [
            {
                "type": "markdown",
                "key": "body_markdown",
                "props": {"content": body}
            }
        ]
    }));

    if message.truncated {
        children.push(serde_json::json!({
            "type": "row",
            "key": "truncated",
            "props": {"style": {"gap": 8, "alignItems": "center"}},
            "children": [
                {
                    "type": "text",
                    "props": {
                        "text": labels.truncated,
                        "selectable": true,
                        "style": {"color": "$warning", "flex": 1}
                    }
                },
                {
                    "type": "button",
                    "props": {
                        "label": open_label,
                        "variant": "outline",
                        "onPress": {"$handler": "open_gofer"}
                    }
                }
            ]
        }));
    }

    serde_json::json!({
        "version": 1,
        "root": {
            "type": "column",
            "key": "reader_root",
            "props": {
                "style": {
                    "flex": 1,
                    "padding": 16,
                    "gap": 12,
                    "alignItems": "stretch"
                }
            },
            "children": children
        }
    })
    .to_string()
}

// ---- homepage widgets ----

/// Widget declaration id for the unread/recent mail list card.
pub const WIDGET_UNREAD_MAIL: &str = "unread-mail";
/// Widget declaration id for the unread stats card.
pub const WIDGET_UNREAD_SUMMARY: &str = "unread-summary";
/// Widget declaration id for the single-number mail counter card.
pub const WIDGET_MAIL_COUNT: &str = "mail-count";
/// Upper bound of items/metrics Wox renders for one snapshot.
pub const WIDGET_MAX_ITEMS: usize = 12;
/// Default number of messages shown by the list card.
pub const WIDGET_DEFAULT_LIMIT: usize = 3;

const WIDGET_SETTING_UNREAD_ONLY: &str = "unread_only";
const WIDGET_SETTING_LIMIT: &str = "limit";

/// Stable widget action ids understood by `run_widget_action`.
pub const ACTION_OPEN_GOFER: &str = "open-gofer";
pub const ACTION_OPEN_UNREAD_QUERY: &str = "open-unread-query";
pub const ACTION_OPEN_ALL_QUERY: &str = "open-all-query";
pub const ACTION_APPROVE_NETWORK: &str = "approve-network";

const ACTION_TITLE_OPEN_GOFER: &str = "i18n:action_open_gofer";
const ACTION_TITLE_SHOW_ALL_UNREAD: &str = "i18n:action_show_all_unread";
const ACTION_TITLE_SHOW_ALL_MAIL: &str = "i18n:action_show_all_mail";
const ACTION_TITLE_APPROVE_NETWORK: &str = "i18n:action_approve_network";
const ACTION_TITLE_OPEN_IN_GOFER: &str = "i18n:action_open_in_gofer";
const ACTION_TITLE_OPEN_CONVERSATION: &str = "i18n:action_open_conversation_in_gofer";
const ACTION_TITLE_VIEW_IN_WINDOW: &str = "i18n:action_view_in_window";
const ACTION_TITLE_MARK_READ: &str = "i18n:action_mark_read";
const ACTION_TITLE_MARK_UNREAD: &str = "i18n:action_mark_unread";
const ACTION_TITLE_MARK_THREAD_READ: &str = "i18n:action_mark_thread_read";
const ACTION_TITLE_MARK_THREAD_UNREAD: &str = "i18n:action_mark_thread_unread";

const EMPTY_TITLE_UNREAD: &str = "i18n:widget_empty_unread_title";
const EMPTY_SUBTITLE_UNREAD: &str = "i18n:widget_empty_unread_subtitle";
const EMPTY_TITLE_ALL: &str = "i18n:widget_empty_all_title";
const EMPTY_SUBTITLE_ALL: &str = "i18n:widget_empty_all_subtitle";
const I18N_NO_SUBJECT: &str = "i18n:no_subject";
const I18N_UNREAD_MARKER: &str = "i18n:tail_unread";
const I18N_UNREAD_TOTAL: &str = "i18n:widget_unread_total";
const I18N_COUNT_UNREAD: &str = "i18n:widget_count_unread";
const I18N_COUNT_TOTAL: &str = "i18n:widget_count_total";
const WIDGET_ICON: &str = "relative:images/app.svg";

/// Per-instance settings of the unread/recent mail list widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WidgetListSettings {
    pub unread_only: bool,
    pub limit: usize,
}

impl Default for WidgetListSettings {
    fn default() -> Self {
        Self {
            unread_only: true,
            limit: WIDGET_DEFAULT_LIMIT,
        }
    }
}

/// Parse the list card message limit, defaulting to 3 and clamping to 1..=12.
pub fn parse_widget_limit(value: &str) -> usize {
    value
        .trim()
        .parse::<usize>()
        .unwrap_or(WIDGET_DEFAULT_LIMIT)
        .clamp(1, WIDGET_MAX_ITEMS)
}

/// Parse the list card instance settings supplied by Wox.
pub fn parse_widget_list_settings(settings: &HashMap<String, String>) -> WidgetListSettings {
    let unread_only = settings
        .get(WIDGET_SETTING_UNREAD_ONLY)
        .map(|value| parse_bool_setting(value, true))
        .unwrap_or(true);
    let limit = settings
        .get(WIDGET_SETTING_LIMIT)
        .map(|value| parse_widget_limit(value))
        .unwrap_or(WIDGET_DEFAULT_LIMIT);
    WidgetListSettings { unread_only, limit }
}

/// A widget action decoded from its stable snapshot action id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WidgetActionId {
    OpenGofer,
    OpenUnreadQuery,
    OpenAllQuery,
    ApproveNetwork,
    OpenMessage {
        folder_id: String,
        message_id: String,
    },
    OpenReader {
        message_id: String,
    },
    MarkMessage {
        message_id: String,
        read: bool,
        thread: bool,
    },
}

pub fn encode_open_message_action(folder_id: &str, message_id: &str) -> String {
    format!(
        "open/{}/{}",
        percent_encode_segment(folder_id),
        percent_encode_segment(message_id)
    )
}

pub fn encode_reader_action(message_id: &str) -> String {
    format!("reader/{}", percent_encode_segment(message_id))
}

pub fn encode_mark_action(message_id: &str, read: bool, thread: bool) -> String {
    let prefix = match (thread, read) {
        (false, true) => "mark-read",
        (false, false) => "mark-unread",
        (true, true) => "mark-thread-read",
        (true, false) => "mark-thread-unread",
    };
    format!("{prefix}/{}", percent_encode_segment(message_id))
}

/// Parse a widget action id. Unknown or malformed ids return `None`.
pub fn parse_widget_action_id(raw: &str) -> Option<WidgetActionId> {
    let raw = raw.trim();
    match raw {
        ACTION_OPEN_GOFER => return Some(WidgetActionId::OpenGofer),
        ACTION_OPEN_UNREAD_QUERY => return Some(WidgetActionId::OpenUnreadQuery),
        ACTION_OPEN_ALL_QUERY => return Some(WidgetActionId::OpenAllQuery),
        ACTION_APPROVE_NETWORK => return Some(WidgetActionId::ApproveNetwork),
        _ => {}
    }
    let (prefix, rest) = raw.split_once('/')?;
    match prefix {
        "open" => {
            let (folder, message) = rest.split_once('/')?;
            let folder_id = percent_decode_segment(folder)?;
            let message_id = percent_decode_segment(message)?;
            if message_id.is_empty() {
                return None;
            }
            Some(WidgetActionId::OpenMessage {
                folder_id,
                message_id,
            })
        }
        "reader" => {
            let message_id = percent_decode_segment(rest)?;
            if message_id.is_empty() {
                None
            } else {
                Some(WidgetActionId::OpenReader { message_id })
            }
        }
        "mark-read" | "mark-unread" | "mark-thread-read" | "mark-thread-unread" => {
            let message_id = percent_decode_segment(rest)?;
            if message_id.is_empty() {
                return None;
            }
            let (thread, read) = match prefix {
                "mark-read" => (false, true),
                "mark-unread" => (false, false),
                "mark-thread-read" => (true, true),
                _ => (true, false),
            };
            Some(WidgetActionId::MarkMessage {
                message_id,
                read,
                thread,
            })
        }
        _ => None,
    }
}

fn percent_decode_segment(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = hex_value(bytes[index + 1])?;
            let low = hex_value(bytes[index + 2])?;
            out.push(high * 16 + low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Build the query used by the "Show all unread" widget action.
pub fn unread_query(trigger_keyword: &str) -> String {
    let keyword = trigger_keyword.trim();
    if keyword.is_empty() {
        "mail unread".to_string()
    } else {
        format!("{keyword} unread")
    }
}

/// Build the query used by the "Show all mail" widget action.
pub fn all_query(trigger_keyword: &str) -> String {
    let keyword = trigger_keyword.trim();
    if keyword.is_empty() {
        "mail all".to_string()
    } else {
        format!("{keyword} all")
    }
}

/// `2026-12-14T21:03:44+08:00` -> `12-14 21:03` for compact widget accessories.
pub fn format_short_date(rfc3339: &str) -> String {
    let bytes = rfc3339.as_bytes();
    if bytes.len() >= 16 && bytes.get(10) == Some(&b'T') {
        format!("{} {}", &rfc3339[5..10], &rfc3339[11..16])
    } else {
        rfc3339.to_string()
    }
}

/// One account row of the unread stats widget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WidgetAccountStat {
    pub id: String,
    pub label: String,
    pub unread: i64,
}

/// Accounts with unread mail, sorted so the busiest account appears first.
pub fn unread_account_stats(summary: &UnreadSummary) -> Vec<WidgetAccountStat> {
    let mut used = HashSet::new();
    let mut rows = Vec::new();
    for (index, account) in summary.accounts.iter().enumerate() {
        if account.unread <= 0 {
            continue;
        }
        let fallback = format!("account-{index}");
        let account_id = account.account_id.trim();
        let base = if account_id.is_empty() {
            fallback.clone()
        } else {
            format!("account-{account_id}")
        };
        let mut id = base.clone();
        let mut suffix = 1;
        while !used.insert(id.clone()) {
            id = format!("{base}-{suffix}");
            suffix += 1;
        }
        let label = if !account.name.trim().is_empty() {
            account.name.trim().to_string()
        } else if !account_id.is_empty() {
            account_id.to_string()
        } else {
            fallback
        };
        rows.push(WidgetAccountStat {
            id,
            label,
            unread: account.unread,
        });
    }
    rows.sort_by(|a, b| {
        b.unread
            .cmp(&a.unread)
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.id.cmp(&b.id))
    });
    rows
}

fn widget_action(id: impl Into<String>, title: impl Into<String>) -> WidgetAction {
    WidgetAction {
        id: id.into(),
        title: title.into(),
        ..Default::default()
    }
}

fn text_span(text: impl Into<String>) -> WidgetTextSpan {
    WidgetTextSpan {
        text: text.into(),
        ..Default::default()
    }
}

fn secondary_span(text: impl Into<String>) -> WidgetTextSpan {
    WidgetTextSpan {
        text: text.into(),
        color: Some(WidgetColor::Value("$textSecondary".to_string())),
        ..Default::default()
    }
}

fn card_actions() -> (Vec<WidgetAction>, Vec<String>) {
    (
        vec![
            widget_action(ACTION_OPEN_UNREAD_QUERY, ACTION_TITLE_SHOW_ALL_UNREAD),
            widget_action(ACTION_OPEN_GOFER, ACTION_TITLE_OPEN_GOFER),
        ],
        vec![
            ACTION_OPEN_UNREAD_QUERY.to_string(),
            ACTION_OPEN_GOFER.to_string(),
        ],
    )
}

fn widget_empty_state(title: &str, subtitle: Option<&str>) -> WidgetEmptyState {
    WidgetEmptyState {
        title: title.to_string(),
        subtitle: subtitle.map(str::to_string),
        ..Default::default()
    }
}

fn account_display(accounts: &HashMap<String, String>, account_id: &str) -> String {
    accounts
        .get(account_id)
        .cloned()
        .unwrap_or_else(|| account_id.to_string())
}

/// Input for building the unread/recent mail list snapshot.
pub struct UnreadListSnapshotInput<'a> {
    pub instance_id: &'a str,
    pub messages: &'a [MessageSummary],
    pub accounts: &'a HashMap<String, String>,
    pub unread_only: bool,
    pub limit: usize,
    /// Localized "{count} unread" text for the card header.
    pub title_accessory: String,
    /// Localized "{count} in conversation" pattern.
    pub thread_count_pattern: &'a str,
    /// Action triggered when a mail item is clicked.
    pub default_action: DefaultMessageAction,
}

/// Build a `list` template snapshot for the unread/recent mail card.
pub fn build_unread_list_snapshot(input: &UnreadListSnapshotInput) -> WidgetSnapshot {
    let (card_actions_list, card_action_ids) = card_actions();
    let mut actions = card_actions_list;
    let mut items = Vec::new();
    let mut seen_ids = HashSet::new();
    let limit = input.limit.clamp(1, WIDGET_MAX_ITEMS);

    for message in input.messages {
        if items.len() >= limit {
            break;
        }
        if message.id.trim().is_empty() || !seen_ids.insert(message.id.clone()) {
            continue;
        }

        let open_id = encode_open_message_action(&message.folder_id, &message.id);
        let reader_id = encode_reader_action(&message.id);
        let target_read = !message.read;
        let mark_id = encode_mark_action(&message.id, target_read, false);
        let thread_id =
            (message.thread_count > 1).then(|| encode_mark_action(&message.id, target_read, true));

        actions.push(widget_action(
            &open_id,
            if message.thread_count > 1 {
                ACTION_TITLE_OPEN_CONVERSATION
            } else {
                ACTION_TITLE_OPEN_IN_GOFER
            },
        ));
        actions.push(widget_action(&reader_id, ACTION_TITLE_VIEW_IN_WINDOW));
        actions.push(widget_action(
            &mark_id,
            if target_read {
                ACTION_TITLE_MARK_READ
            } else {
                ACTION_TITLE_MARK_UNREAD
            },
        ));
        // Wox uses the first ItemActions entry as the item's default action;
        // a legacy ActionId alone is ignored when ActionIds is present.
        let mut action_ids = match input.default_action {
            DefaultMessageAction::OpenInGofer => vec![open_id, reader_id, mark_id],
            DefaultMessageAction::OpenInWindow => vec![reader_id, open_id, mark_id],
            DefaultMessageAction::MarkReadUnread => vec![mark_id, open_id, reader_id],
        };
        let default_action_id = action_ids[0].clone();
        if let Some(thread_id) = thread_id {
            actions.push(widget_action(
                &thread_id,
                if target_read {
                    ACTION_TITLE_MARK_THREAD_READ
                } else {
                    ACTION_TITLE_MARK_THREAD_UNREAD
                },
            ));
            action_ids.push(thread_id);
        }

        let mut accessories = Vec::new();
        if !input.unread_only && !message.read {
            accessories.push(text_span(I18N_UNREAD_MARKER));
        }
        if message.thread_count > 1 {
            accessories.push(text_span(
                input
                    .thread_count_pattern
                    .replace("{count}", &message.thread_count.to_string()),
            ));
        }
        if message.has_attachments {
            accessories.push(text_span("📎"));
        }
        if message.starred {
            accessories.push(text_span("★"));
        }
        let date = format_short_date(&message.date);
        if !date.trim().is_empty() {
            accessories.push(secondary_span(date));
        }
        let account = account_display(input.accounts, &message.account_id);
        if !account.trim().is_empty() {
            accessories.push(secondary_span(account));
        }

        let subject = if message.subject.trim().is_empty() {
            I18N_NO_SUBJECT.to_string()
        } else {
            message.subject.clone()
        };
        let subtitle = message.from.label();
        items.push(WidgetItem {
            id: message.id.clone(),
            title: subject,
            subtitle: (!subtitle.trim().is_empty()).then_some(subtitle),
            accessories: (!accessories.is_empty()).then_some(accessories),
            action_id: Some(default_action_id),
            action_ids: Some(action_ids),
            ..Default::default()
        });
    }

    let empty_state = items.is_empty().then(|| {
        if input.unread_only {
            widget_empty_state(EMPTY_TITLE_UNREAD, Some(EMPTY_SUBTITLE_UNREAD))
        } else {
            widget_empty_state(EMPTY_TITLE_ALL, Some(EMPTY_SUBTITLE_ALL))
        }
    });

    WidgetSnapshot {
        instance_id: input.instance_id.to_string(),
        title_accessory: Some(vec![text_span(input.title_accessory.clone())]),
        items: Some(items),
        actions: Some(actions),
        card_action_ids: Some(card_action_ids),
        empty_state,
        ..Default::default()
    }
}

/// Input for building the unread summary stats snapshot.
pub struct UnreadSummarySnapshotInput<'a> {
    pub instance_id: &'a str,
    pub summary: &'a UnreadSummary,
    pub fetched_at_ms: Option<i64>,
}

/// Build a `stats` template snapshot for the unread overview card.
pub fn build_unread_summary_snapshot(input: &UnreadSummarySnapshotInput) -> WidgetSnapshot {
    let (action_list, card_action_ids) = card_actions();
    let account_rows = unread_account_stats(input.summary);
    let mut stats = Vec::new();
    if input.summary.unread > 0 || !account_rows.is_empty() {
        stats.push(WidgetMetric {
            id: Some("total".to_string()),
            label: Some(I18N_UNREAD_TOTAL.to_string()),
            value: Some(input.summary.unread.max(0).to_string()),
            icon: Some(WIDGET_ICON.to_string()),
            ..Default::default()
        });
        for row in account_rows {
            stats.push(WidgetMetric {
                id: Some(row.id),
                label: Some(row.label),
                value: Some(row.unread.to_string()),
                ..Default::default()
            });
        }
    }
    let empty_state = stats
        .is_empty()
        .then(|| widget_empty_state(EMPTY_TITLE_UNREAD, Some(EMPTY_SUBTITLE_UNREAD)));

    WidgetSnapshot {
        instance_id: input.instance_id.to_string(),
        updated_at_ms: input.fetched_at_ms,
        stats: Some(stats),
        actions: Some(action_list),
        card_action_ids: Some(card_action_ids),
        empty_state,
        ..Default::default()
    }
}

fn count_actions() -> (Vec<WidgetAction>, Vec<String>) {
    (
        vec![
            widget_action(ACTION_OPEN_UNREAD_QUERY, ACTION_TITLE_SHOW_ALL_UNREAD),
            widget_action(ACTION_OPEN_ALL_QUERY, ACTION_TITLE_SHOW_ALL_MAIL),
            widget_action(ACTION_OPEN_GOFER, ACTION_TITLE_OPEN_GOFER),
        ],
        vec![
            ACTION_OPEN_UNREAD_QUERY.to_string(),
            ACTION_OPEN_ALL_QUERY.to_string(),
            ACTION_OPEN_GOFER.to_string(),
        ],
    )
}

/// Input for building the unread and all-mail counter snapshot.
pub struct MailCountSnapshotInput<'a> {
    pub instance_id: &'a str,
    pub unread: i64,
    pub total: i64,
    pub fetched_at_ms: Option<i64>,
}

/// Build a `stats` template snapshot that shows unread and all-mail counts
/// together. Zero is a valid value here, so the card never falls back to an
/// empty state.
pub fn build_mail_count_snapshot(input: &MailCountSnapshotInput) -> WidgetSnapshot {
    let (action_list, card_action_ids) = count_actions();
    let stats = vec![
        WidgetMetric {
            id: Some("unread".to_string()),
            label: Some(I18N_COUNT_UNREAD.to_string()),
            value: Some(input.unread.max(0).to_string()),
            ..Default::default()
        },
        WidgetMetric {
            id: Some("total".to_string()),
            label: Some(I18N_COUNT_TOTAL.to_string()),
            value: Some(input.total.max(0).to_string()),
            ..Default::default()
        },
    ];
    WidgetSnapshot {
        instance_id: input.instance_id.to_string(),
        updated_at_ms: input.fetched_at_ms,
        stats: Some(stats),
        actions: Some(action_list),
        card_action_ids: Some(card_action_ids),
        ..Default::default()
    }
}

/// Build a valid empty snapshot that guides the user (not configured, permission
/// blocked, auth failed). Optionally exposes the `approve-network` card action.
pub fn widget_guidance_snapshot(
    instance_id: &str,
    title: &str,
    subtitle: Option<&str>,
    approve_network: bool,
) -> WidgetSnapshot {
    let mut actions = Vec::new();
    let mut card_action_ids = Vec::new();
    if approve_network {
        actions.push(widget_action(
            ACTION_APPROVE_NETWORK,
            ACTION_TITLE_APPROVE_NETWORK,
        ));
        card_action_ids.push(ACTION_APPROVE_NETWORK.to_string());
    }
    WidgetSnapshot {
        instance_id: instance_id.to_string(),
        empty_state: Some(widget_empty_state(title, subtitle)),
        actions: Some(actions),
        card_action_ids: Some(card_action_ids),
        ..Default::default()
    }
}

/// Build a failed snapshot: Wox keeps the last successful card content and shows
/// the error detail.
pub fn widget_error_snapshot(instance_id: &str, detail: &str) -> WidgetSnapshot {
    WidgetSnapshot {
        instance_id: instance_id.to_string(),
        error: Some(detail.to_string()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_bare_host_defaults_to_http() {
        let address = normalize_address("192.168.1.10:42235").unwrap();
        assert_eq!(address.base_url, "http://192.168.1.10:42235");
        assert_eq!(address.mcp_url, "http://192.168.1.10:42235/mcp");
        assert_eq!(address.host_grant, "192.168.1.10:42235");
    }

    #[test]
    fn normalize_strips_trailing_slash_and_mcp_suffix() {
        for input in [
            "https://gofer.example.com/",
            "https://gofer.example.com/mcp",
            "https://gofer.example.com/mcp/",
            "  https://gofer.example.com  ",
        ] {
            let address = normalize_address(input).unwrap();
            assert_eq!(address.base_url, "https://gofer.example.com", "{input}");
            assert_eq!(address.mcp_url, "https://gofer.example.com/mcp", "{input}");
            assert_eq!(address.host_grant, "gofer.example.com", "{input}");
        }
    }

    #[test]
    fn normalize_keeps_path_prefix() {
        let address = normalize_address("https://example.com/gofer/mcp").unwrap();
        assert_eq!(address.base_url, "https://example.com/gofer");
        assert_eq!(address.mcp_url, "https://example.com/gofer/mcp");
        assert_eq!(address.host_grant, "example.com");
    }

    #[test]
    fn normalize_rejects_bad_addresses() {
        assert!(normalize_address("").is_err());
        assert!(normalize_address("ftp://example.com").is_err());
        assert!(normalize_address("https://user:pass@example.com").is_err());
        assert!(normalize_address("https://example.com/?x=1").is_err());
        assert!(normalize_address("example.com:99999").is_err());
        assert!(normalize_address("example.com:notaport").is_err());
    }

    #[test]
    fn message_url_uses_folder_and_encodes_segments() {
        let address = normalize_address("http://host:8080").unwrap();
        assert_eq!(
            message_url(&address, "inbox", "123"),
            "http://host:8080/folder/inbox/123"
        );
        assert_eq!(
            message_url(&address, "", "123"),
            "http://host:8080/folder/inbox/123"
        );
        assert_eq!(
            message_url(&address, "a/b", "x y"),
            "http://host:8080/folder/a%2Fb/x%20y"
        );
    }

    #[test]
    fn address_list_formatting_and_email_extraction() {
        let addresses = vec![
            Address {
                name: "Bob".to_string(),
                email: "bob@example.com".to_string(),
            },
            Address {
                name: String::new(),
                email: "carol@example.com".to_string(),
            },
            Address {
                name: "No Email".to_string(),
                email: "   ".to_string(),
            },
        ];
        assert_eq!(
            format_address_list(&addresses),
            "Bob <bob@example.com>, carol@example.com, No Email"
        );
        assert_eq!(
            email_addresses(&addresses),
            vec![
                "bob@example.com".to_string(),
                "carol@example.com".to_string()
            ]
        );
    }

    #[test]
    fn parse_tool_result_prefers_structured_content() {
        let body = r#"{"jsonrpc":"2.0","id":2,"result":{
            "content":[{"type":"text","text":"{\"unread\":9}"}],
            "structuredContent":{"unread":3,"accounts":[]}
        }}"#;
        let value = parse_tool_result(body).unwrap();
        assert_eq!(value["unread"], 3);
    }

    #[test]
    fn parse_tool_result_falls_back_to_text_content() {
        let body = r#"{"jsonrpc":"2.0","id":2,"result":{
            "content":[{"type":"text","text":"{\"unread\":9,\"accounts\":[]}"}]
        }}"#;
        let value = parse_tool_result(body).unwrap();
        assert_eq!(value["unread"], 9);
    }

    #[test]
    fn parse_tool_result_reports_tool_errors() {
        let body = r#"{"jsonrpc":"2.0","id":2,"result":{
            "isError":true,
            "content":[{"type":"text","text":"this token does not allow it: it needs the \"mail.organize\" scope (Settings > AI access)"}]
        }}"#;
        let err = parse_tool_result(body).unwrap_err();
        assert!(err.is_missing_scope());
    }

    #[test]
    fn ai_access_disabled_is_detected_from_auth_detail() {
        let error = McpError::Auth(
            "invalid token: the administrator doesn't allow AI access for this account".to_string(),
        );
        assert!(error.is_ai_access_disabled());
        assert!(!error.is_missing_scope());
    }

    #[test]
    fn other_auth_errors_are_not_ai_access_disabled() {
        for detail in ["invalid token", "token expired", "forbidden"] {
            let error = McpError::Auth(detail.to_string());
            assert!(!error.is_ai_access_disabled(), "{detail}");
        }
        let tool = McpError::Tool("the administrator doesn't allow AI access".to_string());
        assert!(!tool.is_ai_access_disabled());
    }

    #[test]
    fn unsupported_list_messages_errors_are_recognized() {
        for detail in [
            "no folder with that ID (see list_folders)",
            "unknown folder",
            "unknown tool",
            "unknown account or folder to search (see list_accounts and list_folders)",
        ] {
            let error = McpError::Tool(detail.to_string());
            assert!(error.is_list_messages_unsupported(), "{detail}");
        }
    }

    #[test]
    fn other_list_messages_errors_do_not_trigger_fallback() {
        let scope = McpError::Tool(
            "this token does not allow it: it needs the \"mail.read\" scope".to_string(),
        );
        assert!(!scope.is_list_messages_unsupported());
        assert!(!McpError::Auth("invalid token".to_string()).is_list_messages_unsupported());
        assert!(!McpError::Network("offline".to_string()).is_list_messages_unsupported());
    }

    #[test]
    fn parse_tool_result_reports_json_rpc_errors() {
        let body = r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"unknown tool"}}"#;
        assert_eq!(
            parse_tool_result(body).unwrap_err(),
            McpError::Tool("unknown tool".to_string())
        );
        assert!(matches!(
            parse_tool_result("not json").unwrap_err(),
            McpError::Protocol(_)
        ));
        assert!(matches!(
            parse_tool_result(r#"{"jsonrpc":"2.0","id":2}"#).unwrap_err(),
            McpError::Protocol(_)
        ));
    }

    #[test]
    fn message_page_deserializes_gofer_shape() {
        let value: Value = serde_json::from_str(
            r#"{"messages":[{
                "id":"42","account_id":"a1","folder_id":"inbox-1",
                "date":"2026-12-14T21:03:44+08:00",
                "from":{"name":"Alice","email":"alice@example.com"},
                "to":[{"email":"me@example.com"}],
                "subject":"Hello","preview":"Hi there","read":false,
                "has_attachments":true,"thread_id":"thread-1","thread_count":3
            }],"total":1}"#,
        )
        .unwrap();
        let page: MessagePage = serde_json::from_value(value).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.messages[0].from.label(), "Alice <alice@example.com>");
        assert!(page.messages[0].has_attachments);
        assert_eq!(page.messages[0].thread_id, "thread-1");
        assert_eq!(page.messages[0].thread_count, 3);
        assert_eq!(format_date(&page.messages[0].date), "2026-12-14 21:03");
    }

    #[test]
    fn message_without_thread_fields_defaults_them() {
        let value: Value = serde_json::from_str(
            r#"{"id":"42","account_id":"a1","subject":"Hello",
                "from":{"email":"alice@example.com"},"date":"","read":false}"#,
        )
        .unwrap();
        let message: MessageSummary = serde_json::from_value(value).unwrap();
        assert!(message.thread_id.is_empty());
        assert_eq!(message.thread_count, 0);
    }

    #[test]
    fn full_message_flattens_summary_fields() {
        let value: Value = serde_json::from_str(
            r#"{"id":"42","account_id":"a1","subject":"Hello",
                "from":{"email":"alice@example.com"},"date":"",
                "read":false,"format":"text","body":"Body text"}"#,
        )
        .unwrap();
        let message: FullMessage = serde_json::from_value(value).unwrap();
        assert_eq!(message.summary.id, "42");
        assert_eq!(message.body, "Body text");
    }

    #[test]
    fn first_poll_only_establishes_baseline() {
        let seen = HashSet::new();
        let current = vec!["1".to_string(), "2".to_string()];
        let plan = plan_poll(false, &seen, &current, 20);
        assert!(plan.baseline);
        assert!(plan.notify.is_empty());
    }

    #[test]
    fn later_polls_notify_only_unseen_ids() {
        let seen: HashSet<String> = ["1".to_string(), "2".to_string()].into_iter().collect();
        let current = vec![
            "3".to_string(),
            "2".to_string(),
            "4".to_string(),
            "3".to_string(),
        ];
        let plan = plan_poll(true, &seen, &current, 20);
        assert!(!plan.baseline);
        assert_eq!(plan.notify, vec!["3".to_string(), "4".to_string()]);
    }

    #[test]
    fn notification_is_capped() {
        let seen = HashSet::new();
        let current: Vec<String> = (0..50).map(|n| n.to_string()).collect();
        let plan = plan_poll(true, &seen, &current, 20);
        assert_eq!(plan.notify.len(), 20);
    }

    #[test]
    fn settings_parsing() {
        assert!(parse_bool_setting("", true));
        assert!(!parse_bool_setting("", false));
        assert!(parse_bool_setting("true", false));
        assert!(!parse_bool_setting("false", true));
        assert_eq!(parse_interval_seconds(""), 60);
        assert_eq!(parse_interval_seconds("10"), 30);
        assert_eq!(parse_interval_seconds("120"), 120);
        assert_eq!(parse_interval_seconds("abc"), 60);
        assert_eq!(
            parse_default_message_action(""),
            DefaultMessageAction::OpenInGofer
        );
        assert_eq!(
            parse_default_message_action("open_in_gofer"),
            DefaultMessageAction::OpenInGofer
        );
        assert_eq!(
            parse_default_message_action("view_in_window"),
            DefaultMessageAction::OpenInWindow
        );
        assert_eq!(
            parse_default_message_action("mark_read_unread"),
            DefaultMessageAction::MarkReadUnread
        );
        assert_eq!(
            parse_default_message_action("unknown"),
            DefaultMessageAction::OpenInGofer
        );
    }

    #[test]
    fn query_limit_parsing() {
        assert_eq!(parse_query_limit(""), 25);
        assert_eq!(parse_query_limit("abc"), 25);
        assert_eq!(parse_query_limit("0"), 1);
        assert_eq!(parse_query_limit("50"), 50);
        assert_eq!(parse_query_limit("500"), 100);
    }

    #[test]
    fn poll_limit_parsing() {
        assert_eq!(parse_poll_limit("", 25), 100);
        assert_eq!(parse_poll_limit("abc", 25), 100);
        assert_eq!(parse_poll_limit("0", 25), 25);
        assert_eq!(parse_poll_limit("20", 25), 25);
        assert_eq!(parse_poll_limit("200", 25), 200);
        assert_eq!(parse_poll_limit("5000", 25), 1000);
        assert_eq!(parse_poll_limit("100", 100), 100);
    }

    #[test]
    fn trigger_keyword_falls_back_when_missing_or_blank() {
        assert_eq!(resolve_trigger_keyword(None), "mail");
        assert_eq!(resolve_trigger_keyword(Some("")), "mail");
        assert_eq!(resolve_trigger_keyword(Some("   ")), "mail");
        assert_eq!(resolve_trigger_keyword(Some(" inbox ")), "inbox");
    }

    #[test]
    fn open_message_query_uses_current_trigger_keyword() {
        assert_eq!(open_message_query("inbox", "42"), "inbox open 42");
        assert_eq!(open_message_query(" mail ", "42"), "mail open 42");
    }

    #[test]
    fn query_intent_defaults_to_all_and_supports_unread() {
        assert_eq!(resolve_query_intent("", "", None), QueryIntent::All);
        assert_eq!(resolve_query_intent("all", "", None), QueryIntent::All);
        assert_eq!(
            resolve_query_intent("unread", "", None),
            QueryIntent::Unread
        );
        assert_eq!(
            resolve_query_intent("  UNREAD  ", "ignored", None),
            QueryIntent::Unread
        );
    }

    #[test]
    fn query_intent_prefers_structured_hint_arguments() {
        assert_eq!(
            resolve_query_intent("search", "foo", Some("foo bar")),
            QueryIntent::Search("foo bar".to_string())
        );
        // Command-less hints still route correctly.
        assert_eq!(
            resolve_query_intent("", "foo", Some("foo bar")),
            QueryIntent::Search("foo bar".to_string())
        );
    }

    #[test]
    fn query_intent_keeps_legacy_text_fallback() {
        assert_eq!(
            resolve_query_intent("", "hello world", None),
            QueryIntent::Search("hello world".to_string())
        );
        // Attention items and older queries use the internal open text route.
        assert_eq!(
            resolve_query_intent("", "open 42", None),
            QueryIntent::Open("42".to_string())
        );
        assert_eq!(
            resolve_query_intent("search", "hello world", None),
            QueryIntent::Search("hello world".to_string())
        );
    }

    fn sample_reader_labels() -> ReaderLabels {
        ReaderLabels {
            open_in_gofer: "Open in Gofer".to_string(),
            open_conversation_in_gofer: "Open conversation in Gofer".to_string(),
            copy_subject: "Copy subject".to_string(),
            copy_sender_email: "Copy sender email".to_string(),
            copy_recipient_email: "Copy recipient email".to_string(),
            mark_read: "Mark as read".to_string(),
            mark_unread: "Mark as unread".to_string(),
            mark_thread_read: "Mark conversation as read".to_string(),
            mark_thread_unread: "Mark conversation as unread".to_string(),
            refresh: "Refresh".to_string(),
            truncated: "Truncated".to_string(),
            empty_body: "(No body)".to_string(),
            unread: "Unread".to_string(),
            thread_count: "{count} in conversation".to_string(),
            attachments: "attachment".to_string(),
            starred: "starred".to_string(),
        }
    }

    fn sample_reader_message() -> ReaderMessage {
        ReaderMessage {
            id: "42".to_string(),
            folder_id: "inbox".to_string(),
            subject: "Hello <world>".to_string(),
            from: "Alice <alice@example.com>".to_string(),
            sender_email: "alice@example.com".to_string(),
            to_line: "To: Bob <bob@example.com>, Carol <carol@example.com>".to_string(),
            cc_line: "Cc: Dave <dave@example.com>".to_string(),
            recipient_emails: vec![
                "bob@example.com".to_string(),
                "carol@example.com".to_string(),
            ],
            date: "2026-12-14 21:03".to_string(),
            account: "Work".to_string(),
            body: "**Body** with \"quotes\"\n\n- item".to_string(),
            read: false,
            starred: true,
            has_attachments: true,
            thread_count: 1,
            truncated: false,
        }
    }

    #[test]
    fn reader_document_contains_body_and_actions() {
        let labels = sample_reader_labels();
        let message = sample_reader_message();
        let document = build_reader_document(&message, &labels);
        let value: Value = serde_json::from_str(&document).unwrap();
        assert_eq!(value["version"], 1);
        assert_eq!(value["root"]["type"], "column");
        assert!(document.contains("\"$handler\":\"open_gofer\""));
        assert!(document.contains("\"$handler\":\"toggle_read\""));
        assert!(document.contains("\"$handler\":\"copy_subject\""));
        assert!(document.contains("\"$handler\":\"copy_sender_email\""));
        assert!(document.contains("Copy sender email"));
        assert!(document.contains("\"$handler\":\"copy_recipient_email\""));
        assert!(document.contains("Copy recipient email"));
        assert!(document.contains("\"$handler\":\"refresh\""));
        assert!(document.contains("To: Bob <bob@example.com>"));
        assert!(document.contains("Cc: Dave <dave@example.com>"));
        assert!(document.contains("Unread"));
        assert!(document.contains("Hello <world>"));
        let children = value["root"]["children"].as_array().unwrap();
        let subject = children
            .iter()
            .find(|node| node["key"] == "subject")
            .unwrap();
        assert_eq!(subject["props"]["selectable"], true);
        let meta = children.iter().find(|node| node["key"] == "meta").unwrap();
        assert_eq!(meta["props"]["selectable"], true);
        let to = children.iter().find(|node| node["key"] == "to").unwrap();
        assert_eq!(to["props"]["selectable"], true);
        let cc = children.iter().find(|node| node["key"] == "cc").unwrap();
        assert_eq!(cc["props"]["selectable"], true);
        let markdown = value["root"]["children"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["type"] == "scroll")
            .unwrap()["children"][0]["props"]["content"]
            .clone();
        assert_eq!(markdown, message.body);
    }

    #[test]
    fn body_format_preparation_preserves_plain_text_and_links() {
        let markdown = prepare_body("markdown", "**bold**\r\nline");
        assert_eq!(markdown, "**bold**\nline");

        let text = prepare_body(
            "text; charset=utf-8",
            "Issue #123 was closed.\n\n-- \nReply to this email or view it on Example: https://example.com/issues/123\nUnsubscribe from this thread: https://example.com/unsubscribe",
        );
        assert!(text.contains("Issue \\#123 was closed\\."));
        assert!(text.contains("\\-\\-  \n"));
        assert!(text.contains("<https://example.com/issues/123>"));
        assert!(text.contains("<https://example.com/unsubscribe>"));
        assert!(text.contains("  \n"));

        let html = prepare_body(
            "html",
            r#"<html><head><title>Ignored</title><script>ignored()</script></head><body>
            <div>Issue <a href="https://example.com/issues/123">#123</a> was closed.</div>
            <p>—<br>Reply to this email or <a href="https://example.com/issues/123">view it on Example</a> or <a href="https://example.com/unsubscribe">unsubscribe</a>.<br>You are receiving this example notification.</p>
            <p>Mobile apps are available for <a href="https://example.com/ios">iOS</a> or <a href="https://example.com/android">Android</a>.</p>
            <div style="display:none">&nbsp;</div>
            </body></html>"#,
        );
        assert!(html.contains("[#123](https://example.com/issues/123)"));
        assert!(html.contains("[view it on Example](https://example.com/issues/123)"));
        assert!(html.contains("[unsubscribe](https://example.com/unsubscribe)"));
        assert!(html.contains("[iOS](https://example.com/ios)"));
        assert!(html.contains("[Android](https://example.com/android)"));
        assert!(html.contains("You are receiving this example notification."));
        assert!(html.contains("Mobile apps are available for"));
        assert!(!html.contains("Ignored"));
        assert!(!html.contains("ignored()"));

        let unknown = prepare_body("markdown-ish", "x");
        assert_eq!(unknown, "x");
    }

    #[test]
    fn plain_text_escapes_markdown_and_links_bare_urls() {
        let text = prepare_body(
            "text",
            "1. *not italic*\nSee https://example.com/a_b for details.",
        );
        assert!(text.contains("1\\. \\*not italic\\*"));
        assert!(text.contains("<https://example.com/a_b>"));
        assert!(text.contains(" for details\\."));
    }

    #[test]
    fn reader_document_shows_conversation_controls_only_for_threads() {
        let labels = sample_reader_labels();
        let single = sample_reader_message();
        let single_document = build_reader_document(&single, &labels);
        assert!(!single_document.contains("\"key\":\"toggle_thread_read\""));
        assert!(!single_document.contains("in conversation"));
        assert!(single_document.contains("Open in Gofer"));
        assert!(!single_document.contains("Open conversation in Gofer"));

        let mut thread = sample_reader_message();
        thread.thread_count = 3;
        let thread_document = build_reader_document(&thread, &labels);
        assert!(thread_document.contains("3 in conversation"));
        assert!(thread_document.contains("\"key\":\"toggle_thread_read\""));
        assert!(thread_document.contains("Mark conversation as read"));
        assert!(thread_document.contains("Open conversation in Gofer"));
        assert!(!thread_document.contains("Open in Gofer"));
    }

    #[test]
    fn reader_document_updates_read_state_and_truncation() {
        let labels = sample_reader_labels();
        let mut message = sample_reader_message();
        message.read = true;
        message.truncated = true;
        message.body.clear();
        let document = build_reader_document(&message, &labels);
        assert!(!document.contains("\"Unread\""));
        assert!(document.contains("Mark as unread"));
        assert!(document.contains("Truncated"));
        assert!(document.contains("(No body)"));
        assert!(document.contains("\"key\":\"truncated\""));
    }

    #[test]
    fn query_intent_reports_missing_keyword() {
        assert_eq!(
            resolve_query_intent("search", "", None),
            QueryIntent::InvalidArgument(ArgumentError::MissingKeyword)
        );
        assert_eq!(
            resolve_query_intent("search", "  ", Some("  ")),
            QueryIntent::InvalidArgument(ArgumentError::MissingKeyword)
        );
    }

    fn sample_widget_message(id: &str, read: bool, thread_count: i64) -> MessageSummary {
        MessageSummary {
            id: id.to_string(),
            account_id: "acc-1".to_string(),
            folder_id: "inbox/1".to_string(),
            date: "2026-12-14T21:03:44+08:00".to_string(),
            from: Address {
                name: "Alice".to_string(),
                email: "alice@example.com".to_string(),
            },
            subject: "Hello".to_string(),
            preview: "Hi".to_string(),
            read,
            starred: true,
            has_attachments: true,
            thread_count,
            ..Default::default()
        }
    }

    fn assert_widget_refs_resolve(snapshot: &WidgetSnapshot) {
        let action_list = snapshot.actions.as_deref().unwrap_or(&[]);
        let action_ids: HashSet<&str> = action_list
            .iter()
            .map(|action| action.id.as_str())
            .collect();
        assert_eq!(action_ids.len(), action_list.len(), "duplicate action id");
        for action in action_list {
            assert!(!action.title.trim().is_empty(), "empty action title");
        }
        for id in snapshot.card_action_ids.iter().flatten() {
            assert!(action_ids.contains(id.as_str()), "unknown card action {id}");
        }
        let mut item_ids = HashSet::new();
        for item in snapshot.items.iter().flatten() {
            if !item.id.is_empty() {
                assert!(item_ids.insert(item.id.as_str()), "duplicate item id");
            }
            if let Some(action_id) = &item.action_id {
                assert!(action_ids.contains(action_id.as_str()));
            }
            for id in item.action_ids.iter().flatten() {
                assert!(action_ids.contains(id.as_str()), "unknown item action {id}");
            }
        }
        let mut metric_ids = HashSet::new();
        for metric in snapshot.stats.iter().flatten() {
            if let Some(id) = &metric.id {
                assert!(metric_ids.insert(id.as_str()), "duplicate metric id");
            }
            for id in metric.action_ids.iter().flatten() {
                assert!(action_ids.contains(id.as_str()));
            }
        }
    }

    #[test]
    fn widget_list_settings_parse_and_clamp() {
        assert_eq!(parse_widget_limit(""), 3);
        assert_eq!(parse_widget_limit("abc"), 3);
        assert_eq!(parse_widget_limit("0"), 1);
        assert_eq!(parse_widget_limit("12"), 12);
        assert_eq!(parse_widget_limit("50"), 12);

        let mut settings = HashMap::new();
        assert_eq!(
            parse_widget_list_settings(&settings),
            WidgetListSettings::default()
        );
        settings.insert("unread_only".to_string(), "false".to_string());
        settings.insert("limit".to_string(), "3".to_string());
        assert_eq!(
            parse_widget_list_settings(&settings),
            WidgetListSettings {
                unread_only: false,
                limit: 3
            }
        );
    }

    #[test]
    fn widget_action_ids_round_trip_and_reject_malformed() {
        assert_eq!(
            parse_widget_action_id(ACTION_OPEN_GOFER),
            Some(WidgetActionId::OpenGofer)
        );
        assert_eq!(
            parse_widget_action_id(ACTION_OPEN_UNREAD_QUERY),
            Some(WidgetActionId::OpenUnreadQuery)
        );
        assert_eq!(
            parse_widget_action_id(ACTION_OPEN_ALL_QUERY),
            Some(WidgetActionId::OpenAllQuery)
        );
        assert_eq!(
            parse_widget_action_id(ACTION_APPROVE_NETWORK),
            Some(WidgetActionId::ApproveNetwork)
        );

        let open = encode_open_message_action("inbox/1", "msg id 42");
        assert_eq!(
            parse_widget_action_id(&open),
            Some(WidgetActionId::OpenMessage {
                folder_id: "inbox/1".to_string(),
                message_id: "msg id 42".to_string(),
            })
        );
        let reader = encode_reader_action("消息 1");
        assert_eq!(
            parse_widget_action_id(&reader),
            Some(WidgetActionId::OpenReader {
                message_id: "消息 1".to_string(),
            })
        );
        for (read, thread) in [(true, false), (false, false), (true, true), (false, true)] {
            let encoded = encode_mark_action("msg/1", read, thread);
            assert_eq!(
                parse_widget_action_id(&encoded),
                Some(WidgetActionId::MarkMessage {
                    message_id: "msg/1".to_string(),
                    read,
                    thread,
                })
            );
        }

        for malformed in [
            "",
            "open",
            "open/onlyfolder",
            "open/folder/",
            "reader/",
            "mark-read/",
            "mark-read/%ZZ",
            "mark-read/%",
            "unknown/1",
            "save/1",
        ] {
            assert_eq!(parse_widget_action_id(malformed), None, "{malformed}");
        }
    }

    #[test]
    fn unread_query_and_short_date() {
        assert_eq!(unread_query("mail"), "mail unread");
        assert_eq!(unread_query("  收件 "), "收件 unread");
        assert_eq!(unread_query("  "), "mail unread");
        assert_eq!(all_query("mail"), "mail all");
        assert_eq!(all_query("  收件 "), "收件 all");
        assert_eq!(all_query("  "), "mail all");
        assert_eq!(
            format_short_date("2026-12-14T21:03:44+08:00"),
            "12-14 21:03"
        );
        assert_eq!(format_short_date("not a date"), "not a date");
    }

    #[test]
    fn unread_account_stats_filters_sorts_and_falls_back() {
        let summary = UnreadSummary {
            unread: 13,
            accounts: vec![
                UnreadAccount {
                    account_id: "a".to_string(),
                    name: "Work".to_string(),
                    unread: 3,
                    folders: vec![],
                },
                UnreadAccount {
                    account_id: "zero".to_string(),
                    name: "Zero".to_string(),
                    unread: 0,
                    folders: vec![],
                },
                UnreadAccount {
                    account_id: "b".to_string(),
                    name: "  ".to_string(),
                    unread: 9,
                    folders: vec![],
                },
                UnreadAccount {
                    account_id: "".to_string(),
                    name: "".to_string(),
                    unread: 1,
                    folders: vec![],
                },
            ],
        };
        let rows = unread_account_stats(&summary);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].label, "b");
        assert_eq!(rows[0].unread, 9);
        assert_eq!(rows[1].label, "Work");
        assert_eq!(rows[1].unread, 3);
        assert_eq!(rows[2].label, rows[2].id);
        assert_eq!(rows[2].unread, 1);
        assert!(rows.iter().all(|row| row.unread > 0));
    }

    #[test]
    fn unread_list_snapshot_builds_items_actions_and_empty_state() {
        let accounts: HashMap<String, String> = [("acc-1".to_string(), "Work".to_string())]
            .into_iter()
            .collect();
        let messages = vec![
            sample_widget_message("m1", false, 3),
            sample_widget_message("m1", false, 3),
            sample_widget_message("m2", true, 1),
        ];
        let snapshot = build_unread_list_snapshot(&UnreadListSnapshotInput {
            instance_id: "list-1",
            messages: &messages,
            accounts: &accounts,
            unread_only: false,
            limit: 1,
            title_accessory: "2 unread".to_string(),
            thread_count_pattern: "{count} in conversation",
            default_action: DefaultMessageAction::OpenInGofer,
        });
        assert_eq!(snapshot.instance_id, "list-1");
        assert_eq!(
            snapshot.title_accessory.as_ref().unwrap()[0].text,
            "2 unread"
        );
        let items = snapshot.items.as_ref().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "m1");
        assert_eq!(items[0].title, "Hello");
        let accessories = items[0].accessories.as_ref().unwrap();
        assert!(accessories
            .iter()
            .any(|span| span.text == "3 in conversation"));
        assert!(accessories.iter().any(|span| span.text == "12-14 21:03"));
        assert!(accessories.iter().any(|span| span.text == "Work"));
        assert!(accessories
            .iter()
            .any(|span| span.text == "i18n:tail_unread"));
        let ids = items[0].action_ids.as_ref().unwrap();
        assert!(ids.iter().any(|id| id.starts_with("mark-thread-read/")));
        assert_eq!(items[0].action_id.as_deref(), Some(ids[0].as_str()));
        assert_widget_refs_resolve(&snapshot);

        let read_messages = vec![sample_widget_message("m2", true, 1)];
        let read_snapshot = build_unread_list_snapshot(&UnreadListSnapshotInput {
            instance_id: "list-2",
            messages: &read_messages,
            accounts: &accounts,
            unread_only: true,
            limit: 8,
            title_accessory: "0 unread".to_string(),
            thread_count_pattern: "{count} in conversation",
            default_action: DefaultMessageAction::OpenInGofer,
        });
        let read_item = &read_snapshot.items.as_ref().unwrap()[0];
        assert!(read_item
            .action_ids
            .as_ref()
            .unwrap()
            .iter()
            .any(|id| id.starts_with("mark-unread/")));
        assert!(!read_item
            .accessories
            .as_ref()
            .unwrap()
            .iter()
            .any(|span| span.text == "i18n:tail_unread"));
        assert_widget_refs_resolve(&read_snapshot);

        let empty = build_unread_list_snapshot(&UnreadListSnapshotInput {
            instance_id: "list-3",
            messages: &[],
            accounts: &accounts,
            unread_only: true,
            limit: 8,
            title_accessory: "0 unread".to_string(),
            thread_count_pattern: "{count} in conversation",
            default_action: DefaultMessageAction::OpenInGofer,
        });
        assert!(empty.items.as_ref().unwrap().is_empty());
        assert_eq!(
            empty.empty_state.as_ref().unwrap().title,
            "i18n:widget_empty_unread_title"
        );
        assert_widget_refs_resolve(&empty);

        let all_empty = build_unread_list_snapshot(&UnreadListSnapshotInput {
            instance_id: "list-4",
            messages: &[],
            accounts: &accounts,
            unread_only: false,
            limit: 8,
            title_accessory: "0 unread".to_string(),
            thread_count_pattern: "{count} in conversation",
            default_action: DefaultMessageAction::OpenInGofer,
        });
        assert_eq!(
            all_empty.empty_state.as_ref().unwrap().title,
            "i18n:widget_empty_all_title"
        );
    }

    #[test]
    fn unread_list_snapshot_uses_configured_default_action() {
        let accounts: HashMap<String, String> = [("acc-1".to_string(), "Work".to_string())]
            .into_iter()
            .collect();
        let messages = vec![
            sample_widget_message("m1", false, 1),
            sample_widget_message("m2", true, 1),
        ];
        let snapshot_for = |default_action| {
            build_unread_list_snapshot(&UnreadListSnapshotInput {
                instance_id: "list-default",
                messages: &messages,
                accounts: &accounts,
                unread_only: false,
                limit: 8,
                title_accessory: "1 unread".to_string(),
                thread_count_pattern: "{count} in conversation",
                default_action,
            })
        };

        let open_snapshot = snapshot_for(DefaultMessageAction::OpenInGofer);
        let open_items = open_snapshot.items.as_ref().unwrap();
        let open_default = open_items[0]
            .action_ids
            .as_ref()
            .unwrap()
            .first()
            .cloned()
            .unwrap();
        assert!(open_default.starts_with("open/"));
        assert_eq!(
            open_items[0].action_id.as_deref(),
            Some(open_default.as_str())
        );

        let window_snapshot = snapshot_for(DefaultMessageAction::OpenInWindow);
        let window_items = window_snapshot.items.as_ref().unwrap();
        for item in window_items {
            assert_eq!(
                item.action_ids
                    .as_ref()
                    .unwrap()
                    .first()
                    .map(String::as_str),
                item.action_id.as_deref()
            );
        }
        assert_eq!(window_items[0].action_id.as_deref(), Some("reader/m1"));
        assert_eq!(window_items[1].action_id.as_deref(), Some("reader/m2"));

        let mark_snapshot = snapshot_for(DefaultMessageAction::MarkReadUnread);
        let mark_items = mark_snapshot.items.as_ref().unwrap();
        for item in mark_items {
            assert_eq!(
                item.action_ids
                    .as_ref()
                    .unwrap()
                    .first()
                    .map(String::as_str),
                item.action_id.as_deref()
            );
        }
        assert_eq!(mark_items[0].action_id.as_deref(), Some("mark-read/m1"));
        assert_eq!(mark_items[1].action_id.as_deref(), Some("mark-unread/m2"));
    }

    #[test]
    fn unread_summary_snapshot_builds_metrics_and_empty_state() {
        let zero = UnreadSummary {
            unread: 0,
            accounts: vec![UnreadAccount {
                account_id: "a".to_string(),
                name: "Work".to_string(),
                unread: 0,
                folders: vec![],
            }],
        };
        let empty = build_unread_summary_snapshot(&UnreadSummarySnapshotInput {
            instance_id: "stats-1",
            summary: &zero,
            fetched_at_ms: Some(123),
        });
        assert!(empty.stats.as_ref().unwrap().is_empty());
        assert_eq!(
            empty.empty_state.as_ref().unwrap().title,
            "i18n:widget_empty_unread_title"
        );
        assert_eq!(empty.updated_at_ms, Some(123));
        assert_widget_refs_resolve(&empty);

        let summary = UnreadSummary {
            unread: 12,
            accounts: vec![
                UnreadAccount {
                    account_id: "a".to_string(),
                    name: "Work".to_string(),
                    unread: 3,
                    folders: vec![],
                },
                UnreadAccount {
                    account_id: "b".to_string(),
                    name: "Personal".to_string(),
                    unread: 9,
                    folders: vec![],
                },
            ],
        };
        let snapshot = build_unread_summary_snapshot(&UnreadSummarySnapshotInput {
            instance_id: "stats-2",
            summary: &summary,
            fetched_at_ms: Some(456),
        });
        assert!(snapshot.empty_state.is_none());
        let stats = snapshot.stats.as_ref().unwrap();
        assert_eq!(stats.len(), 3);
        assert_eq!(stats[0].id.as_deref(), Some("total"));
        assert_eq!(stats[0].label.as_deref(), Some("i18n:widget_unread_total"));
        assert_eq!(stats[0].value.as_deref(), Some("12"));
        assert_eq!(stats[1].label.as_deref(), Some("Personal"));
        assert_eq!(stats[1].value.as_deref(), Some("9"));
        assert_eq!(stats[2].label.as_deref(), Some("Work"));
        assert_widget_refs_resolve(&snapshot);
    }

    #[test]
    fn mail_count_snapshot_shows_unread_and_total_together() {
        let zero = build_mail_count_snapshot(&MailCountSnapshotInput {
            instance_id: "count-1",
            unread: 0,
            total: 42,
            fetched_at_ms: Some(123),
        });
        assert!(zero.empty_state.is_none());
        assert_eq!(zero.updated_at_ms, Some(123));
        let stats = zero.stats.as_ref().unwrap();
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].id.as_deref(), Some("unread"));
        assert_eq!(stats[0].label.as_deref(), Some(I18N_COUNT_UNREAD));
        assert_eq!(stats[0].value.as_deref(), Some("0"));
        assert!(stats[0].icon.is_none());
        assert_eq!(stats[1].id.as_deref(), Some("total"));
        assert_eq!(stats[1].label.as_deref(), Some(I18N_COUNT_TOTAL));
        assert_eq!(stats[1].value.as_deref(), Some("42"));
        assert!(stats[1].icon.is_none());
        assert_eq!(
            zero.card_action_ids.as_ref().unwrap(),
            &vec![
                ACTION_OPEN_UNREAD_QUERY.to_string(),
                ACTION_OPEN_ALL_QUERY.to_string(),
                ACTION_OPEN_GOFER.to_string()
            ]
        );
        assert_widget_refs_resolve(&zero);

        let negative = build_mail_count_snapshot(&MailCountSnapshotInput {
            instance_id: "count-2",
            unread: -1,
            total: -3,
            fetched_at_ms: None,
        });
        let stats = negative.stats.as_ref().unwrap();
        assert_eq!(stats[0].value.as_deref(), Some("0"));
        assert_eq!(stats[1].value.as_deref(), Some("0"));
        assert_widget_refs_resolve(&negative);
    }

    #[test]
    fn widget_guidance_and_error_snapshots() {
        let blocked = widget_guidance_snapshot("i1", "Network access needed", Some("host"), true);
        assert_eq!(
            blocked.card_action_ids.as_ref().unwrap(),
            &vec![ACTION_APPROVE_NETWORK.to_string()]
        );
        assert_eq!(
            blocked.actions.as_ref().unwrap()[0].title,
            "i18n:action_approve_network"
        );
        assert!(blocked.empty_state.is_some());
        assert_widget_refs_resolve(&blocked);

        let guidance = widget_guidance_snapshot("i1", "Gofer isn't set up", None, false);
        assert!(guidance.actions.as_ref().unwrap().is_empty());
        assert!(guidance.card_action_ids.as_ref().unwrap().is_empty());
        assert_widget_refs_resolve(&guidance);

        let error = widget_error_snapshot("i1", "offline");
        assert_eq!(error.error.as_deref(), Some("offline"));
        assert!(error.empty_state.is_none());
    }
}
