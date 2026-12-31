//! Keeping secrets for this user, as Windows' DPAPI does there: a random key is in the desktop's keyring (GNOME Keyring,
//! KWallet), which opens at sign-in, and things are encrypted with it. Where there's no keyring, the key is in a file only
//! this user can read.

use std::collections::HashMap;
use std::sync::Mutex;

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

const NAME: &str = "org.freedesktop.secrets";
const ROOT: &str = "/org/freedesktop/secrets";
type Secret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);

/// The key, once it was found. Not finding one isn't kept: the keyring may be locked just now.
static KEY: Mutex<Option<[u8; 32]>> = Mutex::new(None);

fn proxy<'a>(c: &Connection, path: &'a str, interface: &'a str) -> zbus::Result<Proxy<'a>> {
    Proxy::new(c, NAME, path, interface)
}

/// Let the desktop ask its question (to unlock the keyring, say), and wait for the answer.
fn prompt(c: &Connection, path: &ObjectPath) -> zbus::Result<Option<OwnedValue>> {
    if path.as_str() == "/" {
        return Ok(None);
    }
    let p = proxy(c, path.as_str(), "org.freedesktop.Secret.Prompt")?;
    let mut done = p.receive_signal("Completed")?;
    p.call_method("Prompt", &(""))?;
    let Some(m) = done.next() else { return Ok(None) };
    let (dismissed, result): (bool, OwnedValue) = m.body().deserialize()?;
    if dismissed { Err(zbus::Error::Failure("dismissed".into())) } else { Ok(Some(result)) }
}

/// The key in the keyring, made there the first time.
fn from_keyring() -> zbus::Result<[u8; 32]> {
    let c = Connection::session()?;
    let service = proxy(&c, ROOT, "org.freedesktop.Secret.Service")?;
    let (_, session): (OwnedValue, OwnedObjectPath) = service.call("OpenSession", &("plain", Value::from("")))?;
    let attributes = HashMap::from([("application", "qwktray"), ("purpose", "settings key")]);
    let (open, locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) = service.call("SearchItems", &(&attributes,))?;
    let item = match (open.into_iter().next(), locked.into_iter().next()) {
        (Some(i), _) => Some(i),
        (None, Some(i)) => {
            let (_, p): (Vec<OwnedObjectPath>, OwnedObjectPath) = service.call("Unlock", &(vec![&i],))?;
            prompt(&c, &p)?;
            Some(i)
        }
        _ => None,
    };
    if let Some(i) = item {
        let (secret,): (Secret,) = proxy(&c, i.as_str(), "org.freedesktop.Secret.Item")?.call_method("GetSecret", &(&session,))?.body().deserialize()?;
        return secret.2.try_into().map_err(|_| zbus::Error::Failure("an odd key".into()));
    }
    let mut key = [0u8; 32];
    if !super::net::random(&mut key) {
        return Err(zbus::Error::Failure("no random numbers".into()));
    }
    let home: OwnedObjectPath = service.call("ReadAlias", &("default",))?;
    if home.as_str() == "/" {
        return Err(zbus::Error::Failure("no keyring yet".into()));
    }
    let (_, p): (Vec<OwnedObjectPath>, OwnedObjectPath) = service.call("Unlock", &(vec![&home],))?;
    prompt(&c, &p)?;
    let about: HashMap<&str, Value> =
        HashMap::from([("org.freedesktop.Secret.Item.Label", Value::from("QwkTray")), ("org.freedesktop.Secret.Item.Attributes", Value::from(attributes))]);
    let secret = (&session, Vec::<u8>::new(), key.to_vec(), "application/octet-stream");
    let (_, p): (OwnedObjectPath, OwnedObjectPath) = proxy(&c, home.as_str(), "org.freedesktop.Secret.Collection")?.call("CreateItem", &(about, secret, true))?;
    prompt(&c, &p)?;
    Ok(key)
}

/// The key in a file. `make`: write one if there's none.
fn from_file(make: bool) -> Option<[u8; 32]> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = super::dirs::data().join("key");
    if let Ok(k) = std::fs::read(&path) {
        return k.try_into().ok();
    }
    let mut key = [0u8; 32];
    if !make || !super::net::random(&mut key) {
        return None;
    }
    std::fs::create_dir_all(path.parent()?).ok()?;
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).ok()?.write_all(&key).ok()?;
    Some(key)
}

/// The mark in front of what's sealed says where its key is.
const RING: u8 = 1;
const FILE: u8 = 2;

fn ring_key() -> Option<[u8; 32]> {
    if cfg!(test) {
        return None; // the tests leave the user's keyring alone
    }
    let mut k = KEY.lock().unwrap_or_else(|e| e.into_inner());
    if k.is_none() {
        match from_keyring() {
            Ok(found) => *k = Some(found),
            Err(e) => crate::log(&format!("the keyring can't be used: {e}")),
        }
    }
    *k
}

fn cipher(key: [u8; 32]) -> Option<LessSafeKey> {
    Some(LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &key).ok()?))
}

/// Encrypt for this user, so a copied settings folder doesn't let anyone in.
pub fn seal(data: &[u8]) -> Option<Vec<u8>> {
    let (mark, key) = match ring_key() {
        Some(k) => (RING, k),
        None => (FILE, from_file(true)?),
    };
    let mut nonce = [0u8; NONCE_LEN];
    if !super::net::random(&mut nonce) {
        return None;
    }
    let mut body = data.to_vec();
    cipher(key)?.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from([mark]), &mut body).ok()?;
    Some([&[mark][..], &nonce, &body].concat())
}

pub fn unseal(data: &[u8]) -> Option<Vec<u8>> {
    let (mark, rest) = data.split_first()?;
    let (nonce, body) = rest.split_at_checked(NONCE_LEN)?;
    let key = match *mark {
        RING => ring_key()?,
        FILE => from_file(false)?,
        _ => return None,
    };
    let mut body = body.to_vec();
    let n = cipher(key)?.open_in_place(Nonce::try_assume_unique_for_key(nonce).ok()?, Aad::from([*mark]), &mut body).ok()?.len();
    body.truncate(n);
    Some(body)
}
