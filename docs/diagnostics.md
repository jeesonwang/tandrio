# Diagnostic logs

The standalone CLI writes one JSON object per line under `${TANDRIO_HOME:-$HOME/.tandrio}/logs/`. ACP uses the `.tandrio/logs/` directory in its state directory. The filename follows local dates. Each event has a UTC `timestamp`, `level`, `target`, `pid` and `event`. An explicit `--log-file` selects the older text format and replaces rolling output.

The default level is INFO. Use `RUST_LOG=off` to disable logging. To include preparation, cancellation and cache reset details for an interactive session, run

```sh
RUST_LOG=tandrio::request=debug,tandrio::prompt_cache=debug,sampler::request=debug tandrio
```

## Find turns that need investigation

The shell emits one `TURN_STOP` when a started turn ends. Use `session_id` and `turn_id` for the whole turn and `request_id`, when present, for its last main sampling request. `elapsed_ms` covers the whole turn including retries, tool calls and waits. `outcome` names the shell result. The optional `stop_reason` contains only a recognized provider label.

```sh
# Default rolling JSON logs
rg '"event":"TURN_STOP"' "${TANDRIO_HOME:-$HOME/.tandrio}/logs" | rg '"needs_investigation":true'
# Text logs from --log-file
grep TURN_STOP tandrio.log | grep needs_investigation=true
```

| reason | needs_investigation | Interpretation |
| --- | --- | --- |
| `normal` | false | The final response explicitly reported a normal stop. |
| `interrupted` | false | Cancellation, denied tool permission or a pause for user input. Check `outcome` for the distinction. |
| `failure` | true | A turn error, including an unrecovered stream disconnect. |
| `crash` | true | The supervisor caught a turn worker panic. |
| `limit` | true | Token, request, repetition or continuation limit. A capped `pause_turn` can still return `completed` with partial text or `empty`. |
| `guardrail` | true | Provider refusal. |
| `unknown` | true | A completed or empty turn lacks conclusive final provider evidence. A Chat Completions `[DONE]` alone gives no finish reason. |

Only the last main response counts. A tool call or earlier pause cannot establish normal completion. Check `stream_interrupted` and `request_failed` for transport details. A normal provider stop does not guarantee that the answer fulfilled the task.

## Follow one request

Find a warning and copy its `request_id`. The second command finds related events across rotated files.

```sh
logs="${TANDRIO_HOME:-$HOME/.tandrio}/logs"
rg '"event":"prefix_drift"' "$logs"
jq -c --arg id 'REQUEST_ID' 'select(.request_id == $id)' "$logs"/tandrio.*.log
```

- Use `session_id` and `turn_id` to group work. Child sessions and tool approvals can also carry `parent_session_id` and `tool_call_id`.
- `request_kind` distinguishes `main`, `compaction`, `title`, `difficulty`, `approval`, `approval_review` and `approval_main`. Each sampler request gets its own ID. `attempt` counts sends, including credential refresh and cache-format fallback. Zero means the sampler has yet to send a request.
- `request_started` and `request_cancelled` are DEBUG. Look for `request_retry`, `provider_fallback`, `stream_interrupted`, `request_failed` or `request_completed`. A provider error inside a valid stream can have HTTP status 200. Check `error_kind` and `stage`.
- Missing measurements mean no reading was available. A recorded zero is a real value. Cache events `main` and `compaction` repeat usage from the corresponding completed request. Count each request once.

## Interpret timing

All durations are milliseconds. Main-request preparation runs before sampler timing. `request_prepared` includes tool selection and context construction. It is logged at WARN for preparation lasting at least one second and DEBUG otherwise.

`total_ms` covers sampler work including retries and backoff. `auth_ms`, `encode_ms` and `image_prepare_ms` accumulate across attempts. `response_headers_ms` and `stream_ms` refer to the last send. `first_token_ms` measures time from sampler start to the first meaningful text, thinking or tool delta. `first_text_ms` measures time to the first nonempty text delta. A tool-only response can lack a text reading. These intervals overlap.

## Investigate a cache warning

`prefix_drift` reports which serialized fields changed and the previous and current byte and tool counts. `changed_sections` identifies a system, project or extension section only when its origin can be verified. Ambiguous changes are marked `unknown`. The guard records one warning per transition and lets the request proceed.

Normal changes such as switching models, replacing history or changing the tool roster produce a DEBUG `prefix_epoch_reset` with a `reason`. Check nearby `model_switched`, `skills_catalog_refreshed`, `mcp_catalog_refreshed` and `agents_roles_refreshed` events. For compaction, match `compaction_id` across start, individual summary requests and the terminal outcome. The trigger can be `manual`, `auto` or `hard`.

Rolling logs omit prompt text, tool arguments, raw errors and cache keys. They still contain operational identifiers and may identify a provider or model. Review them before sharing. Logging is best effort. An unwritable log directory does not stop a turn.
