---
id: inbox
title: The inbox
parent: configuration
order: 34
actions: []
---

# The inbox

The native inbox brings your mail and tasks into thegn's notifications. The
daemon polls each account you configure and records new items as notification
rows of kind `inbox_item`, shown as `[<account>] <title>`. Rules can fire on
them (see [[automations]]) and the Lead reads them (see [[lead]]). It is
read-only: thegn never marks mail read, completes a task or replies.

Inbox rows show the account name so items with the same provider id in separate
accounts stay distinct. A failed refresh keeps that account's last good rows
and read state in the Notifications section, with the account error shown
alongside other accounts' items.

It is off by default. Nothing runs unless `[daemon] enabled`,
`[daemon] headless_producers` and `[inbox] enabled` are all `true` and at least
one enabled account has an implemented kind. The UI never polls the inbox. No
rule is needed for items to appear: they are for you to see. Restart the daemon
after upgrading (schema v116 adds the `inbox` producer lease).

```toml
[daemon]
enabled = true
headless_producers = true

[inbox]
enabled = true
poll_interval_secs = 300   # default for accounts; never below 60
```

`[inbox]` is read from your global config only. It is not honoured in a repo,
workspace or profile overlay, and the Lead cannot set it.

## Slack Socket Mode

The Slack Socket Mode adapter is off by default. It accepts events only from
the listed workspace ids and requires the app-level token as a SecretRef.
Mention and thread-reply events are normalized for a future intake consumer;
this adapter does not start agent runs.

```toml
[inbox.slack_socket]
enabled = true
app_token = "keyring:slack-app"
bot_user_id = "U123456"
allowed_workspaces = ["T123456"]
```

`thegn secret set slack-app` reads the token from stdin and prints a SecretRef.
Use that reference as `app_token`; it may be a `keyring:` or `file:` reference.
The token value must not appear in config.

## Accounts

Each `[[inbox.accounts]]` entry has a `name` (lowercase letters, digits, `_`
and `-`, up to 40 characters), a `kind`, and the common keys `enabled`,
`poll_interval_secs` (`0` inherits), `max_items` (1 to 500, default 50) and
`timeout_secs` (1 to 120, default 30). `timeout_secs` bounds backend I/O for
one fetch, including every request and page, in the daemon and in `thegn inbox
test`. Synchronous secret resolution can finish before the runtime observes
an expired deadline.

### Gmail or any mail server over IMAP

Use `kind = "imap"` with an app password. Gmail needs 2-step verification on
and an app password; thegn has no Google sign-in.

```toml
[[inbox.accounts]]
name = "mail"
kind = "imap"
host = "imap.gmail.com"
port = 993                       # TLS
username = "you@example.com"
password = "keyring:inbox-mail"
mailbox = "INBOX"
unseen_only = true
```

Only the `From`, `Subject` and `Message-ID` headers are read, and at most the
first 8 KiB of them per message, so one oversized header cannot fail a poll. A
`Subject` or `From` cut by that limit keeps its available prefix; a cut
`Message-ID` is treated as absent instead of producing a link.

A `mailbox` name with non-ASCII characters is sent in modified UTF-7 for you;
an all-ASCII name (including one you already wrote in modified UTF-7) is sent
as written.

When the server rejects a login or another IMAP command, the error names the
command and at most a recognized protocol response code; server free text is
never shown.

Store the secret first, without it appearing on a command line:

```sh
printf %s "$APP_PASSWORD" | thegn secret set inbox-mail
```

### Todoist

```toml
[[inbox.accounts]]
name = "tasks"
kind = "todoist"
token = "keyring:inbox-todoist"
filter = "today | overdue"       # default
```

### Any command

`kind = "command"` runs an argv (no shell) and reads items as newline-delimited
JSON from its stdout. `exec` is accepted as an alias. This is how to read mail
through the Himalaya v3 CLI or issues through a Jira JQL script:

For a command account, only a program path beginning with `~/` expands against
the daemon user's home directory. A bare program name (including `~`) is
looked up on `PATH`.

```toml
[[inbox.accounts]]
name = "himalaya"
kind = "command"
command = ["sh", "-c", """
output="$(himalaya envelope search --json --page-size "$THEGN_INBOX_MAX_ITEMS" is:unread)" || exit $?
printf '%s\n' "$output" \
  | jq -c '{method:"items", params:{mode:"snapshot", items:[.envelopes[] | {
      id: ("msg-" + .id), title: (.subject // ""),
      from: ([.from[]? | (.name // .email // "")] | join(", ")),
      labels: [.flags[]? | (.iana // .raw)]}]}}'
"""]

[[inbox.accounts]]
name = "jira"
kind = "command"
command = ["/home/me/bin/jira-inbox.sh"]   # runs your JQL, prints items
cwd = "/home/me"
env = { JIRA_TOKEN = "keyring:inbox-jira" }
```

An `env` key must be non-empty and contain no `=` or NUL, and a value must
contain no NUL; `thegn config validate` refuses anything else.

`cwd` must be an existing directory. A missing or misspelled `cwd` fails the
fetch with `cwd not found` (and `thegn inbox test` and the probe report it)
instead of running the command somewhere else.

The command prints newline-delimited JSON, one message per line. Items come in
`{"method":"items","params":{"items":[...]}}` lines; each item is an object
with `id` and optionally `title`, `url`, `from`, `labels`, `due`, `updated_at`
and `priority`; a `null` optional field counts as omitted. Several `items`
lines are joined. A `{"method":"log",
"params":{"level":"...","message":"..."}}` line goes to the daemon log only.
A run that prints no `items` line, an unknown method, or more than
`THEGN_INBOX_MAX_ITEMS` items fails as a whole and changes nothing. The
Himalaya example checks its exit status before mapping output because v3 may
print partial JSON and still exit with an error.
The command receives `THEGN_INBOX_ACCOUNT`, `THEGN_INBOX_CURSOR` and
`THEGN_INBOX_MAX_ITEMS` in its environment. An item with a missing or empty
string `id` is dropped; a non-string `id` makes the items message malformed
and fails the run.

### Reserved kinds

`gmail`, `jmap`, `outlook` and `slack` are reserved names. They are not
implemented, and an account using one is refused by `thegn config validate`.

## Secrets: credentials stay in the daemon

Nonempty `token` and `password` secret references (`keyring:`, `env:` or
`file:`) are resolved in the daemon at fetch time. A literal `token` or
`password` is refused by `thegn config validate`. A
command's `env` values may be secret references or plain strings; a nonempty
reference that does not resolve fails the fetch before the command starts.
Empty references such as `env:` pass through as plain strings. Set a keyring
secret with `thegn secret set <name>` (pipe the value in) and refer to it as
`keyring:<name>`; see [[privacy]].

References are resolved in the daemon at fetch time, and only then. The Lead
never receives them: it sees only the sanitized notification rows and the
`producers.status` reply, whose error strings are scrubbed and capped at 200
characters.

## The first poll is a baseline

The first successful poll of an account, and the first after its settings
change, records what is there so old items do not fire. It shows at most the 20
newest as notifications and submits no rule events. Later polls notify, and
submit rule facts, for new ids only. An item that leaves the account's set and
comes back counts as new. The seen-set is kept per account (at most 2,000 ids)
in the database, separate from notifications, so clearing notifications never
re-fires old items. If the daemon stops after routing an item but before saving
the new seen-set, replay checks the existing notification and does not emit a
duplicate fact. If routing did not record a notification, the item remains
eligible for rule evaluation on replay.

## Untrusted text

Everything an item carries comes from outside. Before it is stored, titles,
senders, labels, URLs and ids are stripped of control, bidi and zero-width
characters, whitespace is collapsed, and lengths are capped (title 300, sender
120, URL 2048 and `http(s)` only or dropped, id 128 characters of
`A-Za-z0-9._:@+=-` or the item is dropped, up to 16 labels of 64 characters).
For IMAP messages with multiple `From` mailboxes, the displayed sender uses
the first mailbox; comments do not supply its address or name.
Item text never becomes a command, environment value, path, scope, rule,
autonomy level or approval.

## Commands

```sh
thegn inbox list [--account <a>] [--unread] [--json]
thegn inbox test <account> [--json]   # fetch once; shows counts, stores nothing
thegn inbox status [--json]           # per-account last poll, count, error
```

## Rules on inbox items

`when = "inbox_item"` rules can select with `inbox_account`, `inbox_kind` and
`inbox_label`. An item's title reaches a rule only as `message`.

- `inbox_item` rules are capped at `review` autonomy, never `merge`.
- A `pipeline.start`, `sessions.open` or `lead.wake` action on an `inbox_item`
  rule may not use `{message}` in its template; `thegn config validate`
  refuses it. A sender can write any title, so it must not reach a prompt.

To evaluate a rule against the checked-in normalized inbox event without
running its action, use this dry-run command (see [[automations]]):

```sh
thegn automations test <rule> --fixture test/fixtures/automation/inbox_item.json
```

For the fixture dry run, define a named rule in global config or the active
profile. This example matches the fixture's account, kind and label:

```toml
[[automations.rules]]
name = "urgent-work-inbox"
when = "inbox_item"
autonomy = "review"

[automations.rules.if]
inbox_account = "work"
inbox_kind = "command"
inbox_label = "urgent"

[automations.rules.then]
cap = "notify.push"
title = "Urgent inbox item"
body = "Review the new work item"
```

Run the fixture command from the source checkout root, or pass an absolute
fixture path. `thegn inbox list --account work` independently checks rows that
already exist; it does not create a fixture item or a rule. The fixture dry run
checks rule evaluation and the planned action without fetching an account or
changing the database. `thegn automations test` finds the named rule in compiled
config and resolves relative fixture paths from the current working directory.
Check `thegn automations list` for the rule's effective autonomy and any cap
note. A real item is submitted for rule evaluation only after that account's
baseline poll, and policy may still skip a matching rule.

## Why calendar is separate

Events are time-keyed and read by the bars and the calendar overlay with their
own sync, so they stay on the calendar seam (see [[calendar]]). The inbox is
for items that need attention, not a schedule.
