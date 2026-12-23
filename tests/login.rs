//! The login loop against served pages and a fake `op`. Headless only;
//! never the owner's real 1Password.
mod common;
use serde_json::json;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use valet::chrome::Display;
use valet::config::{OpConfig, OpMode};
use valet::login::{Login, LoginResult, LoginStatus};
use valet::onepassword::Op;
use valet::pool::BrowserPool;

const TOKEN: &str = "ops_loginfixturetoken";
const USER: &str = "dev-fixture@example.com";
const PW: &str = "hunter2-fixture-pw";
const OTP: &str = "735190";

/// Shared page script: count events in sessionStorage (per origin, per tab).
const JS: &str = "<script>function bump(k){sessionStorage[k]=(+sessionStorage[k]||0)+1}</script>";

fn page(body: &str) -> String {
    format!("<html><head>{JS}</head><body>{body}</body></html>")
}

fn pages() -> Vec<(&'static str, String)> {
    vec![
        ("/home", page("<h1>Welcome</h1><p>You are signed in.</p>")),
        ("/v3/signin/challenge/pk", page("<h1>Welcome</h1><h2>Verifying it\u{2019}s you...</h2><p>Complete sign-in using your passkey</p><button>Try another way</button>")),
        ("/pk-neutral", page("<h1>Welcome</h1><h2>Verifying it\u{2019}s you...</h2><p>Complete sign-in using your passkey</p><button>Try another way</button>")),
        (
            "/one",
            page(
                "<h1>Sign in</h1><form id=f><input type=email name=email autocomplete=username aria-label=Email>\
                 <input type=password name=pw aria-label=Password><button type=submit>Sign in</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('pw');location.href='/home'}</script>",
            ),
        ),
        (
            "/email",
            page(
                "<h1>Sign in</h1><form id=f><input type=email name=email autocomplete=username aria-label=Email>\
                 <button type=submit>Next</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('user');location.href='/password'}</script>",
            ),
        ),
        (
            "/password",
            page(
                "<h1>Enter your password</h1><form id=f><input type=password name=pw aria-label=Password>\
                 <button type=submit>Next</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('pw');location.href='/code'}</script>",
            ),
        ),
        (
            "/code",
            page(
                "<h1>2-Step Verification</h1><form id=f><input name=code autocomplete=one-time-code inputmode=numeric aria-label=Code>\
                 <button type=submit>Verify</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('code');location.href='/home'}</script>",
            ),
        ),
        (
            "/reject",
            page(
                "<h1 id=h>Enter your password</h1><form id=f><input type=password name=pw aria-label=Password>\
                 <button type=submit>Next</button></form>\
                 <script>if(sessionStorage.rej)h.textContent='Wrong password. Try again';\
                 f.onsubmit=e=>{e.preventDefault();bump('rej');location.reload()}</script>",
            ),
        ),
        (
            "/push",
            page(
                "<h1 id=h>Sign in</h1><form id=f><input type=email name=email autocomplete=username aria-label=Email>\
                 <input type=password name=pw aria-label=Password><button type=submit>Sign in</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('push');\
                 for(const i of f.elements)i.disabled=true;h.textContent='Check your phone'}</script>",
            ),
        ),
        (
            "/decoy",
            page(
                "<h1>Sign in</h1><form id=f><input type=email name=email autocomplete=username aria-label=Email>\
                 <input type=password name=decoy style=\"display:none\">\
                 <input type=password name=pw aria-label=Password><button type=submit>Sign in</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();\
                 sessionStorage.decoy=String(f.decoy.value.length);sessionStorage.pwlen=String(f.pw.value.length);\
                 location.href='/home'}</script>",
            ),
        ),
        (
            "/click",
            page(
                "<h1>Sign in</h1><div><input type=email name=email autocomplete=username aria-label=Email>\
                 <input type=password name=pw aria-label=Password>\
                 <button id=go>Sign in</button></div>\
                 <script>go.onclick=()=>{bump('clk');location.href='/home'}</script>",
            ),
        ),
        (
            "/id",
            page(
                "<h1>Sign in</h1><form id=f><input type=email name=email autocomplete=username aria-label=Email>\
                 <button type=submit>Next</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('id');location.href='/pw'}</script>",
            ),
        ),
        (
            "/pw",
            page(
                "<h1>Enter your password</h1><form id=f><input type=password name=pw aria-label=Password>\
                 <button type=submit>Next</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('pw2');location.href='/id'}</script>",
            ),
        ),
        (
            "/slow",
            page(
                "<h1>Sign in</h1><form id=f><input type=email name=email autocomplete=username aria-label=Email>\
                 <input type=password name=pw aria-label=Password><button type=submit>Sign in</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('slow');setTimeout(()=>location.href='/home',1500)}</script>",
            ),
        ),
        (
            "/stuck",
            page(
                "<h1>Sign in</h1><form id=f><input type=email name=email autocomplete=username aria-label=Email>\
                 <input type=password name=pw aria-label=Password><button type=submit>Sign in</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('stuck')}</script>",
            ),
        ),
        (
            "/pwc",
            page(
                "<h1>Enter your password</h1><form id=f><input type=password name=pw aria-label=Password>\
                 <button type=submit>Next</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();location.href='/challenge'}</script>",
            ),
        ),
        ("/challenge", page("<h1>2-Step Verification</h1><p>Open the app on your phone.</p>")),
        (
            "/pwx",
            page(
                "<h1>Enter your password</h1><form id=f><input type=password name=pw aria-label=Password>\
                 <button type=submit>Next</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('pwx');location.href='/toomany'}</script>",
            ),
        ),
        ("/toomany", page("<h1>Too many attempts</h1><a href=\"/help\">Get help</a>")),
        (
            "/news",
            page(
                "<h1>Dashboard</h1><form id=f><input type=email name=news placeholder=\"Your email\" aria-label=Newsletter>\
                 <button type=submit>Subscribe</button></form>\
                 <input name=postal_code inputmode=numeric maxlength=6 aria-label=\"Postal code\">",
            ),
        ),
        (
            "/typehop",
            page(
                "<h1>Sign in</h1><form id=f><input type=email name=email autocomplete=username aria-label=Email \
                 oninput=\"location.href='http://localhost:'+location.port+'/one';const t=Date.now();while(Date.now()-t<500);\">\
                 <input type=password name=pw aria-label=Password><button type=submit>Sign in</button></form>",
            ),
        ),
        (
            "/blur",
            page(
                "<h1>Sign in</h1><form id=f><input type=email name=email autocomplete=username aria-label=Email>\
                 <input type=password name=pw aria-label=Password oninput=\"this.blur()\"><button type=submit>Sign in</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('blur');location.href='/home'}</script>",
            ),
        ),
        (
            "/checkout",
            page(
                "<h1>Checkout</h1><form id=f><label>Security code <input name=cvc autocomplete=cc-csc inputmode=numeric maxlength=4></label>\
                 <label>Area code <input type=tel name=area maxlength=4></label>\
                 <input name=member_code inputmode=numeric maxlength=6 aria-label=\"Member code\">\
                 <button type=submit>Pay now</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('paid')}</script>",
            ),
        ),
        (
            "/code2",
            page(
                "<h1>Enter the code from your app</h1><form id=f><input name=otp inputmode=numeric maxlength=6 aria-label=Code>\
                 <button type=submit>Verify</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('code2');location.href='/home'}</script>",
            ),
        ),
        (
            "/hop",
            page(
                "<h1>Enter your password</h1><form id=f><input type=password name=pw aria-label=Password>\
                 <button type=submit>Next</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('pw');\
                 location.href='http://localhost:'+location.port+'/code'}</script>",
            ),
        ),
        (
            "/hopok",
            page(
                "<h1>Enter your password</h1><form id=f><input type=password name=pw aria-label=Password>\
                 <button type=submit>Next</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('hopok');\
                 location.href='http://localhost:'+location.port+'/home'}</script>",
            ),
        ),
        (
            "/broken",
            page(
                "<h1>Sign in</h1><div><input type=email name=email autocomplete=username aria-label=Email>\
                 <input type=password name=pw aria-label=Password><button id=go>Sign in</button></div>",
            ),
        ),
        ("/choose", page("<h1>Choose an account</h1><ul><li>Someone</li><li>Use another account</li></ul>")),
        (
            "/dis-email",
            page(
                "<h1>Sign in</h1><form id=f><input type=email name=email autocomplete=username aria-label=Email>\
                 <button type=submit>Next</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();location.href='/dis-pw'}</script>",
            ),
        ),
        (
            "/dis-pw",
            page(
                "<h1>Enter your password</h1><form id=f><input type=password id=pw name=pw aria-label=Password disabled>\
                 <button type=submit>Next</button></form>\
                 <script>setTimeout(()=>pw.disabled=false,1000);\
                 f.onsubmit=e=>{e.preventDefault();bump('dis');location.href='/home'}</script>",
            ),
        ),
        (
            "/fade-email",
            page(
                "<h1>Sign in</h1><form id=f><input type=email name=email autocomplete=username aria-label=Email>\
                 <button type=submit>Next</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();location.href='/fade-pw'}</script>",
            ),
        ),
        (
            "/fade-pw",
            page(
                "<h1>Enter your password</h1><form id=f>\
                 <input type=password id=pw name=pw aria-label=Password style=\"opacity:0;transition:opacity .6s\">\
                 <button type=submit>Next</button></form>\
                 <script>setTimeout(()=>pw.style.opacity='1',1000);\
                 f.onsubmit=e=>{e.preventDefault();bump('fade');location.href='/home'}</script>",
            ),
        ),
        (
            "/pwv",
            page(
                "<h1>Enter your password</h1><form id=f><input type=password name=pw aria-label=Password>\
                 <button type=submit>Next</button></form>\
                 <script>f.onsubmit=e=>{e.preventDefault();bump('pwv');location.href='/verify'}</script>",
            ),
        ),
        ("/verify", page("<h1>Verify it\u{2019}s you</h1><p>Confirm on another device.</p>")),
    ]
}

/// A fake `op` in its own temp dir.
struct Rig {
    dir: TempDir,
    bin: PathBuf,
}

/// (id, title, website)
type ItemSpec<'a> = (&'a str, &'a str, String);

impl Rig {
    fn new(items: &[ItemSpec]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let bin = p.join("fake-op");
        std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-op"), &bin).unwrap();
        std::fs::write(p.join("token"), TOKEN).unwrap();
        let list: Vec<_> = items
            .iter()
            .map(|(id, title, url)| json!({ "id": id, "title": title, "urls": [{ "href": url, "primary": true }] }))
            .collect();
        std::fs::write(p.join("items.json"), serde_json::to_string(&list).unwrap()).unwrap();
        for (id, title, url) in items {
            let item = json!({ "id": id, "title": title, "urls": [{ "href": url }], "fields": [
                { "id": "username", "type": "STRING", "purpose": "USERNAME", "value": USER },
                { "id": "password", "type": "CONCEALED", "purpose": "PASSWORD", "value": PW },
            ]});
            std::fs::write(p.join(format!("item-{id}.json")), item.to_string()).unwrap();
            std::fs::write(p.join(format!("otp-{id}")), format!("{OTP}\n")).unwrap();
        }
        Rig { dir, bin }
    }
    fn one(base: &str) -> Self {
        Self::new(&[("i1", "Test site", base.to_owned())])
    }
    fn path(&self, f: &str) -> PathBuf {
        self.dir.path().join(f)
    }
    fn login(&self) -> Login {
        let op = Op::new_with_binary(OpConfig { mode: OpMode::ServiceAccount, vault: "Agent Browser".into(), ..OpConfig::default() }, self.bin.clone())
            .with_env("FAKE_OP_DIR", self.dir.path().to_str().unwrap())
            .with_env("FAKE_OP_LOG", self.path("log").to_str().unwrap());
        Login::new(op, true)
    }
    fn log(&self) -> String {
        std::fs::read_to_string(self.path("log")).unwrap_or_default()
    }
    fn count(&self, needle: &str) -> usize {
        self.log().lines().filter(|l| l.contains(needle)).count()
    }
}

macro_rules! setup {
    ($profile:expr) => {{
        if common::chrome_or_skip().is_none() {
            return;
        }
        common::test_home();
        let base = common::serve_html(pages()).await;
        let pool = BrowserPool::new(Display::Headless);
        (base, pool, $profile)
    }};
}

async fn eval(pool: &BrowserPool, tab: &str, expr: &str) -> String {
    let h = pool.tab_handle(tab).await.unwrap();
    let v = h
        .cdp
        .call(Some(&h.session), "Runtime.evaluate", json!({ "expression": expr, "returnByValue": true }))
        .await
        .unwrap();
    match &v["result"]["value"] {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Null => String::new(),
        o => o.to_string(),
    }
}

fn steps(r: &LoginResult) -> Vec<&str> {
    r.steps.iter().map(String::as_str).collect()
}

fn assert_no_secret(what: &str, text: &str) {
    assert!(!text.contains(PW), "{what} has the password:\n{text}");
    assert!(!text.contains(OTP), "{what} has the code:\n{text}");
    assert!(!text.contains(TOKEN), "{what} has the token:\n{text}");
    assert!(!text.contains(USER), "{what} has the username:\n{text}");
}

#[tokio::test]
async fn one_page_login() {
    let (base, pool, p) = setup!("login-one");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/one")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert_eq!(steps(&res), ["username", "password"]);
        assert_eq!(res.item.as_deref(), Some("Test site"));
        assert_eq!(eval(&pool, "t1", "document.querySelector('h1').textContent").await, "Welcome");
        assert_eq!(eval(&pool, "t1", "sessionStorage.pw").await, "1");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn three_step_login_with_otp() {
    let (base, pool, p) = setup!("login-three");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/email")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert_eq!(steps(&res), ["username", "password", "otp"]);
        assert_eq!(rig.count("--otp"), 1, "{}", rig.log());
        assert_eq!(eval(&pool, "t1", "location.pathname").await, "/home");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn already_signed_in() {
    let (base, pool, p) = setup!("login-already");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/home")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert!(res.steps.is_empty());
        assert_eq!(res.reason.as_deref(), Some("no sign-in form on this page"));
        assert_eq!(rig.count("item get"), 0, "{}", rig.log());
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn signed_in_page_without_matching_item_is_logged_in() {
    // Google signs in on accounts.google.com, so play.google.com has no
    // item: a signed-in page there must not read as a failure.
    let (base, pool, p) = setup!("login-nomatch-signed-in");
    let rig = Rig::one(&base); // items are on 127.0.0.1 only
    let other = base.replace("127.0.0.1", "localhost");
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{other}/home")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert_eq!(res.reason.as_deref(), Some("no sign-in form on this page"));
        assert!(res.item.is_none());

        // A real sign-in form on a host with no item is still no_match.
        pool.navigate("t1", &format!("{other}/one")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NoMatch), "{}", serde_json::to_string(&res)?);
        assert_eq!(rig.count("item get"), 0, "{}", rig.log());
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn passkey_challenge_is_not_signed_in() {
    // Google's passkey step: h1 "Welcome", the prompt only in an h2, no
    // fields, on a /signin/challenge/ path. Seen on the real Google flow.
    let (base, pool, p) = setup!("login-passkey");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/v3/signin/challenge/pk")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        // Same page on a neutral path, prompt only in the h2: still not signed in.
        pool.navigate("t1", &format!("{base}/pk-neutral")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(rig.count("item get"), 0, "{}", rig.log());
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn rejected_password_cools_down() {
    let (base, pool, p) = setup!("login-reject");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/reject")).await?;
        let login = rig.login();
        let res = login.login(&pool, "t1", None).await?;
        let reason = res.reason.clone().unwrap_or_default();
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert!(reason.contains("rejected"), "{reason}");
        assert_eq!(eval(&pool, "t1", "sessionStorage.rej").await, "1");

        let res = login.login(&pool, "t1", None).await?;
        let reason = res.reason.clone().unwrap_or_default();
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert!(reason.contains("Test site was rejected at "), "{reason}");
        assert!(reason.ends_with("; check it in 1Password"), "{reason}");
        assert!(res.steps.is_empty());
        assert_eq!(eval(&pool, "t1", "sessionStorage.rej").await, "1");

        assert!(login.reset("Test site"));
        assert!(!login.reset("Test site"));
        let res = login.login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(eval(&pool, "t1", "sessionStorage.rej").await, "2");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn push_prompt_needs_human() {
    let (base, pool, p) = setup!("login-push");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/push")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        let reason = res.reason.clone().unwrap_or_default();
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert!(reason.contains("Check your phone"), "{reason}");
        assert_eq!(steps(&res), ["username", "password"]);
        // Submitted once, by Enter; the button was not clicked as well.
        assert_eq!(eval(&pool, "t1", "sessionStorage.push").await, "1");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn lookalike_host_gets_nothing() {
    let (base, pool, p) = setup!("login-lookalike");
    let port = base.rsplit(':').next().unwrap().to_owned();
    let rig = Rig::new(&[("i1", "Test site", format!("http://localhost:{port}"))]);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/one")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NoMatch), "{}", serde_json::to_string(&res)?);
        assert!(res.item.is_none() && res.steps.is_empty());
        assert_eq!(rig.count("item get"), 0, "{}", rig.log());
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=pw]').value").await, "");
        // A named item must match the page too.
        let res = rig.login().login(&pool, "t1", Some("Test site")).await?;
        assert!(matches!(res.status, LoginStatus::NoMatch), "{}", serde_json::to_string(&res)?);
        assert_eq!(rig.count("item get"), 0, "{}", rig.log());
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn host_change_mid_login_stops() {
    let (base, pool, p) = setup!("login-hop");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/hop")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        let reason = res.reason.clone().unwrap_or_default();
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert!(reason.contains("page left 127.0.0.1"), "{reason}");
        assert_eq!(steps(&res), ["password"]);
        assert_eq!(rig.count("--otp"), 0, "{}", rig.log());
        assert_eq!(eval(&pool, "t1", "location.hostname").await, "localhost");
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=code]').value").await, "");
        assert_eq!(eval(&pool, "t1", "sessionStorage.code || ''").await, "");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn decoy_not_filled() {
    let (base, pool, p) = setup!("login-decoy");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/decoy")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert_eq!(eval(&pool, "t1", "sessionStorage.decoy").await, "0");
        assert_eq!(eval(&pool, "t1", "sessionStorage.pwlen").await, PW.len().to_string());
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn two_matches_lists_candidates() {
    let (base, pool, p) = setup!("login-two");
    let rig = Rig::new(&[("a1", "Account A", base.clone()), ("b1", "Account B", format!("{base}/other"))]);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/one")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NoMatch), "{}", serde_json::to_string(&res)?);
        let mut c = res.candidates.clone();
        c.sort();
        assert_eq!(c, ["Account A", "Account B"]);
        assert_eq!(rig.count("item get"), 0, "{}", rig.log());
        let v = serde_json::to_value(&res)?;
        assert_eq!(v["status"], "no_match");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn named_item_used() {
    let (base, pool, p) = setup!("login-named");
    let rig = Rig::new(&[("a1", "Account A", base.clone()), ("b1", "Account B", base.clone())]);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/one")).await?;
        let res = rig.login().login(&pool, "t1", Some("Account B")).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert_eq!(res.item.as_deref(), Some("Account B"));
        assert_eq!(rig.count("item get b1"), 1, "{}", rig.log());
        assert_eq!(rig.count("item get a1"), 0, "{}", rig.log());
        let v = serde_json::to_value(&res)?;
        assert!(v.get("candidates").is_none(), "{v}");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn missing_password_needs_human() {
    let (base, pool, p) = setup!("login-nopw");
    let rig = Rig::one(&base);
    let item = json!({ "id": "i1", "title": "Test site", "fields": [
        { "id": "username", "type": "STRING", "purpose": "USERNAME", "value": USER }]});
    std::fs::write(rig.path("item-i1.json"), item.to_string()).unwrap();
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/one")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(res.reason.as_deref(), Some("Test site has no password"));
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=email]').value").await, "");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn enter_ignored_clicks_submit() {
    let (base, pool, p) = setup!("login-click");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/click")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert_eq!(steps(&res), ["username", "password"]);
        assert_eq!(eval(&pool, "t1", "sessionStorage.clk").await, "1");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn identifier_bounce_types_password_once() {
    let (base, pool, p) = setup!("login-bounce");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/id")).await?;
        let login = rig.login();
        let res = login.login(&pool, "t1", None).await?;
        let reason = res.reason.clone().unwrap_or_default();
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert!(reason.contains("rejected"), "{reason}");
        assert_eq!(eval(&pool, "t1", "sessionStorage.pw2").await, "1");
        let res = login.login(&pool, "t1", None).await?;
        let reason = res.reason.clone().unwrap_or_default();
        assert!(reason.contains("was rejected at"), "{reason}");
        assert_eq!(eval(&pool, "t1", "sessionStorage.pw2").await, "1");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn slow_submit_is_not_rejection() {
    let (base, pool, p) = setup!("login-slow");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/slow")).await?;
        let login = rig.login();
        let res = login.login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert_eq!(steps(&res), ["username", "password"]);
        assert_eq!(eval(&pool, "t1", "sessionStorage.slow").await, "1");
        assert!(!login.reset("Test site"), "slow submit put the item on cooldown");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn unresponsive_page_is_not_rejection() {
    let (base, pool, p) = setup!("login-stuck");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/stuck")).await?;
        let login = rig.login();
        let res = login.login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(res.reason.as_deref(), Some("the sign-in page didn't respond"));
        assert_eq!(eval(&pool, "t1", "sessionStorage.stuck").await, "1");
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=pw]').value").await, "");
        assert!(!login.reset("Test site"), "no evidence of rejection, but cooled down");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn challenge_page_needs_human() {
    let (base, pool, p) = setup!("login-challenge");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/pwc")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(res.reason.as_deref(), Some("2-Step Verification"));
        assert_eq!(eval(&pool, "t1", "location.pathname").await, "/challenge");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn error_page_after_password_cools_down() {
    let (base, pool, p) = setup!("login-toomany");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/pwx")).await?;
        let login = rig.login();
        let res = login.login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(res.reason.as_deref(), Some("Too many attempts"));
        let res = login.login(&pool, "t1", None).await?;
        let reason = res.reason.clone().unwrap_or_default();
        assert!(reason.contains("Test site was rejected at "), "{reason}");
        assert_eq!(eval(&pool, "t1", "sessionStorage.pwx").await, "1");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn signed_in_page_with_other_inputs_is_left_alone() {
    let (base, pool, p) = setup!("login-news");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/news")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert!(res.steps.is_empty());
        assert_eq!(res.reason.as_deref(), Some("no sign-in form on this page"));
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=news]').value").await, "");
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=postal_code]').value").await, "");
        assert_eq!(rig.count("item get"), 0, "{}", rig.log());
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn checkout_codes_are_not_otp() {
    let (base, pool, p) = setup!("login-checkout");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/checkout")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert!(res.steps.is_empty());
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=cvc]').value").await, "");
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=area]').value").await, "");
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=member_code]').value").await, "");
        assert_eq!(eval(&pool, "t1", "sessionStorage.paid || ''").await, "");
        assert_eq!(rig.count("--otp"), 0, "{}", rig.log());
        assert_eq!(rig.count("item get"), 0, "{}", rig.log());
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn code_page_without_autocomplete_is_filled() {
    let (base, pool, p) = setup!("login-code2");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/code2")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert_eq!(steps(&res), ["otp"]);
        assert_eq!(rig.count("--otp"), 1, "{}", rig.log());
        assert_eq!(eval(&pool, "t1", "sessionStorage.code2").await, "1");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn host_checked_before_each_field() {
    let (base, pool, p) = setup!("login-typehop");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/typehop")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        let reason = res.reason.clone().unwrap_or_default();
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(reason, "page left 127.0.0.1");
        assert_eq!(steps(&res), ["username"]);
        assert_eq!(eval(&pool, "t1", "location.hostname").await, "localhost");
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=email]').value").await, "");
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=pw]').value").await, "");
        assert_eq!(eval(&pool, "t1", "sessionStorage.pw || ''").await, "");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn focus_lost_before_enter_needs_human() {
    let (base, pool, p) = setup!("login-blur");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/blur")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(res.reason.as_deref(), Some("the page changed while signing in"));
        assert_eq!(eval(&pool, "t1", "sessionStorage.blur || ''").await, "");
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=pw]').value").await, "");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn concurrent_logins_on_one_tab() {
    let (base, pool, p) = setup!("login-concurrent");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/one")).await?;
        let login = rig.login();
        let (a, b) = tokio::join!(login.login(&pool, "t1", None), login.login(&pool, "t1", None));
        let (a, b) = (a?, b?);
        assert!(matches!(a.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&a)?);
        assert!(matches!(b.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&b)?);
        let mut n = [a.steps.len(), b.steps.len()];
        n.sort();
        assert_eq!(n, [0, 2]);
        assert_eq!(eval(&pool, "t1", "sessionStorage.pw").await, "1");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn no_secret_leaks() {
    let (base, pool, p) = setup!("login-leaks");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/email")).await?;
        let login = rig.login();
        let res = login.login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert_no_secret("result", &serde_json::to_string(&res)?);
        assert_no_secret("last snapshot", &pool.last_snapshot_text("t1"));
        assert_no_secret("snapshot", &pool.snapshot("t1").await?.text);

        // Filled fields that stay on the page (disabled, still holding
        // their values) show only as •••.
        let t = pool.open(p, &format!("{base}/push")).await?.tab;
        let res = login.login(&pool, &t, None).await?;
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(eval(&pool, &t, "document.querySelector('[name=email]').value").await, USER);
        assert_no_secret("result", &serde_json::to_string(&res)?);
        assert_no_secret("last snapshot", &pool.last_snapshot_text(&t));
        let s = pool.snapshot(&t).await?.text;
        assert_no_secret("snapshot", &s);
        assert_eq!(s.matches("value=\"•••\"").count(), 2, "{s}");
        assert!(!rig.log().contains(PW) && !rig.log().contains(TOKEN));
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn success_on_another_host_is_logged_in() {
    let (base, pool, p) = setup!("login-hopok");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/hopok")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert_eq!(steps(&res), ["password"]);
        assert_eq!(eval(&pool, "t1", "location.hostname").await, "localhost");
        assert_eq!(eval(&pool, "t1", "document.querySelector('h1').textContent").await, "Welcome");
        // Nothing was typed on localhost (its session storage is untouched).
        assert_eq!(eval(&pool, "t1", "Object.keys(sessionStorage).length").await, "0");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn unsubmitted_secret_is_cleared() {
    let (base, pool, p) = setup!("login-broken");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/broken")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(steps(&res), ["username", "password"]);
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=pw]').value").await, "");
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=email]').value").await, "");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn account_chooser_needs_human() {
    let (base, pool, p) = setup!("login-choose");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/choose")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(res.reason.as_deref(), Some("Choose an account"));
        assert!(res.steps.is_empty());
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn briefly_disabled_password_is_typed() {
    let (base, pool, p) = setup!("login-disabled");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/dis-email")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert_eq!(steps(&res), ["username", "password"]);
        assert_eq!(eval(&pool, "t1", "sessionStorage.dis").await, "1");
        assert_eq!(eval(&pool, "t1", "location.pathname").await, "/home");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn fading_in_password_is_typed() {
    let (base, pool, p) = setup!("login-fade");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/fade-email")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::LoggedIn), "{}", serde_json::to_string(&res)?);
        assert_eq!(steps(&res), ["username", "password"]);
        assert_eq!(eval(&pool, "t1", "sessionStorage.fade").await, "1");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn verify_page_after_password_is_not_a_rejection() {
    let (base, pool, p) = setup!("login-verify");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/pwv")).await?;
        let login = rig.login();
        let res = login.login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(res.reason.as_deref(), Some("Verify it\u{2019}s you"));
        let res = login.login(&pool, "t1", None).await?;
        let reason = res.reason.clone().unwrap_or_default();
        assert!(!reason.contains("was rejected at"), "{reason}");
        assert!(!login.reset("Test site"), "a verify page put the item on cooldown");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn op_failure_after_typing_keeps_steps() {
    let (base, pool, p) = setup!("login-otpfail");
    let rig = Rig::one(&base);
    std::fs::write(rig.path("otp_err"), "[ERROR] connection reset by peer").unwrap();
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/email")).await?;
        let res = rig.login().login(&pool, "t1", None).await?;
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(steps(&res), ["username", "password"]);
        assert_eq!(
            res.reason.as_deref(),
            Some("1Password didn't answer ([ERROR] connection reset by peer)")
        );
        assert_no_secret("result", &serde_json::to_string(&res)?);
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn overall_deadline_needs_human() {
    let (base, pool, p) = setup!("login-deadline");
    let rig = Rig::one(&base);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/broken")).await?;
        let started = std::time::Instant::now();
        let res = rig.login().with_deadline(std::time::Duration::from_secs(3)).login(&pool, "t1", None).await?;
        assert!(started.elapsed() < std::time::Duration::from_secs(8), "{:?}", started.elapsed());
        assert!(matches!(res.status, LoginStatus::NeedsHuman), "{}", serde_json::to_string(&res)?);
        assert_eq!(res.reason.as_deref(), Some("sign-in took too long"));
        assert_eq!(steps(&res), ["username", "password"]);
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=pw]').value").await, "");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}

#[tokio::test]
async fn named_item_with_duplicate_title_is_no_match() {
    let (base, pool, p) = setup!("login-twins");
    let rig = Rig::new(&[("a1", "Twin", base.clone()), ("b1", "Twin", base.clone())]);
    let r: anyhow::Result<()> = async {
        pool.open(p, &format!("{base}/one")).await?;
        let res = rig.login().login(&pool, "t1", Some("Twin")).await?;
        assert!(matches!(res.status, LoginStatus::NoMatch), "{}", serde_json::to_string(&res)?);
        let reason = res.reason.clone().unwrap_or_default();
        assert!(reason.contains("2 items named \"Twin\""), "{reason}");
        assert_eq!(res.candidates, ["Twin", "Twin"]);
        assert_eq!(rig.count("item get"), 0, "{}", rig.log());
        assert_eq!(eval(&pool, "t1", "document.querySelector('[name=pw]').value").await, "");
        Ok(())
    }
    .await;
    pool.shutdown().await;
    r.unwrap();
}
