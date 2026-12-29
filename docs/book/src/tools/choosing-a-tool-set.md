# Choosing a tool set

Every model call carries the agent's tool definitions and its system prompt. A
smaller tool set makes each call cheaper, but an agent with fewer tools may need
more calls to finish the same task. Which effect wins depends on the model and
on the work. This page compares the common setups and gives measured numbers
for frontier and local models.

## The setups

`allowed_tools` belongs to the agent's risk profile (see
[`allowed_tools` / `excluded_tools`](mcp.md#authorization-allowed_tools--excluded_tools)),
`optional` to `[tools]` (see [Minimal and full tools](overview.md#minimal-and-full-tools)),
and `builtin_skills` to its runtime profile (see [Skills](skills.md)).

| Setup | Configuration | Tools sent | Fixed tokens per call |
|---|---|---|---|
| Full (default) | none | 43 | 11,887 |
| Minimal | `[tools] optional = []` | 11 | 2,902 |
| Shell only | `allowed_tools = ["shell"]` | 1 | 803 |
| Full, with the built-in guide | `builtin_skills = true` | 44 | 12,134 |
| Minimal, with the built-in guide | minimal plus `builtin_skills = true` | 11 | 3,745 |
| Shell only, with the built-in guide | shell only plus `builtin_skills = true` | 1 | 1,646 |
| Shell only, guide on demand | `allowed_tools = ["shell", "read_skill"]` plus `builtin_skills = true` | 2 | 1,051 |

"Fixed tokens" counts the tool definitions and system prompt of the first
request in a turn, with the o200k tokenizer, on a bare agent with no workspace
files, skills, or MCP servers. Your own agents will be larger by whatever those
add.

The built-in `zeroclaw-docs` guide explains how to operate ZeroClaw itself. It
is off unless the agent's runtime profile sets `builtin_skills = true`. An agent
with `read_skill` then sees only the guide's name and description and loads the
rest when needed. Minimal and shell-only include no `read_skill`, so ZeroClaw
writes the full guide into every request instead; add `read_skill` to load it
on demand. In the default `full` prompt-injection mode, `read_skill` is
registered only when a skill loads on demand, which is why the full set has one
tool fewer without the guide.

A shell-only setup:

```toml
[agents.coder]
risk_profile = "coder"

[risk_profiles.coder]
allowed_tools = ["shell"]
```

## When to use which

- **Full** is the default and the right choice for general assistants, channel
  bots, and any agent that uses the web, memory, scheduling, delegation, or
  integrations. It is also the safer choice for smaller local models: in the
  measurements below, a 27B local model needed about twice as many calls and
  more than twice the time without the file tools.
- **Minimal** keeps the file, search, memory, web-fetch, and git tools at about a
  quarter of the full prompt.
- **Shell only** suits coding and operations agents on frontier models, where
  input tokens per task are the main cost. In the measurements below, shell
  only used about a third of the input tokens of the full set, with a similar
  pass rate.
- **The built-in guide** is worth trying for agents whose job is operating
  ZeroClaw, but measure it on your own tasks first. In the
  [configuration test](#the-built-in-guide-on-configuration-tasks) below,
  agents did as well without it, and it added about 850 tokens to every
  request.

Shell-only agents depend on the [command policy](#shell-only-and-the-command-policy).
Read that section before choosing it.

## What we measured

### Coding tasks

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
| Full, with the built-in guide | 10/10 | 8.6 | 97,838 | 48 s |
| Shell only, with the built-in guide | 8/10 | 11.7 | 46,620 | 52 s |
| Shell only | 9/10 | 12.9 | 34,037 | 57 s |

Qwen3.8-27B, Unsloth Dynamic IQ4_XS quantization
(`Qwen3.8-27B-UD-IQ4_XS.gguf`), served by llama.cpp build `b1-a029242` with a
262,144-token context on one NVIDIA RTX 3090 (24 GB), sampling temperature 1.0,
top-k 20, top-p 0.95, min-p 0.05:

| Setup | Passed | Calls per task | Input tokens per task | Time per task |
|---|---|---|---|---|
| Full, with the built-in guide | 10/10 | 13 | 217,123 | 73 s |
| Shell only, with the built-in guide | 9/10 | 27 | 214,069 | 193 s |
| Shell only | 10/10 | 23 | 173,492 | 176 s |

Measured on 2026-12-07, when the built-in guide was on by default, so the full
set also carried the guide's name and description and `read_skill`. Ten runs per
setup is a small sample; treat the differences in pass rate as indicative only.

### The built-in guide on configuration tasks

Four tasks about the agent's own installation, three rounds each: name the key
that caps daily spending, report the agent's hourly action limit, name the key
that lists its tools, and set its history limit to 30 messages. The agents were
limited to the shell and ran with the guide inlined (`builtin_skills = true`),
without it, or with `read_skill` to load it on demand, in the same sandbox and
with the same limits as above.

| Model | Guide inlined | No guide | Guide on demand |
|---|---|---|---|
| `gpt-6.2-sol` | 11/12 | 12/12, −1% | 10/12, +29% |
| Qwen3.8-27B | 8/12 | 10/12, −26% | 10/12, −2% |

Each cell gives the tasks passed and the change in total input tokens against
the guide inlined. With the guide, agents started by reading this
installation's values with `zeroclaw config list` or `get`. An earlier version
of the guide sent them to `zeroclaw config schema` first, which describes every
possible key and its default rather than this installation's values. On the
same build, the current guide used 55% fewer input tokens than that version on
these tasks with `gpt-6.2-sol` and 53% fewer with Qwen3.8-27B, and took less
time. Every failed run had at least one file write refused by the command
policy below. Measured on 2026-12-10; the per-run results and analysis are in
[zeroclaw-ab](https://github.com/zeroclaw-labs/zeroclaw-ab/tree/main/findings/2026-12-guide-rewrite),
and the earlier version's results, including `claude-opus-5-5`, are in
[the first test](https://github.com/zeroclaw-labs/zeroclaw-ab/tree/main/findings/2026-12-builtin-guide).

## Shell-only and the command policy

Every shell-only failure above came from the command policy, not from the
model. Unless `allowed_commands` is `["*"]` and `block_high_risk_commands` is
off, the policy refuses the usual ways a shell writes a file:

- output redirection to a file (`echo ok > answer.txt`)
- `tee`
- `python3 -c` and `python3 -m`, which also rules out `python3 -m unittest`
- a program piped into `python3` or `node`, or given to them in a heredoc
- `find -fprint`, `-fprintf` and `-fls`
- unquoted parentheses, which also refuses a heredoc whose body contains them

Agents work around this with `sed -i`, `patch` and `cp`, at the cost of extra
calls. In each of the three failed cloud runs, the model had the right answer
but could not save it.

`allowed_commands = ["*"]` together with `block_high_risk_commands = false`
turns these checks off, so the shell accepts redirection, `tee`, heredocs and
inline interpreter code. That lets the agent write anywhere its account can, so
only do it inside a [sandbox](../security/sandboxing.md) that limits what the
agent can reach.
