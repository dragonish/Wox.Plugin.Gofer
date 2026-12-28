# Gofer

A [Wox](https://woxlauncher.com/) plugin that shows unread mail and searches messages from your [Gofer](https://gofer.email/) server, and pushes new mail to Wox attention items.

## Screenshots

Search mail:

![Searching mail in Wox](screenshots/search.jpg)

New mail in attention items:

![New mail in Wox attention items](screenshots/attention.jpg)

## Features

- List recent mail or unread mail, grouped into conversations on Gofer v0.28.0 or later, with an unread summary and per-account breakdown
- Search messages by keyword, with sender, account, date, and content previews
- Unread, attachment (📎), starred (★), and conversation-size markers on message results
- Mark a whole conversation as read or unread, and open the full conversation in Gofer (conversation-level actions require Gofer v0.28.0 or later)
- Read messages in a standalone window with HTML rendering, mark as read/unread, copy subject/sender/recipient, and refresh
- Poll Gofer in the background for new unread mail
- Push each new unread message to Wox attention items, with an optional Toast notification
- Report polling failures and recovery through attention items
- Homepage widgets on Wox 2.5.3 or later: an unread mail list card, an unread overview card, and a mail count card showing unread and total counts together
- English and Simplified Chinese UI

## Requirements

- Wox 2.5.3 or later
- A reachable Gofer server
- A Gofer personal MCP token with the `mail.read` scope; the optional `mail.organize` scope is required for marking messages as read. The plugin only uses these mail scopes and does not need the calendar or contacts scopes.
- On a managed-mode Gofer server, an administrator must allow AI access for your account or group in the admin console under **Policies > Advanced > AI access**. Until then Gofer refuses tokens, including tokens created earlier.

## Install

```shell
wpm install Gofer
```

## Setup

1. In Gofer, open **Settings > Advanced > AI access** and create a personal MCP token. On a managed-mode server, ask the administrator to allow AI access first if they have not already.
2. In Wox, open the Gofer plugin settings and fill in:
   - **Gofer address**: for example `https://gofer.example.com` or `http://192.168.1.10:8090`. A trailing `/mcp` is optional.
   - **MCP token**: the personal token from Gofer. It is stored on this machine only and is excluded from Wox cloud sync.
3. Approve the network access request the first time Wox connects to your Gofer host.

### Settings

| Setting | Default | Description |
| --- | --- | --- |
| Gofer address | _(empty)_ | Base URL of your Gofer server. Required. |
| MCP token | _(empty)_ | Personal token from Gofer. Required. |
| Poll interval | `60` s | How often to check for new mail. Minimum 30 seconds. |
| Visible messages per query | `25` | Maximum number of messages shown by `all`, `unread`, and `search`. Range 1–100. |
| Unread messages fetched per poll | `100` | Number of recent unread messages fetched on each background poll. Should be larger than the visible message limit so notifications are not missed or delayed; if smaller, it is raised to at least the visible limit. Range 1–1000. |
| Push new mail to attention items | On | Each new unread message becomes a persistent attention item in Wox. |
| Show a toast for new mail | On | Show a transient Wox Toast when new mail arrives. |
| Default action for mail | Open in Gofer | Action triggered when you press Enter on a mail result or click a mail in the unread mail widget: **Open in Gofer**, **Open in window**, or **Mark as read/unread** (toggles according to the message's current state). |

## Usage

Trigger the plugin with the `mail` keyword:

| Query | Description |
| --- | --- |
| `mail` or `mail all` | Show recent mail; on Gofer v0.28.0 or later each row is a conversation with its message count |
| `mail unread` | Show the unread count, per-account breakdown, and unread mail (conversations on Gofer v0.28.0 or later) |
| `mail search <keyword>` | Search individual messages by keyword; Gofer's search does not return conversation counts yet |
| `mail <keyword>` | Quick search messages by keyword |

### Message actions

Select a message result to see its preview, then use:

- **Open in Gofer**: open the message in the Gofer web interface; for a conversation with more than one message, this becomes **Open conversation in Gofer** and opens the full conversation in Gofer
- **View in window**: open the message in a standalone Wox reader window
- **Mark as read** / **Mark as unread** (toggles according to the message's current state)
- **Mark conversation as read** / **Mark conversation as unread**: shown for messages in a conversation with more than one message (Gofer v0.28.0 or later)
- **Copy subject**
- **Copy sender email**
- **Copy recipient email**

The default action (triggered by Enter) is configurable under **Default action for mail**: **Open in Gofer** (default), **Open in window**, or **Mark as read/unread**. The last option toggles according to the message's current read state.

Messages in a multi-message conversation show an **N in conversation** marker. The reader window also supports opening in Gofer, copying subject/sender/recipient, toggling read state, marking the whole conversation read or unread, and refreshing the message. Message bodies longer than 20,000 characters are truncated with a notice to read the full message in Gofer. Opening a full conversation in Gofer requires Gofer's **Group conversations** setting to be enabled.

### Homepage widgets

On Wox 2.5.3 or later, Gofer provides three widgets for the Wox homepage. Enable **Enable widgets** under **Settings > General > Start page** and add them from **Manage widgets** (or search `widgets`):

- **Unread mail**: a list of unread messages with subject, sender, conversation size, attachment/starred markers, time, and account. Select a message to run the configured default action: open it in Gofer, open it in the Wox reader window, or toggle its read state. The item actions also let you mark its conversation as read or unread. The card actions open Gofer or jump to the `mail unread` query. Per-card settings let you show recent mail including read messages and choose how many messages (1–12, default 3) the card shows.
- **Unread overview**: total unread mail and per-account unread counts from Gofer's unread summary. Select the card to jump to `mail unread` or open Gofer.
- **Mail count**: shows **Unread** (from Gofer's unread summary) and **All mail** (from the all-mail list total) together with no account breakdown. When Gofer groups conversations, the all-mail count is the number of conversations. Zero is shown as `0` rather than an empty state. The card actions jump to `mail unread`, jump to `mail all`, or open Gofer.

All three widgets refresh when the homepage opens and every 60 seconds when background refresh is enabled for the card. When Gofer cannot be reached, the last successful card content stays visible and the error detail is available from Wox's widget error view. If network access to your Gofer host has not been approved yet, the card offers an **Approve network access** action.

## Attention items and notifications

- The first background poll establishes a baseline of existing unread messages and does not notify for them.
- After the baseline, each new unread message creates a persistent attention item that links back to the message in Wox.
- Opening an attention item runs `mail open <id>`, which marks the message as read on Gofer when the token has the `mail.organize` scope. If that fails, the message still opens and stays unread. The attention inbox's own **Mark as read** action only marks the Wox attention item read, not the remote message; use **Open** to mark it read on Gofer.
- Marking a message read from mail queries, the reader window, or the unread mail widget also marks its Wox attention item read.
- At most 20 attention items are pushed per poll to avoid flooding the attention inbox during a bulk import.
- When enabled, new mail shows a Toast. If more than three new messages arrive in one poll, a single summary Toast replaces per-message Toasts.
- If polling keeps failing, a persistent attention item reports the error and opens the plugin settings when selected. The same item is updated when polling recovers.
- Disable **Push new mail to attention items** or **Show a toast for new mail** in the settings if you prefer either form of notification off.

## Privacy and troubleshooting

The MCP token is kept in machine-local Wox settings and is never synced to the cloud. The plugin only connects to the Gofer address you configure, besides opening links in your browser when you choose an open action.

If the plugin does not work, check the message shown in Wox:

- **Gofer is unavailable / not configured**: enter the Gofer address and MCP token in the plugin settings.
- **Token rejected**: re-check or regenerate the MCP token in Gofer **Settings > Advanced > AI access**.
- **AI access not enabled (managed mode)**: an administrator must allow AI access for your account or group in the Gofer admin console under **Policies > Advanced > AI access**. Existing tokens work again once it is allowed.
- **Missing scope**: make sure the token has `mail.read`, and `mail.organize` if you want to mark messages as read or unread.
- **Network access not approved**: approve network access for the Gofer host when Wox asks, or run **Approve network access** from the error result.
- **Could not reach Gofer / HTTP error**: verify the server address and that the Gofer server is running and reachable from this machine.

## License

This project is licensed under the [Mozilla Public License 2.0](LICENSE).
