# Milestone 3: 1Password login — design

Date: 2026-12-22. Status: draft for owner approval. Matching rule and profile scope decided by the owner after the builder check.

## Intent

Agents get stuck on sign-in pages. Valet should sign a tab in by itself, using the owner's 1Password, without any agent ever seeing a password or one-time code. The first real target is Google Play Console (Google sign-in on `accounts.google.com`); App Store Connect follows.

An agent calls `login(tab)`. Valet finds the 1Password item saved for the page's domain, types the username, password and one-time code into the page itself, and answers `logged_in`, `needs_human` or `no_match`.

## Goals

- `login(tab, item?)` as a daemon method, MCP tool and CLI command.
- Credentials come only from one vault, **Agent Browser**, through a 1Password service account with read-only access to it.
- An item is only ever typed into a page whose host matches the item's saved website (rule below).
- Multi-step sign-in forms (email → password → code on separate pages) work.
- One-time codes (TOTP stored in the item) are entered automatically.
- No secret appears in results, errors, logs, the audit log, snapshots or diffs.

## Non-goals (this milestone)

- The desktop-app fallback for logins outside the agent vault (milestone 5).
- Showing a window for push prompts, SMS codes or CAPTCHAs (milestone 4). Until then Valet returns `needs_human` and the agent tells the owner.
- Passkeys. A passkey-only sign-in returns `needs_human`.
- Saving new logins or filling non-login forms.

## Anti-goals (failure even if it "works")

- A secret reaching the agent, a log, the audit log or an error message.
- Typing a credential into any page whose host doesn't match the item, including after a redirect between checking and typing.
- Locking an account by resubmitting a rejected password.

## Decisions made with the owner

- **Service account token** lives in the owner's own 1Password (Personal/Private vault). The daemon reads it with `op read` through the 1Password desktop app, so the owner approves (fingerprint or password) once per daemon run. It is held in memory only, for the daemon's life.
- **Build on the `op` CLI** (installed, v2.44). The token is passed to `op` only through the child's `OP_SERVICE_ACCOUNT_TOKEN` environment variable.
- **Matching rule: exact host only.** An item matches a page only if the page's host equals the host of one of the item's saved website URLs (case-insensitive, trailing dot ignored). No subdomain matching: user-content hosts like `sites.google.com` or `*.github.io` could otherwise phish a parent-domain login. The owner adds each sign-in host (e.g. `accounts.google.com`) as a website on the item in 1Password. Scheme must be `https` (an `http` page never gets a credential). Ports, paths and queries are ignored. `valet op check` warns for items whose websites look like bare parent domains (e.g. `google.com` with no `accounts.google.com`).
- **No per-profile item lists (for now):** any profile may use any matching item in the agent vault; the vault itself is the owner's allowlist. The README's "each profile lists the 1Password items it may use" line is updated to say this.
- **Multi-step forms:** fill what the current page shows, submit, wait for the next page, repeat, up to 5 steps. Stop at a page that can't be filled and return `needs_human` with the reason.
- **Several matching items:** don't guess. Return `no_match` with the matching item titles; the agent retries with `login(tab, item: "<title>")`.

## Approaches considered

1. **`op` CLI (chosen).** Already installed and officially supported; reads items and current one-time codes. Costs one process spawn per 1Password call.
2. **1Password SDK in a Go/JS sidecar.** No Rust SDK exists, so this adds a second runtime for no gain.
3. **1Password Connect server.** Self-hosted, built for teams; too heavy for one machine.

## How it works

### Setup (owner, once)

README documents these, with the token never printed to the terminal:

1. Create the vault: `op vault create "Agent Browser"`.
2. Move the logins Valet may use into it (start with the Google developer login), and make sure each lists its sign-in host as a website (for Google: `https://accounts.google.com`). Moving keeps one copy, so the owner's own autofill keeps working.
3. Create the service account read-only on that vault and save its token straight into the owner's Private vault, e.g. `op service-account create valet --vault "Agent Browser:read_items" --raw | op item create --category "API Credential" --title "Valet service account" --vault Private 'credential[password]=-'` (exact stdin form left to the builder to verify; the token must never be echoed).
4. `valet op check` confirms Valet can read the token and list the vault (prints item titles and their websites, never secrets).

### Configuration

`config_dir()/config.json` (0600, optional):

```json
{
  "onepassword": {
    "token_ref": "op://Private/Valet service account/credential",
    "vault": "Agent Browser"
  }
}
```

Both values have these defaults when the file or key is absent. `$VALET_OP` overrides the `op` binary path (tests use a fake).

### Getting secrets

- **Token:** on the first `login` (not at daemon start, so a daemon that never logs in never prompts), run `op read <token_ref>` without the service account variable, so it goes through the desktop app. Wait up to 60 s for the owner's approval. Cache the token in memory. If it fails or times out, `login` returns `onepassword_unavailable: <reason>` (reason from `op`'s stderr, scrubbed of anything token-shaped); the next `login` tries again. The README suggests running `valet op check` once after starting work so the approval happens while the owner is watching. Every `op` call has a timeout (60 s for `read`, 20 s otherwise).
- **Item list:** `op item list --vault <vault> --format json` with the token, giving ids, titles and website URLs. Cache it for 60 s.
- **Item secrets:** `op item get <id> --vault <vault> --reveal --format json`, taking the username and password fields by purpose (`USERNAME`, `PASSWORD`). Fetched per login, kept only for the duration of the call, then dropped.
- **One-time code:** `op item get <id> --vault <vault> --otp`, fetched at the moment the code field is filled (codes expire).

### The login loop

For up to 5 steps:

1. Verify the tab's current top-level URL matches the chosen item (rule above). If not, stop: `needs_human: page left <host>` — never type.
2. Find visible, enabled fields in the main frame:
   - username: `autocomplete` `username`/`email`, or `type=email`, or a text input whose name/id/label suggests user/email/login;
   - password: `type=password`;
   - one-time code: `autocomplete=one-time-code`, or a short numeric input whose name/id/label suggests code/otp/2fa/totp.
3. Nothing fillable: if this is step 1 and the page shows no sign-in form, return `logged_in` if a previous step submitted, otherwise `no_match: no sign-in form on this page`. If a previous step submitted and the page now shows something else Valet can't fill (push prompt, passkey prompt, CAPTCHA, "verify it's you"), return `needs_human` with a one-line description from the page's heading.
4. Fill the fields found, then submit (press Enter in the last filled field; if the page doesn't change, click the form's visible submit button).
5. Re-check the document identity (main-frame loaderId) between the step-1 check and each keystroke batch; if it changed, restart the step from 1.
6. Wait for the page to settle, then loop.

**Rejected credentials:** if the same field kind (password or code) is asked for again right after Valet submitted it, stop with `needs_human: sign-in rejected the password` (or code). Never submit the same secret twice. *(Builder's call, settled:)* a rejection puts that item on a 15-minute cooldown in daemon memory; `login` with it during the cooldown returns `needs_human: <item> was rejected at <time>; check it in 1Password`. Only the owner clears it early, with `valet op reset <title>` (CLI only, not an MCP tool). A daemon restart also clears it.

**`logged_in` (settled):** needs a positive signal, not just "no fields left". After at least one submit, the page has no fillable sign-in field, its URL (host + path) differs from every URL where Valet filled a field, and its main heading doesn't read as an error (contains none of: "couldn't", "can't", "wrong", "incorrect", "try again", "too many", "unusual", "verify", "blocked", "denied" — case-insensitive). Otherwise `needs_human` with that heading as the reason.

**Already signed in (settled):** if the page shows no sign-in form at step 1, return `logged_in` with empty `steps` and reason `no sign-in form on this page`.

**Item problems (settled):** an item missing a field the page asks for (no password, no one-time code configured) → `needs_human: <item> has no <field>`. A named `item` must still match the page's domain; otherwise `no_match`.

**Typing safely (settled):**
- A per-tab lock serializes `login` with `act`, `navigate` and `close` on the same tab, so nothing interleaves with typing.
- Immediately before each field is typed, verify in one page-side check that the focused element is the intended input, in the top frame, and that the document identity (loaderId) and URL still match. If any check fails, stop with `needs_human: the page changed while signing in` and never retry within the call. A half-typed field is cleared if it is still reachable; otherwise left (it is on the matching domain by construction).
- Secrets are typed with `Input.insertText` into the focused input (same path as `act type`), never key events to "whatever has focus".

### Interface

- Daemon method `login{tab, item?}` → `{status: "logged_in"|"needs_human"|"no_match", item?: <title>, steps: ["username", "password", "otp", …], reason?: <one line>, candidates?: [<titles>]}`.
- MCP tool `login` with that schema; description tells agents to call it when a page asks them to sign in, and that it never returns secrets.
- CLI `valet login <tab> [--item <title>]` and `valet op check`.
- Audit entry: method `login`, tab, profile, url, item title, steps, status. No secrets, ever.
- Snapshots and diffs must not contain typed secrets *(settled)*: `value=` is always masked as `value="•••"` for password and one-time-code fields, and for any field Valet filled during a login (tracked by backend node id for the life of that document, even if the agent edits it later).

### Errors

New codes: `onepassword_unavailable`, `no_match` (as a status, not an error), `needs_human` (status). Existing `unknown_tab`, `browser_exited`, `bad_request` apply.

## Testing

- A fake `op` (script selected by `$VALET_OP`) returns fixture JSON for `read`, `item list`, `item get` and `--otp`, and records its arguments and environment so tests can assert the token is only in `OP_SERVICE_ACCOUNT_TOKEN` and never in argv.
- Served test pages: one-page form, three-step form (email → password → code), wrong-password page (asks again), push-prompt page, a lookalike-host page that must get nothing, a page that redirects to another host mid-login, two matching items.
- Assert no secret appears in results, the audit log, snapshots, diffs or daemon log.
- Never use the owner's real 1Password in automated tests. A final manual check on the real `google-dev` profile is done with the owner.

## Left to the builder

- Exact field-detection heuristics beyond the rules above, and Google's identifier page specifics.
- How to mask filled values in snapshots.
- Zeroizing secrets in memory (nice to have).
- Whether `op` calls get a timeout (they should; pick one).

## Amendments during implementation (2026-12-22)

These supersede the rules above where they differ.

- **Success words (R4):** besides the error words, a "pending" list keeps a page from counting as signed in: `verification`, `2-step`, `two-step`, `check your`, `approve`, `confirm`, `passkey`, `security key`, `sign in`, `signing in`, `robot`, `choose an account`. A match returns `needs_human`.
- **Step 0 (R5):** a page with no sign-in fields at step 0 is `logged_in` only if its heading matches neither list; otherwise `needs_human` (e.g. Google's account chooser).
- **Cooldown (R6):** only a re-asked field kind, a cleared field, or a rejection word (`wrong`, `incorrect`, `try again`, `too many`) after a password or code was submitted starts the 15-minute cooldown. Other error words (`verify`, `unusual`, …) return `needs_human` without one.
- **Leaving the host:** after at least one step, a page on another host is never typed into. It counts as `logged_in` when it shows no sign-in fields and a plain heading (Google and Apple always leave their sign-in host on success); otherwise `needs_human: page left <host>`.
- **Unsubmitted fields** Valet typed into are cleared (same document only) whenever a login ends without success, and screenshots wait for the tab lock.
- **Never twice:** a field kind already typed in a call is never typed again in that call.
- **Deadline:** one `login` call's sign-in steps stop after 2 minutes (`needs_human: sign-in took too long`).
- **Duplicate titles:** two matching items with the same title are never chosen between; cooldowns are kept per item id.
- **Desktop approval is the default (owner's decision, 2026-12-22):** `onepassword.mode` defaults to `desktop`: no service-account token; `op` runs through the owner's 1Password app, which asks them to approve; every `op` call gets the 60 s approval timeout. `vault` defaults to empty (all vaults) and `account` is optional; item listing is limited to `--categories Login`. The service-account mode above stays available with `"mode": "service_account"`.
- **Passkey fallback (verified on the real Google flow, 2026-12-22):** in the private-display and headless modes every tab gets `WebAuthn.enable {enableUI:false}` plus an empty virtual authenticator (no resident keys, no user verification, presence simulated). A passkey request fails at once with `NotAllowedError`, so sites offer other sign-ins (Google: "Try another way" → "Enter your password"); the agent picks the password route and calls `login`. The authenticator can't hold a passkey or verify a user, so a site's "create a passkey" can't register one (by configuration; not provable in a test here). The visible (handoff) window keeps real passkeys.
- **Headings:** all visible h1–h3 headings are read, and a URL path that looks like a sign-in step (`signin`, `login`, `challenge`, `verify`, `passkey`, `2fa`, `mfa`, `otp`, `auth`, …) never counts as signed in. Browser UI pages (`chrome://…`) are never tabs.
