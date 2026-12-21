# Application format

An app is an `app.toml` and a WebAssembly module. `omnirt build` packs them into a `.omni` bundle.

## `app.toml`

```toml
manifest_version = 1

[app]
name = "simple_counter"
version = "0.1.0"
description = "Counts how many times it has run."

[execution]
entry = "target/wasm32-unknown-unknown/release/simple_counter.wasm"

[limits]
memory_mb = 16
timeout_ms = 1000
fuel = 50_000_000

[capabilities]
storage = true
data_points = []
```

| Field | Required | Allowed values | Default |
| --- | --- | --- | --- |
| `manifest_version` | yes | `1` | |
| `app.name` | yes | 1 to 64 lowercase letters, digits and underscores, starting with a letter, such as `mess_menu` (Omniport's rule for app names) | |
| `app.version` | yes | a version like `1.2.0` | |
| `app.description` | no | any text | |
| `execution.entry` | yes | a path inside the app to a `.wasm` file, with `/` between folders | |
| `limits.memory_mb` | no | 1 to 4096 | 64 |
| `limits.timeout_ms` | no | 1 to 600000 | 3000 |
| `limits.fuel` | no | 1 or more | 1,000,000,000 |
| `capabilities.storage` | no | `true` or `false` | `false` |
| `capabilities.data_points` | no | data points by their Omniport names. Only `"person.full_name"` so far | `[]` |

Unknown keys are errors, so a typo is reported instead of ignored. The name is also the name of the app's storage.

## The module

The entry must be a binary WebAssembly module, not the text format. It must:

- export a function `run` that takes and returns nothing. omnirt calls it once per run.
- export its memory as `memory` if it imports any host function.
- import nothing but the host functions below. WASI isn't available.

Each run starts from a fresh instance: nothing in memory survives from one run to the next.

## Host functions

All come from the import module `omnirt`. Every parameter and result is an `i32`. Pointers and lengths point into the app's memory.

| Function | Capability | What it does |
| --- | --- | --- |
| `log(ptr, len)` | none | Writes one line of UTF-8 text. A run may log 1 MiB in all. |
| `storage_get(key_ptr, key_len, buf_ptr, buf_len) -> i32` | storage | Returns `-1` if the key isn't set. Otherwise returns the value's length, and copies the value into the buffer if it fits. If it doesn't fit, nothing is copied: grow the buffer and call again. |
| `storage_set(key_ptr, key_len, value_ptr, value_len) -> i32` | storage | Sets the key. Returns `0`, `-2` if the app would be storing more than 1 MiB, or `-3` if the key is empty or longer than 256 bytes. |
| `data_point_get(name_ptr, name_len, buf_ptr, buf_len) -> i32` | the data point named, such as `person.full_name` | Reads a data point about the person using the app. Returns `-1` if the run has no person or they have no value for it. Otherwise returns the value's length, and copies the UTF-8 value into the buffer if it fits, as `storage_get` does. |

These stop the app instead of returning a code: a pointer outside its memory, log text that isn't UTF-8, logging too much, calling a function without the capability it needs, or asking `data_point_get` for a data point omnirt doesn't support. See [capability-system.md](capability-system.md).

In Rust, [`omnirt-guest`](../crates/guest) wraps all of this.

## Bundles

A `.omni` file is a plain tar archive (format 1) or one Zstandard frame containing a tar archive (format 2). `omnirt build` defaults to format 1. Use `omnirt build --format 2` to opt in. `omnirt verify app.omni` reports the detected format.

- List format 1 with `tar tvf app.omni`.
- List format 2 with `zstd -dc app.omni | tar -tvf -`.

```text
simple_counter-0.1.0.omni
├── omnirt-bundle.json
├── app.toml
└── target/wasm32-unknown-unknown/release/simple_counter.wasm
```

The first file is always `omnirt-bundle.json`, the index:

```json
{"format":1,"files":[{"path":"app.toml","size":291,"blake3":"5d1c…"},{"path":"target/…/simple_counter.wasm","size":20811,"blake3":"a07e…"}]}
```

It lists every other file in path order, with its uncompressed size and the BLAKE3 hash of its contents. The index in format 2 has `"format":2`. Its writer uses deterministic tar headers and Zstandard level 3, single-threaded, with no dictionary, an 8 MiB window limit, a frame checksum, and no content-size field. The encoder version is recorded in `Cargo.lock` so builds with the same locked dependencies and settings produce identical bytes.

The bundle's **digest** in either format is the BLAKE3 hash of the exact format 1 JSON index rebuilt from the verified files. It uses `"format":1`, then `files`, with each entry's `path`, `size` and `blake3` in that order. The same files and paths therefore keep the same digest across formats and compression levels.

A bundle is refused, before anything in it is used, if the index isn't first or can't be read, a file isn't in the index or is missing from the bundle, a hash doesn't match, a path leaves the bundle (`..`, `/` at the start, `\`), an entry isn't a regular file, the files add up to more than 64 MiB, or `app.toml` is invalid. Unpacking never overwrites existing files.

Format 2 also limits the index to 4 MiB, the decoder window to 8 MiB, and the entire decompressed tar stream to 72 MiB, including the index, headers and padding. Reading stops when any limit is exceeded. Additional frames and data after the archive are rejected.
