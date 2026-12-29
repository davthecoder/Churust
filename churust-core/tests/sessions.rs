//! Sessions carried by a signed cookie.

use churust_core::{Churust, Session, Sessions, TestClient};

fn app() -> churust_core::App {
    Churust::server()
        .install(Sessions::cookie("test-key"))
        .routing(|r| {
            r.get("/bump", |s: Session| async move {
                let n: u32 = s.get("count").and_then(|v| v.parse().ok()).unwrap_or(0);
                s.set("count", (n + 1).to_string());
                format!("{}", n + 1)
            });
            r.get("/peek", |s: Session| async move {
                s.get("count").unwrap_or_else(|| "none".into())
            });
            r.get("/logout", |s: Session| async move {
                s.clear();
                "bye".to_string()
            });
        })
        .build()
}

/// Pull the session cookie value out of a Set-Cookie header.
fn session_cookie(res: &churust_core::TestResponse) -> String {
    let sc = res.header("set-cookie").expect("expected a session cookie");
    sc.split(';').next().unwrap().to_string()
}

#[tokio::test]
async fn a_session_persists_across_requests() {
    let client = TestClient::new(app());

    let first = client.get("/bump").send().await;
    assert_eq!(first.text(), "1");
    let cookie = session_cookie(&first);

    let second = client.get("/bump").header("cookie", &cookie).send().await;
    assert_eq!(second.text(), "2", "the session should have carried over");
}

#[tokio::test]
async fn no_cookie_means_a_fresh_session() {
    let client = TestClient::new(app());
    assert_eq!(client.get("/bump").send().await.text(), "1");
    assert_eq!(
        client.get("/bump").send().await.text(),
        "1",
        "without the cookie each request starts over"
    );
}

#[tokio::test]
async fn an_unchanged_session_is_not_reissued() {
    let client = TestClient::new(app());
    let first = client.get("/bump").send().await;
    let cookie = session_cookie(&first);

    // /peek only reads.
    let res = client.get("/peek").header("cookie", &cookie).send().await;
    assert_eq!(res.text(), "1");
    assert!(
        res.header("set-cookie").is_none(),
        "an unchanged session must not be rewritten, which would also extend its expiry"
    );
}

#[tokio::test]
async fn a_tampered_cookie_is_rejected() {
    let client = TestClient::new(app());
    let first = client.get("/bump").send().await;
    let cookie = session_cookie(&first);

    // Flip the payload while keeping the signature.
    let tampered = cookie.replace("count=1", "count=99");
    assert_ne!(
        tampered, cookie,
        "the test needs to actually change something"
    );

    let res = client.get("/peek").header("cookie", &tampered).send().await;
    assert_eq!(
        res.text(),
        "none",
        "a payload that does not match its signature must be discarded, not trusted"
    );
}

#[tokio::test]
async fn a_cookie_signed_with_another_key_is_rejected() {
    let other = Churust::server()
        .install(Sessions::cookie("a-different-key"))
        .routing(|r| {
            r.get("/bump", |s: Session| async move {
                s.set("count", "42");
                "set".to_string()
            });
        })
        .build();

    let foreign = session_cookie(&TestClient::new(other).get("/bump").send().await);

    let res = TestClient::new(app())
        .get("/peek")
        .header("cookie", &foreign)
        .send()
        .await;
    assert_eq!(
        res.text(),
        "none",
        "another key's cookie must not be honoured"
    );
}

#[tokio::test]
async fn clear_empties_the_session() {
    let client = TestClient::new(app());
    let cookie = session_cookie(&client.get("/bump").send().await);

    let out = client.get("/logout").header("cookie", &cookie).send().await;
    let cleared = session_cookie(&out);

    let res = client.get("/peek").header("cookie", &cleared).send().await;
    assert_eq!(res.text(), "none");
}

#[tokio::test]
async fn values_containing_separators_survive() {
    let app = Churust::server()
        .install(Sessions::cookie("k"))
        .routing(|r| {
            r.get("/set", |s: Session| async move {
                s.set("odd", "a=b&c.d%e");
                "ok".to_string()
            });
            r.get("/get", |s: Session| async move {
                s.get("odd").unwrap_or_else(|| "none".into())
            });
        })
        .build();
    let client = TestClient::new(app);

    let cookie = session_cookie(&client.get("/set").send().await);
    let res = client.get("/get").header("cookie", &cookie).send().await;
    assert_eq!(res.text(), "a=b&c.d%e");
}

#[tokio::test]
async fn the_signature_is_a_real_mac() {
    // HMAC-SHA256 is 32 bytes, hex-encoded to 64 characters. The previous FNV
    // digest was 16, which is why this asserts the width: a regression to a
    // short non-cryptographic tag would be silent otherwise.
    let client = TestClient::new(app());
    let cookie = session_cookie(&client.get("/bump").send().await);
    let value = cookie.split_once('=').unwrap().1;
    let sig = value.split_once('.').unwrap().0;

    assert_eq!(sig.len(), 64, "expected a hex HMAC-SHA256 tag, got {sig:?}");
    assert!(sig.chars().all(|c| c.is_ascii_hexdigit()), "got {sig:?}");
}

#[tokio::test]
async fn flipping_one_bit_of_the_signature_is_rejected() {
    let client = TestClient::new(app());
    let cookie = session_cookie(&client.get("/bump").send().await);

    let (name, value) = cookie.split_once('=').unwrap();
    let (sig, payload) = value.split_once('.').unwrap();
    let mut chars: Vec<char> = sig.chars().collect();
    chars[0] = if chars[0] == 'a' { 'b' } else { 'a' };
    let forged = format!("{name}={}.{payload}", chars.into_iter().collect::<String>());

    let res = client.get("/peek").header("cookie", &forged).send().await;
    assert_eq!(res.text(), "none");
}

mod expiry {
    use churust_core::session::{CookieStore, SessionStore};
    use std::collections::BTreeMap;

    fn data() -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        m.insert("user".into(), "ana".into());
        m
    }

    #[tokio::test]
    async fn a_cookie_past_its_signed_deadline_is_refused() {
        // `Max-Age` on `Set-Cookie` is a hint to a well-behaved client; a copied
        // cookie ignores it. Without a deadline inside the signature, a captured
        // session stayed valid for as long as the signing key did.
        let issuer = CookieStore::new(b"k".to_vec()).with_max_age(-1);
        let raw = issuer.store(&data(), None).await.unwrap().unwrap();
        let reader = CookieStore::new(b"k".to_vec()).with_max_age(3600);
        assert!(
            reader.load(&raw).await.is_none(),
            "an expired session cookie was accepted"
        );
    }

    #[tokio::test]
    async fn a_cookie_inside_its_deadline_still_loads() {
        let store = CookieStore::new(b"k".to_vec()).with_max_age(3600);
        let raw = store.store(&data(), None).await.unwrap().unwrap();
        let back = store.load(&raw).await.expect("a live session must load");
        assert_eq!(back.get("user").map(String::as_str), Some("ana"));
    }

    #[tokio::test]
    async fn the_deadline_is_not_visible_as_session_data() {
        // The reserved key is an implementation detail, not something a handler
        // should see in its session map.
        let store = CookieStore::new(b"k".to_vec()).with_max_age(3600);
        let raw = store.store(&data(), None).await.unwrap().unwrap();
        let back = store.load(&raw).await.unwrap();
        assert_eq!(back.len(), 1, "{back:?}");
        assert!(back.keys().all(|k| !k.starts_with("__churust")), "{back:?}");
    }

    #[tokio::test]
    async fn an_application_cannot_forge_the_deadline_key() {
        // Writing the reserved key from application code must not become the
        // signed deadline.
        let store = CookieStore::new(b"k".to_vec()).with_max_age(3600);
        let mut m = data();
        m.insert("__churust_exp".into(), "99999999999".into());
        let raw = store.store(&m, None).await.unwrap().unwrap();
        let back = store.load(&raw).await.unwrap();
        assert_eq!(back.len(), 1, "the forged key survived: {back:?}");
    }

    #[tokio::test]
    async fn without_a_max_age_a_cookie_does_not_expire() {
        // Only when asked for: the default is a day.
        let store = CookieStore::new(b"k".to_vec()).without_max_age();
        let raw = store.store(&data(), None).await.unwrap().unwrap();
        assert!(store.load(&raw).await.is_some());
    }

    #[tokio::test]
    async fn the_deadline_is_covered_by_the_signature() {
        // Editing the expiry must invalidate the cookie rather than extend it.
        let store = CookieStore::new(b"k".to_vec()).with_max_age(-1);
        let raw = store.store(&data(), None).await.unwrap().unwrap();
        let (sig, payload) = raw.split_once('.').unwrap();
        let tampered = format!(
            "{sig}.{}",
            payload.replace("__churust_exp=", "__churust_exp=9")
        );
        assert!(store.load(&tampered).await.is_none());
    }
}

mod revocation {
    use async_trait::async_trait;
    use churust_core::session::SessionStore;
    use churust_core::{Churust, Session, Sessions, TestClient};
    use std::collections::BTreeMap;

    /// A server-side store whose backing state has gone away at the worst
    /// possible moment: it can still recognise the cookie it issued, but it
    /// cannot withdraw the record behind it.
    ///
    /// This is what a Redis outage looks like from the middleware's side, and
    /// the case the store trait has to be able to describe: the alternative is
    /// a logout that returns `200` while the session it was supposed to destroy
    /// is still valid.
    struct CannotRevoke;

    #[async_trait]
    impl SessionStore for CannotRevoke {
        async fn load(&self, _raw: &str) -> Option<BTreeMap<String, String>> {
            let mut data = BTreeMap::new();
            data.insert("user".to_string(), "ana".to_string());
            Some(data)
        }

        async fn store(
            &self,
            data: &BTreeMap<String, String>,
            _previous: Option<&str>,
        ) -> churust_core::Result<Option<String>> {
            if data.is_empty() {
                return Err(churust_core::Error::internal("session was not revoked"));
            }
            Ok(Some("live".to_string()))
        }
    }

    fn app() -> churust_core::App {
        Churust::server()
            .install(Sessions::with_store(CannotRevoke))
            .routing(|r| {
                r.get("/logout", |s: Session| async move {
                    s.clear();
                    "bye".to_string()
                });
            })
            .build()
    }

    #[tokio::test]
    async fn a_logout_the_store_could_not_carry_out_is_not_answered_with_success() {
        let res = TestClient::new(app())
            .get("/logout")
            .header("cookie", "churust_session=whatever")
            .send()
            .await;

        assert_eq!(
            res.status(),
            500,
            "a revocation that did not happen must not be reported as a logout, got {:?}",
            res.text()
        );
        assert_ne!(res.text(), "bye", "the handler's answer must not stand");
    }
}

/// Anyone can sign with an empty key, so a store holding one authenticates
/// whatever a visitor writes.
#[test]
#[should_panic(expected = "signing key")]
fn an_empty_signing_key_is_refused() {
    let _ = Sessions::cookie("");
}

mod defaults {
    use super::{app, session_cookie};
    use churust_core::session::{CookieStore, SessionStore};
    use churust_core::{Churust, Session, Sessions, TestClient};
    use std::collections::BTreeMap;

    async fn set_cookie(sessions: Sessions) -> String {
        let app = Churust::server()
            .install(sessions)
            .routing(|r| {
                r.get("/", |s: Session| async move {
                    s.set("user", "ana");
                    ""
                });
            })
            .build();
        let res = TestClient::new(app).get("/").send().await;
        res.header("set-cookie").unwrap().to_string()
    }

    #[tokio::test]
    async fn the_cookie_is_secure_and_lasts_a_day() {
        let c = set_cookie(Sessions::cookie("k")).await;
        assert!(c.contains("; Secure"), "{c}");
        assert!(c.contains("; Max-Age=86400"), "{c}");
        assert!(c.contains("__churust_exp="), "{c}");
    }

    #[tokio::test]
    async fn both_defaults_can_be_turned_off() {
        let c = set_cookie(Sessions::cookie("k").secure(false).without_max_age()).await;
        assert!(!c.contains("Secure"), "{c}");
        assert!(!c.contains("Max-Age"), "{c}");
        assert!(!c.contains("__churust_exp"), "{c}");
    }

    #[tokio::test]
    async fn a_payload_without_an_expiry_is_refused() {
        let eternal = CookieStore::new(b"k".to_vec()).without_max_age();
        let raw = eternal
            .store(&BTreeMap::new(), None)
            .await
            .unwrap()
            .unwrap();
        assert!(eternal.load(&raw).await.is_some());
        assert!(CookieStore::new(b"k".to_vec()).load(&raw).await.is_none());
        assert!(CookieStore::new(b"k".to_vec())
            .with_max_age(60)
            .load(&raw)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn an_issued_cookie_still_loads() {
        let client = TestClient::new(app());
        let cookie = session_cookie(&client.get("/bump").send().await);
        let res = client.get("/peek").header("cookie", &cookie).send().await;
        assert_eq!(res.text(), "1");
    }
}

#[tokio::test]
async fn the_cookie_lives_as_long_as_the_store_signs_for() {
    use churust_core::CookieStore;
    for (store, expected) in [
        (
            CookieStore::new("k").with_max_age(604800),
            Some("Max-Age=604800"),
        ),
        (CookieStore::new("k").without_max_age(), None),
        (CookieStore::new("k"), Some("Max-Age=86400")),
    ] {
        let app = Churust::server()
            .install(Sessions::with_store(store))
            .routing(|r| {
                r.get("/", |s: Session| async move {
                    s.set("a", "b");
                    "ok"
                });
            })
            .build();
        let res = TestClient::new(app).get("/").send().await;
        let cookie = res.header("set-cookie").unwrap();
        let age = cookie.split("; ").find(|part| part.starts_with("Max-Age="));
        assert_eq!(age, expected, "{cookie}");
    }
}
