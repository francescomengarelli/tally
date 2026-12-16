//! Claude Code's logins: read them, store refreshed tokens. Claude keeps a
//! login in `.credentials.json` in its folder or, on macOS, in the login
//! keychain under a name derived from the folder; it looks in the keychain
//! first, and so does tally.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::Account;

const FILE: &str = ".credentials.json";

pub struct Oauth {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Milliseconds since the epoch; a login without one never counts as
    /// expired, so a 401 decides instead of a rotation on every call.
    pub expires_at: i64,
    pub rate_limit_tier: Option<String>,
}

/// The keychain item Claude Code uses for a folder: plain when
/// `CLAUDE_CONFIG_DIR` is unset (tally's main account), else suffixed with
/// the first 8 hex digits of the folder's sha256.
pub fn service(dir: &Path, is_main: bool) -> String {
    if is_main {
        return "Claude Code-credentials".into();
    }
    let hash = Sha256::digest(dir.as_os_str().as_encoded_bytes());
    let hex: String = hash.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("Claude Code-credentials-{hex}")
}

/// The `security` tool, on macOS only. `TALLY_SECURITY` replaces it, and
/// set empty turns the keychain off.
fn security_bin() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("TALLY_SECURITY") {
        return (!v.is_empty()).then(|| PathBuf::from(v));
    }
    // Unit tests never look at the real keychain.
    cfg!(all(target_os = "macos", not(test))).then(|| PathBuf::from("/usr/bin/security"))
}

/// Where an account's login is looked up.
pub struct Place {
    dir: PathBuf,
    keychain: Option<(PathBuf, String)>,
}

impl Place {
    pub fn of(account: &Account) -> Place {
        Place {
            dir: account.dir.clone(),
            keychain: security_bin().map(|bin| (bin, service(&account.dir, account.is_main))),
        }
    }

    #[cfg(test)]
    fn file(dir: &Path) -> Place {
        Place {
            dir: dir.to_path_buf(),
            keychain: None,
        }
    }

    #[cfg(test)]
    fn keychain(dir: &Path, bin: &Path, service: &str) -> Place {
        Place {
            dir: dir.to_path_buf(),
            keychain: Some((bin.to_path_buf(), service.into())),
        }
    }
}

/// The keychain item's attributes, or None when there is none. Never holds
/// the secret.
struct Item {
    account: String,
    modified: String,
}

fn item(bin: &Path, service: &str) -> Result<Option<Item>> {
    let out = Command::new(bin)
        .args(["find-generic-password", "-s", service])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("i couldn't run security")?;
    if !out.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // `"acct"<blob>="name"` and `"mdat"<timedate>=0x… "20261216224820Z\000"`
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(key))
            .and_then(|rest| rest.split_once('"'))
            .map(|(_, v)| v.rsplit_once('"').map_or(v, |(v, _)| v).to_string())
    };
    Ok(Some(Item {
        account: field("\"acct\"").unwrap_or_default(),
        modified: field("\"mdat\"").unwrap_or_default(),
    }))
}

fn keychain_load(bin: &Path, service: &str) -> Result<Option<Value>> {
    let out = Command::new(bin)
        .args(["find-generic-password", "-s", service, "-w"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("i couldn't run security")?;
    if !out.status.success() {
        return Ok(None);
    }
    let v = serde_json::from_slice(out.stdout.trim_ascii())
        .with_context(|| format!("i couldn't parse the keychain item '{service}'"))?;
    Ok(Some(v))
}

/// Replace the item's secret. It goes through stdin, never the arguments,
/// so no other process can see it.
fn keychain_store(bin: &Path, service: &str, account: &str, v: &Value) -> Result<()> {
    let hex: String = serde_json::to_string(v)?
        .bytes()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut child = Command::new(bin)
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("i couldn't run security")?;
    let line = format!("add-generic-password -U -a \"{account}\" -s \"{service}\" -X \"{hex}\"\n");
    let sent = child.stdin.take().map(|mut i| i.write_all(line.as_bytes()));
    let status = child.wait().context("i couldn't run security")?;
    if !matches!(sent, Some(Ok(()))) || !status.success() {
        bail!("i couldn't update the keychain item '{service}'");
    }
    Ok(())
}

/// The login as JSON and where it was found, or None when there is none.
/// Errors never quote the contents: they hold tokens.
fn load(place: &Place) -> Result<Option<(Value, Found)>> {
    if let Some((bin, service)) = &place.keychain
        && let Some(v) = keychain_load(bin, service)?
    {
        return Ok(Some((v, Found::Keychain)));
    }
    let path = place.dir.join(FILE);
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("i couldn't read {}", path.display())),
    };
    let v = serde_json::from_str(&text)
        .with_context(|| format!("i couldn't parse {}", path.display()))?;
    Ok(Some((v, Found::File)))
}

enum Found {
    Keychain,
    File,
}

/// The login, or None when it isn't logged in (nothing stored, no
/// `claudeAiOauth`, e.g. after a logout that left only `mcpOAuth`).
pub fn read(place: &Place) -> Result<Option<Oauth>> {
    let Some((v, _)) = load(place)? else {
        return Ok(None);
    };
    let Some(o) = v.get("claudeAiOauth") else {
        return Ok(None);
    };
    let Some(access_token) = o.get("accessToken").and_then(Value::as_str) else {
        return Ok(None);
    };
    let text = |k: &str| o.get(k).and_then(Value::as_str).map(str::to_string);
    Ok(Some(Oauth {
        access_token: access_token.to_string(),
        refresh_token: text("refreshToken"),
        expires_at: o
            .get("expiresAt")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX),
        rate_limit_tier: text("rateLimitTier"),
    }))
}

/// When the login last changed: tells a dead login from a new one without
/// keeping any token.
pub fn stamp(place: &Place) -> Option<String> {
    if let Some((bin, service)) = &place.keychain
        && let Ok(Some(item)) = item(bin, service)
    {
        return Some(format!("keychain:{}", item.modified));
    }
    let at = fs::metadata(place.dir.join(FILE))
        .and_then(|m| m.modified())
        .ok()?;
    let since = at.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(since.as_nanos().to_string())
}

/// Replace the tokens, keep every other field, and write the login back
/// where it was found. `refresh = None` keeps the old refresh token.
pub fn store_tokens(
    place: &Place,
    access: &str,
    refresh: Option<&str>,
    expires_at: i64,
) -> Result<()> {
    let path = place.dir.join(FILE);
    let Some((mut v, found)) = load(place)? else {
        bail!(
            "i couldn't update the login in {}: there is none",
            place.dir.display()
        );
    };
    let Some(o) = v.get_mut("claudeAiOauth").and_then(Value::as_object_mut) else {
        bail!(
            "i couldn't update the login in {}: there is none",
            place.dir.display()
        );
    };
    o.insert("accessToken".into(), access.into());
    if let Some(r) = refresh {
        o.insert("refreshToken".into(), r.into());
    }
    o.insert("expiresAt".into(), expires_at.into());

    if let (Found::Keychain, Some((bin, service))) = (found, &place.keychain) {
        let account = item(bin, service)?
            .map(|i| i.account)
            .filter(|a| !a.is_empty())
            .with_context(|| format!("i couldn't read the keychain item '{service}'"))?;
        return keychain_store(bin, service, &account, &v);
    }

    // A link stays a link: the new file replaces what it points at.
    let target = match path.symlink_metadata() {
        Ok(m) if m.is_symlink() => fs::canonicalize(&path)
            .with_context(|| format!("i couldn't resolve {}", path.display()))?,
        _ => path.clone(),
    };
    let target_dir = target.parent().unwrap_or(&place.dir);

    let mut tmp = tempfile::NamedTempFile::new_in(target_dir)
        .with_context(|| format!("i couldn't write in {}", target_dir.display()))?;
    tmp.write_all(serde_json::to_string(&v)?.as_bytes())
        .with_context(|| format!("i couldn't write {}", path.display()))?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("i couldn't protect {}", path.display()))?;
    // On disk before the rename, so a crash can't leave an empty login.
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("i couldn't write {}", path.display()))?;
    tmp.persist(&target)
        .map_err(|e| e.error)
        .with_context(|| format!("i couldn't replace {}", path.display()))?;
    if let Ok(d) = fs::File::open(target_dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn write(dir: &Path, v: &Value) {
        fs::write(dir.join(".credentials.json"), v.to_string()).unwrap();
    }

    fn full() -> Value {
        json!({
            "claudeAiOauth": {
                "accessToken": "old-access",
                "refreshToken": "old-refresh",
                "expiresAt": 1000,
                "scopes": ["user:inference", "user:profile"],
                "subscriptionType": "team",
                "rateLimitTier": "default_claude_max_5x"
            },
            "mcpOAuth": { "runpod|abc": { "serverName": "runpod" } }
        })
    }

    fn stored(dir: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(dir.join(".credentials.json")).unwrap()).unwrap()
    }

    #[test]
    fn missing_file_is_none() {
        let d = tempfile::tempdir().unwrap();
        assert!(read(&Place::file(d.path())).unwrap().is_none());
    }

    #[test]
    fn only_mcp_oauth_is_none() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), &json!({"mcpOAuth": {"x": {}}}));
        assert!(read(&Place::file(d.path())).unwrap().is_none());
    }

    #[test]
    fn no_access_token_is_none() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), &json!({"claudeAiOauth": {"expiresAt": 1}}));
        assert!(read(&Place::file(d.path())).unwrap().is_none());
    }

    #[test]
    fn malformed_json_is_an_error_without_tokens() {
        let d = tempfile::tempdir().unwrap();
        fs::write(
            d.path().join(".credentials.json"),
            r#"{"accessToken":"sekret"#,
        )
        .unwrap();
        let e = format!("{:#}", read(&Place::file(d.path())).err().unwrap());
        assert!(e.contains("i couldn't parse"));
        assert!(!e.contains("sekret"));
    }

    #[test]
    fn reads_fields() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), &full());
        let o = read(&Place::file(d.path())).unwrap().unwrap();
        assert_eq!(o.access_token, "old-access");
        assert_eq!(o.refresh_token.as_deref(), Some("old-refresh"));
        assert_eq!(o.expires_at, 1000);
        assert_eq!(o.rate_limit_tier.as_deref(), Some("default_claude_max_5x"));
    }

    #[test]
    fn store_keeps_other_fields_and_mode() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), &full());
        store_tokens(
            &Place::file(d.path()),
            "new-access",
            Some("new-refresh"),
            2000,
        )
        .unwrap();
        let v = stored(d.path());
        assert_eq!(v["mcpOAuth"], full()["mcpOAuth"]);
        let o = &v["claudeAiOauth"];
        assert_eq!(o["scopes"], full()["claudeAiOauth"]["scopes"]);
        assert_eq!(o["subscriptionType"], "team");
        assert_eq!(o["accessToken"], "new-access");
        assert_eq!(o["refreshToken"], "new-refresh");
        assert_eq!(o["expiresAt"], 2000);
        let mode = fs::metadata(d.path().join(".credentials.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            fs::read_dir(d.path()).unwrap().count(),
            1,
            "no temp file left"
        );
    }

    #[test]
    fn missing_expiry_is_not_expired() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), &json!({"claudeAiOauth": {"accessToken": "a"}}));
        assert_eq!(
            read(&Place::file(d.path())).unwrap().unwrap().expires_at,
            i64::MAX
        );
    }

    #[test]
    fn store_through_a_symlink_keeps_the_link() {
        let d = tempfile::tempdir().unwrap();
        let real = tempfile::tempdir().unwrap();
        write(real.path(), &full());
        std::os::unix::fs::symlink(
            real.path().join(".credentials.json"),
            d.path().join(".credentials.json"),
        )
        .unwrap();
        store_tokens(
            &Place::file(d.path()),
            "new-access",
            Some("new-refresh"),
            2000,
        )
        .unwrap();
        let link = d.path().join(".credentials.json");
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert_eq!(
            stored(real.path())["claudeAiOauth"]["accessToken"],
            "new-access"
        );
        assert_eq!(
            stored(d.path())["claudeAiOauth"]["refreshToken"],
            "new-refresh"
        );
        assert_eq!(
            fs::read_dir(real.path()).unwrap().count(),
            1,
            "no temp file left"
        );
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
    }

    #[test]
    fn store_without_refresh_keeps_old() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), &full());
        store_tokens(&Place::file(d.path()), "new-access", None, 2000).unwrap();
        assert_eq!(
            stored(d.path())["claudeAiOauth"]["refreshToken"],
            "old-refresh"
        );
    }

    #[test]
    fn store_errors_without_login() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), &json!({"mcpOAuth": {}}));
        assert!(store_tokens(&Place::file(d.path()), "a", None, 1).is_err());
        let d = tempfile::tempdir().unwrap();
        assert!(store_tokens(&Place::file(d.path()), "a", None, 1).is_err());
    }

    /// A stand-in for macOS's `security`, keeping items as files next to it.
    fn fake_security(root: &Path) -> std::path::PathBuf {
        let bin = root.join("security");
        fs::write(
            &bin,
            r#"#!/bin/sh
here=$(dirname "$0")
if [ "$1" = "-i" ]; then
    read -r line
    eval "set -- $line"
    [ "$1" = add-generic-password ] || exit 1
    shift
    while [ $# -gt 0 ]; do
        case "$1" in
            -a) acct=$2; shift 2 ;;
            -s) svc=$2; shift 2 ;;
            -X) hex=$2; shift 2 ;;
            *) shift ;;
        esac
    done
    perl -e 'print pack "H*", shift' "$hex" > "$here/$svc.secret"
    printf '%s' "$acct" > "$here/$svc.acct"
    echo x >> "$here/$svc.writes"
    exit 0
fi
[ "$1" = find-generic-password ] && [ "$2" = -s ] || exit 1
[ -f "$here/$3.secret" ] || exit 44
if [ "$4" = -w ]; then
    cat "$here/$3.secret"; echo
else
    printf '    "acct"<blob>="%s"\n' "$(cat "$here/$3.acct")"
    printf '    "mdat"<timedate>=0x00  "%s\\000"\n' "$(cat "$here/$3.writes" 2>/dev/null | wc -l | tr -d ' ')"
fi
"#,
        )
        .unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    fn put_item(root: &Path, service: &str, v: &Value) {
        fs::write(root.join(format!("{service}.secret")), v.to_string()).unwrap();
        fs::write(root.join(format!("{service}.acct")), "someone").unwrap();
    }

    fn item_value(root: &Path, service: &str) -> Value {
        serde_json::from_str(&fs::read_to_string(root.join(format!("{service}.secret"))).unwrap())
            .unwrap()
    }

    #[test]
    fn service_names_match_claude_code() {
        assert_eq!(
            service(Path::new("/anywhere"), true),
            "Claude Code-credentials"
        );
        // sha256("/Users/me/.local/share/tally/personal")[..8]
        let dir = Path::new("/Users/me/.local/share/tally/personal");
        let hex: String = Sha256::digest(dir.as_os_str().as_encoded_bytes())
            .iter()
            .take(4)
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            service(dir, false),
            format!("Claude Code-credentials-{hex}")
        );
        assert_eq!(
            service(dir, false).len(),
            "Claude Code-credentials-".len() + 8
        );
    }

    #[test]
    fn keychain_login_is_read_before_the_file() {
        let d = tempfile::tempdir().unwrap();
        let kc = tempfile::tempdir().unwrap();
        let bin = fake_security(kc.path());
        write(
            d.path(),
            &json!({"claudeAiOauth": {"accessToken": "from-file"}}),
        );
        put_item(kc.path(), "Claude Code-credentials", &full());
        let place = Place::keychain(d.path(), &bin, "Claude Code-credentials");
        assert_eq!(read(&place).unwrap().unwrap().access_token, "old-access");
    }

    #[test]
    fn no_keychain_item_falls_back_to_the_file() {
        let d = tempfile::tempdir().unwrap();
        let kc = tempfile::tempdir().unwrap();
        let bin = fake_security(kc.path());
        let place = Place::keychain(d.path(), &bin, "Claude Code-credentials-x");
        assert!(read(&place).unwrap().is_none());
        write(d.path(), &full());
        assert_eq!(read(&place).unwrap().unwrap().access_token, "old-access");
    }

    #[test]
    fn store_writes_back_to_the_keychain() {
        let d = tempfile::tempdir().unwrap();
        let kc = tempfile::tempdir().unwrap();
        let bin = fake_security(kc.path());
        let svc = "Claude Code-credentials-1234abcd";
        put_item(kc.path(), svc, &full());
        let place = Place::keychain(d.path(), &bin, svc);
        let before = stamp(&place).unwrap();
        store_tokens(&place, "new-access", Some("new-refresh"), 2000).unwrap();
        let v = item_value(kc.path(), svc);
        assert_eq!(v["mcpOAuth"], full()["mcpOAuth"]);
        assert_eq!(v["claudeAiOauth"]["accessToken"], "new-access");
        assert_eq!(v["claudeAiOauth"]["refreshToken"], "new-refresh");
        assert_eq!(v["claudeAiOauth"]["subscriptionType"], "team");
        assert_eq!(
            fs::read_to_string(kc.path().join(format!("{svc}.acct"))).unwrap(),
            "someone"
        );
        assert!(
            !d.path().join(".credentials.json").exists(),
            "no file written"
        );
        assert!(before.starts_with("keychain:"));
        assert_ne!(stamp(&place).unwrap(), before);
    }

    #[test]
    fn malformed_keychain_item_is_an_error_without_tokens() {
        let d = tempfile::tempdir().unwrap();
        let kc = tempfile::tempdir().unwrap();
        let bin = fake_security(kc.path());
        fs::write(kc.path().join("s.secret"), r#"{"accessToken":"sekret"#).unwrap();
        fs::write(kc.path().join("s.acct"), "someone").unwrap();
        let e = format!(
            "{:#}",
            read(&Place::keychain(d.path(), &bin, "s")).err().unwrap()
        );
        assert!(e.contains("i couldn't parse"));
        assert!(!e.contains("sekret"));
    }
}
