# 1Password Login (Milestone 3) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `login(tab, item?)` signs a tab in with a login from the owner's 1Password "Agent Browser" vault, typing secrets straight into the page so no agent, log or result ever sees them.

**Architecture:** A small `op` CLI wrapper (`src/onepassword.rs`) reads the service-account token once through the desktop app and lists/reads items with it. A login loop (`src/login.rs`) finds sign-in fields in the tab, checks the exact-host rule before every field, types with the existing `act` typing path, submits, and repeats up to 5 steps. The daemon exposes `login`, `op_check` and `op_reset`; MCP exposes only `login`.

**Tech Stack:** Rust 2024, tokio, existing CDP/pool/actions code, the `op` CLI (v2.44) as a subprocess. No new crates unless a task says so.

**Spec:** `docs/superpowers/specs/2026-12-22-1password-login-design.md` (read it; it is the authority). Background: `README.md`.

## Global Constraints

- Secrets (passwords, one-time codes, the service-account token) never appear in: results, errors, the audit log, snapshots, diffs, the daemon log, `op` argv, or test output.
- The token reaches `op` only via the child's `OP_SERVICE_ACCOUNT_TOKEN` env var; `op read` of the token runs with that var removed.
- Matching is exact host only, `https` only (case-insensitive host, trailing dot ignored; ports/paths/queries ignored). Sole exception: config `onepassword.insecure_loopback_http: true` lets `http://127.0.0.1` / `http://localhost` pages match items saved with those exact hosts (tests only).
- Defaults: `token_ref = "op://Private/Valet service account/credential"`, `vault = "Agent Browser"`. Config file `config_dir()/config.json`, mode 0600, optional.
- Timeouts: `op read` 60 s, other `op` calls 20 s. Item list cache 60 s. Rejection cooldown 15 min. Max 5 login steps.
- Error words for the `logged_in` check (case-insensitive substring of the main heading): `couldn't`, `can't`, `wrong`, `incorrect`, `try again`, `too many`, `unusual`, `verify`, `blocked`, `denied`.
- `$VALET_OP` overrides the `op` binary path. Automated tests use a fake `op` only — never the owner's real 1Password.
- Tests headless only; never a window on the real desktop; no `valet serve`/Chromium left afterwards (kill by PID, never `pkill -f`).
- Build/test: `nice -n 19 taskset -c 0-3 cargo …`, `-- --test-threads=2`; `cargo clippy --all-targets -- -D warnings` clean.
- Commits authored as `darkharasho`, ending `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. The owner's real name appears nowhere.

## Review Focus

1. **`op` missing or the desktop app locked/never approved:** `login` returns `onepassword_unavailable:` within the timeout, and the next call retries. Test in Task 2.
2. **Token prompt ignored:** a hanging `op read` is killed at the timeout and the call fails cleanly (no zombie `op`). Test in Task 2.
3. **Two `login` calls on one tab at once:** they serialize; the second sees an already-signed-in page and returns `logged_in` with empty steps, never typing twice. Test in Task 4.
4. **Hidden decoy fields** (a `display:none` password input, or a password input in a cross-origin iframe): only visible, enabled, top-frame fields are filled. Test in Task 4.
5. **Item with several websites, one `http`:** an `https` page on that host matches; the same host over `http` doesn't. Test in Task 1.

---

## File Structure

| File | Responsibility |
| --- | --- |
| `src/config.rs` | Load `config.json` (onepassword section + defaults) |
| `src/onepassword.rs` | `op` subprocess wrapper, token cache, item list/get/otp, stderr scrubbing, host matching, rejection cooldowns |
| `src/login.rs` | The login loop: field detection, per-field safety checks, fill, submit, outcome |
| `src/actions.rs` | Expose typing/click/Enter helpers for reuse by `login.rs` |
| `src/pool.rs` | Per-tab operation lock; masked nodes in snapshots |
| `src/snapshot.rs` | `value="•••"` for masked nodes |
| `src/daemon.rs`, `src/audit.rs` | `login`, `op_check`, `op_reset` methods; audit fields |
| `src/mcp.rs`, `src/cli.rs`, `src/format.rs`, `src/main.rs` | `login` tool/command; `valet op check|reset` |
| `tests/fixtures/fake-op` | Fake `op` (bash) driven by files in `$FAKE_OP_DIR`, logging to `$FAKE_OP_LOG` |
| `tests/login.rs`, `tests/onepassword.rs` | Integration tests |

---

### Task 1: Config, host matching, cooldowns

**Files:**
- Create: `src/config.rs`, `src/onepassword.rs` (pure parts only)
- Modify: `src/lib.rs`
- Test: unit tests in both files

**Interfaces:**
- Produces:
  - `config::OpConfig { pub token_ref: String, pub vault: String, pub insecure_loopback_http: bool }` (serde, defaults from Global Constraints); `config::Config { pub onepassword: OpConfig }`; `pub fn load(path: &Path) -> anyhow::Result<Config>` (missing file → defaults; unknown keys ignored); `pub fn config_path() -> PathBuf` (`paths::config_dir().join("config.json")`).
  - `onepassword::OpItem { pub id: String, pub title: String, pub urls: Vec<String> }`
  - `pub fn page_matches(page_url: &str, item_urls: &[String], loopback_http: bool) -> bool`
  - `pub fn matching_items<'a>(items: &'a [OpItem], page_url: &str, loopback_http: bool) -> Vec<&'a OpItem>`
  - `pub fn parse_item_list(json: &str) -> anyhow::Result<Vec<OpItem>>` (from `op item list --format json`: array of `{id, title, urls: [{href, ...}]}`; items without `urls` get `[]`)
  - `pub struct Cooldowns` with `pub fn new(dur: Duration) -> Self`, `pub fn reject(&mut self, title: &str)`, `pub fn blocked(&self, title: &str) -> Option<SystemTime>` (when it was rejected, if still within `dur`), `pub fn reset(&mut self, title: &str) -> bool`.
  - `pub fn bare_parent_warning(item: &OpItem) -> Option<String>`: `Some("<title>: only lists <host>; add the sign-in host (e.g. accounts.<host>)")` when every URL host has exactly two labels (e.g. `google.com`).

- [ ] **Step 1: Failing tests**

```rust
#[test] fn exact_host_only() {
    let u = vec!["https://accounts.google.com".to_string()];
    assert!(page_matches("https://accounts.google.com/v3/signin?x=1", &u, false));
    assert!(page_matches("https://ACCOUNTS.google.com.:443/", &u, false));
    for bad in ["https://google.com/", "https://sites.google.com/", "https://accounts.google.com.evil.com/",
                "http://accounts.google.com/", "https://evilaccounts.google.com/", "file:///x", "about:blank"] {
        assert!(!page_matches(bad, &u, false), "{bad}");
    }
}
#[test] fn mixed_scheme_item() {
    let u = vec!["http://example.com".to_string(), "https://example.com/login".to_string()];
    assert!(page_matches("https://example.com/", &u, false));
    assert!(!page_matches("http://example.com/", &u, false));
}
#[test] fn loopback_http_only_when_enabled() {
    let u = vec!["http://127.0.0.1:8080".to_string()];
    assert!(!page_matches("http://127.0.0.1:9/a", &u, false));
    assert!(page_matches("http://127.0.0.1:9/a", &u, true));
    assert!(!page_matches("http://10.0.0.1/a", &vec!["http://10.0.0.1".into()], true));
    assert!(!page_matches("http://localhost/a", &u, true));
}
#[test] fn parses_item_list_and_matches() { /* fixture with 3 items incl. one without urls; matching_items for accounts.google.com returns exactly the Google one */ }
#[test] fn cooldown_expires_and_resets() { /* new(Duration::from_millis(50)); reject; blocked is Some; sleep 60ms → None; reject; reset → true; blocked None */ }
#[test] fn bare_parent_warned() { /* google.com only → Some(..); with accounts.google.com → None */ }
#[test] fn config_defaults_and_overrides() { /* missing file → defaults; file with {"onepassword":{"vault":"X"}} → vault X, token_ref default */ }
```

- [ ] **Step 2: Run** `cargo test --lib onepassword config` — expected: compile failure.
- [ ] **Step 3: Implement.** Parse URLs with a small hand parser or `url` crate (`cargo add url` allowed).
- [ ] **Step 4: Run** — expected: pass.
- [ ] **Step 5: Commit** `feat(op): config, exact-host matching, rejection cooldowns`

---

### Task 2: The `op` client

**Files:**
- Modify: `src/onepassword.rs`
- Create: `tests/fixtures/fake-op` (executable bash), `tests/onepassword.rs`

**Interfaces:**
- Consumes: Task 1 types and `config::OpConfig`.
- Produces:
  - `pub struct Op` with `pub fn new(cfg: OpConfig) -> Self` (binary from `$VALET_OP`, else `op` on PATH) and `#[doc(hidden)] pub fn with_timeouts(self, read: Duration, other: Duration) -> Self`.
  - `pub async fn items(&self) -> Result<Vec<OpItem>>` (token fetched lazily and cached; list cached 60 s)
  - `pub async fn credentials(&self, id: &str) -> Result<Credentials>` where `pub struct Credentials { pub username: Option<Secret>, pub password: Option<Secret> }` (fields by `purpose` `USERNAME`/`PASSWORD`)
  - `pub async fn otp(&self, id: &str) -> Result<Option<Secret>>` (`None` when the item has no one-time code)
  - `pub struct Secret(String)` with `pub fn expose(&self) -> &str`; `Debug`/`Display` print `***`; no `Serialize`.
  - Errors start `onepassword_unavailable:` with `op`'s stderr after `scrub()`: replace any `ops_[A-Za-z0-9_-]+` and the cached token's literal value with `***`, truncate to 300 chars.
- Fake `op` protocol: `read <ref>` → prints `$FAKE_OP_DIR/token` (or sleeps `$FAKE_OP_DIR/read_sleep` seconds first if present; exits 1 with `$FAKE_OP_DIR/read_err` text if present); `item list …` → `items.json`; `item get <id> … --reveal --format json` → `item-<id>.json`; `item get <id> … --otp` → `otp-<id>` (exit 1 "no OTP" if missing). Item commands exit 1 unless `OP_SERVICE_ACCOUNT_TOKEN` equals the token file. Every invocation appends `argv | token-env-present(yes/no)` to `$FAKE_OP_LOG`.

- [ ] **Step 1: Failing tests** (`tests/onepassword.rs`, each with its own temp `FAKE_OP_DIR`, `VALET_OP` set per `Op` via a test constructor `Op::new_with_binary(cfg, path)` exposed `#[doc(hidden)]` to avoid process-wide env races)
  - `token_only_in_env`: `items()` then `credentials("g1")`; log shows `read` with env `no`, item calls with env `yes`, and no log line contains the token string.
  - `reads_username_password_and_otp`: values match fixtures; `format!("{:?}", creds)` contains no secret.
  - `token_read_once`: two `items()` calls → exactly one `read` line.
  - `missing_op_is_unavailable`: binary path `/nonexistent/op` → error starts `onepassword_unavailable:` in < 2 s.
  - `read_timeout_kills_op`: `read_sleep` = 30, read timeout 1 s → error within 3 s, and no fake-op process remains (`pgrep -f` on the unique temp dir path, bracket trick).
  - `stderr_is_scrubbed`: `read_err` = `bad token ops_abcDEF123 for you` → error contains `***`, not `ops_abc`.
  - `no_otp_is_none`: item without `otp-<id>` → `Ok(None)`.
- [ ] **Step 2: Run** `cargo test --test onepassword` — expected: fail.
- [ ] **Step 3: Implement** with `tokio::process::Command`, `kill_on_drop(true)`, stdin null, `env_remove("OP_SERVICE_ACCOUNT_TOKEN")` for `read`.
- [ ] **Step 4: Run** — expected: pass.
- [ ] **Step 5: Commit** `feat(op): op CLI client with lazy token and scrubbed errors`

---

### Task 3: Tab lock, masking, reusable input helpers

**Files:**
- Modify: `src/pool.rs`, `src/snapshot.rs`, `src/actions.rs`
- Test: `tests/pool.rs`, `tests/actions.rs`, unit tests in `src/snapshot.rs`

**Interfaces:**
- Produces:
  - `snapshot::from_ax_tree_masked(nodes: &[Value], origin: &str, max_lines: usize, masked: &HashSet<i64>) -> Snapshot`; `from_ax_tree` delegates with an empty set. A masked node with a value renders `value="•••"`.
  - `BrowserPool::lock_tab(&self, tab: &str) -> Result<tokio::sync::OwnedMutexGuard<()>>` (`#[doc(hidden)] pub`); `act`, `navigate`, `close` take it for their whole duration.
  - `BrowserPool::mark_filled(&self, tab: &str, node: i64)` (`pub(crate)`): node stays masked until the document changes.
  - Snapshots mask: nodes from `mark_filled` ∪ nodes for `input[type=password]` and `[autocomplete~=one-time-code]` in the main frame (collected per snapshot via `Runtime.evaluate` returning the elements + `DOM.describeNode` for backend ids).
  - In `actions.rs`, `pub(crate)` helpers with the existing safety checks (document identity, top-frame focus): `type_text(pool, tab, h, node, text) -> Result<()>` (focus, select existing, verify, insertText), `click_node(pool, tab, h, node) -> Result<()>` (hit-tested click), `press_enter(pool, tab, h) -> Result<()>`. `perform` uses them; `act` behavior unchanged.

- [ ] **Step 1: Failing tests**
  - snapshot unit `masked_values_hidden`: fixture textbox with value `hunter2` and its backend id in `masked` → line contains `value="•••"`, not `hunter2`.
  - pool `password_and_otp_values_masked`: page with `<input type=password value=s3cret>` and `<input autocomplete=one-time-code value=123456>` → snapshot contains neither `s3cret` nor `123456`.
  - pool `filled_node_stays_masked`: `act type` "visible-text" into a plain textbox, then call `mark_filled` for its node → next snapshot shows `•••`; after navigating away and back, the new document's textbox is no longer masked.
  - actions `tab_lock_serializes`: hold `lock_tab("t1")` in the test; an `act` on t1 doesn't complete within 300 ms; after dropping the guard it completes.
- [ ] **Step 2: Run** `cargo test --test pool --test actions -- --test-threads=2` and `cargo test --lib snapshot` — expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — expected: pass, existing tests unchanged.
- [ ] **Step 5: Commit** `feat: per-tab lock, masked fields in snapshots, reusable input helpers`

---

### Task 4: The login loop

**Files:**
- Create: `src/login.rs`, `tests/login.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: `Op`, `OpItem`, `matching_items`, `page_matches`, `Cooldowns`, `Secret` (Tasks 1–2); `BrowserPool::{tab_handle, lock_tab, mark_filled, verify_document}`, `actions::{type_text, click_node, press_enter}` (Task 3); `settle::wait`.
- Produces:
  - `#[derive(Serialize)] #[serde(rename_all = "snake_case")] pub enum LoginStatus { LoggedIn, NeedsHuman, NoMatch }`
  - `#[derive(Serialize)] pub struct LoginResult { pub status: LoginStatus, pub item: Option<String>, pub steps: Vec<String>, pub reason: Option<String>, pub candidates: Vec<String> }` (`steps` entries: `"username" | "password" | "otp"`; `candidates` omitted when empty)
  - `pub struct Login { op: Op, cooldowns: Mutex<Cooldowns>, loopback_http: bool }` with `pub fn new(op: Op, loopback_http: bool) -> Self`, `pub async fn login(&self, pool: &BrowserPool, tab: &str, item: Option<&str>) -> Result<LoginResult>`, `pub async fn check(&self) -> Result<Vec<(OpItem, Option<String>)>>` (items + bare-parent warning), `pub fn reset(&self, title: &str) -> bool`.
- Behavior: exactly the spec's "The login loop" and its settled rules (5 steps; host check before every field via `page_matches` + `verify_document`; fields visible/enabled/top-frame only; submit = Enter then, if URL and field set unchanged after settle, click the form's visible submit; rejection → `needs_human` + cooldown; positive `logged_in` signal with the error-word list; already signed in → `logged_in`, empty steps, reason `no sign-in form on this page`; missing item field → `needs_human: <item> has no <field>`; several matches → `no_match` + `candidates`; cooldown → `needs_human: <item> was rejected at <rfc3339>; check it in 1Password`). Holds `lock_tab` for the whole call. Fetches the OTP only when an OTP field is present. Calls `mark_filled` for every filled node.
- Test pages (served by `common::serve_html`; items in the fake op point at `http://127.0.0.1:<port>`; `Login::new(op, true)`):
  - `/one`: username + password + submit on one page → `/home` (heading "Welcome").
  - `/email` → `/password` → `/code` → `/home` (three pages; each form posts via JS navigation).
  - `/reject`: password page that reloads itself with heading "Wrong password. Try again".
  - `/push`: after password, a page with heading "Check your phone" and no fields.
  - `/decoy`: visible username+password plus `<input type=password style="display:none" name=decoy>`; the server records which fields arrived (e.g. via query string on submit).
  - `/hop`: password page whose submit goes to `http://localhost:<port>/code` (other host).

- [ ] **Step 1: Failing tests** (`tests/login.rs`, headless, each test its own profile and fake-op dir)
  - `one_page_login`: `LoggedIn`, steps `["username","password"]`, final page heading "Welcome".
  - `three_step_login_with_otp`: `LoggedIn`, steps `["username","password","otp"]`; fake-op log has exactly one `--otp` call.
  - `already_signed_in`: on `/home` → `LoggedIn`, steps `[]`, reason `no sign-in form on this page`.
  - `rejected_password_cools_down`: `/reject` → `NeedsHuman`, reason contains `rejected`; password typed once (page counter = 1); a second `login` → `NeedsHuman` with `was rejected at`; after `reset(title)` a third call types again.
  - `push_prompt_needs_human`: reason contains `Check your phone`.
  - `lookalike_host_gets_nothing`: item saved for `http://localhost:<port>`, page on `127.0.0.1` → `NoMatch`, no `item get` in the fake-op log.
  - `host_change_mid_login_stops`: `/hop` → `NeedsHuman`, no `--otp` call, and the `localhost` page received nothing.
  - `decoy_not_filled`: decoy field empty on submit.
  - `two_matches_lists_candidates` / `named_item_used`.
  - `concurrent_logins_on_one_tab`: two `login` calls joined → one `LoggedIn` with steps, the other `LoggedIn` with empty steps; password typed once.
  - `no_secret_leaks`: after a full three-step login, the result JSON, a fresh `pool.snapshot(tab)` text, and `pool.last_snapshot_text(tab)` contain none of the fixture password/OTP strings, and the username appears only as `•••`.
- [ ] **Step 2: Run** `cargo test --test login -- --test-threads=2` — expected: fail.
- [ ] **Step 3: Implement** `src/login.rs`. Field detection runs one page-side function returning element handles (`returnByValue: false`), resolved to backend ids via `DOM.describeNode`.
- [ ] **Step 4: Run** — expected: pass; no Chromium/fake-op left.
- [ ] **Step 5: Commit** `feat: login loop with exact-host checks before every field`

---

### Task 5: Daemon methods and audit

**Files:**
- Modify: `src/daemon.rs`, `src/audit.rs`
- Test: `tests/daemon.rs`

**Interfaces:**
- Consumes: `Login` (Task 4), `config::load` (Task 1), `Op::new`.
- Produces daemon methods: `login{tab, item?}` → `LoginResult`; `op_check{}` → `{vault, items: [{title, hosts: [..], warning?}]}`; `op_reset{title}` → `{reset: bool}`. The `Login` is built once at `serve` start from `config::load(config_path())`. `AuditEntry` gains `item: Option<String>`, `steps: Option<Vec<String>>`, `status: Option<String>` (all `skip_serializing_if = "Option::is_none"`); `login` entries carry tab, profile, url, item, steps, status.
- Test hook: `#[doc(hidden)] pub async fn serve_with_op(display: Display, socket: &Path, op_binary: Option<PathBuf>) -> Result<()>`; `serve` calls it with `None` (then `Op::new` uses `$VALET_OP` or `op`). Tests never set `VALET_OP` process-wide (parallel tests would race).
- [ ] **Step 1: Failing tests** (daemon started in-process headless via `serve_with_op` pointing at the fake `op`; config with `insecure_loopback_http: true` written to the test's config dir)
  - `login_over_socket`: one-page login via `Client::call("login", …)` → `status: "logged_in"`.
  - `audit_has_login_without_secrets`: the audit log has a `login` line with `item`, `steps`, `status`, `profile`; the whole audit file and `daemon.log` contain no fixture secret.
  - `op_check_lists_items_and_warns`: returns titles and hosts; the `google.com`-only fixture item has a warning.
  - `op_reset_clears_cooldown`.
- [ ] **Step 2: Run** `cargo test --test daemon -- --test-threads=2` — expected: fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — expected: pass.
- [ ] **Step 5: Commit** `feat: login, op_check and op_reset daemon methods`

---

### Task 6: CLI, MCP, README

**Files:**
- Modify: `src/cli.rs`, `src/main.rs`, `src/format.rs`, `src/mcp.rs`, `README.md`
- Test: `tests/cli.rs`, `tests/mcp.rs`, unit tests in `src/format.rs`

**Interfaces:**
- CLI: `valet login <tab> [--item <title>]` prints `logged_in`/`needs_human: <reason>`/`no_match: <reason>` plus `steps: username, password` and `candidates: …` lines; exit 0 for all three statuses, 1 for daemon errors. `valet op check` prints `<title>  <hosts>` per item and `warning: …` lines. `valet op reset <title>`.
- MCP: tool `login` `{tab (required), item}`; description: "Sign the tab in with the matching login from the owner's 1Password. Returns logged_in, needs_human (tell the owner why) or no_match (pick one of candidates with item). Never returns secrets." `op_check`/`op_reset` are not MCP tools; `tools/list` now has eight tools.
- README: Status (milestone 3 done); the one-time 1Password setup from the spec's "Setup (owner, once)" (with the sign-in-host note), `valet op check` once per session, the `login` tool/CLI; Profiles section: "any profile may use any matching item in the Agent Browser vault"; Agent tools table marks `login` implemented; Milestones list marks 3 done.
- [ ] **Step 1: Failing tests**: format unit `login_lines` for the three statuses; MCP `tools/list` has eight tools including `login` and not `op_check`; CLI `valet login t9` → exit 1 `unknown_tab:`.
- [ ] **Step 2: Run** — expected: fail.
- [ ] **Step 3: Implement**, then update README.
- [ ] **Step 4: Run** the full suite twice and clippy — expected: all pass, clean; grep README/docs/src for the owner's real name (from `~/.claude/CLAUDE.md`, never written anywhere) → no matches.
- [ ] **Step 5: Commit** `feat: login in CLI and MCP; docs for 1Password setup`

The final manual check (owner's real vault, `google-dev`, Play Console) happens with the owner after review, not in this task.
