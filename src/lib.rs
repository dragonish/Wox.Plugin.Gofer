//! Gofer new-mail integration for Wox (pure WASM / Rust SDK).
//
//! The plugin polls Gofer's MCP server (`POST {base}/mcp`, bearer token,
//! stateless JSON responses) from a persistent repeating alarm, pushes
//! each new unread message into Wox's attention inbox, and offers
//! `mail` queries for the unread list, search and single messages.

mod pure;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use pure::{
    all_query, build_mail_count_snapshot, build_reader_document, build_unread_list_snapshot,
    build_unread_summary_snapshot, email_addresses, format_address_list, format_date,
    json_rpc_notification, json_rpc_request, message_url, normalize_address, open_message_query,
    parse_bool_setting, parse_default_message_action, parse_interval_seconds, parse_poll_limit,
    parse_query_limit, parse_tool_result, parse_widget_action_id, parse_widget_list_settings,
    plan_poll, prepare_body, resolve_query_intent, resolve_trigger_keyword, unread_query,
    widget_error_snapshot, widget_guidance_snapshot, AccountList, ArgumentError,
    DefaultMessageAction, FullMessage, GoferAddress, MailCountSnapshotInput, McpError, MessagePage,
    MessageSummary, QueryIntent, ReaderLabels, ReaderMessage, UnreadListSnapshotInput,
    UnreadSummary, UnreadSummarySnapshotInput, WidgetActionId, WidgetListSettings,
    WIDGET_MAIL_COUNT, WIDGET_UNREAD_MAIL, WIDGET_UNREAD_SUMMARY,
};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use wox_plugin::{
    export_wox_plugin, AttentionAction, ClearAlarmOption, Context, CopyParams, CreateAlarmOption,
    DbExecOption, DbQueryOption, DbScope, DbStatement, GetWidgetSnapshotsOption,
    GetWidgetSnapshotsResult, HttpFetchOption, InitParams, ListNetworkPermissionsOption, LogLevel,
    MarkAttentionReadOption, NetworkPermissionRequestOption, OpenUrlOption, PlainQuery,
    PluginAlarm, PluginResult, PushAttentionRequest, Query, QueryResponse, QueryResult,
    QueryResultTail, RefreshQueryParam, RunWidgetActionOption, RunWidgetActionResult,
    SetSettingOption, ShowToastMsgOption, ToastMsgAction, WidgetReason, WidgetSnapshot, WoxApi,
    WoxImage, WoxPlugin, WoxPreview,
};

const ALARM_NAME: &str = "gofer-poll";
const DB_NAME: &str = "gofer";
const ICON_PATH: &str = "images/app.svg";
const ACTION_ICON_OPEN: &str = "images/open.svg";
const ACTION_ICON_COPY: &str = "images/copy.svg";
const ACTION_ICON_VIEW_IN_WINDOW: &str = "images/view-in-window.svg";
const ACTION_ICON_MARK_READ: &str = "images/mark-read.svg";
const ACTION_ICON_MARK_UNREAD: &str = "images/mark-unread.svg";
const ACTION_ICON_APPROVE_NETWORK: &str = "images/approve-network.svg";
/// Cap attention items per poll so a bulk import cannot flood the inbox.
const NOTIFY_CAP: usize = 20;
/// Above this many new messages, one summary toast replaces per-mail toasts.
const TOAST_SUMMARY_THRESHOLD: usize = 3;
/// Body size requested by the standalone reader window.
const READER_MAX_CHARS: usize = 20_000;

const KEY_BASE_URL: &str = "base_url";
const KEY_TOKEN: &str = "token";
const KEY_INTERVAL: &str = "poll_interval_seconds";
const KEY_QUERY_LIMIT: &str = "query_limit";
const KEY_POLL_LIMIT: &str = "poll_limit";
const KEY_PUSH_ATTENTION: &str = "push_attention";
const KEY_SHOW_TOAST: &str = "show_toast";
const KEY_DEFAULT_ACTION: &str = "default_message_action";
const KEY_TRIGGER_KEYWORD: &str = "trigger_keyword";

#[derive(Debug, Clone)]
struct Config {
    address: GoferAddress,
    token: String,
    interval_seconds: u64,
    query_limit: usize,
    poll_limit: usize,
    push_attention: bool,
    show_toast: bool,
    default_action: DefaultMessageAction,
}

fn tr(ctx: &Context, api: &WoxApi, key: &str) -> String {
    let text = api.get_translation(ctx, key);
    if text.is_empty() {
        key.to_string()
    } else {
        text
    }
}

fn trf(ctx: &Context, api: &WoxApi, key: &str, replacements: &[(&str, String)]) -> String {
    let mut text = tr(ctx, api, key);
    for (placeholder, value) in replacements {
        text = text.replace(placeholder, value);
    }
    text
}

fn icon() -> WoxImage {
    WoxImage::relative_path(ICON_PATH)
}

fn action_icon(path: &str) -> WoxImage {
    WoxImage::relative_path(path)
}

/// Load settings. Returns `None` plus a user-facing reason when the
/// address or token is missing/invalid.
fn load_config(ctx: &Context, api: &WoxApi) -> Result<Config, McpError> {
    let base_url = api.get_setting(ctx, KEY_BASE_URL);
    let token = api.get_setting(ctx, KEY_TOKEN).trim().to_string();
    if base_url.trim().is_empty() || token.is_empty() {
        return Err(McpError::NotConfigured);
    }
    let address = normalize_address(&base_url).map_err(McpError::Protocol)?;
    let query_limit = parse_query_limit(&api.get_setting(ctx, KEY_QUERY_LIMIT));
    let poll_limit = parse_poll_limit(&api.get_setting(ctx, KEY_POLL_LIMIT), query_limit);
    Ok(Config {
        address,
        token,
        interval_seconds: parse_interval_seconds(&api.get_setting(ctx, KEY_INTERVAL)),
        query_limit,
        poll_limit,
        push_attention: parse_bool_setting(&api.get_setting(ctx, KEY_PUSH_ATTENTION), true),
        show_toast: parse_bool_setting(&api.get_setting(ctx, KEY_SHOW_TOAST), true),
        default_action: parse_default_message_action(&api.get_setting(ctx, KEY_DEFAULT_ACTION)),
    })
}

/// Re-save the token as a machine-local setting so it stays out of Wox
/// cloud sync. SettingDefinitions cannot declare `isLocal`, and the
/// settings UI saves syncable values, so the plugin flips the stored
/// record to local whenever it sees the token. Re-saving the same value
/// does not retrigger the setting-changed callback.
fn localize_token(ctx: &Context, api: &WoxApi) {
    let token = api.get_setting(ctx, KEY_TOKEN);
    if !token.trim().is_empty() {
        api.set_setting(ctx, SetSettingOption::new(KEY_TOKEN, token).is_local(true));
    }
}

// ---- MCP client over http_fetch ----

struct McpClient<'a> {
    ctx: &'a Context,
    api: &'a WoxApi,
    config: &'a Config,
    next_id: u64,
}

impl<'a> McpClient<'a> {
    fn new(ctx: &'a Context, api: &'a WoxApi, config: &'a Config) -> Self {
        Self {
            ctx,
            api,
            config,
            next_id: 1,
        }
    }

    /// Run the initialize handshake. Gofer's server is stateless, so the
    /// handshake is not strictly required between calls, but doing it
    /// once per batch keeps us a well-behaved MCP client.
    fn connect(&mut self) -> Result<(), McpError> {
        let id = self.take_id();
        let body = json_rpc_request(
            id,
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "wox-plugin-gofer", "version": env!("CARGO_PKG_VERSION")},
            }),
        );
        let response = self.post(&body)?;
        // Surface JSON-RPC level errors from initialize as well.
        let root: Value = serde_json::from_str(&response)
            .map_err(|err| McpError::Protocol(format!("invalid JSON response: {err}")))?;
        if let Some(error) = root.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("initialize failed");
            return Err(McpError::Tool(message.to_string()));
        }
        // Notification: no response body is expected (202 Accepted).
        let _ = self.post(&json_rpc_notification("notifications/initialized"));
        Ok(())
    }

    fn call_tool<T: DeserializeOwned>(
        &mut self,
        name: &str,
        arguments: Value,
    ) -> Result<T, McpError> {
        let id = self.take_id();
        let body = json_rpc_request(
            id,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        );
        let response = self.post(&body)?;
        let value = parse_tool_result(&response)?;
        serde_json::from_value(value)
            .map_err(|err| McpError::Protocol(format!("unexpected {name} result shape: {err}")))
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn post(&self, body: &str) -> Result<String, McpError> {
        let option = HttpFetchOption::new(self.config.address.mcp_url.clone())
            .method("POST")
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("Authorization", format!("Bearer {}", self.config.token))
            .body(body.to_string())
            .timeout_ms(15_000);
        let result = self.api.http_fetch(self.ctx, option);

        if !result.blocked_host.is_empty()
            || matches!(
                result.err_code,
                wox_plugin::HttpFetchErrorCode::PermissionDenied
            )
        {
            let host = if result.blocked_host.is_empty() {
                self.config.address.host_grant.clone()
            } else {
                result.blocked_host.clone()
            };
            return Err(McpError::PermissionBlocked {
                host,
                detail: result.err_msg,
            });
        }
        if !result.success {
            return Err(McpError::Network(if result.err_msg.is_empty() {
                "request failed".to_string()
            } else {
                result.err_msg
            }));
        }
        match result.status_code {
            200..=299 => Ok(result.body),
            401 | 403 => Err(McpError::Auth(truncate(&result.body, 200))),
            status => Err(McpError::Http {
                status,
                detail: truncate(&result.body, 200),
            }),
        }
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        format!("{}…", trimmed.chars().take(max_chars).collect::<String>())
    }
}

/// Human-readable, localized explanation of an MCP failure.
fn describe_error(ctx: &Context, api: &WoxApi, error: &McpError) -> String {
    match error {
        McpError::NotConfigured => tr(ctx, api, "error_not_configured"),
        McpError::Auth(_) if error.is_ai_access_disabled() => {
            tr(ctx, api, "error_ai_access_disabled")
        }
        McpError::Auth(_) => tr(ctx, api, "error_auth"),
        McpError::PermissionBlocked { host, .. } => trf(
            ctx,
            api,
            "error_permission_blocked",
            &[("{host}", host.clone())],
        ),
        McpError::Network(detail) => {
            trf(ctx, api, "error_network", &[("{detail}", detail.clone())])
        }
        McpError::Http { status, detail } => trf(
            ctx,
            api,
            "error_http",
            &[
                ("{status}", status.to_string()),
                ("{detail}", detail.clone()),
            ],
        ),
        McpError::Tool(detail) if error.is_missing_scope() => trf(
            ctx,
            api,
            "error_missing_scope",
            &[("{detail}", detail.clone())],
        ),
        McpError::Tool(detail) | McpError::Protocol(detail) => {
            trf(ctx, api, "error_tool", &[("{detail}", detail.clone())])
        }
    }
}

// ---- network permission ----

/// Ask Wox to approve the Gofer host when it is not approved yet.
/// Only call this from user-visible moments (query, setting change),
/// never from the alarm.
fn ensure_network_permission(ctx: &Context, api: &WoxApi, config: &Config) {
    let host = &config.address.host_grant;
    let listed = api.list_network_permissions(ctx, ListNetworkPermissionsOption::default());
    let approved = listed
        .manifest_hosts
        .iter()
        .chain(listed.granted_hosts.iter())
        .any(|granted| granted.eq_ignore_ascii_case(host));
    if !approved {
        api.request_network_permission(
            ctx,
            NetworkPermissionRequestOption::new(vec![host.clone()]).with_reason(tr(
                ctx,
                api,
                "network_permission_reason",
            )),
        );
    }
}

// ---- alarm ----

/// Create the repeating poll alarm when missing or when the interval
/// changed. Re-creating on every init would keep pushing the next poll
/// back, so an existing alarm with the right period is left alone
/// unless `force` is set (interval setting changed).
fn ensure_alarm(ctx: &Context, api: &WoxApi, force: bool) {
    match load_config(ctx, api) {
        Ok(config) => {
            let period_ms = (config.interval_seconds * 1000) as i64;
            if !force {
                let existing = api.get_alarm(ctx, wox_plugin::GetAlarmOption::new(ALARM_NAME));
                if existing.found {
                    if let Some(alarm) = existing.alarm {
                        if alarm.period_ms == period_ms {
                            return;
                        }
                    }
                }
            }
            let result = api.create_alarm(ctx, CreateAlarmOption::repeating(ALARM_NAME, period_ms));
            if !result.success {
                api.log(
                    ctx,
                    LogLevel::Error,
                    format!("gofer: create alarm failed: {}", result.err_msg),
                );
            }
        }
        Err(_) => {
            // Not configured: nothing to poll. The alarm is created when
            // the settings become valid (setting change or next query).
            api.clear_alarm(ctx, ClearAlarmOption::new(ALARM_NAME));
        }
    }
}

// ---- seen-message storage (plugin SQLite, durable scope) ----

fn db_exec(ctx: &Context, api: &WoxApi, sql: &str, args: Vec<Value>) -> bool {
    let result = api.db_exec(
        ctx,
        DbExecOption::new(DB_NAME, sql)
            .args(args)
            .scope(DbScope::Data),
    );
    if !result.success {
        api.log(
            ctx,
            LogLevel::Error,
            format!("gofer: db exec failed: {}", result.err_msg),
        );
    }
    result.success
}

fn db_init(ctx: &Context, api: &WoxApi) {
    let result = api.db_exec(
        ctx,
        DbExecOption::batch(
            DB_NAME,
            vec![
                DbStatement::new(
                    "CREATE TABLE IF NOT EXISTS seen_messages (id TEXT PRIMARY KEY)",
                    vec![],
                ),
                DbStatement::new(
                    "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
                    vec![],
                ),
            ],
        )
        .scope(DbScope::Data),
    );
    if !result.success {
        api.log(
            ctx,
            LogLevel::Error,
            format!("gofer: db init failed: {}", result.err_msg),
        );
    }
}

fn meta_get(ctx: &Context, api: &WoxApi, key: &str) -> Option<String> {
    let result = api.db_query(
        ctx,
        DbQueryOption::new(DB_NAME, "SELECT value FROM meta WHERE key = ?")
            .args(vec![json!(key)])
            .scope(DbScope::Data),
    );
    result
        .rows
        .first()
        .and_then(|row| row.first())
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn meta_set(ctx: &Context, api: &WoxApi, key: &str, value: &str) {
    db_exec(
        ctx,
        api,
        "INSERT INTO meta (key, value) VALUES (?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        vec![json!(key), json!(value)],
    );
}

fn seen_ids(ctx: &Context, api: &WoxApi) -> HashSet<String> {
    let result = api.db_query(
        ctx,
        DbQueryOption::new(DB_NAME, "SELECT id FROM seen_messages")
            .max_rows(5000)
            .scope(DbScope::Data),
    );
    result
        .rows
        .iter()
        .filter_map(|row| row.first().and_then(Value::as_str).map(str::to_string))
        .collect()
}

fn record_seen(ctx: &Context, api: &WoxApi, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let rows: Vec<Vec<Value>> = ids.iter().map(|id| vec![json!(id)]).collect();
    let result = api.db_exec(
        ctx,
        DbExecOption::batch(
            DB_NAME,
            vec![
                DbStatement::with_rows("INSERT OR IGNORE INTO seen_messages (id) VALUES (?)", rows),
                // Keep the table bounded; rowid order is insertion order.
                DbStatement::new(
                    "DELETE FROM seen_messages WHERE rowid NOT IN \
                     (SELECT rowid FROM seen_messages ORDER BY rowid DESC LIMIT 1000)",
                    vec![],
                ),
            ],
        )
        .scope(DbScope::Data),
    );
    if !result.success {
        api.log(
            ctx,
            LogLevel::Error,
            format!("gofer: record seen failed: {}", result.err_msg),
        );
    }
}

// ---- account labels ----

fn account_labels(client: &mut McpClient) -> HashMap<String, String> {
    let mut labels = HashMap::new();
    if let Ok(list) = client.call_tool::<AccountList>("list_accounts", json!({})) {
        for account in list.accounts {
            let label = if account.name.trim().is_empty() {
                account.email.clone()
            } else {
                account.name.clone()
            };
            labels.insert(account.id, label);
        }
    }
    labels
}

fn account_label(labels: &HashMap<String, String>, message: &MessageSummary) -> String {
    labels
        .get(&message.account_id)
        .cloned()
        .unwrap_or_else(|| message.account_id.clone())
}

fn subject_or_placeholder(ctx: &Context, api: &WoxApi, message: &MessageSummary) -> String {
    if message.subject.trim().is_empty() {
        tr(ctx, api, "no_subject")
    } else {
        message.subject.clone()
    }
}

fn message_subtitle(labels: &HashMap<String, String>, message: &MessageSummary) -> String {
    let mut parts = vec![message.from.label()];
    let account = account_label(labels, message);
    if !account.is_empty() {
        parts.push(account);
    }
    let date = format_date(&message.date);
    if !date.is_empty() {
        parts.push(date);
    }
    parts.join(" · ")
}

// ---- result construction ----

fn open_in_gofer_action(
    ctx: &Context,
    api: &WoxApi,
    config: &Config,
    message: &MessageSummary,
    is_default: bool,
) -> wox_plugin::QueryResultAction {
    let url = message_url(&config.address, &message.folder_id, &message.id);
    let name = tr(
        ctx,
        api,
        if message.thread_count > 1 {
            "action_open_conversation_in_gofer"
        } else {
            "action_open_in_gofer"
        },
    );
    api.action(ctx, name, move |ctx, api, _| {
        let result = api.open_url(ctx, OpenUrlOption::new(url.clone()));
        if !result.success {
            api.show_toast_msg(
                ctx,
                ShowToastMsgOption::new(result.err_msg).title(tr(ctx, api, "toast_open_failed")),
            );
        }
    })
    .with_default(is_default)
    .with_icon(action_icon(ACTION_ICON_OPEN))
}

fn reader_labels(ctx: &Context, api: &WoxApi) -> ReaderLabels {
    ReaderLabels {
        open_in_gofer: tr(ctx, api, "action_open_in_gofer"),
        open_conversation_in_gofer: tr(ctx, api, "action_open_conversation_in_gofer"),
        copy_subject: tr(ctx, api, "action_copy_subject"),
        copy_sender_email: tr(ctx, api, "action_copy_sender_email"),
        copy_recipient_email: tr(ctx, api, "action_copy_recipient_email"),
        mark_read: tr(ctx, api, "action_mark_read"),
        mark_unread: tr(ctx, api, "action_mark_unread"),
        mark_thread_read: tr(ctx, api, "action_mark_thread_read"),
        mark_thread_unread: tr(ctx, api, "action_mark_thread_unread"),
        refresh: tr(ctx, api, "action_refresh"),
        truncated: tr(ctx, api, "reader_truncated"),
        empty_body: tr(ctx, api, "reader_empty_body"),
        unread: tr(ctx, api, "tail_unread"),
        thread_count: tr(ctx, api, "tail_thread_count"),
        attachments: "📎".to_string(),
        starred: "★".to_string(),
    }
}

fn reader_message_from_full(
    ctx: &Context,
    api: &WoxApi,
    full: &FullMessage,
    accounts: &HashMap<String, String>,
) -> ReaderMessage {
    let summary = &full.summary;
    let account = accounts
        .get(&summary.account_id)
        .cloned()
        .unwrap_or_else(|| summary.account_id.clone());
    let to = format_address_list(&summary.to);
    let cc = format_address_list(&full.cc);
    let to_line = if to.is_empty() {
        String::new()
    } else {
        trf(ctx, api, "preview_to", &[("{value}", to)])
    };
    let cc_line = if cc.is_empty() {
        String::new()
    } else {
        trf(ctx, api, "preview_cc", &[("{value}", cc)])
    };
    let body = prepare_body(&full.format, &full.body);
    ReaderMessage {
        id: summary.id.clone(),
        folder_id: summary.folder_id.clone(),
        subject: subject_or_placeholder(ctx, api, summary),
        from: summary.from.label(),
        sender_email: summary.from.email.trim().to_string(),
        to_line,
        cc_line,
        recipient_emails: email_addresses(&summary.to),
        date: format_date(&summary.date),
        account,
        body,
        read: summary.read,
        starred: summary.starred,
        has_attachments: summary.has_attachments,
        thread_count: summary.thread_count,
        truncated: full.truncated,
    }
}

struct ReaderWindowState {
    config: Config,
    message: ReaderMessage,
    sequence: u64,
}

fn update_reader_window(
    ctx: &Context,
    api: &WoxApi,
    window_id: &str,
    document_id: &str,
    data: String,
    sequence: u64,
) {
    let result = api.window_content_update(
        ctx,
        window_id,
        wox_plugin::WindowContentUpdateOption {
            data: data.clone(),
            document_id: document_id.to_string(),
            sequence,
        },
    );
    if result.success {
        return;
    }
    let fallback = api.window_content_set(
        ctx,
        window_id,
        wox_plugin::WindowContentSetOption {
            content: wox_plugin::WindowContent::wox_view(data),
        },
    );
    if !fallback.success {
        api.log(
            ctx,
            LogLevel::Error,
            format!("gofer: update reader window failed: {}", fallback.err_msg),
        );
    }
}

fn toggle_reader_read(
    ctx: &Context,
    api: &WoxApi,
    state: &Arc<Mutex<ReaderWindowState>>,
    event: &wox_plugin::WindowEvent,
    thread: bool,
) {
    let (config, message_id, target_read) = {
        let guard = state.lock().unwrap_or_else(|err| err.into_inner());
        (
            guard.config.clone(),
            guard.message.id.clone(),
            !guard.message.read,
        )
    };
    let mut client = McpClient::new(ctx, api, &config);
    let outcome = client
        .connect()
        .and_then(|_| mark_messages_request(&mut client, &message_id, target_read, thread));
    match outcome {
        Ok(_) => {
            if target_read {
                mark_attention_read_for_message(ctx, api, &message_id);
            }
            let labels = reader_labels(ctx, api);
            let (document, sequence) = {
                let mut guard = state.lock().unwrap_or_else(|err| err.into_inner());
                guard.message.read = target_read;
                guard.sequence += 1;
                (
                    build_reader_document(&guard.message, &labels),
                    guard.sequence,
                )
            };
            update_reader_window(
                ctx,
                api,
                &event.window_id,
                &event.document_id,
                document,
                sequence,
            );
            let toast_key = match (thread, target_read) {
                (true, true) => "toast_thread_marked_read",
                (true, false) => "toast_thread_marked_unread",
                (false, true) => "toast_marked_read",
                (false, false) => "toast_marked_unread",
            };
            api.show_toast_msg(ctx, ShowToastMsgOption::new(tr(ctx, api, toast_key)));
            api.refresh_query(ctx, RefreshQueryParam::default());
        }
        Err(error) => {
            api.show_toast_msg(
                ctx,
                ShowToastMsgOption::new(describe_error(ctx, api, &error)).title(tr(
                    ctx,
                    api,
                    "toast_mark_failed",
                )),
            );
        }
    }
}

fn handle_reader_window_event(
    ctx: &Context,
    api: &WoxApi,
    state: &Arc<Mutex<ReaderWindowState>>,
    event: wox_plugin::WindowEvent,
) {
    if event.event_type == wox_plugin::WindowEventType::Error {
        api.log(
            ctx,
            LogLevel::Error,
            format!(
                "gofer: reader window error: {} {}",
                event.err_msg, event.data
            ),
        );
        return;
    }
    if event.event_type != wox_plugin::WindowEventType::WoxViewEvent {
        return;
    }

    let data = match &event.data {
        Value::String(raw) => serde_json::from_str::<Value>(raw).unwrap_or(Value::Null),
        other => other.clone(),
    };
    let handler = data
        .get("Handler")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match handler {
        "open_gofer" => {
            let url = {
                let guard = state.lock().unwrap_or_else(|err| err.into_inner());
                message_url(
                    &guard.config.address,
                    &guard.message.folder_id,
                    &guard.message.id,
                )
            };
            let result = api.open_url(ctx, OpenUrlOption::new(url));
            if !result.success {
                api.show_toast_msg(
                    ctx,
                    ShowToastMsgOption::new(result.err_msg).title(tr(
                        ctx,
                        api,
                        "toast_open_failed",
                    )),
                );
            }
        }
        "copy_subject" => {
            let subject = {
                let guard = state.lock().unwrap_or_else(|err| err.into_inner());
                guard.message.subject.clone()
            };
            api.copy(ctx, CopyParams::text(subject));
        }
        "copy_sender_email" => {
            let email = {
                let guard = state.lock().unwrap_or_else(|err| err.into_inner());
                guard.message.sender_email.clone()
            };
            if email.is_empty() {
                api.show_toast_msg(
                    ctx,
                    ShowToastMsgOption::new(tr(ctx, api, "toast_no_sender_email")),
                );
            } else {
                api.copy(ctx, CopyParams::text(email));
            }
        }
        "copy_recipient_email" => {
            let emails = {
                let guard = state.lock().unwrap_or_else(|err| err.into_inner());
                guard.message.recipient_emails.clone()
            };
            if emails.is_empty() {
                api.show_toast_msg(
                    ctx,
                    ShowToastMsgOption::new(tr(ctx, api, "toast_no_recipient_email")),
                );
            } else {
                api.copy(ctx, CopyParams::text(emails.join(", ")));
            }
        }
        "toggle_read" => toggle_reader_read(ctx, api, state, &event, false),
        "toggle_thread_read" => toggle_reader_read(ctx, api, state, &event, true),
        "refresh" => {
            let (config, message_id) = {
                let guard = state.lock().unwrap_or_else(|err| err.into_inner());
                (guard.config.clone(), guard.message.id.clone())
            };
            let mut client = McpClient::new(ctx, api, &config);
            let outcome = client.connect().and_then(|_| {
                client.call_tool::<FullMessage>(
                    "read_message",
                    json!({
                        "message_id": message_id,
                        "max_chars": READER_MAX_CHARS,
                        "format": "html"
                    }),
                )
            });
            match outcome {
                Ok(full) => {
                    let accounts = account_labels(&mut client);
                    let message = reader_message_from_full(ctx, api, &full, &accounts);
                    let labels = reader_labels(ctx, api);
                    let (document, sequence) = {
                        let mut guard = state.lock().unwrap_or_else(|err| err.into_inner());
                        guard.message = message;
                        guard.sequence += 1;
                        (
                            build_reader_document(&guard.message, &labels),
                            guard.sequence,
                        )
                    };
                    update_reader_window(
                        ctx,
                        api,
                        &event.window_id,
                        &event.document_id,
                        document,
                        sequence,
                    );
                }
                Err(error) => {
                    api.show_toast_msg(
                        ctx,
                        ShowToastMsgOption::new(describe_error(ctx, api, &error)).title(tr(
                            ctx,
                            api,
                            "toast_refresh_failed",
                        )),
                    );
                }
            }
        }
        _ => {}
    }
}

fn open_reader_window(ctx: &Context, api: &WoxApi, config: &Config, message_id: &str) -> bool {
    let mut client = McpClient::new(ctx, api, config);
    let outcome = client.connect().and_then(|_| {
        client.call_tool::<FullMessage>(
            "read_message",
            json!({
                "message_id": message_id,
                "max_chars": READER_MAX_CHARS,
                "format": "html"
            }),
        )
    });
    let full = match outcome {
        Ok(full) => full,
        Err(error) => {
            api.show_toast_msg(
                ctx,
                ShowToastMsgOption::new(describe_error(ctx, api, &error)).title(tr(
                    ctx,
                    api,
                    "toast_read_failed",
                )),
            );
            return false;
        }
    };
    let accounts = account_labels(&mut client);
    let labels = reader_labels(ctx, api);
    let message = reader_message_from_full(ctx, api, &full, &accounts);
    let title = message.subject.clone();
    let document = build_reader_document(&message, &labels);
    let state = Arc::new(Mutex::new(ReaderWindowState {
        config: config.clone(),
        message,
        sequence: 0,
    }));
    let state_for_event = Arc::clone(&state);
    let window = wox_plugin::WindowOptions {
        title,
        width: Some(900.0),
        height: Some(720.0),
        min_width: Some(480.0),
        min_height: Some(360.0),
        presentation: Some(wox_plugin::WindowPresentation::Window),
        focusable: Some(true),
        resizable: Some(true),
        movable: Some(true),
        closable: Some(true),
        ..Default::default()
    };
    let created = api.create_window(
        ctx,
        wox_plugin::CreateWindowOption {
            content: wox_plugin::WindowContent::wox_view(document),
            window,
        },
        move |event_ctx, event_api, event| {
            handle_reader_window_event(event_ctx, event_api, &state_for_event, event);
        },
    );
    if !created.success {
        api.log(
            ctx,
            LogLevel::Error,
            format!("gofer: create reader window failed: {}", created.err_msg),
        );
        api.show_toast_msg(
            ctx,
            ShowToastMsgOption::new(created.err_msg).title(tr(ctx, api, "toast_window_failed")),
        );
        return false;
    }
    let shown = api.window_show(
        ctx,
        &created.window_id,
        wox_plugin::WindowShowOption { activate: true },
    );
    if !shown.success {
        api.log(
            ctx,
            LogLevel::Error,
            format!("gofer: show reader window failed: {}", shown.err_msg),
        );
        api.show_toast_msg(
            ctx,
            ShowToastMsgOption::new(shown.err_msg).title(tr(ctx, api, "toast_window_failed")),
        );
        return false;
    }
    true
}

fn open_reader_action(
    ctx: &Context,
    api: &WoxApi,
    config: &Config,
    message_id: &str,
    is_default: bool,
) -> wox_plugin::QueryResultAction {
    let name = tr(ctx, api, "action_view_in_window");
    let config = config.clone();
    let message_id = message_id.to_string();
    api.action(ctx, name, move |ctx, api, _| {
        open_reader_window(ctx, api, &config, &message_id);
    })
    .with_default(is_default)
    .with_prevent_hide(true)
    .with_icon(action_icon(ACTION_ICON_VIEW_IN_WINDOW))
}

fn attention_key_for_message(message_id: &str) -> String {
    format!("gofer-message-{message_id}")
}

fn mark_attention_read_for_message(ctx: &Context, api: &WoxApi, message_id: &str) {
    api.mark_attention_read(
        ctx,
        MarkAttentionReadOption {
            key: attention_key_for_message(message_id),
        },
    );
}

fn mark_messages_request(
    client: &mut McpClient,
    message_id: &str,
    target_read: bool,
    thread: bool,
) -> Result<Value, McpError> {
    let mut arguments = json!({"message_ids": [message_id], "read": target_read});
    if thread {
        arguments["thread"] = json!(true);
    }
    client.call_tool::<Value>("mark_messages", arguments)
}

fn mark_message_read(
    ctx: &Context,
    api: &WoxApi,
    config: &Config,
    message_id: &str,
    target_read: bool,
    thread: bool,
) -> bool {
    let mut client = McpClient::new(ctx, api, config);
    let outcome = client
        .connect()
        .and_then(|_| mark_messages_request(&mut client, message_id, target_read, thread));
    match outcome {
        Ok(_) => {
            if target_read {
                mark_attention_read_for_message(ctx, api, message_id);
            }
            let toast_key = match (thread, target_read) {
                (true, true) => "toast_thread_marked_read",
                (true, false) => "toast_thread_marked_unread",
                (false, true) => "toast_marked_read",
                (false, false) => "toast_marked_unread",
            };
            api.show_toast_msg(ctx, ShowToastMsgOption::new(tr(ctx, api, toast_key)));
            true
        }
        Err(error) => {
            api.show_toast_msg(
                ctx,
                ShowToastMsgOption::new(describe_error(ctx, api, &error)).title(tr(
                    ctx,
                    api,
                    "toast_mark_failed",
                )),
            );
            false
        }
    }
}

fn mark_read_action(
    ctx: &Context,
    api: &WoxApi,
    config: &Config,
    message: &MessageSummary,
    thread: bool,
    is_default: bool,
) -> wox_plugin::QueryResultAction {
    let target_read = !message.read;
    let name = tr(
        ctx,
        api,
        match (thread, target_read) {
            (true, true) => "action_mark_thread_read",
            (true, false) => "action_mark_thread_unread",
            (false, true) => "action_mark_read",
            (false, false) => "action_mark_unread",
        },
    );
    let config = config.clone();
    let message_id = message.id.clone();
    api.action(ctx, name, move |ctx, api, _| {
        if mark_message_read(ctx, api, &config, &message_id, target_read, thread) {
            api.refresh_query(ctx, RefreshQueryParam::default());
        }
    })
    .with_default(is_default)
    .with_prevent_hide(true)
    .with_icon(action_icon(if target_read {
        ACTION_ICON_MARK_READ
    } else {
        ACTION_ICON_MARK_UNREAD
    }))
}

fn copy_subject_action(
    ctx: &Context,
    api: &WoxApi,
    message: &MessageSummary,
) -> wox_plugin::QueryResultAction {
    let subject = message.subject.clone();
    let name = tr(ctx, api, "action_copy_subject");
    api.action(ctx, name, move |ctx, api, _| {
        api.copy(ctx, CopyParams::text(subject.clone()));
    })
    .with_icon(action_icon(ACTION_ICON_COPY))
}

fn copy_sender_email_action(
    ctx: &Context,
    api: &WoxApi,
    message: &MessageSummary,
) -> wox_plugin::QueryResultAction {
    let email = message.from.email.trim().to_string();
    let name = tr(ctx, api, "action_copy_sender_email");
    api.action(ctx, name, move |ctx, api, _| {
        if email.is_empty() {
            api.show_toast_msg(
                ctx,
                ShowToastMsgOption::new(tr(ctx, api, "toast_no_sender_email")),
            );
        } else {
            api.copy(ctx, CopyParams::text(email.clone()));
        }
    })
    .with_icon(action_icon(ACTION_ICON_COPY))
}

fn copy_recipient_email_action(
    ctx: &Context,
    api: &WoxApi,
    message: &MessageSummary,
) -> wox_plugin::QueryResultAction {
    let emails = email_addresses(&message.to).join(", ");
    let name = tr(ctx, api, "action_copy_recipient_email");
    api.action(ctx, name, move |ctx, api, _| {
        if emails.is_empty() {
            api.show_toast_msg(
                ctx,
                ShowToastMsgOption::new(tr(ctx, api, "toast_no_recipient_email")),
            );
        } else {
            api.copy(ctx, CopyParams::text(emails.clone()));
        }
    })
    .with_icon(action_icon(ACTION_ICON_COPY))
}

fn thread_count_tail(
    ctx: &Context,
    api: &WoxApi,
    message: &MessageSummary,
) -> Option<QueryResultTail> {
    (message.thread_count > 1).then(|| {
        QueryResultTail::text(trf(
            ctx,
            api,
            "tail_thread_count",
            &[("{count}", message.thread_count.to_string())],
        ))
    })
}

fn message_actions(
    ctx: &Context,
    api: &WoxApi,
    config: &Config,
    message: &MessageSummary,
) -> Vec<wox_plugin::QueryResultAction> {
    let default_action = config.default_action;
    let mut actions = vec![
        open_in_gofer_action(
            ctx,
            api,
            config,
            message,
            default_action == DefaultMessageAction::OpenInGofer,
        ),
        open_reader_action(
            ctx,
            api,
            config,
            &message.id,
            default_action == DefaultMessageAction::OpenInWindow,
        ),
        mark_read_action(
            ctx,
            api,
            config,
            message,
            false,
            default_action == DefaultMessageAction::MarkReadUnread,
        ),
    ];
    if message.thread_count > 1 {
        actions.push(mark_read_action(ctx, api, config, message, true, false));
    }
    actions.extend([
        copy_subject_action(ctx, api, message),
        copy_sender_email_action(ctx, api, message),
        copy_recipient_email_action(ctx, api, message),
    ]);
    actions
}

fn message_result(
    ctx: &Context,
    api: &WoxApi,
    config: &Config,
    labels: &HashMap<String, String>,
    message: &MessageSummary,
    score: i64,
) -> QueryResult {
    let mut tails = Vec::new();
    if !message.read {
        tails.push(QueryResultTail::text(tr(ctx, api, "tail_unread")));
    }
    if let Some(thread_tail) = thread_count_tail(ctx, api, message) {
        tails.push(thread_tail);
    }
    if message.has_attachments {
        tails.push(QueryResultTail::text("📎"));
    }
    if message.starred {
        tails.push(QueryResultTail::text("★"));
    }

    let mut preview = format!(
        "**{}**\n\n{} · {}\n\n",
        subject_or_placeholder(ctx, api, message),
        message.from.label(),
        format_date(&message.date),
    );
    let to = format_address_list(&message.to);
    if !to.is_empty() {
        preview.push_str(&trf(ctx, api, "preview_to", &[("{value}", to)]));
        preview.push_str("\n\n");
    }
    preview.push_str(&truncate(&message.preview, 500));

    QueryResult::new(subject_or_placeholder(ctx, api, message))
        .with_subtitle(message_subtitle(labels, message))
        .with_icon(icon())
        .with_score(score)
        .with_identity_key(format!("gofer-message-{}", message.id))
        .with_preview(WoxPreview::markdown(preview))
        .with_tails(tails)
        .with_actions(message_actions(ctx, api, config, message))
}

fn error_result(
    ctx: &Context,
    api: &WoxApi,
    config: Option<&Config>,
    error: &McpError,
) -> QueryResult {
    let mut actions = Vec::new();
    if let (McpError::PermissionBlocked { .. }, Some(config)) = (error, config) {
        let config = config.clone();
        let name = tr(ctx, api, "action_approve_network");
        actions.push(
            api.action(ctx, name, move |ctx, api, _| {
                ensure_network_permission(ctx, api, &config);
                api.refresh_query(ctx, RefreshQueryParam::default());
            })
            .with_default(true)
            .with_prevent_hide(true)
            .with_icon(action_icon(ACTION_ICON_APPROVE_NETWORK)),
        );
    }
    QueryResult::new(tr(ctx, api, "error_title"))
        .with_subtitle(describe_error(ctx, api, error))
        .with_icon(icon())
        .with_actions(actions)
}

// ---- queries ----

fn hint_argument(query: &Query, id: &str) -> Option<String> {
    let hint = query.query_hint.as_ref()?;
    hint.elements
        .iter()
        .find(|element| element.id == id && element.kind.eq_ignore_ascii_case("argument"))
        .map(|element| element.value.trim().to_string())
}

fn argument_error_result(ctx: &Context, api: &WoxApi, error: ArgumentError) -> QueryResult {
    let key = match error {
        ArgumentError::MissingKeyword => "query_arg_missing_keyword",
    };
    QueryResult::new(tr(ctx, api, key)).with_icon(icon())
}

fn list_or_search_messages(
    client: &mut McpClient,
    list_arguments: Value,
    search_arguments: Value,
) -> Result<(MessagePage, bool), McpError> {
    match client.call_tool::<MessagePage>("list_messages", list_arguments) {
        Ok(page) => Ok((page, true)),
        Err(error) if error.is_list_messages_unsupported() => client
            .call_tool::<MessagePage>("search_messages", search_arguments)
            .map(|page| (page, false)),
        Err(error) => Err(error),
    }
}

fn query_all(ctx: &Context, api: &WoxApi, config: &Config) -> QueryResponse {
    ensure_network_permission(ctx, api, config);
    let mut client = McpClient::new(ctx, api, config);
    if let Err(error) = client.connect() {
        return QueryResponse::from_results(vec![error_result(ctx, api, Some(config), &error)]);
    }
    let (page, by_conversation) = match list_or_search_messages(
        &mut client,
        json!({"folder_id": "all", "limit": config.query_limit}),
        json!({"limit": config.query_limit}),
    ) {
        Ok(result) => result,
        Err(error) => {
            return QueryResponse::from_results(vec![error_result(ctx, api, Some(config), &error)]);
        }
    };
    let unread = if page.total > 0 {
        client
            .call_tool::<UnreadSummary>("get_unread_summary", json!({}))
            .map(|summary| summary.unread)
            .unwrap_or(0)
    } else {
        0
    };
    let labels = account_labels(&mut client);

    let base_url = config.address.base_url.clone();
    let open_name = tr(ctx, api, "action_open_gofer");
    let summary_action = api
        .action(ctx, open_name, move |ctx, api, _| {
            api.open_url(ctx, OpenUrlOption::new(base_url.clone()));
        })
        .with_default(true)
        .with_icon(action_icon(ACTION_ICON_OPEN));

    let subtitle = if page.total <= 0 {
        tr(ctx, api, "all_none_subtitle")
    } else if unread > 0 {
        let key = if by_conversation {
            "all_summary_conversations_unread"
        } else {
            "all_summary_count_unread"
        };
        trf(
            ctx,
            api,
            key,
            &[
                ("{count}", page.total.to_string()),
                ("{unread}", unread.to_string()),
            ],
        )
    } else {
        let key = if by_conversation {
            "all_summary_conversations"
        } else {
            "all_summary_count"
        };
        trf(ctx, api, key, &[("{count}", page.total.to_string())])
    };

    let mut results = vec![QueryResult::new(tr(ctx, api, "all_summary_title"))
        .with_subtitle(subtitle)
        .with_icon(icon())
        .with_score(1000)
        .with_actions(vec![summary_action])];

    for (index, message) in page.messages.iter().enumerate() {
        results.push(message_result(
            ctx,
            api,
            config,
            &labels,
            message,
            900 - index as i64,
        ));
    }
    QueryResponse::from_results(results)
}

fn query_unread(ctx: &Context, api: &WoxApi, config: &Config) -> QueryResponse {
    ensure_network_permission(ctx, api, config);
    let mut client = McpClient::new(ctx, api, config);
    if let Err(error) = client.connect() {
        return QueryResponse::from_results(vec![error_result(ctx, api, Some(config), &error)]);
    }
    let summary = match client.call_tool::<UnreadSummary>("get_unread_summary", json!({})) {
        Ok(summary) => summary,
        Err(error) => {
            return QueryResponse::from_results(vec![error_result(ctx, api, Some(config), &error)]);
        }
    };
    let page = match list_or_search_messages(
        &mut client,
        json!({"folder_id": "all", "unread_only": true, "limit": config.query_limit}),
        json!({"unread_only": true, "limit": config.query_limit}),
    ) {
        Ok((page, _)) => page,
        Err(error) => {
            return QueryResponse::from_results(vec![error_result(ctx, api, Some(config), &error)]);
        }
    };
    let labels = account_labels(&mut client);

    let breakdown = summary
        .accounts
        .iter()
        .filter(|account| account.unread > 0)
        .map(|account| format!("{}: {}", account.name, account.unread))
        .collect::<Vec<_>>()
        .join(" · ");
    let base_url = config.address.base_url.clone();
    let open_name = tr(ctx, api, "action_open_gofer");
    let summary_action = api
        .action(ctx, open_name, move |ctx, api, _| {
            api.open_url(ctx, OpenUrlOption::new(base_url.clone()));
        })
        .with_default(true)
        .with_icon(action_icon(ACTION_ICON_OPEN));

    let mut results = vec![QueryResult::new(trf(
        ctx,
        api,
        "unread_summary_title",
        &[("{count}", summary.unread.to_string())],
    ))
    .with_subtitle(if breakdown.is_empty() {
        tr(ctx, api, "unread_none_subtitle")
    } else {
        breakdown
    })
    .with_icon(icon())
    .with_score(1000)
    .with_actions(vec![summary_action])];

    for (index, message) in page.messages.iter().enumerate() {
        results.push(message_result(
            ctx,
            api,
            config,
            &labels,
            message,
            900 - index as i64,
        ));
    }
    QueryResponse::from_results(results)
}

fn query_search(ctx: &Context, api: &WoxApi, config: &Config, keyword: &str) -> QueryResponse {
    ensure_network_permission(ctx, api, config);
    let mut client = McpClient::new(ctx, api, config);
    if let Err(error) = client.connect() {
        return QueryResponse::from_results(vec![error_result(ctx, api, Some(config), &error)]);
    }
    match client.call_tool::<MessagePage>(
        "search_messages",
        json!({"query": keyword, "limit": config.query_limit}),
    ) {
        Ok(page) => {
            let labels = account_labels(&mut client);
            if page.messages.is_empty() {
                return QueryResponse::from_results(vec![QueryResult::new(trf(
                    ctx,
                    api,
                    "search_no_results",
                    &[("{keyword}", keyword.to_string())],
                ))
                .with_icon(icon())]);
            }
            QueryResponse::from_results(
                page.messages
                    .iter()
                    .enumerate()
                    .map(|(index, message)| {
                        message_result(ctx, api, config, &labels, message, 900 - index as i64)
                    })
                    .collect(),
            )
        }
        Err(error) => {
            QueryResponse::from_results(vec![error_result(ctx, api, Some(config), &error)])
        }
    }
}

fn query_open(ctx: &Context, api: &WoxApi, config: &Config, message_id: &str) -> QueryResponse {
    ensure_network_permission(ctx, api, config);
    let mut client = McpClient::new(ctx, api, config);
    if let Err(error) = client.connect() {
        return QueryResponse::from_results(vec![error_result(ctx, api, Some(config), &error)]);
    }
    match client.call_tool::<FullMessage>(
        "read_message",
        json!({
            "message_id": message_id,
            "max_chars": READER_MAX_CHARS,
            "format": "html"
        }),
    ) {
        Ok(mut message) => {
            if !message.summary.read {
                match mark_messages_request(&mut client, message_id, true, false) {
                    Ok(_) => {
                        message.summary.read = true;
                        mark_attention_read_for_message(ctx, api, &message.summary.id);
                    }
                    Err(error) => {
                        api.log(
                            ctx,
                            LogLevel::Warning,
                            format!(
                                "gofer: could not mark message read on open: {}",
                                describe_error(ctx, api, &error)
                            ),
                        );
                    }
                }
            }
            let labels = account_labels(&mut client);
            let summary = &message.summary;
            let body = prepare_body(&message.format, &message.body);
            let to = format_address_list(&summary.to);
            let cc = format_address_list(&message.cc);
            let mut preview = format!(
                "**{}**\n\n{} · {}\n\n",
                subject_or_placeholder(ctx, api, summary),
                summary.from.label(),
                format_date(&summary.date),
            );
            if !to.is_empty() {
                preview.push_str(&trf(ctx, api, "preview_to", &[("{value}", to)]));
                preview.push_str("\n\n");
            }
            if !cc.is_empty() {
                preview.push_str(&trf(ctx, api, "preview_cc", &[("{value}", cc)]));
                preview.push_str("\n\n");
            }
            preview.push_str(&truncate(&body, 3000));
            if message.truncated {
                preview.push_str("\n\n…");
            }
            let result = QueryResult::new(subject_or_placeholder(ctx, api, summary))
                .with_subtitle(message_subtitle(&labels, summary))
                .with_icon(icon())
                .with_identity_key(format!("gofer-message-{}", summary.id))
                .with_preview(WoxPreview::markdown(preview))
                .with_tails(thread_count_tail(ctx, api, summary).into_iter().collect())
                .with_actions(message_actions(ctx, api, config, summary));
            QueryResponse::from_results(vec![result])
        }
        Err(error) => {
            QueryResponse::from_results(vec![error_result(ctx, api, Some(config), &error)])
        }
    }
}

// ---- background polling ----

fn poll(ctx: &Context, api: &WoxApi) {
    let config = match load_config(ctx, api) {
        Ok(config) => config,
        Err(_) => return,
    };
    db_init(ctx, api);

    // A different Gofer instance (or a moved address) invalidates the
    // seen set: start over with a fresh baseline instead of comparing
    // ids across instances.
    let instance = config.address.base_url.clone();
    if meta_get(ctx, api, "instance").as_deref() != Some(instance.as_str()) {
        db_exec(ctx, api, "DELETE FROM seen_messages", vec![]);
        meta_set(ctx, api, "baseline_done", "0");
        meta_set(ctx, api, "instance", &instance);
    }

    let mut client = McpClient::new(ctx, api, &config);
    let page = client.connect().and_then(|_| {
        client.call_tool::<MessagePage>(
            "search_messages",
            json!({"unread_only": true, "limit": config.poll_limit}),
        )
    });

    let page = match page {
        Ok(page) => page,
        Err(error) => {
            let detail = describe_error(ctx, api, &error);
            api.log(
                ctx,
                LogLevel::Error,
                format!("gofer: poll failed: {detail}"),
            );
            // One persistent attention item with a fixed key reports the
            // ongoing failure; identical content stays read, so this
            // does not nag every interval. No toast for poll errors.
            if config.push_attention {
                api.push_attention(
                    ctx,
                    PushAttentionRequest::new(
                        "gofer-poll-error",
                        tr(ctx, api, "attention_poll_failed_title"),
                    )
                    .with_description(detail.clone())
                    .with_icon(icon())
                    .with_action(wox_plugin::AttentionAction {
                        action_type: wox_plugin::AttentionActionType::OpenPluginSettings,
                        query: String::new(),
                    }),
                );
            }
            meta_set(ctx, api, "last_poll_error", &detail);
            return;
        }
    };

    let trigger_keyword =
        resolve_trigger_keyword(meta_get(ctx, api, KEY_TRIGGER_KEYWORD).as_deref());

    // Recovered after a reported failure: update the same attention
    // item once so the stale error does not sit there forever.
    if meta_get(ctx, api, "last_poll_error").is_some_and(|value| !value.is_empty()) {
        if config.push_attention {
            api.push_attention(
                ctx,
                PushAttentionRequest::new(
                    "gofer-poll-error",
                    tr(ctx, api, "attention_poll_recovered_title"),
                )
                .with_description(tr(ctx, api, "attention_poll_recovered_desc"))
                .with_icon(icon())
                .with_action(AttentionAction::change_query(trigger_keyword.clone())),
            );
        }
        meta_set(ctx, api, "last_poll_error", "");
    }

    let baseline_done = meta_get(ctx, api, "baseline_done").as_deref() == Some("1");
    let seen = seen_ids(ctx, api);
    let current_ids: Vec<String> = page.messages.iter().map(|m| m.id.clone()).collect();
    let plan = plan_poll(baseline_done, &seen, &current_ids, NOTIFY_CAP);

    if plan.baseline {
        record_seen(ctx, api, &current_ids);
        meta_set(ctx, api, "baseline_done", "1");
        api.log(
            ctx,
            LogLevel::Info,
            format!(
                "gofer: baseline established with {} unread messages",
                current_ids.len()
            ),
        );
        return;
    }

    if !plan.notify.is_empty() {
        let labels = account_labels(&mut client);
        let by_id: HashMap<&str, &MessageSummary> = page
            .messages
            .iter()
            .map(|message| (message.id.as_str(), message))
            .collect();
        let new_messages: Vec<&MessageSummary> = plan
            .notify
            .iter()
            .filter_map(|id| by_id.get(id.as_str()).copied())
            .collect();

        if config.push_attention {
            for message in &new_messages {
                api.push_attention(
                    ctx,
                    PushAttentionRequest::new(
                        attention_key_for_message(&message.id),
                        subject_or_placeholder(ctx, api, message),
                    )
                    .with_description(message_subtitle(&labels, message))
                    .with_icon(icon())
                    .with_action(AttentionAction::change_query(open_message_query(
                        &trigger_keyword,
                        &message.id,
                    ))),
                );
            }
        }

        if config.show_toast {
            if new_messages.len() > TOAST_SUMMARY_THRESHOLD {
                let base_url = config.address.base_url.clone();
                api.show_toast_msg(
                    ctx,
                    ShowToastMsgOption::new(trf(
                        ctx,
                        api,
                        "toast_new_messages",
                        &[("{count}", new_messages.len().to_string())],
                    ))
                    .title(tr(ctx, api, "toast_new_mail_title"))
                    .with_action(ToastMsgAction::new(
                        tr(ctx, api, "action_open_gofer"),
                        move |ctx, api, _| {
                            api.open_url(ctx, OpenUrlOption::new(base_url.clone()));
                        },
                    )),
                );
            } else {
                for message in &new_messages {
                    let url = message_url(&config.address, &message.folder_id, &message.id);
                    api.show_toast_msg(
                        ctx,
                        ShowToastMsgOption::new(message_subtitle(&labels, message))
                            .title(subject_or_placeholder(ctx, api, message))
                            .with_action(ToastMsgAction::new(
                                tr(ctx, api, "action_open_in_gofer"),
                                move |ctx, api, _| {
                                    api.open_url(ctx, OpenUrlOption::new(url.clone()));
                                },
                            )),
                    );
                }
            }
        }
    }

    record_seen(ctx, api, &current_ids);
}

// ---- homepage widgets ----

fn now_unix_ms() -> Option<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis() as i64)
        .filter(|value| *value > 0)
}

fn widget_cache_key(request: &wox_plugin::WidgetRequest) -> String {
    let mut entries: Vec<(&String, &String)> = request.settings.iter().collect();
    entries.sort();
    let settings = entries
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    format!("{}|{}|{settings}", request.widget_id, request.instance_id)
}

fn widget_snapshot_for_error(
    ctx: &Context,
    api: &WoxApi,
    instance_id: &str,
    error: &McpError,
) -> WidgetSnapshot {
    match error {
        McpError::PermissionBlocked { .. } => {
            let title = tr(ctx, api, "widget_permission_title");
            let detail = describe_error(ctx, api, error);
            widget_guidance_snapshot(instance_id, &title, Some(&detail), true)
        }
        McpError::NotConfigured => {
            let title = tr(ctx, api, "widget_not_configured_title");
            let detail = describe_error(ctx, api, error);
            widget_guidance_snapshot(instance_id, &title, Some(&detail), false)
        }
        McpError::Auth(_) => {
            let title = tr(ctx, api, "error_title");
            let detail = describe_error(ctx, api, error);
            widget_guidance_snapshot(instance_id, &title, Some(&detail), false)
        }
        McpError::Tool(_) if error.is_missing_scope() => {
            let title = tr(ctx, api, "error_title");
            let detail = describe_error(ctx, api, error);
            widget_guidance_snapshot(instance_id, &title, Some(&detail), false)
        }
        _ => {
            let detail = describe_error(ctx, api, error);
            widget_error_snapshot(instance_id, &detail)
        }
    }
}

fn widget_snapshot_for_config_error(
    ctx: &Context,
    api: &WoxApi,
    instance_id: &str,
    error: &McpError,
) -> WidgetSnapshot {
    let title_key = if matches!(error, McpError::NotConfigured) {
        "widget_not_configured_title"
    } else {
        "error_title"
    };
    let title = tr(ctx, api, title_key);
    let detail = describe_error(ctx, api, error);
    widget_guidance_snapshot(instance_id, &title, Some(&detail), false)
}

fn handle_get_widget_snapshots(
    cache: &mut HashMap<String, WidgetSnapshot>,
    ctx: &Context,
    api: &WoxApi,
    option: GetWidgetSnapshotsOption,
) -> GetWidgetSnapshotsResult {
    if option.instances.is_empty() {
        return GetWidgetSnapshotsResult::default();
    }

    let reason = option.refresh_reason();

    // The cards are width-independent. On resize, serve the last successful
    // snapshot from this process when available instead of hitting the network.
    if reason == Some(WidgetReason::Resize)
        && option
            .instances
            .iter()
            .all(|request| cache.contains_key(&widget_cache_key(request)))
    {
        let snapshots = option
            .instances
            .iter()
            .filter_map(|request| cache.get(&widget_cache_key(request)).cloned())
            .collect();
        return GetWidgetSnapshotsResult { snapshots };
    }

    let config = match load_config(ctx, api) {
        Ok(config) => config,
        Err(error) => {
            let snapshots = option
                .instances
                .iter()
                .map(|request| {
                    widget_snapshot_for_config_error(ctx, api, &request.instance_id, &error)
                })
                .collect();
            return GetWidgetSnapshotsResult { snapshots };
        }
    };

    // Only ask for network permission from visible refreshes; background
    // refreshes must stay silent.
    if reason != Some(WidgetReason::Background) && reason != Some(WidgetReason::Resize) {
        ensure_network_permission(ctx, api, &config);
    }

    let mut client = McpClient::new(ctx, api, &config);
    let summary = match client
        .connect()
        .and_then(|_| client.call_tool::<UnreadSummary>("get_unread_summary", json!({})))
    {
        Ok(summary) => summary,
        Err(error) => {
            let snapshots = option
                .instances
                .iter()
                .map(|request| widget_snapshot_for_error(ctx, api, &request.instance_id, &error))
                .collect();
            return GetWidgetSnapshotsResult { snapshots };
        }
    };

    let mut list_settings: HashMap<String, WidgetListSettings> = HashMap::new();
    let mut unread_only_limit = 0usize;
    let mut all_limit = 0usize;
    for request in &option.instances {
        if request.widget_id == WIDGET_UNREAD_MAIL {
            let settings = parse_widget_list_settings(&request.settings);
            if settings.unread_only {
                unread_only_limit = unread_only_limit.max(settings.limit);
            } else {
                all_limit = all_limit.max(settings.limit);
            }
            list_settings.insert(request.instance_id.clone(), settings);
        } else if request.widget_id == WIDGET_MAIL_COUNT {
            all_limit = all_limit.max(1);
        }
    }

    let mut unread_page: Option<Result<MessagePage, McpError>> = None;
    if unread_only_limit > 0 {
        unread_page = Some(
            list_or_search_messages(
                &mut client,
                json!({"folder_id": "all", "unread_only": true, "limit": unread_only_limit}),
                json!({"unread_only": true, "limit": unread_only_limit}),
            )
            .map(|(page, _)| page),
        );
    }
    let mut all_page: Option<Result<MessagePage, McpError>> = None;
    if all_limit > 0 {
        all_page = Some(
            list_or_search_messages(
                &mut client,
                json!({"folder_id": "all", "limit": all_limit}),
                json!({"limit": all_limit}),
            )
            .map(|(page, _)| page),
        );
    }

    let any_list_ok =
        matches!(unread_page.as_ref(), Some(Ok(_))) || matches!(all_page.as_ref(), Some(Ok(_)));
    let labels: HashMap<String, String> = if !list_settings.is_empty() && any_list_ok {
        account_labels(&mut client)
    } else {
        HashMap::new()
    };

    let fetched_at_ms = now_unix_ms();
    let title_accessory = trf(
        ctx,
        api,
        "widget_unread_count",
        &[("{count}", summary.unread.max(0).to_string())],
    );
    let thread_count_pattern = tr(ctx, api, "tail_thread_count");

    let mut snapshots = Vec::with_capacity(option.instances.len());
    for request in &option.instances {
        let snapshot = match request.widget_id.as_str() {
            WIDGET_UNREAD_MAIL => {
                let settings = list_settings
                    .get(&request.instance_id)
                    .copied()
                    .unwrap_or_default();
                let page_result = if settings.unread_only {
                    unread_page.as_ref()
                } else {
                    all_page.as_ref()
                };
                match page_result {
                    Some(Ok(page)) => build_unread_list_snapshot(&UnreadListSnapshotInput {
                        instance_id: &request.instance_id,
                        messages: &page.messages,
                        accounts: &labels,
                        unread_only: settings.unread_only,
                        limit: settings.limit,
                        title_accessory: title_accessory.clone(),
                        thread_count_pattern: &thread_count_pattern,
                        default_action: config.default_action,
                    }),
                    Some(Err(error)) => {
                        widget_snapshot_for_error(ctx, api, &request.instance_id, error)
                    }
                    None => {
                        widget_error_snapshot(&request.instance_id, &tr(ctx, api, "error_title"))
                    }
                }
            }
            WIDGET_UNREAD_SUMMARY => build_unread_summary_snapshot(&UnreadSummarySnapshotInput {
                instance_id: &request.instance_id,
                summary: &summary,
                fetched_at_ms,
            }),
            WIDGET_MAIL_COUNT => match all_page.as_ref() {
                Some(Ok(page)) => build_mail_count_snapshot(&MailCountSnapshotInput {
                    instance_id: &request.instance_id,
                    unread: summary.unread,
                    total: page.total,
                    fetched_at_ms,
                }),
                Some(Err(error)) => {
                    widget_snapshot_for_error(ctx, api, &request.instance_id, error)
                }
                None => widget_error_snapshot(&request.instance_id, &tr(ctx, api, "error_title")),
            },
            _ => widget_error_snapshot(
                &request.instance_id,
                &format!("unknown widget: {}", request.widget_id),
            ),
        };
        if snapshot.error.is_none() {
            cache.insert(widget_cache_key(request), snapshot.clone());
        }
        snapshots.push(snapshot);
    }

    GetWidgetSnapshotsResult { snapshots }
}

fn handle_run_widget_action(
    ctx: &Context,
    api: &WoxApi,
    option: RunWidgetActionOption,
) -> RunWidgetActionResult {
    let Some(action) = parse_widget_action_id(&option.action_id) else {
        return RunWidgetActionResult { success: false };
    };
    let success = match action {
        WidgetActionId::OpenUnreadQuery => {
            let trigger_keyword =
                resolve_trigger_keyword(meta_get(ctx, api, KEY_TRIGGER_KEYWORD).as_deref());
            api.change_query(ctx, PlainQuery::input(unread_query(&trigger_keyword)));
            true
        }
        WidgetActionId::OpenAllQuery => {
            let trigger_keyword =
                resolve_trigger_keyword(meta_get(ctx, api, KEY_TRIGGER_KEYWORD).as_deref());
            api.change_query(ctx, PlainQuery::input(all_query(&trigger_keyword)));
            true
        }
        WidgetActionId::ApproveNetwork => match load_config(ctx, api) {
            Ok(config) => {
                ensure_network_permission(ctx, api, &config);
                true
            }
            Err(_) => false,
        },
        WidgetActionId::OpenGofer => match load_config(ctx, api) {
            Ok(config) => {
                let result = api.open_url(ctx, OpenUrlOption::new(config.address.base_url.clone()));
                if !result.success {
                    api.show_toast_msg(
                        ctx,
                        ShowToastMsgOption::new(result.err_msg).title(tr(
                            ctx,
                            api,
                            "toast_open_failed",
                        )),
                    );
                }
                result.success
            }
            Err(_) => false,
        },
        WidgetActionId::OpenMessage {
            folder_id,
            message_id,
        } => match load_config(ctx, api) {
            Ok(config) => {
                let url = message_url(&config.address, &folder_id, &message_id);
                let result = api.open_url(ctx, OpenUrlOption::new(url));
                if !result.success {
                    api.show_toast_msg(
                        ctx,
                        ShowToastMsgOption::new(result.err_msg).title(tr(
                            ctx,
                            api,
                            "toast_open_failed",
                        )),
                    );
                }
                result.success
            }
            Err(_) => false,
        },
        WidgetActionId::OpenReader { message_id } => match load_config(ctx, api) {
            Ok(config) => open_reader_window(ctx, api, &config, &message_id),
            Err(error) => {
                api.show_toast_msg(
                    ctx,
                    ShowToastMsgOption::new(describe_error(ctx, api, &error)).title(tr(
                        ctx,
                        api,
                        "toast_read_failed",
                    )),
                );
                false
            }
        },
        WidgetActionId::MarkMessage {
            message_id,
            read,
            thread,
        } => match load_config(ctx, api) {
            Ok(config) => mark_message_read(ctx, api, &config, &message_id, read, thread),
            Err(error) => {
                api.show_toast_msg(
                    ctx,
                    ShowToastMsgOption::new(describe_error(ctx, api, &error)).title(tr(
                        ctx,
                        api,
                        "toast_mark_failed",
                    )),
                );
                false
            }
        },
    };
    RunWidgetActionResult { success }
}

// ---- plugin ----

#[derive(Default)]
struct GoferPlugin {
    trigger_keyword: Option<String>,
    widget_cache: HashMap<String, WidgetSnapshot>,
}

impl GoferPlugin {
    /// Remember the trigger keyword Wox used for this query so background
    /// attention actions target the current keyword, not a fixed default.
    fn remember_trigger_keyword(&mut self, ctx: &Context, api: &WoxApi, keyword: &str) {
        let keyword = keyword.trim();
        if keyword.is_empty() || self.trigger_keyword.as_deref() == Some(keyword) {
            return;
        }
        meta_set(ctx, api, KEY_TRIGGER_KEYWORD, keyword);
        self.trigger_keyword = Some(keyword.to_string());
    }
}

impl WoxPlugin for GoferPlugin {
    fn init(&mut self, ctx: &Context, api: &WoxApi, _params: InitParams) -> PluginResult<()> {
        // Query callbacks persist the trigger keyword to `meta`; make
        // sure the table exists before the first query runs.
        db_init(ctx, api);
        localize_token(ctx, api);
        api.on_setting_changed(ctx, |ctx, api, key, _value| {
            if key == KEY_TOKEN {
                localize_token(ctx, api);
            }
            if key == KEY_BASE_URL {
                if let Ok(config) = load_config(ctx, api) {
                    ensure_network_permission(ctx, api, &config);
                }
            }
            ensure_alarm(ctx, api, key == KEY_INTERVAL);
        });
        ensure_alarm(ctx, api, false);
        Ok(())
    }

    fn query(&mut self, ctx: &Context, api: &WoxApi, query: Query) -> PluginResult<QueryResponse> {
        self.remember_trigger_keyword(ctx, api, &query.trigger_keyword);

        // Make sure polling is scheduled even if settings were filled in
        // while the plugin was not running.
        ensure_alarm(ctx, api, false);

        let config = match load_config(ctx, api) {
            Ok(config) => config,
            Err(error) => {
                return Ok(QueryResponse::from_results(vec![error_result(
                    ctx, api, None, &error,
                )]));
            }
        };

        let keyword_hint = hint_argument(&query, "keyword");
        match resolve_query_intent(&query.command, &query.search, keyword_hint.as_deref()) {
            QueryIntent::All => Ok(query_all(ctx, api, &config)),
            QueryIntent::Unread => Ok(query_unread(ctx, api, &config)),
            QueryIntent::Search(keyword) => Ok(query_search(ctx, api, &config, &keyword)),
            QueryIntent::Open(message_id) => Ok(query_open(ctx, api, &config, &message_id)),
            QueryIntent::InvalidArgument(error) => {
                Ok(QueryResponse::from_results(vec![argument_error_result(
                    ctx, api, error,
                )]))
            }
        }
    }

    fn on_alarm(&mut self, ctx: &Context, api: &WoxApi, alarm: PluginAlarm) -> PluginResult<()> {
        if alarm.name == ALARM_NAME {
            poll(ctx, api);
        }
        Ok(())
    }

    fn get_widget_snapshots(
        &mut self,
        ctx: &Context,
        api: &WoxApi,
        option: GetWidgetSnapshotsOption,
    ) -> PluginResult<GetWidgetSnapshotsResult> {
        Ok(handle_get_widget_snapshots(
            &mut self.widget_cache,
            ctx,
            api,
            option,
        ))
    }

    fn run_widget_action(
        &mut self,
        ctx: &Context,
        api: &WoxApi,
        option: RunWidgetActionOption,
    ) -> PluginResult<RunWidgetActionResult> {
        Ok(handle_run_widget_action(ctx, api, option))
    }
}

export_wox_plugin!(GoferPlugin);
