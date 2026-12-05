# Rust Engineering Guide

Concise conventions for writing clean, idiomatic, production-grade Rust across libraries, CLIs, services, and web apps (including Laravel for Rust). Reject "compile-driven hacking" (chasing a green `cargo check` at the expense of ownership, soundness, or clarity).

## 1. Clean Code Without Comments
Write code that explains itself through types, names, and structure. Omit 99% of comments.
* **Name for intent, not mechanics.** Use domain nouns for types (`BookmarkFilters`), verbs for actions (`publish`), and predicates (`is_`, `has_`, `can_`, `should_`) for booleans. Avoid vague names (`process`, `handle_data`, `utils`, `helpers`).
* **Use blank lines as paragraphs.** Separate logical phases (input normalization, guards, core work, return) with a single blank line. Do not put blank lines immediately inside `{ ... }` blocks.
* **Order files top-down.** Place public types and high-level entry points first, followed by private helpers they call.
* **Keep control flow flat.** Prefer early returns with `?`, `Option`/`Result` combinators (`as_deref()`, `map()`, `filter()`, `and_then()`), and explicit `match`/`if` over nested pyramids.
* **Rare exceptions only:**
  * `//` only for a non-obvious *why* (external API quirk, allocator rationale, or mandatory `// SAFETY:` invariant on `unsafe`), never to narrate *what* code does.
  * `///` only on public library APIs, `# Safety` sections on `pub unsafe fn`, or macro-consumed descriptions (e.g. CLI command help).
  * Never use comments or `#[allow(...)]` notes to justify hacks or incomplete fixes.

## 2. Project Structure & Module Conventions
Patterns validated from modern Rust and the `laravel-rust` codebase:
* **Thin `main.rs`, testable `lib.rs`.** Keep `src/main.rs` minimal (allocator + bootstrap returning `ExitCode`). Put application code in `src/lib.rs` so `tests/` imports from the library crate cleanly.
* **Tight visibility, clean re-exports.** Keep implementation submodules private (`mod foo;`) and re-export only the intended surface (`pub use foo::Bar;`).
* **Co-locate cohesive types.** Rust does not require one type per file. Keep a domain type together with its enums, policy, and test factory in one file, and keep single-use input/query structs beside the handler that consumes them. Split files by responsibility, not line count.
* **Flat, resource-oriented modules.** Group by domain or standard resource verbs (`index`, `show`, `create`, `store`, `edit`, `update`, `destroy`). Extract a sub-resource module (e.g. `bookmark_favorites.rs`) instead of adding custom verbs to an existing module.
* **Centralize configuration and time.** Read environment variables in a dedicated `config` module, never scattered across feature code. Abstract wall-clock time (e.g. `laravel::now()` or an injected clock) so tests stay deterministic.
* **Fast dev builds and clean formatting.** Use `rustfmt.toml` (`max_width = 120`), group imports (`std`/external crates, blank line, `crate::*`), set `[profile.dev] debug = "line-tables-only"` and `[profile.dev.package."*"] debug = false`, and declare explicit `cargo::rerun-if-changed` paths in `build.rs`.

## 3. Ownership, Borrowing & Type Design
* **Make invalid states unrepresentable.** Use enums, newtypes, typestates, and typed extractors (`Query<T>`, `Valid<T>`) so invalid inputs fail at compile time. Mark sensitive fields `#[serde(skip)]`.
* **Accept borrowed slices, not owned containers.** Prefer `&str`, `&[T]`, `impl Into<String>`, or `Cow<'a, T>` over `&String` and `&Vec<T>`.
* **Fix ownership instead of cloning or locking.** Never silence the borrow checker with `.clone()` spam, default `Arc<Mutex<T>>` / `Rc<RefCell<T>>`, forced `T: 'static`, or `unsafe` pointer tricks. Prefer borrowing, struct splitting, or message passing (`mpsc`).
* **Refactor internal APIs directly.** When an internal boundary across modules or workspace crates is awkward, fix the API instead of stacking duplicate wrappers.
* **Prefer concrete types.** Favor concrete types, static dispatch (`impl Trait` / generics), or `enum` dispatch over `Box<dyn Trait>` and speculative repository/manager abstractions.

## 4. Error Handling, Soundness, Async & Performance
* **No panics or silent drops in production code.** Avoid `.unwrap()`, `.expect()`, direct indexing (`arr[i]` instead of `.get(i)`), and error swallowing (`let _ = ...`, `unwrap_or_default()` hiding failures) outside `#[cfg(test)]`. Use `thiserror` for structured library errors and contextual errors (`anyhow` or framework `Result`) in applications.
* **Keep `unsafe` out of business logic.** Default to `unsafe_code = "forbid"`. Never write `unsafe impl Send`/`Sync` without verified thread safety, never expose unsound safe wrappers (mark functions with caller preconditions `pub unsafe fn`), and verify any `unsafe` with `cargo +nightly miri test`.
* **Never block async executors.** Drop `std::sync::MutexGuard` before `.await`, never run blocking I/O (`std::fs`, `std::thread::sleep`) or heavy CPU work directly in `async fn` (use `tokio::fs` or `tokio::task::spawn_blocking`), and check cancellation safety in `tokio::select!`.
* **Avoid accidental overhead.** Do not allocate inside hot loops (`format!`, needless intermediate `.collect()`, missing `with_capacity`), and `Box` unusually large enum variants.

## 5. Deterministic Guardrails & Verification
* **Enforce rules in `Cargo.toml` `[lints]`.** Prefer compiler and Clippy enforcement (`unsafe_code = "forbid"`, `unwrap_used = "deny"`, `expect_used = "deny"`, `panic = "deny"`, `clone_on_ref_ptr = "warn"`, `needless_collect = "warn"`, `large_enum_variant = "warn"`) over adding prose rules. Fix warnings instead of silencing them.
* **Run the inner loop before finishing:**
  1. `cargo fmt --check`
  2. `cargo clippy --all-targets --all-features -- -D warnings`
  3. `cargo test` (plus `cargo +nightly miri test` if `unsafe` was touched)
* **Test behavior cleanly.** Write integration/feature tests returning `Result<()>` (using `?` and fluent test factories with isolated in-memory config), cover both happy and validation/error paths, and pair list queries with deterministic ordering (`id` tie-breaker).
* **Prevent API drift.** Never guess crate versions, APIs, or Cargo feature flags from memory. Check `Cargo.toml`, installed crate docs, or use `cargo add`.
