//! SSH signatures as `ssh-keygen -Y sign` makes them (OpenSSH's PROTOCOL.sshsig), from ed25519
//! keys, plain or on a hardware key. Nothing else signs a release.

use std::collections::BTreeSet;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256, Sha512};

/// What a release's signatures are made for, so one made for anything else can't pass for one.
pub(crate) const NAMESPACE: &str = "wrath-release";

const MAGIC: &[u8] = b"SSHSIG";
const ED25519: &[u8] = b"ssh-ed25519";
const SK_ED25519: &[u8] = b"sk-ssh-ed25519@openssh.com";
const BEGIN: &str = "-----BEGIN SSH SIGNATURE-----";
const END: &str = "-----END SSH SIGNATURE-----";
/// The flag a hardware key sets when someone touched it.
const USER_PRESENT: u8 = 0x01;

/// A public key that may sign releases, as an `authorized_keys` line gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Key {
    public: [u8; 32],
    /// The application a hardware key was made for; none for a key kept in a file.
    application: Option<Vec<u8>>,
}

impl Key {
    pub(crate) fn parse(line: &str) -> Result<Key, String> {
        let not_a_key = || format!("`{line}` isn't an SSH public key");
        let mut words = line.split_whitespace();
        let (Some(kind), Some(blob)) = (words.next(), words.next()) else {
            return Err(not_a_key());
        };
        let bytes = BASE64.decode(blob).map_err(|_| not_a_key())?;
        let mut reader = Reader(&bytes);
        let key = Key::read(&mut reader)?;
        reader.end().map_err(|_| not_a_key())?;
        let named = if key.application.is_some() {
            SK_ED25519
        } else {
            ED25519
        };
        if kind.as_bytes() != named {
            return Err(not_a_key());
        }
        Ok(key)
    }

    fn read(reader: &mut Reader) -> Result<Key, String> {
        let kind = reader.string()?;
        if kind != ED25519 && kind != SK_ED25519 {
            return Err(format!(
                "{} keys can't sign releases: use an ed25519 key, in a file or on a hardware key",
                String::from_utf8_lossy(kind)
            ));
        }
        let public = reader
            .string()?
            .try_into()
            .map_err(|_| "an ed25519 key is 32 bytes")?;
        let application = match kind {
            SK_ED25519 => Some(reader.string()?.to_vec()),
            _ => None,
        };
        Ok(Key {
            public,
            application,
        })
    }
}

/// The armored signatures in a `.sig` file, one after another.
pub(crate) fn armored(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(BEGIN) {
        let Some(len) = rest[start..].find(END) else {
            break;
        };
        let end = start + len + END.len();
        found.push(&rest[start..end]);
        rest = &rest[end..];
    }
    found
}

/// Which of `keys` signed `record` in `namespace`, each once.
pub(crate) fn signers(
    signatures: &str,
    record: &[u8],
    namespace: &str,
    keys: &[Key],
) -> BTreeSet<usize> {
    armored(signatures)
        .into_iter()
        .filter_map(|armored| signer(armored, record, namespace, keys).ok())
        .collect()
}

/// Which of `keys` made `armored`, a signature over `message` in `namespace`.
pub(crate) fn signer(
    armored: &str,
    message: &[u8],
    namespace: &str,
    keys: &[Key],
) -> Result<usize, String> {
    let body: String = armored
        .trim()
        .strip_prefix(BEGIN)
        .and_then(|rest| rest.strip_suffix(END))
        .ok_or("isn't an SSH signature")?
        .split_whitespace()
        .collect();
    let blob = BASE64.decode(&body).map_err(|_| "isn't an SSH signature")?;
    let mut reader = Reader(&blob);
    if reader.take(MAGIC.len())? != MAGIC {
        return Err("isn't an SSH signature".into());
    }
    if reader.u32()? != 1 {
        return Err("is an SSH signature of a version wrath doesn't read".into());
    }
    let mut public = Reader(reader.string()?);
    let key = Key::read(&mut public)?;
    public.end()?;
    let signed_namespace = reader.string()?;
    let reserved = reader.string()?;
    let hash_name = reader.string()?;
    let signature = reader.string()?;
    reader.end()?;

    if signed_namespace != namespace.as_bytes() {
        return Err(format!(
            "was made for `{}`, not `{namespace}`",
            String::from_utf8_lossy(signed_namespace)
        ));
    }
    let index = keys
        .iter()
        .position(|listed| *listed == key)
        .ok_or("is by a key not listed")?;
    let hash = match hash_name {
        b"sha512" => Sha512::digest(message).to_vec(),
        b"sha256" => Sha256::digest(message).to_vec(),
        _ => return Err("uses a hash wrath doesn't read".into()),
    };
    let mut signed = MAGIC.to_vec();
    for field in [namespace.as_bytes(), reserved, hash_name, &hash] {
        put_string(&mut signed, field);
    }
    check(&key, signature, &signed)?;
    Ok(index)
}

/// Whether `signature`, in SSH's encoding, is `key`'s over `data`. A hardware key signs a hash
/// of what it was given, with its application, flags and counter.
fn check(key: &Key, signature: &[u8], data: &[u8]) -> Result<(), String> {
    let mut reader = Reader(signature);
    let kind = reader.string()?;
    let raw: [u8; 64] = reader.string()?.try_into().map_err(|_| "is cut short")?;
    let signed = match &key.application {
        None if kind == ED25519 => data.to_vec(),
        Some(application) if kind == SK_ED25519 => {
            let flags = reader.take(1)?[0];
            let counter = reader.take(4)?;
            if flags & USER_PRESENT == 0 {
                return Err("was made without anyone touching the hardware key".into());
            }
            [
                &Sha256::digest(application)[..],
                &[flags],
                counter,
                &Sha256::digest(data),
            ]
            .concat()
        }
        _ => return Err("is of another kind than its key".into()),
    };
    reader.end()?;
    VerifyingKey::from_bytes(&key.public)
        .map_err(|_| "is by a key that isn't a valid ed25519 key")?
        .verify_strict(&signed, &Signature::from_bytes(&raw))
        .map_err(|_| "doesn't match what was signed".into())
}

/// An ed25519 key that signs, as OpenSSH keeps one in a file: a machine's host key.
pub(crate) struct FileSigner(ed25519_dalek::SigningKey);

const PRIVATE_BEGIN: &str = "-----BEGIN OPENSSH PRIVATE KEY-----";
const PRIVATE_END: &str = "-----END OPENSSH PRIVATE KEY-----";
const PRIVATE_MAGIC: &[u8] = b"openssh-key-v1\0";

impl FileSigner {
    pub(crate) fn from_seed(seed: [u8; 32]) -> Self {
        FileSigner(ed25519_dalek::SigningKey::from_bytes(&seed))
    }

    /// The ed25519 key in `text`, an OpenSSH private key file without a passphrase.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let not_a_key = || "isn't an OpenSSH private key".to_owned();
        let body: String = text
            .trim()
            .strip_prefix(PRIVATE_BEGIN)
            .and_then(|rest| rest.strip_suffix(PRIVATE_END))
            .ok_or_else(not_a_key)?
            .split_whitespace()
            .collect();
        let blob = BASE64.decode(body).map_err(|_| not_a_key())?;
        let mut reader = Reader(&blob);
        if reader.take(PRIVATE_MAGIC.len())? != PRIVATE_MAGIC {
            return Err(not_a_key());
        }
        if reader.string()? != b"none" {
            return Err("is kept under a passphrase".into());
        }
        let (_kdf, _options) = (reader.string()?, reader.string()?);
        if reader.u32()? != 1 {
            return Err("holds more than one key".into());
        }
        let _public = reader.string()?;
        let mut private = Reader(reader.string()?);
        if private.u32()? != private.u32()? {
            return Err(not_a_key());
        }
        if private.string()? != ED25519 {
            return Err("isn't an ed25519 key".into());
        }
        let _public = private.string()?;
        let pair = private.string()?;
        let seed: [u8; 32] = pair
            .get(..32)
            .and_then(|seed| seed.try_into().ok())
            .ok_or("is cut short")?;
        Ok(FileSigner::from_seed(seed))
    }

    fn public(&self) -> Vec<u8> {
        let mut blob = Vec::new();
        put_string(&mut blob, ED25519);
        put_string(&mut blob, &self.0.verifying_key().to_bytes());
        blob
    }

    /// The public key, as an `authorized_keys` line gives it.
    #[cfg(test)]
    pub(crate) fn line(&self) -> String {
        format!("ssh-ed25519 {}", BASE64.encode(self.public()))
    }

    /// An armored signature over `message` in `namespace`, as `ssh-keygen -Y sign` makes one.
    pub(crate) fn sign_in(&self, namespace: &str, message: &[u8]) -> String {
        use ed25519_dalek::Signer;
        let data = signed_data(namespace, message);
        let mut signature = Vec::new();
        put_string(&mut signature, ED25519);
        put_string(&mut signature, &self.0.sign(&data).to_bytes());
        armor(namespace, &self.public(), &signature)
    }
}

/// What an SSH signature over `message` in `namespace` signs, by its SHA-512 hash.
fn signed_data(namespace: &str, message: &[u8]) -> Vec<u8> {
    let hash = Sha512::digest(message);
    let mut data = MAGIC.to_vec();
    for field in [namespace.as_bytes(), b"", b"sha512", &hash] {
        put_string(&mut data, field);
    }
    data
}

/// An armored signature in `namespace` by the key blob `public`, carrying `signature`.
fn armor(namespace: &str, public: &[u8], signature: &[u8]) -> String {
    let mut blob = MAGIC.to_vec();
    blob.extend_from_slice(&1u32.to_be_bytes());
    for field in [public, namespace.as_bytes(), b"", b"sha512", signature] {
        put_string(&mut blob, field);
    }
    let text = BASE64.encode(blob);
    let lines: Vec<&str> = text
        .as_bytes()
        .chunks(70)
        .map(|line| std::str::from_utf8(line).expect("base64 is ASCII"))
        .collect();
    format!("{BEGIN}\n{}\n{END}\n", lines.join("\n"))
}

fn put_string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

/// SSH's wire format: big-endian lengths before each string.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        if self.0.len() < len {
            return Err("is cut short".into());
        }
        let (taken, rest) = self.0.split_at(len);
        self.0 = rest;
        Ok(taken)
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_be_bytes(
            self.take(4)?.try_into().expect("four bytes"),
        ))
    }

    fn string(&mut self) -> Result<&'a [u8], String> {
        let len = self.u32()? as usize;
        self.take(len)
    }

    fn end(&self) -> Result<(), String> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err("has bytes past its end".into())
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    const KEY: &str = include_str!("testdata/key.pub");
    const RELEASE: &[u8] = include_bytes!("testdata/release.toml");
    const SHA512: &str = include_str!("testdata/sha512.sig");
    const SHA256: &str = include_str!("testdata/sha256.sig");
    const FILE: &str = include_str!("testdata/file.sig");

    fn key() -> Key {
        Key::parse(KEY).unwrap()
    }

    /// An ed25519 key kept in a file, from a seed.
    pub(crate) struct FileKey(FileSigner);

    impl FileKey {
        pub(crate) fn new(seed: u8) -> Self {
            FileKey(FileSigner::from_seed([seed; 32]))
        }

        /// The key as `signed_by` lists it.
        pub(crate) fn line(&self) -> String {
            self.0.line()
        }

        /// An armored release signature over `message`.
        pub(crate) fn sign(&self, message: &[u8]) -> String {
            self.0.sign_in(NAMESPACE, message)
        }

        /// An armored signature over `message` in `namespace`.
        pub(crate) fn sign_in(&self, namespace: &str, message: &[u8]) -> String {
            self.0.sign_in(namespace, message)
        }
    }

    /// A signature as a hardware key makes it, with `flags`, by the key with this seed.
    fn hardware(seed: u8, flags: u8, message: &[u8]) -> (Key, String) {
        let signing = SigningKey::from_bytes(&[seed; 32]);
        let application = b"ssh:".to_vec();
        let key = Key {
            public: signing.verifying_key().to_bytes(),
            application: Some(application),
        };
        let mut public = Vec::new();
        for field in [SK_ED25519, &key.public, b"ssh:"] {
            put_string(&mut public, field);
        }
        let counter = 7u32.to_be_bytes();
        let signed = [
            &Sha256::digest(b"ssh:")[..],
            &[flags],
            &counter,
            &Sha256::digest(signed_data(NAMESPACE, message)),
        ]
        .concat();
        let mut signature = Vec::new();
        put_string(&mut signature, SK_ED25519);
        put_string(&mut signature, &signing.sign(&signed).to_bytes());
        signature.push(flags);
        signature.extend_from_slice(&counter);
        (key, armor(NAMESPACE, &public, &signature))
    }

    #[test]
    fn reads_what_ssh_keygen_signed() {
        for armored in [SHA512, SHA256] {
            assert_eq!(signer(armored, RELEASE, NAMESPACE, &[key()]), Ok(0));
        }
    }

    #[test]
    fn signs_with_a_key_openssh_keeps_in_a_file() {
        let file = FileSigner::parse(include_str!("testdata/host_key")).unwrap();
        let public = include_str!("testdata/host_key.pub");
        assert!(public.starts_with(&format!("{} ", file.line())));
        let armored = file.sign_in("file", b"hello\n");
        assert_eq!(
            signer(&armored, b"hello\n", "file", &[Key::parse(public).unwrap()]),
            Ok(0)
        );
    }

    #[test]
    fn refuses_a_key_kept_under_a_passphrase_and_what_isnt_a_key() {
        let locked = FileSigner::parse(include_str!("testdata/locked_key"));
        assert_eq!(locked.err(), Some("is kept under a passphrase".into()));
        let public = FileSigner::parse(include_str!("testdata/host_key.pub"));
        assert_eq!(public.err(), Some("isn't an OpenSSH private key".into()));
    }

    #[test]
    fn says_which_listed_key_signed() {
        let (other, _) = hardware(1, USER_PRESENT, RELEASE);
        assert_eq!(signer(SHA512, RELEASE, NAMESPACE, &[other, key()]), Ok(1));
    }

    #[test]
    fn refuses_changed_bytes() {
        let changed = b"serial = 2\n";
        assert_eq!(
            signer(SHA512, changed, NAMESPACE, &[key()]),
            Err("doesn't match what was signed".into())
        );
    }

    #[test]
    fn refuses_another_namespace() {
        assert_eq!(
            signer(FILE, RELEASE, NAMESPACE, &[key()]),
            Err("was made for `file`, not `wrath-release`".into())
        );
    }

    #[test]
    fn refuses_a_key_not_listed() {
        let (other, _) = hardware(1, USER_PRESENT, RELEASE);
        assert_eq!(
            signer(SHA512, RELEASE, NAMESPACE, &[other]),
            Err("is by a key not listed".into())
        );
    }

    #[test]
    fn reads_a_hardware_key_that_was_touched() {
        let (key, armored) = hardware(2, USER_PRESENT, RELEASE);
        assert_eq!(signer(&armored, RELEASE, NAMESPACE, &[key]), Ok(0));
    }

    #[test]
    fn refuses_a_hardware_key_nobody_touched() {
        let (key, armored) = hardware(2, 0, RELEASE);
        assert_eq!(
            signer(&armored, RELEASE, NAMESPACE, &[key]),
            Err("was made without anyone touching the hardware key".into())
        );
    }

    #[test]
    fn refuses_a_hardware_signature_over_other_bytes() {
        let (key, armored) = hardware(2, USER_PRESENT, b"serial = 2\n");
        assert_eq!(
            signer(&armored, RELEASE, NAMESPACE, &[key]),
            Err("doesn't match what was signed".into())
        );
    }

    #[test]
    fn parses_hardware_keys_and_refuses_other_kinds() {
        let (key, _) = hardware(3, USER_PRESENT, RELEASE);
        let mut blob = Vec::new();
        for field in [SK_ED25519, &key.public, b"ssh:"] {
            put_string(&mut blob, field);
        }
        let line = format!("sk-ssh-ed25519@openssh.com {} alice", BASE64.encode(&blob));
        assert_eq!(Key::parse(&line), Ok(key));
        assert!(
            Key::parse(&line.replacen("sk-ssh-ed25519@openssh.com", "ssh-ed25519", 1)).is_err()
        );

        let mut rsa = Vec::new();
        put_string(&mut rsa, b"ssh-rsa");
        let refused = Key::parse(&format!("ssh-rsa {}", BASE64.encode(&rsa))).unwrap_err();
        assert!(
            refused.starts_with("ssh-rsa keys can't sign releases"),
            "{refused}"
        );
        assert!(Key::parse("not a key").is_err());
    }

    #[test]
    fn finds_each_signature_in_a_file() {
        let (_, hardware) = hardware(4, USER_PRESENT, RELEASE);
        let file = format!("{SHA512}{hardware}\n{SHA256}");
        let found = armored(&file);
        assert_eq!(found.len(), 3);
        assert_eq!(signer(found[2], RELEASE, NAMESPACE, &[key()]), Ok(0));
        assert!(armored("nothing here").is_empty());
    }
}
