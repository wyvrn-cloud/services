//! Someone a service's settings name by a public address, recognised when they
//! write.
//!
//! A service knows people by the DID their messages come from. A person's app
//! writes from its account's DID, and shows them a public address
//! (`did:webvh:…:id.example:alice`): another DID, of the same holder. An address
//! put in a setting (`ANNOUNCE_ADMINS`) therefore never matches a sender by name.
//! It matches by key: the address's document lists the key-agreement keys of its
//! holder's devices, and a message is authenticated with one of the sender's.
//! Whoever wrote with a key the address lists is who the address names.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use didcomm_core::crypto::{CryptoService, SecretsManager};
use didcomm_core::messaging::DIDCommMessaging;
use didcomm_core::resolver::{DIDResolver, ResolutionError};
use didcomm_diddoc::VerificationMethod;
use serde_json::Value;
use wyvrn_hosted_did::keys::keys_for;

/// did-hosting/1.0, which a service that follows a correspondent to its public
/// address discloses in the role [`CORRESPONDENT`] (did-hosting/1.0, "Roles"): it
/// resolves a `did:webvh` sender, follows a `from_prior` onto one, and reads its log
/// again for a key its copy doesn't list (as the DIDComm library's resolver does).
pub const DID_HOSTING: &str = "https://wyvrn.app/did-hosting/1.0";
pub const CORRESPONDENT: &str = "correspondent";

/// Whether a DID is one fetched from a host, whose document can change: a
/// `did:web` or `did:webvh`. Only those are looked into; any other DID in a
/// setting is who it says, and matched by name.
pub fn is_hosted(did: &str) -> bool {
    did.starts_with("did:web:") || did.starts_with("did:webvh:")
}

/// Who authenticated a message, and with which key: what its envelope was opened
/// with, not what a document says later.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Opened {
    /// The id of the sender's key (`did:…#key-2`); `None` if nobody authenticated it.
    pub kid: Option<String>,
    /// That key itself (multibase), as the resolver gave it to the decryption that
    /// succeeded: the sender holds its secret. `None` without a `kid`, or for a key
    /// not written as `publicKeyMultibase` (which no named address is matched by).
    pub key: Option<String>,
}

/// A resolver that notes each verification method it dereferences, as it hands it
/// to the library.
struct Noting<'a> {
    inner: &'a dyn DIDResolver,
    seen: Mutex<Vec<(String, VerificationMethod)>>,
}

#[async_trait::async_trait]
impl DIDResolver for Noting<'_> {
    async fn resolve(&self, did: &str) -> Result<Value, ResolutionError> {
        self.inner.resolve(did).await
    }
    async fn is_resolvable(&self, did: &str) -> bool {
        self.inner.is_resolvable(did).await
    }
    async fn resolve_fresh(&self, did: &str) -> Result<Option<Value>, ResolutionError> {
        self.inner.resolve_fresh(did).await
    }
    async fn resolve_and_dereference_verification_method(&self, did_url: &str) -> Result<VerificationMethod, ResolutionError> {
        let method = self.inner.resolve_and_dereference_verification_method(did_url).await?;
        self.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push((did_url.to_string(), method.clone()));
        Ok(method)
    }
}

/// Opens `packed` with `messaging` (an agent's own: its keys, its resolver) to
/// learn who authenticated it and with which key. The key is the one the library
/// decrypted with, taken as it was handed over: a second lookup of the sender's
/// document, by any resolver, can be answered with another document (a did:web
/// serves what it likes, to each request), and would say a key was written with
/// that never was (security review 2026-12 (re-review), SVC-R1).
///
/// Only the envelope is opened here; a service has its message from the agent's
/// `receive`, which checks the rest.
pub async fn opened<C, S>(messaging: &DIDCommMessaging<C, S>, packed: &[u8]) -> Opened
where
    C: CryptoService,
    S: SecretsManager<SecretKey = C::SecretKey>,
{
    let noting = Noting { inner: messaging.resolver.as_ref(), seen: Mutex::new(Vec::new()) };
    let Ok((_, metadata)) = messaging.packaging.unpack(&messaging.crypto, &noting, &messaging.secrets, packed).await else {
        return Opened::default();
    };
    let Some(kid) = metadata.sender_kid else {
        return Opened::default();
    };
    let seen = noting.seen.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut keys = seen.iter().filter(|(id, _)| *id == kid).map(|(_, method)| method.public_key_multibase.clone());
    // One key for the kid, or none is trusted: a document that gave two would
    // leave which one decrypted in doubt.
    let key = match (keys.next(), keys.next()) {
        (Some(key), None) => key,
        (Some(key), Some(other)) if key == other && keys.all(|more| more == key) => key,
        _ => None,
    };
    Opened { kid: Some(kid), key }
}

/// How long a named DID's keys are remembered: a message from anyone not yet
/// recognised asks after them.
const REMEMBERED: Duration = Duration::from_secs(300);

/// A DID's keys, and when they were read.
type Remembered = HashMap<String, (Instant, Vec<String>)>;

static KEYS: Mutex<Option<Remembered>> = Mutex::new(None);

fn remember(did: &str, keys: &[String]) {
    KEYS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get_or_insert_with(HashMap::new).insert(did.to_string(), (Instant::now(), keys.to_vec()));
}

async fn keys_of(resolver: &dyn DIDResolver, did: &str) -> Vec<String> {
    let remembered = |did: &str| {
        let keys = KEYS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        keys.as_ref().and_then(|keys| keys.get(did)).filter(|(at, _)| at.elapsed() < REMEMBERED).map(|(_, keys)| keys.clone())
    };
    if let Some(keys) = remembered(did) {
        return keys;
    }
    match resolver.resolve(did).await {
        Ok(document) => {
            let keys = keys_for(&document, "keyAgreement");
            remember(did, &keys);
            keys
        }
        Err(error) => {
            tracing::warn!(%did, %error, "couldn't read a DID the settings name, to see whether this is its holder writing");
            Vec::new()
        }
    }
}

/// The DID among `named` whose holder wrote this message: a hosted one that lists
/// `key`, the key the message's envelope was opened with ([`opened`],
/// [`Incoming::sender_key`](crate::Incoming::sender_key)). `None` if there is none,
/// or the message was authenticated by nobody.
///
/// The sender's own document isn't looked up again: what it says on a second
/// fetch need not be what it said to the library that opened the message
/// (security review 2026-12 (re-review), SVC-R1).
///
/// A sender that is itself a hosted DID `named` names -- an account speaking as
/// its public address (multi-device/1.0, "Speaking as a public address") -- is
/// that DID's holder, having written with a key of its own document: nothing else
/// is looked up for it.
pub async fn holder_among<'a>(resolver: &dyn DIDResolver, named: &'a [String], sender: &str, key: Option<&str>) -> Option<&'a str> {
    let hosted: Vec<&String> = named.iter().filter(|did| is_hosted(did)).collect();
    if hosted.is_empty() {
        return None;
    }
    let key = key?.to_string();
    if let Some(itself) = hosted.iter().find(|did| did.as_str() == sender) {
        return Some(itself.as_str());
    }
    let hosted: Vec<&String> = hosted.into_iter().filter(|did| did.as_str() != sender).collect();
    for did in &hosted {
        if keys_of(resolver, did).await.contains(&key) {
            return Some(did.as_str());
        }
    }
    // None lists it as held: an address whose holder has since added a device
    // lists the new key only in a newer document. Asked again past what the
    // resolver keeps (it says when it has nothing fresher, or fetched too
    // recently to fetch again).
    for did in hosted {
        match resolver.resolve_fresh(did).await {
            Ok(Some(document)) => {
                let keys = keys_for(&document, "keyAgreement");
                remember(did, &keys);
                if keys.contains(&key) {
                    return Some(did.as_str());
                }
            }
            Ok(None) => {}
            Err(error) => tracing::debug!(%did, %error, "couldn't read a named DID afresh"),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use didcomm_core::resolver::ResolutionError;
    use serde_json::json;

    fn document(did: &str, agreement: &[(&str, &str)], other: &[(&str, &str)]) -> Value {
        let method = |(fragment, key): &(&str, &str)| json!({ "id": format!("{did}#{fragment}"), "type": "Multikey", "publicKeyMultibase": key });
        json!({
            "id": did,
            "verificationMethod": agreement.iter().chain(other).map(method).collect::<Vec<_>>(),
            "keyAgreement": agreement.iter().map(|(fragment, _)| format!("{did}#{fragment}")).collect::<Vec<_>>(),
        })
    }

    #[test]
    fn only_a_did_fetched_from_a_host_is_looked_into() {
        assert!(is_hosted("did:webvh:QmScid:id.example:alice") && is_hosted("did:web:id.example:alice"));
        assert!(!is_hosted("did:peer:4zQm") && !is_hosted("did:key:z6Mk"));
    }

    /// A resolver that holds an old document for the address, and has a newer
    /// one when asked afresh.
    struct Held {
        sender: Value,
        held: Value,
        fresh: Option<Value>,
    }

    #[async_trait::async_trait]
    impl DIDResolver for Held {
        async fn resolve(&self, did: &str) -> Result<Value, ResolutionError> {
            Ok(if did.starts_with("did:peer:") { self.sender.clone() } else { self.held.clone() })
        }
        async fn is_resolvable(&self, _did: &str) -> bool {
            true
        }
        async fn resolve_fresh(&self, _did: &str) -> Result<Option<Value>, ResolutionError> {
            Ok(self.fresh.clone())
        }
    }

    #[tokio::test]
    async fn a_sender_that_is_the_named_address_is_its_holder_by_a_key_it_was_opened_with() {
        let address = "did:webvh:QmScid:id.example:speaks";
        let own = document(address, &[("z6LSphone", "z6LSphone")], &[("z6Mksigns", "z6Mksigns")]);
        // The resolver gives the address's own document for the address, and nothing
        // newer: nothing more is asked of it.
        let resolver = Held { sender: Value::Null, held: own.clone(), fresh: None };
        let named = vec!["did:web:id.example:speaks".to_string(), address.to_string()];
        assert_eq!(holder_among(&resolver, &named, address, Some("z6LSphone")).await, Some(address));
        // Not by nobody.
        assert_eq!(holder_among(&resolver, &named, address, None).await, None);
    }

    #[tokio::test]
    async fn a_holder_with_a_new_device_is_found_in_the_addresss_newer_document() {
        let address = "did:webvh:QmScid:id.example:newdevice";
        let sender = document("did:peer:4zNew", &[("key-2", "z6LSnewphone")], &[]);
        let held = document(address, &[("key-1", "z6LSoldphone")], &[]);
        let named = vec![address.to_string()];
        // Only the held document, and nothing fresher: not recognised.
        let stale = Held { sender: sender.clone(), held: held.clone(), fresh: None };
        assert_eq!(holder_among(&stale, &named, "did:peer:4zNew", Some("z6LSnewphone")).await, None);
        // The address read afresh lists the new device's key.
        let fresh = Held { sender, held, fresh: Some(document(address, &[("key-1", "z6LSoldphone"), ("key-2", "z6LSnewphone")], &[])) };
        assert_eq!(holder_among(&fresh, &named, "did:peer:4zNew", Some("z6LSnewphone")).await, Some(address));
    }

    mod opened {
        use super::*;
        use didcomm_agent::Identity;
        use didcomm_core::secrets::InMemorySecretsManager;
        use didcomm_crypto_askar::{AskarCryptoService, AskarSecretKey};
        use std::sync::atomic::{AtomicUsize, Ordering};

        const SERVICE: &str = "did:web:service.example";
        const ATTACKER: &str = "did:web:evil.example";
        const ADMIN: &str = "did:web:id.example:admin";
        const DEVICE: &str = "did:web:device.example";

        /// Serves fixed documents, but the attacker's DID differently after its
        /// first fetch: a did:web answers each request as it likes.
        struct Flipping {
            documents: HashMap<String, Value>,
            later: Option<Value>,
            fetched: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl DIDResolver for Flipping {
            async fn resolve(&self, did: &str) -> Result<Value, ResolutionError> {
                if did == ATTACKER && self.fetched.fetch_add(1, Ordering::SeqCst) > 0 {
                    if let Some(later) = &self.later {
                        return Ok(later.clone());
                    }
                }
                self.documents.get(did).cloned().ok_or_else(|| ResolutionError::NotFound(did.to_string()))
            }
            async fn is_resolvable(&self, did: &str) -> bool {
                self.documents.contains_key(did)
            }
        }

        fn key_of(document: &Value) -> String {
            keys_for(document, "keyAgreement").remove(0)
        }

        fn messaging(identity: &Identity, did: &str, resolver: Flipping) -> DIDCommMessaging<AskarCryptoService, InMemorySecretsManager<AskarSecretKey>> {
            let secrets = InMemorySecretsManager::new();
            secrets.add_secret(AskarSecretKey::new(format!("{did}#key-2"), identity.key_agreement_key().clone()));
            DIDCommMessaging::new(AskarCryptoService, secrets, Box::new(resolver))
        }

        fn documents(of: &[(&str, &Identity)]) -> HashMap<String, Value> {
            of.iter().map(|(did, identity)| (did.to_string(), identity.did_document(did, "https://example.invalid/"))).collect()
        }

        async fn sent(from: &Identity, from_did: &str, resolver: Flipping) -> Vec<u8> {
            let message = json!({ "id": "1", "type": "https://didcomm.org/basicmessage/2.0/message", "from": from_did, "to": [SERVICE], "body": { "content": "hi" } });
            messaging(from, from_did, resolver).pack(&message, SERVICE, Some(from_did)).await.unwrap().message
        }

        #[tokio::test]
        async fn a_did_web_that_shows_the_holder_another_document_later_is_not_its_holder() {
            let (service, attacker, admin) = (Identity::generate().unwrap(), Identity::generate().unwrap(), Identity::generate().unwrap());
            let honest = documents(&[(SERVICE, &service), (ATTACKER, &attacker), (ADMIN, &admin)]);
            // What the attacker's server answers every request after the first: its
            // own `#key-2`, under keyAgreement by its own id, with the admin's key.
            let mut lying = honest[ATTACKER].clone();
            lying["verificationMethod"][1]["publicKeyMultibase"] = json!(key_of(&honest[ADMIN]));
            let packed = sent(&attacker, ATTACKER, Flipping { documents: honest.clone(), later: None, fetched: AtomicUsize::new(0) }).await;
            let resolver = Flipping { documents: honest.clone(), later: Some(lying), fetched: AtomicUsize::new(0) };
            let service_side = messaging(&service, SERVICE, resolver);
            let opened = opened(&service_side, &packed).await;
            // The key it was opened with is the attacker's own, whatever its document
            // says now; or, where the library itself looks the sender up more than
            // once (as of wyvrn-didcomm 812f8ee, matching its key by absolute id), the
            // two answers disagree and it isn't opened at all.
            if opened.kid.is_some() {
                assert_eq!(opened.kid.as_deref(), Some(&*format!("{ATTACKER}#key-2")));
                assert_eq!(opened.key, Some(key_of(&honest[ATTACKER])));
            }
            assert_ne!(opened.key, Some(key_of(&honest[ADMIN])));
            let named = vec![ADMIN.to_string()];
            assert_eq!(holder_among(service_side.resolver.as_ref(), &named, ATTACKER, opened.key.as_deref()).await, None);
            // What deciding by a second fetch would have concluded (SVC-R1).
            let second = service_side.resolver.resolve(ATTACKER).await.unwrap();
            assert_eq!(keys_for(&second, "keyAgreement"), keys_for(&honest[ADMIN], "keyAgreement"));
        }

        #[tokio::test]
        async fn a_device_whose_key_the_address_lists_is_its_holder() {
            // An address of its own: what a named DID lists is remembered process-wide.
            const ADMIN: &str = "did:web:id.example:device-admin";
            let (service, device) = (Identity::generate().unwrap(), Identity::generate().unwrap());
            let mut known = documents(&[(SERVICE, &service), (DEVICE, &device)]);
            // The admin's address lists the device's key for agreement.
            let address = device.did_document(ADMIN, "https://example.invalid/");
            known.insert(ADMIN.to_string(), address);
            let packed = sent(&device, DEVICE, Flipping { documents: known.clone(), later: None, fetched: AtomicUsize::new(0) }).await;
            let service_side = messaging(&service, SERVICE, Flipping { documents: known, later: None, fetched: AtomicUsize::new(0) });
            let opened = opened(&service_side, &packed).await;
            let named = vec![ADMIN.to_string()];
            assert_eq!(holder_among(service_side.resolver.as_ref(), &named, DEVICE, opened.key.as_deref()).await, Some(ADMIN));
        }

        #[tokio::test]
        async fn a_decoy_method_with_the_holders_key_is_not_what_it_was_opened_with() {
            // SVC-1's document: under keyAgreement, a method of another DID with the
            // admin's key. The envelope opens only with the attacker's own key.
            let (service, attacker, admin) = (Identity::generate().unwrap(), Identity::generate().unwrap(), Identity::generate().unwrap());
            const ADMIN: &str = "did:web:id.example:decoy-admin";
            let honest = documents(&[(SERVICE, &service), (ATTACKER, &attacker), (ADMIN, &admin)]);
            let mut known = honest.clone();
            let decoy = json!({ "id": "did:web:decoy#key-2", "type": "Multikey", "controller": "did:web:decoy", "publicKeyMultibase": key_of(&known[ADMIN]) });
            let attacker_document = known.get_mut(ATTACKER).unwrap();
            attacker_document["verificationMethod"].as_array_mut().unwrap().push(decoy);
            attacker_document["keyAgreement"] = json!(["did:web:decoy#key-2"]);
            let packed = sent(&attacker, ATTACKER, Flipping { documents: honest, later: None, fetched: AtomicUsize::new(0) }).await;
            let service_side = messaging(&service, SERVICE, Flipping { documents: known.clone(), later: None, fetched: AtomicUsize::new(0) });
            let opened = opened(&service_side, &packed).await;
            assert_ne!(opened.key, Some(key_of(&known[ADMIN])));
            assert_eq!(holder_among(service_side.resolver.as_ref(), &[ADMIN.to_string()], ATTACKER, opened.key.as_deref()).await, None);
        }
    }
}
