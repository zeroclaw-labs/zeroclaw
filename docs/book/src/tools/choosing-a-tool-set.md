# Choosing a tool set

Every model call carries the agent's tool definitions and its system prompt. A
smaller tool set makes each call cheaper, but an agent with fewer tools may need
more calls to finish the same task. Which effect wins depends on the model and
on the work. This page compares the common setups and gives measured numbers
for one frontier model and one local model.

## The setups

`allowed_tools` belongs to the agent's risk profile (see
[`allowed_tools` / `excluded_tools`](mcp.md#authorization-allowed_tools--excluded_tools)),
`optional` to `[tools]` (see [Minimal and full tools](overview.md#minimal-and-full-tools)),
and `builtin_skills` to its runtime profile (see [Skills](skills.md#advanced-config)).

| Setup | Configuration | Tools sent | Fixed tokens per call |
|---|---|---|---|
| Full (default) | none | 44 | 12,148 |
| Minimal | `[tools] optional = []` | 11 | 4,340 |
| Minimal, no built-in skills | minimal plus `builtin_skills = false` | 11 | 2,899 |
| Shell only | `allowed_tools = ["shell"]` | 1 | 2,246 |
| Shell only, guide on demand | `allowed_tools = ["shell", "read_skill"]` | 2 | 1,071 |
| Shell only, no built-in skills | `allowed_tools = ["shell"]` plus `builtin_skills = false` | 1 | 805 |

"Fixed tokens" counts the tool definitions and system prompt of the first
request in a turn, with the o200k tokenizer, on a bare agent with no workspace
files, skills, or MCP servers. Your own agents will be larger by whatever those
add.

Minimal and shell-only cost more than you might expect because neither includes
`read_skill`. Without it, ZeroClaw writes the full text of the built-in
`zeroclaw-docs` guide into every request instead of loading it when needed.
`builtin_skills = false` removes the guide; adding `read_skill` keeps it but
loads it on demand.

A shell-only setup:

```toml
[agents.coder]
risk_profile = "coder"
runtime_profile = "coder"

[risk_profiles.coder]
allowed_tools = ["shell"]

[runtime_profiles.coder]
builtin_skills = false
```

## When to use which

- **Full** is the default and the right choice for general assistants, channel
  bots, and any agent that uses the web, memory, scheduling, delegation, or
  integrations. It is also the safer choice for smaller local models: in the
  measurements below, a 27B local model needed about twice as many calls and
  more than twice the time without the file tools.
- **Minimal** keeps the file, search, memory, web-fetch, and git tools at about a
  third of the full prompt. Add `builtin_skills = false` unless the agent
  configures ZeroClaw itself.
- **Shell only** suits coding and operations agents on frontier models, where
  input tokens per task are the main cost. In the measurements below, shell
  only without built-in skills used about a third of the input tokens of the
  full set, with a similar pass rate.
- **Keep the built-in guide**, or allow `read_skill`, for agents that answer
  questions about ZeroClaw or change its configuration. In the measurements
  below the frontier model found the `zeroclaw` CLI without the guide, but the
  local model did not.

Shell-only agents depend on the [command policy](#shell-only-and-the-command-policy).
Read that section before choosing it.

## What we measured

Five coding tasks, each run twice per setup: fix a failing test, implement a
function from its docstring, total a column in a CSV file, rename a function
across a small package, and find and fix the commit that broke a test. A hidden
test or expected answer decided each run. Input tokens are summed over every
model call in the task, as reported by the provider, so the two models'
tokenizers differ.

Agents ran with `level = "full"`, a 31-command `allowed_commands` list,
`block_high_risk_commands = true`, and a 40-step limit, in a private network
namespace that could reach only the model.

`gpt-6.2-sol` through the OpenAI Codex provider, reasoning effort `medium`:

| Setup | Passed | Calls per task | Input tokens per task | Time per task |
|---|---|---|---|---|
| Full | 10/10 | 8.6 | 97,838 | 48 s |
| Shell only | 8/10 | 11.7 | 46,620 | 52 s |
| Shell only, no built-in skills | 9/10 | 12.9 | 34,037 | 57 s |

Qwen3.8-27B, Unsloth Dynamic IQ4_XS quantization
(`Qwen3.8-27B-UD-IQ4_XS.gguf`), served by llama.cpp build `b1-a029242` with a
262,144-token context on one NVIDIA RTX 3090 (24 GB), sampling temperature 1.0,
top-k 20, top-p 0.95, min-p 0.05:

| Setup | Passed | Calls per task | Input tokens per task | Time per task |
|---|---|---|---|---|
| Full | 10/10 | 13 | 217,123 | 73 s |
| Shell only | 9/10 | 27 | 214,069 | 193 s |
| Shell only, no built-in skills | 10/10 | 23 | 173,492 | 176 s |

Measured on 2026-12-07. Ten runs per setup is a small sample; treat the
differences in pass rate as indicative only.

## Shell-only and the command policy

Every shell-only failure above came from the command policy, not from the
model. Unless `allowed_commands` is `["*"]` and `block_high_risk_commands` is
off, the policy refuses the usual ways a shell writes a file:

- output redirection to a file (`echo ok > answer.txt`)
- `tee`
- `python3 -c` and `python3 -m`, which also rules out `python3 -m unittest`
- unquoted parentheses, which also refuses a heredoc whose body contains them

Agents work around this with `sed -i`, `patch` and `cp`, at the cost of extra
calls. In each of the three failed cloud runs, the model had the right answer
but could not save it.

`allowed_commands = ["*"]` together with `block_high_risk_commands = false`
turns these checks off, so the shell accepts redirection, `tee`, heredocs and
inline interpreter code. That lets the agent write anywhere its account can, so
only do it inside a [sandbox](../security/sandboxing.md) that limits what the
agent can reach.
