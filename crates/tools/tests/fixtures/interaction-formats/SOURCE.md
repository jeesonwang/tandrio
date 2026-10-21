# Offline format fixtures

Unmodified JSON-Schema-Test-Suite files, MIT; see LICENSE.
Source commit: `55719286c33ae0d1823bfb65fea10338a19bc37c`.
Repository: https://github.com/json-schema-org/JSON-Schema-Test-Suite
Paths: `tests/draft2020-12/optional/format/{email,uri,date,date-time}.json`.

Git blob SHA-1:

- email.json: 50e214622bbbac75413ee642fe16b263f8bc547e
- uri.json: 0ee48462430e880adaa40815596775eb11cba247
- date.json: a8a19261ad632830760ecf022af760a3baefada4
- date-time.json: 590f2f678147124a0793443d66172511e502c7db
- LICENSE: c28adbadd9114a30a302fef37c3d14f490645c1c

`interaction::formats::tests::official_string_format_answers_and_defaults` reads
all four local files. It runs the 222 string cases (65/41/75/41) through the
actual elicitation FormSchema and checks both accepted answers and schema
defaults (444 validity assertions). Non-string cases are explicitly filtered:
standalone JSON Schema format is ignored for non-strings, while elicitation
properties have an explicit string type that must reject them. This harness
makes no claim to run the full JSON Schema Test Suite or its non-string format
semantics. No network is used during tests.

Run from the workspace:

```sh
/private/tmp/acp-cargo-low-disk test --offline -p tools interaction::formats::tests --lib
```
