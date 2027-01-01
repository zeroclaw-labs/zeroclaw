# OpenAI-compatible chat completions

`POST /v1/chat/completions` lets a client written for the OpenAI API talk to a
ZeroClaw agent. It is a compatibility adapter, not a model proxy: `model` picks
an agent, the agent runs its own tools, and generation settings stay in your
ZeroClaw configuration.

## Turning it on

The endpoint is off by default and answers `404` until you enable it:

```toml
[gateway]
chat_completions_enabled = true
```

It needs the same pairing-derived bearer token as `/webhook`. Send the token as
the API key. Tokens bound to one user are not accepted, because sessions on this
route belong to the shared operator.

Requests are limited by `gateway.webhook_rate_limit_per_minute`, counted apart
from webhook deliveries. One deadline,
`gateway.long_running_request_timeout_secs`, covers the whole request, including
a streamed reply.

## A first request

```sh
curl http://127.0.0.1:42617/v1/chat/completions \
  -H "Authorization: Bearer $ZEROCLAW_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"model": "zeroclaw", "messages": [{"role": "user", "content": "Hello"}]}'
```

With the OpenAI Python SDK:

```python
from openai import OpenAI

client = OpenAI(base_url="http://127.0.0.1:42617/v1", api_key=ZEROCLAW_TOKEN)
reply = client.chat.completions.create(
    model="zeroclaw/researcher",
    messages=[{"role": "user", "content": "Hello"}],
)
print(reply.choices[0].message.content)
```

If `gateway.path_prefix` is set, put it in front of `/v1`.

## Choosing the agent

| `model` | Agent |
|---|---|
| `zeroclaw/<alias>` | The configured, enabled agent with that alias |
| `zeroclaw`, `zeroclaw/default`, empty or absent | The default agent |
| Anything else | `400` |

The response's `model` names the agent that ran. The model behind it is part of
the agent's configuration and cannot be chosen per request.

## Sessions

Every turn is saved. The `x-session-key` header names the session, using only
letters, digits, `_` and `-`; without it a new key is generated. Both ways, the
key comes back in the `x-session-key` response header. It is the same id
`/ws/chat` and `/api/sessions/{id}` use.

What you send decides where the conversation comes from:

- **One message:** the agent continues from the saved session.
- **Several messages:** your messages are the conversation. The saved history is
  not read into the turn, but the new exchange is still added to it.

A session belongs to the agent that first used it. Using it with another agent
is refused, however many messages you send. Ownership needs the SQLite session
backend; other backends get `503`.

Turns in one session run one at a time. Closing the connection cancels the turn,
and so does `POST /api/sessions/{id}/abort`.

## Messages

Roles are `system`, `developer`, `user` and `assistant`, and the last
conversation message must be from `user`. Content is a string or a list of
`text` parts. Images, audio, `tool` messages, `name` and `tool_calls` are
refused.

`system` and `developer` text does not replace or extend the agent's system
prompt. It is placed in front of your user message, labelled as client context,
for that turn only. It is not saved, so send it with every request that needs
it.

## Tools

The agent uses its configured tools and permissions. Tool calls and their
results are not returned to the client.

`tools` can only narrow the set, by name. Descriptions and parameters you send
are ignored in favour of the configured ones. A name the agent does not have is
refused, and so are tools that could act outside the narrowed set, such as
`delegate`. `tool_choice` accepts `auto` and `none`.

Nobody can answer an approval prompt on this route, so a tool call that needs
approval is denied. Under the default `supervised` risk level that includes
`shell`, unless the agent's risk profile pre-approves it.

## Unsupported parameters

These are refused with `400` and the code `unsupported_parameter`, because
ignoring them would suggest they had worked: `temperature`, `max_tokens`,
`max_completion_tokens`, `top_p`, `stop`, `presence_penalty`,
`frequency_penalty`, `n`, `seed`, `response_format`, `logprobs`, `top_logprobs`,
`logit_bias`, `parallel_tool_calls`, `service_tier`, `reasoning_effort`,
`functions`, `function_call`, `modalities`, `audio`, `prediction`,
`web_search_options` and `user`.

A `null` value counts as not sent. `metadata`, `store` and fields not listed
here are ignored. If a client always sends one of the refused parameters, turn
that parameter off in the client.

## Streaming and errors

`stream: true` returns `chat.completion.chunk` events and a final `[DONE]`. Add
`stream_options: {"include_usage": true}` for a last chunk with token counts,
which cover every model call the turn made. Text the agent writes before a tool
call is streamed too, so a streamed reply can contain more than the final answer
that a request without streaming returns.

Errors use OpenAI's `{"error": {...}}` body. Once a stream has started, an error
arrives as an event with that body, followed by `[DONE]`.

OpenAI SDKs retry some failures on their own. A failure after the turn started
carries `x-should-retry: false`, because the agent's tools may already have
acted. Check the outcome before you repeat such a request.

The endpoint answers `503` while `gateway.acp_webchat_cutover` is on, since that
setting retires the session store it saves to.
