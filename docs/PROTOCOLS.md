# BYOK Protocols & Metering

**English** &nbsp;|&nbsp; [简体中文](zh-CN/PROTOCOLS.md)

Flint ships with four native LLM protocol adapters managed centrally inside `flint-daemon`. Configure a provider endpoint and API key in **Settings → Providers & Keys**, fetch available models, and start working immediately.

---

## Supported Protocols

| Protocol | Use Case | Default Chat Path | Model Catalog Path |
| --- | --- | --- | --- |
| **OpenAI Chat Completions** | OpenAI & OpenAI-compatible gateways | `/v1/chat/completions` | `/v1/models` |
| **OpenAI Responses** | OpenAI Responses API | `/v1/responses` | `/v1/models` |
| **Anthropic Messages** | Anthropic & compatible proxies | `/v1/messages` | `/v1/models` |
| **Google Gemini** | Google Gemini API & gateways | `/v1beta/models/{model}:streamGenerateContent?alt=sse` | `/v1beta/models` |

### Endpoint Normalization & Validation
- Supplying a base origin automatically appends the default method path; custom gateway prefixes (such as `/gateway/v1`) are preserved and suffixed as needed.
- Only **HTTPS** and **loopback HTTP** (`localhost`, `127.0.0.1`, `::1`) endpoints are accepted. Embedded URL credentials, query strings, and invalid path characters are rejected.

---

## Reasoning Effort

Flint provides a unified 5-level reasoning effort control (`Off / Low / Medium / High / XHigh`) configurable per session or per orchestration role. When unset — or when a model marks reasoning as unsupported — no reasoning parameters are injected.

| Protocol | Request Mapping |
| --- | --- |
| **OpenAI Chat Completions** | Sends `reasoning_effort`; newer reasoning families automatically switch to `max_completion_tokens` |
| **OpenAI Responses** | Sends `reasoning.effort` and requests encrypted reasoning items + summaries when enabled; omitted when off |
| **Anthropic Messages** | Sets `thinking.budget_tokens` and expands the output limit accordingly; explicitly disables thinking when off |
| **Google Gemini** | Adapts `thinkingConfig` budget or thinking level per model family; suppresses visible thoughts when off |

---

## Streaming & Multi-Turn Tool Replay

- **Strict Terminal Verification**: All four protocols decode through a unified SSE pipeline into text, reasoning, tool rounds, usage, and terminal states. Malformed frames, truncated streams, and abnormal finish reasons are caught and never treated as successful completions.
- **Stream Resilience**: Transient network failures retry with bounded backoff; `length` / `max_tokens` cutoffs trigger automatic bounded continuation; tool-only rounds without a final reply are nudged to produce a concise summary.
- **Faithful Tool & Signature Replay**: Multi-turn tool loops preserve call IDs, block ordering, and protocol-specific reasoning artifacts (Responses encrypted reasoning items, Anthropic thought signatures, Gemini `thoughtSignature`) to maintain context continuity and cache hits.

---

## Multimodal Vision

- Attach images from disk or paste screenshots directly with **`Ctrl+V`** (PNG, JPEG, WebP).
- Up to **4 images** per turn (**10 MiB** each), attached to the active user turn and encoded using each protocol's native vision format (`image_url`, `input_image`, `image`, or `inlineData`).

---

## Prompt Caching & Exact Decimal Metering

### Stable Prefixes & Cache Hygiene
- System prompts, workspace rules (such as `AGENTS.md`), and tool schemas are ordered deterministically to minimize prefix churn.
- Official OpenAI and Anthropic endpoints receive native prompt-caching hints, with per-role reuse tracking to avoid paying for cold cache rewrites.

### Normalized Usage & Cost Calculation
Provider usage reports are normalized into a single accounting model and priced with **exact decimal arithmetic** (missing rates stay explicitly unknown and are never fabricated as `0`):

```text
total_input  = uncached_input + cache_read + cache_write
native_cost  = (uncached_input * input_price + cache_read * cache_read_price
                + cache_write * cache_write_price + total_output * output_price) / 1,000,000
display_cost = native_cost * exchange_rate * multiplier
```

- **Built-In Reference Price Book**: When custom pricing is off, Flint matches exact upstream model IDs against its built-in reference rates (including tiered long-context pricing) and honestly reports unknown prices for unlisted models.
- **Custom Pricing & Multipliers**: Enable custom pricing per model to override USD-per-million rates and relay multipliers for third-party gateways.
- **Context Waterline & Trimming**: Click the circular context meter in the composer to inspect per-step token breakdowns, cache hit rates, and session totals, or trim older large tool outputs from the model context without deleting local history.
