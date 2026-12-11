# noroshi (狼煙)

Signal-fire alerts for AI coding agents. noroshi reads a Claude Code hook
payload on stdin, decides whether the event is worth the operator's attention,
and delivers it to every configured backend: an [ntfy](https://ntfy.sh) topic
(phone push), a Discord webhook, or both.

guardrail is what the agent must not do; noroshi is what the operator must be told.

## CLI

```bash
noroshi hook                   # Claude Code hook entrypoint; always exits 0, prints nothing
noroshi hook --explain         # the same, and say on stderr why it was silent or which backends it reached
noroshi check                  # report the config and whether each backend can deliver
noroshi test [--event Stop]    # send one test alert through every backend
```

`--config <path>` overrides `$XDG_CONFIG_HOME/noroshi/noroshi.yaml`.

## Configuration

```yaml
host: workstation
events:                         # per event: signal | silent; unlisted = silent
  Stop: signal
  Notification: signal
  SubagentStop: silent
  SessionEnd: silent
ntfy:
  server: https://ntfy.sh       # default; the single-server spelling
  servers: [https://plo.example.ts.net:2586, https://ntfy.sh]  # each gets its own copy; replaces server
  topic_file: /path/to/topic    # read at run time; the topic is a secret
  proxy: socks5h://relay.example:11080       # optional; every ntfy server is reached through it
  delivery: { attempts: 3, backoff_ms: 1000, direct_fallback: false }  # default attempts 1
  priorities: { Stop: 5, Notification: 4 }   # 1..5, default 3
  tags: { Stop: [white_check_mark] }
  titles: { Stop: "Done" }
webhook_url_file: /path/to/discord-webhook   # optional Discord backend
webhook_hosts: [discord.com, discordapp.com] # default; replaces, never adds
mention: "<@123>"                            # optional Discord mention
```

Every `servers` entry is a separate ntfy backend: a message is published to
each, one failure never stops the others, and `noroshi send` succeeds when any
one delivers. A fleet's own ntfy goes first and ntfy.sh stays as the phone's
fan-out copy.

`ntfy.proxy` sends every ntfy request through one relay (`socks5h://`, `socks5://`
or `http://`), for a host whose own egress cannot reach the server. Backends are
then named `ntfy <server> via <proxy>`. Unset, the `ALL_PROXY` / `HTTPS_PROXY`
environment applies as before.

`ntfy.delivery` widens the single attempt. `attempts` tries a route again on a
transport failure or a 5xx, pausing `backoff_ms` and doubling it each time; a
429 or any other answer ends the route at once, so a rate limit is never
hammered. `direct_fallback: true` sends once more with no proxy after every
proxied try failed in transport; leave it off where policy requires the relay.
A fallback delivery reports `direct after the proxy failed`.

Secrets are never values in the config, only paths read when an alert fires, so
a topic or webhook never lands in a Nix store path. ntfy is published as JSON to
the server root, so the topic stays out of the URL.

An alert carries the host, the event and the first eight characters of the
session id. Nothing else from the payload (prompts, messages, paths, code) is
sent anywhere.

The Discord backend posts only to a `webhook_hosts` entry, matched whole as
`host` or `host:port`. On a Discord host the path must also be `/api/webhooks/`.
Anything else is refused before a request exists, so a mistyped secret cannot
post to the host it happens to name, and the refusal names the secret's path,
never its contents. To allow another host, set the list in `/etc`, the user
config, `--config` or `NOROSHI_WEBHOOK_HOSTS`. A `.noroshi.yaml` in the working
tree cannot change it: `noroshi check` reports that entry as ignored and the rest
of the file still applies.

A bad entry (an unknown policy, a priority outside 1..5) is ignored on its own
and reported by `noroshi check`; one backend failing never stops another.

Silence carries its reason: `noroshi hook --explain` says why an event sent
nothing (set to silent, not listed, a bad entry, no backend, a bad payload), so a
quiet event can be told from a broken one. It writes to stderr only and still
exits 0, and it names the event but no other part of the payload.

## Modules

| Module | Responsibility |
|--------|----------------|
| `config` | `noroshi.yaml`; per-entry resolution of policies and ntfy priorities (`Priority` is 1..=5) |
| `alert` | `Alert` from a payload: host, event, 8-char session label, nothing else |
| `verdict` | `decide`: payload and config to `Signal(Alert)` or `Silent(reason)`, the one decision `noroshi hook` acts on and `--explain` reports |
| `sink` | `Sink` (Discord, Ntfy) builds an `HttpRequest` from an `Alert` or a composed `Message` (`noroshi send`, JSON on stdin; plantao delivers through it); `Transport` sends it (`Ureq` in production, a recorder in tests) |

## Wiring

In the pleme-io fleet, blackmatter-claude's `noroshi` options render the config
and register `noroshi hook` only on events set to `signal`.

## License

MIT
