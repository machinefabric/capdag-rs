//! Keys, certificates and signatures for the tests, made as a publisher makes
//! them: a release line of three roots and a release key two of them certify,
//! signing manifests, charters and artifacts.
//!
//! The certificate and signature formats are written out here, not taken from
//! the verifier: a test that asked the code under test what a certificate
//! looks like would agree with it whatever it said.

use blake2::{Blake2b512, Digest};
use ed25519_dalek::{Signer, SigningKey};
use mg_srel::{CharterTrust, Trust};
use serde_json::json;

/// An ed25519 key with a minisign key id.
pub(crate) struct Key(SigningKey, [u8; 8]);

impl Key {
    pub(crate) fn new(seed: u8) -> Key {
        Key(SigningKey::from_bytes(&[seed; 32]), [seed; 8])
    }

    pub(crate) fn id(&self) -> String {
        self.1.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The public key in minisign's form: `Ed`, the key id, the ed25519 key.
    pub(crate) fn public(&self) -> String {
        let mut bytes = b"Ed".to_vec();
        bytes.extend_from_slice(&self.1);
        bytes.extend_from_slice(self.0.verifying_key().as_bytes());
        base64(&bytes)
    }

    /// A raw ed25519 signature over `bytes`, in base64.
    pub(crate) fn sign(&self, bytes: &[u8]) -> String {
        base64(&self.0.sign(bytes).to_bytes())
    }

    /// The minisign signature document over `bytes`, as `minisign -S` writes
    /// it: the signature of the BLAKE2b-512 of the bytes (`ED`, prehashed),
    /// and the global signature over that signature and the trusted comment.
    pub(crate) fn minisign(&self, bytes: &[u8]) -> String {
        let signature = self.0.sign(&Blake2b512::digest(bytes)).to_bytes();
        let mut line = b"ED".to_vec();
        line.extend_from_slice(&self.1);
        line.extend_from_slice(&signature);
        let trusted = "timestamp:1700000000\tfile:artifact";
        let mut global = signature.to_vec();
        global.extend_from_slice(trusted.as_bytes());
        format!(
            "untrusted comment: signature from a test key\n{}\ntrusted comment: {trusted}\n{}\n",
            base64(&line),
            base64(&self.0.sign(&global).to_bytes())
        )
    }
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> shift) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A release line: three roots and a release key two of them certify, for
/// the prod label, between two moments.
pub(crate) struct Line {
    pub(crate) roots: [Key; 3],
    pub(crate) release: Key,
    pub(crate) issued_at: u64,
    pub(crate) not_after: u64,
}

impl Line {
    /// The line whose certificate is issued at `issued_at` and lapses at
    /// `not_after`.
    pub(crate) fn between(issued_at: u64, not_after: u64) -> Line {
        Line { roots: [Key::new(1), Key::new(2), Key::new(3)], release: Key::new(9), issued_at, not_after }
    }

    /// The line, its certificate good from a day before this moment to a year
    /// after it: for the tests whose code reads the clock itself.
    pub(crate) fn current() -> Line {
        let now = mg_srel::unix_now();
        Line::between(now - 86_400, now + 365 * 86_400)
    }

    pub(crate) fn roots(&self) -> Vec<String> {
        self.roots.iter().map(Key::public).collect()
    }

    pub(crate) fn trust(&self) -> Trust {
        let roots = self.roots();
        let roots: Vec<&str> = roots.iter().map(String::as_str).collect();
        Trust::new(&roots, "prod", crate::bifaci::trust::content_formats()).expect("three distinct roots")
    }

    /// The same roots, as the charter trust — MachineFabric's roots sign both
    /// a prod line's certificates and every charter's.
    pub(crate) fn charter_trust(&self) -> CharterTrust {
        let roots = self.roots();
        let roots: Vec<&str> = roots.iter().map(String::as_str).collect();
        crate::bifaci::trust::charter_trust_from(&roots).expect("three distinct roots")
    }

    /// The prod certificate of this line's release key, with two root
    /// signatures, as `(certificate, root_signatures)`.
    pub(crate) fn certificate(&self) -> (String, Vec<serde_json::Value>) {
        let certificate = json!({
            "format": "machinefabric-release-key-cert/1",
            "release_pubkey": self.release.public(),
            "key_id": self.release.id(),
            "environment": "prod",
            "issued_at": self.issued_at,
            "not_after": self.not_after,
        })
        .to_string();
        let root_signatures: Vec<_> = self.roots[..2]
            .iter()
            .map(|root| json!({ "root_key_id": root.id(), "signature": root.sign(certificate.as_bytes()) }))
            .collect();
        (certificate, root_signatures)
    }

    /// The signature file of `manifest`, as a publish writes it.
    pub(crate) fn sign(&self, manifest: &[u8]) -> Vec<u8> {
        let (certificate, root_signatures) = self.certificate();
        json!({
            "format": "machinefabric-manifest-sig/1",
            "certificates": [{ "certificate": certificate, "root_signatures": root_signatures }],
            "manifest_signature": { "key_id": self.release.id(), "signature": self.release.sign(manifest) },
        })
        .to_string()
        .into_bytes()
    }

    /// The charter `body` and its signature file, as a charter is issued.
    pub(crate) fn charter(&self, body: serde_json::Value) -> (Vec<u8>, Vec<u8>) {
        let body = body.to_string().into_bytes();
        let (certificate, root_signatures) = self.certificate();
        let signature = json!({
            "format": "machinefabric-charter-sig/1",
            "certificates": [{ "certificate": certificate, "root_signatures": root_signatures }],
            "charter_signature": { "key_id": self.release.id(), "signature": self.release.sign(&body) },
        })
        .to_string()
        .into_bytes();
        (body, signature)
    }
}
