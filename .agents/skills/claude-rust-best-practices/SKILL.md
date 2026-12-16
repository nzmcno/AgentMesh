---
name: claude-rust-best-practices
description: This skill should be used when writing, reviewing, or refactoring Rust code. Activate when the user asks about Rust patterns, error handling, performance, testing, types, generics, pointers, async, concurrency, unsafe code, API design, serde, or naming. Also activate for any task that involves creating or editing .rs files or Cargo.toml files.
version: 1.1.0
---

# Rust Best Practices

Apply these rules whenever writing or reviewing Rust code. They are distilled from the
[Apollo GraphQL Rust Programming Best Practices Handbook](https://github.com/apollographql/rust-best-practices),
[Microsoft's Pragmatic Rust Guidelines](https://microsoft.github.io/rust-guidelines/),
the [leonardomso/rust-skills](https://github.com/leonardomso/rust-skills) rule collection,
and the official [Rust API Guidelines](https://rust-lang.github.io/api-guidelines/).
Consult those sources for deeper context, rationale, and worked examples.

---

## Ownership & Borrowing

- **Borrow over clone.** Prefer `&T`, `&str`, `&[T]` over owned `T`, `String`, `Vec<T>` in function parameters.
- **Never accept `&String` or `&Vec<T>`** — take `&str` / `&[T]`; they accept strictly more callers.
- **Make ownership requirements explicit.** If a function needs ownership, require it in the signature — never clone inside a function to work around a borrow.
- **Clone at the last possible moment.** If cloning is genuinely needed, delay it as long as possible.
- **Use `.cloned()` / `.copied()`** at the end of an iterator chain instead of `.map(|x| x.clone())`.
- **Use `Cow<'_, T>`** when a function might or might not need to own its data.
- **Use `mem::take` / `mem::replace`** to move a value out of a `&mut T` without cloning.
- Rely on lifetime elision; add explicit lifetimes only when the compiler requires them.
- `&T` for shared read access · `&mut T` for exclusive mutation · `Box<T>` for heap-allocated owned data.

## Copy Types

- Derive `Copy` only when: all fields are `Copy`, the struct is ≤24 bytes, and it holds no heap allocations.
- Never derive `Copy` on types containing `String`, `Vec`, or other heap-owning fields.
- Enum size is determined by its largest variant — factor this into `Copy` decisions. **Box large variants** (`Large(Box<BigStruct>)`) to keep the enum small.

## Option & Result Patterns

- **`let Ok(x) = expr else { return Err(...); }`** — preferred early-return pattern (flat, readable).
- **`if let Ok(x) = expr { ... } else { ... }`** — when the else-branch needs computation.
- **`match`** — when pattern-matching on inner types or transforming `Result<T,E>` to `Result<Option<U>,E>`.
- **`.ok()`, `.ok_or()`, `.ok_or_else()`** — for conversions between `Option` and `Result`; never use a `match` that just maps `Ok(t) => Some(t), Err(_) => None`.
- **Never use `unwrap()` or `expect()` in production code.** Reserve them for tests and provably-impossible cases.

## Pattern Matching

- **Use `matches!(expr, Pattern)`** for boolean pattern tests instead of a `match` returning `true`/`false`.
- **Match owned enums exhaustively** — avoid catch-all `_` arms that silently absorb new variants.
- Use `@` bindings (`n @ 1..=9`) to capture a value while matching against a pattern.
- Use if-let chains (`if let Some(x) = a && x > 0`) to combine bindings and conditions.

## Lazy Allocation

- Use `*_else` variants whenever the fallback allocates or calls a function:
  - `unwrap_or_else(|| ...)` not `unwrap_or(expensive_call())`
  - `ok_or_else(|| ...)` not `ok_or(format!(...))`
  - `map_or_else(|e| ..., |v| ...)` not `map_or(String::new(), |v| ...)`

## Iterators vs. `for` Loops

- **Prefer iterators** for collection transforms — the compiler fuses chains into a single tight loop and eliminates bounds checks.
- **Prefer `for`** when you need early exits (`break`/`continue`/`return`) or simple side-effects.
- **Never collect into an intermediate `Vec`** just to hand it to the next step — pass the iterator directly (`fn process(iter: impl Iterator<Item = T>)`).
- Use `.sum()` over `.fold(0, |acc, x| acc + x)` — the compiler can specialize it.
- Iterators are **lazy**: no work happens until a consumer (`.collect()`, `.sum()`, `.for_each()`, etc.) is called.
- Prefer `.iter()` over `.into_iter()` unless you need to consume the collection.
- Use `.enumerate()` instead of a manual counter variable.

## Error Handling

- **Return `Result<T, E>`** from any fallible function. Expected failures (bad input, I/O, network) are `Err`; they are not panics.
- **Panic on detected programming bugs** — a broken invariant that code cannot act upon at runtime warrants `panic!`/`unreachable!`, not an error the caller must launder. Every intentional panic message must state what went wrong and include the relevant values.
- **Use `thiserror`** for library/crate error types. Derive with `#[derive(Debug, thiserror::Error)]` and use `#[from]` for automatic conversion chains:
  ```rust
  #[derive(Debug, thiserror::Error)]
  pub enum MyError {
      #[error("invalid data: {0}")]
      InvalidData(String),
      #[error(transparent)]
      Io(#[from] std::io::Error),
  }
  ```
- **Use `anyhow` only in binaries**, never in libraries — it erases error types that callers need. In binaries, add context at each level with `.context("reading config")` / `.with_context(|| ...)`.
- **Preserve source chains** with `#[from]`/`#[source]` so callers can walk `err.source()`.
- **Error messages are lowercase without trailing punctuation** ("invalid header", not "Invalid header.") — they compose into chains.
- **Use `?`** for propagation. Use `inspect_err(|e| tracing::error!(...))` for logging. Use `map_err` to transform errors.
- **Async errors** must implement `Send + Sync + 'static` across `.await` boundaries.
- **Test error messages** via `err.to_string()` when `PartialEq` isn't implemented on the error type.

## Numeric & Arithmetic Safety

- **Handle overflow explicitly** in arithmetic that can exceed bounds: `checked_*`, `saturating_*`, `wrapping_*`, or `overflowing_*` — never rely on debug-mode panics.
- **Never use `as` for narrowing casts.** Use `From` for lossless widening and `TryFrom` for narrowing (`u64::try_from(x)?`).
- **Never compare floats with `==`.** Compare against a tolerance; use `total_cmp` for ordering/sorting.
- Use `NonZeroUsize` and friends to forbid zero in the type and unlock the niche optimization (`Option<NonZeroUsize>` is pointer-sized).
- Bound values with `.clamp(min, max)` instead of manual min/max chains.

## Async & Await

- **Never hold a `Mutex`/`RwLock` guard across an `.await` point.** Drop the guard first, or use `tokio::sync::Mutex` when the lock must span awaits.
- **Move CPU-bound or blocking work to `spawn_blocking`** (or `rayon`); never block the async executor — use `tokio::fs`, not `std::fs`, in async code.
- **Run independent futures concurrently** with `join!` / `try_join!`; race them with `select!`.
- **Futures used in `select!` branches must be cancellation-safe** — losing a `select!` race drops the future mid-flight; don't lose buffered data.
- **Use bounded channels** (`mpsc::channel(n)`) for backpressure; unbounded channels are an OOM waiting to happen. Channel choice: `mpsc` for queues, `oneshot` for request/response, `broadcast` for pub-sub, `watch` for latest-value.
- Use `JoinSet` to manage dynamic collections of spawned tasks; use `CancellationToken` for graceful shutdown.
- Use native `async fn` in traits (stable since 1.75); reach for `#[async_trait]` only when you need `dyn` dispatch.
- Public async types and futures should be `Send` so they work with multi-threaded runtimes.
- Long-running loops in async tasks should contain `yield_now().await` points for fair scheduling.

## Concurrency

- **Use `rayon`'s `par_iter()`** for CPU-bound data parallelism; keep `tokio` for I/O-bound concurrency.
- **Use `std::thread::scope`** to borrow stack data across threads without `Arc`.
- Prefer message passing (channels) over shared mutable state; when sharing, `Arc<Mutex<T>>` / `Arc<RwLock<T>>` (RwLock only when reads dominate).
- For atomics, use the weakest correct memory `Ordering` — and if you're unsure, you probably want a `Mutex`.
- Prefer `thread_local!` with `Cell`/`RefCell` over `static mut` (which is UB-prone and denied in edition 2024).

## Performance

- **Don't optimize without measuring.** Use `cargo flamegraph` and `cargo bench` (with `criterion` and `std::hint::black_box`) first; always profile with `--release`.
- Run `cargo clippy -- -D clippy::perf` for performance lint feedback.
- **Pre-size collections:** `Vec::with_capacity(n)` / `HashMap::with_capacity(n)` when the size is known or estimable.
- **Reuse allocations:** `.clear()` and reuse buffers in loops; `clone_from(&src)` instead of `*x = src.clone()`; `drain(..)` to empty while keeping capacity.
- **Avoid `format!` in hot paths** — use string literals when static, or `write!` into an existing buffer.
- Use the `Entry` API (`map.entry(k).or_insert_with(...)`) instead of a `contains_key` + `insert` pair.
- Wrap `Read`/`Write` in `BufReader`/`BufWriter` for many small I/O operations.
- Store frequently-read immutable data as `Box<[T]>` / `Arc<str>` instead of `Vec<T>` / `String`.
- Consider `SmallVec` for usually-small collections and `ahash`/`FxHashMap` when HashDoS resistance isn't needed.
- Keep small `Copy` types on the stack. Heap-allocate types >512 bytes; prefer `&T` over passing by value.
- Heap-allocate recursive data structures with `Box<T>`.
- Only use `#[inline]` when benchmarks prove it helps — the compiler inlines well without hints.
- Release profile for maximum performance: `lto = "fat"`, `codegen-units = 1`; consider `target-cpu=native` when the deployment hardware is known.

## Collections

- Default to `Vec`; use `VecDeque` for queues/deques; avoid `LinkedList`.
- Maps by access pattern: `HashMap` (fast, unordered) · `BTreeMap` (sorted, range queries) · `IndexMap` (insertion order).
- Use `HashSet`/`BTreeSet` for membership tests and dedup — not linear `Vec::contains`.
- Use `BinaryHeap` for priority queues / repeated max-extraction.

## Linting

- **Always run:** `cargo clippy --all-targets --all-features --locked -- -D warnings`
- **Never silence warnings with `#[allow(...)]`.** Use `#[expect(clippy::lint_name, reason = "...")]` — it also warns when the suppression becomes unnecessary.
- Key lints to enforce: `redundant_clone`, `needless_borrow`, `clone_on_copy`, `large_enum_variant`, `needless_collect`, `map_unwrap_or`.
- Configure workspace-level lints in `Cargo.toml`:
  ```toml
  [workspace.lints.clippy]
  all = { level = "deny", priority = 10 }
  redundant_clone = { level = "deny", priority = 9 }
  pedantic = { level = "warn", priority = 3 }
  ```
- Broader static verification for CI: `cargo fmt --check`, `cargo audit` (vulnerable deps), `cargo hack` (feature combinations), `cargo udeps` (unused deps), and `cargo miri test` for crates containing `unsafe`.

## Unsafe Code

- Valid reasons for `unsafe` are FFI, measured performance, and novel abstractions — never convenience or bypassing the borrow checker.
- **Every `unsafe` block needs a `// SAFETY:` comment** stating why the invariants hold; every `unsafe fn` needs a `# Safety` doc section stating what the caller must uphold.
- **Minimize the scope**: wrap only the operation that requires unsafety, not surrounding safe code.
- `unsafe` on a function means "misuse risks undefined behavior" — don't mark functions unsafe for merely dangerous-but-sound behavior.
- Never expose *unsound* safe APIs: if safe code can trigger UB through your abstraction, the abstraction is broken.
- Use `MaybeUninit<T>` for uninitialized memory — never `mem::uninitialized()`/`mem::zeroed()` for types with invariants.
- Run `cargo miri test` in CI for any crate containing `unsafe`.

## API Design

- **Parse, don't validate:** convert unvalidated input into a validated type at the boundary (`Email::parse(s) -> Result<Email>`), so the rest of the code can't hold bad data.
- **Newtype wrappers** prevent mixing semantically different values: `UserId(u64)`, `Miles(f64)`. Use `#[repr(transparent)]` for FFI newtypes.
- **Implement `From<T>`, never `Into<U>`** — `From` gives you `Into` for free. Implement `TryFrom` for fallible conversions and `FromStr` to enable `.parse()`.
- **Flexible parameters:** accept `impl Into<String>`, `impl AsRef<Path>`, `impl Iterator<Item = T>`, `impl Read`/`impl Write` at API boundaries rather than concrete types.
- **Builder pattern** for complex construction: setters are infallible and `#[must_use]`; validation happens once in `.build() -> Result<T>`.
- **Mark `#[must_use]`** on functions and types where ignoring the result is likely a bug.
- **Derive the standard traits** (`Debug`, `Clone`, `PartialEq`, and where sensible `Eq`, `Hash`, `Default`) on public types. All public types implement `Debug` (redact sensitive fields); user-readable types implement `Display`.
- Use `#[non_exhaustive]` on public enums/structs that may grow, and sealed traits to prevent external implementations.
- Prefer `std` types over third-party types in public signatures — leaked dependency types make semver upgrades breaking.
- Cargo features must be **strictly additive** — any combination must compile and work. Make `serde` support a feature flag in libraries.
- Public items should be reachable through exactly one canonical path.

## Generics & Dispatch

- **Default to static dispatch** (`impl Trait` / `<T: Trait>`): zero runtime cost, better for performance-critical paths.
- **Use dynamic dispatch** (`Box<dyn Trait>`, `Arc<dyn Trait>`) only when runtime polymorphism is required: heterogeneous collections, plugin architectures, or stable public API boundaries.
- Prefer `&dyn Trait` over `Box<dyn Trait>` when ownership isn't needed.
- Use `Arc<dyn Trait + Send + Sync>` for shared trait objects across threads.
- **Don't box prematurely inside structs** — use generics internally; box only at public API boundaries.
- Object safety requires: no generic methods, no `Self: Sized` bounds, methods take `&self`/`&mut self`/`self`.
- Use an **associated type** when each impl has exactly one output type; use a **generic parameter** when a type implements the trait for many input types.
- Respect the orphan rule — wrap a foreign type in a newtype to implement a foreign trait for it.
- Return closures as `impl Fn(...)`, not `Box<dyn Fn(...)>`; accept callbacks with the least restrictive bound (`FnOnce` when called once, then `FnMut`, then `Fn`).

## Type State Pattern

- Encode state as types using `PhantomData<State>` to make illegal states unrepresentable at compile time.
- State transition functions should be the only entry point (e.g., `fn open(path) -> Result<File<Opened>>`).
- Use when enforcing API invariants, required-field builders, or protocol state machines.
- Avoid when states are trivial, runtime flexibility is needed, or type signatures become impractical.
- `PhantomData` is erased at compile time — no runtime overhead.
- More broadly: use enums for mutually exclusive states and validated newtypes instead of stringly-typed APIs.

## Pointer Selection

| Need | Use |
|------|-----|
| Read-only shared access | `&T` |
| Exclusive mutation | `&mut T` |
| Heap allocation / recursive types | `Box<T>` |
| Shared ownership, single-thread | `Rc<T>` |
| Shared ownership, multi-thread | `Arc<T>` |
| Interior mutability, Copy types, single-thread | `Cell<T>` |
| Interior mutability, any type, single-thread | `RefCell<T>` (may panic) |
| Shared mutable state, multi-thread | `Arc<Mutex<T>>` or `Arc<RwLock<T>>` |
| Static one-time init, single-thread | `OnceCell<T>` / `LazyCell<T>` |
| Static one-time init, multi-thread | `OnceLock<T>` / `LazyLock<T>` |
| FFI / raw memory | `*const T` / `*mut T` in `unsafe` |

`Rc<T>` is not `Send`/`Sync`. `RefCell<T>` panics on borrow violations at runtime. Always wrap `Mutex`/`RwLock` in `Arc` for multi-thread sharing.

## Naming Conventions

- `UpperCamelCase` for types/traits/variants; `snake_case` for functions/methods/modules; `SCREAMING_SNAKE_CASE` for constants/statics.
- Conversion prefixes: **`as_`** = free borrow-to-borrow (`as_str`), **`to_`** = expensive/allocating (`to_string`), **`into_`** = consuming ownership transfer (`into_bytes`).
- **No `get_` prefix** on getters: `fn len(&self)`, not `fn get_len(&self)`.
- Booleans read as predicates: `is_`, `has_`, `can_`, `should_`.
- Iterator methods are `iter()`, `iter_mut()`, `into_iter()`; iterator types are named after their method (`Windows` from `windows()`).
- Treat acronyms as words: `HttpServer`, `parse_json` — not `HTTPServer`.
- Keep identifiers short (≤2 compound words); avoid weasel words like `Manager`, `Service`, `Factory`, `Util`.
- Don't suffix crate names with `-rs` or `-rust`.

## Serde

- Match external naming with `#[serde(rename_all = "camelCase")]` rather than renaming fields.
- Use `#[serde(default)]` for optional/backward-compatible fields; `#[serde(skip_serializing_if = "Option::is_none")]` to omit empty fields.
- Choose enum representation deliberately: externally tagged (default), `#[serde(tag = "type")]` internally tagged, adjacently tagged, or untagged — this is a wire-format commitment.
- Validate while deserializing with `#[serde(try_from = "RawType")]` so invalid data never constructs the type.
- Use `#[serde(deny_unknown_fields)]` for strict formats (config files); leave it off for forward-compatible APIs.

## Testing

- **Test names describe behavior:** `fn returns_error_when_input_is_negative()` not `fn test_foo()`.
- **One behavior per test, ideally one assertion.** Use `rstest` with named cases for parameterized inputs. Structure the body as Arrange → Act → Assert.
- **Group tests** in `mod` blocks mirroring the unit under test: `mod process { #[test] fn ... }`.
- **Unit tests:** same module as code (access to private functions), focus on edge cases and errors.
- **Integration tests:** `tests/` directory, public API only, external state allowed.
- **Doc tests (`///`):** write for all public APIs; run separately with `cargo test --doc` (nextest skips them).
- **Snapshot tests (`cargo insta`):** use for generated code, serialized structs, CLI output; not for simple primitives; apply redactions for UUIDs/timestamps; commit snapshots to git.
- Use `#[tokio::test]` for async tests; `proptest` for property-based testing of parsers and invariants; `loom` for exhaustively testing lock-free/concurrent code; `criterion` for benchmarks.
- Depend on traits (not concrete types) where you need to mock; `mockall` can generate the mocks.
- Tests verify meaningful behavior — never write tautological tests that restate the definition of the code under test.
- `assert!` and `assert_eq!` should include a failure message describing the actual vs. expected state.

## Observability

- **Use `tracing`, never `println!`/`eprintln!`,** for production diagnostics.
- **Record structured fields**, not interpolated strings: `tracing::info!(user_id = %id, "login succeeded")` — structured events are filterable and machine-parseable.
- Use `#[tracing::instrument]` / spans to attach context to async tasks and request handlers.
- **Libraries emit through the `tracing`/`log` facade and never install a subscriber** — that's the application's job.
- Log each error exactly once, at the level where it's handled, with its full source chain.
- Never log secrets or PII; redact them (consider the `secrecy` crate for sensitive values).
- Keep telemetry off the hot path — it must not meaningfully affect throughput.

## Comments & Documentation

- **`// comment`** — explain *why*, not what. Use prefixes: `// SAFETY:`, `// PERF:`, `// CONTEXT:`.
- **`/// doc`** — document all public items: purpose, `# Examples`, `# Errors`, `# Panics`, `# Safety`.
- The first doc sentence is a short (~15 words) standalone summary — it's what appears in item listings.
- **`//! module doc`** — crate/module purpose, placed at top of `lib.rs` or `mod.rs`. Every public module gets one.
- Use intra-doc links (`[`Foo`]`) to connect related items; unify README and crate docs with `#![doc = include_str!("../README.md")]`.
- Document behavior and usage, not design history — no meta narratives about why the code was structured this way.
- Hardcoded magic values need a comment explaining why that value and what changing it would do.
- Never write comments that restate obvious code. Replace comment blocks with well-named helper functions.
- `// TODO`s must reference a tracked issue: `// TODO(#42): remove after hyper 2.0 upgrade`.
- Enable doc lints: `missing_docs`, `broken_intra_doc_links`, `missing_errors_doc`, `missing_panics_doc`, `missing_safety_doc`.
- Doc examples should be testable (`cargo test` runs them); prefer `?` over `.unwrap()` in examples; hide boilerplate with leading `#`.

## Project Structure

- **Keep `main.rs` minimal** — argument parsing and a call into `lib.rs`, where the testable logic lives. Multiple binaries go in `src/bin/`.
- Organize modules by feature/domain, not by kind (`network/`, not `structs/` + `traits/`).
- Restrict visibility deliberately: `pub(crate)` for internal APIs, `pub(super)` for parent-only; re-export the public surface with `pub use` at the crate root.
- Multi-crate repos use a workspace: crates in a flat `crates/` directory, versions centralized in `[workspace.dependencies]`, lints in `[workspace.lints]`.
- Err toward more, smaller crates — improves compile times and prevents cyclic dependencies.
- Declare `rust-version` (MSRV) in `Cargo.toml` and verify it in CI; target the latest stable edition for new crates.
- Keep `build.rs` minimal, deterministic, and idempotent.
- Libraries avoid global state (statics, thread-locals) where a consistent view matters for correctness.

## Imports

Order: `std` → external crates → workspace crates → `super::` / `crate::`. Enforce via `rustfmt.toml`:
```toml
reorder_imports = true
imports_granularity = "Crate"
group_imports = "StdExternalCrate"
```
Avoid wildcard imports except preludes and `use super::*` in test modules.
