//! The cluster's authorities, and the certificates they sign. Those a control plane makes for its
//! own parts are kept while they say what's wanted, come from the authority and have a month or
//! more left; otherwise they're made again, with a new key. A node's own certificate is for a key
//! that never leaves it.

use std::net::IpAddr;
use std::ops::Range;
use std::path::Path;

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, PublicKeyData, SanType,
    SubjectPublicKeyInfo,
};
use time::{Duration, OffsetDateTime};
use wrath_whole::replace;
use x509_parser::certificate::X509Certificate;
use x509_parser::pem::parse_x509_pem;

/// A certificate authority: its certificate and key, as PEM.
pub struct Authority {
    pub crt: String,
    pub key: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Usage {
    Server,
    Client,
    Both,
}

impl Usage {
    fn purposes(self) -> Vec<ExtendedKeyUsagePurpose> {
        match self {
            Usage::Server => vec![ExtendedKeyUsagePurpose::ServerAuth],
            Usage::Client => vec![ExtendedKeyUsagePurpose::ClientAuth],
            Usage::Both => {
                vec![
                    ExtendedKeyUsagePurpose::ServerAuth,
                    ExtendedKeyUsagePurpose::ClientAuth,
                ]
            }
        }
    }

    fn word(self) -> &'static str {
        match self {
            Usage::Server => "server",
            Usage::Client => "client",
            Usage::Both => "server,client",
        }
    }
}

/// What a certificate says: its subject's organization and common name, what it's for, and the
/// names and addresses it's good for.
pub struct Wanted<'a> {
    pub organization: Option<&'a str>,
    pub name: &'a str,
    pub usage: Usage,
    pub names: &'a [String],
}

impl<'a> Wanted<'a> {
    pub fn server(name: &'a str, names: &'a [String]) -> Self {
        Self {
            organization: None,
            name,
            usage: Usage::Server,
            names,
        }
    }

    pub fn client(name: &'a str) -> Self {
        Self {
            organization: None,
            name,
            usage: Usage::Client,
            names: &[],
        }
    }
}

impl Wanted<'_> {
    /// A line that changes whenever what the certificate should say does.
    fn line(&self, authority: &Authority) -> String {
        format!(
            "{} {} {} {} {}",
            self.organization.unwrap_or("-"),
            self.name,
            self.usage.word(),
            self.names.join(","),
            fingerprint(&authority.crt),
        )
    }
}

/// Makes `NAME.crt` and `NAME.key` in `dir` unless those there will do. Says whether it made them.
pub fn certificate(
    dir: &Path,
    name: &str,
    authority: &Authority,
    wanted: &Wanted,
    now: OffsetDateTime,
) -> Result<bool, String> {
    let crt = dir.join(format!("{name}.crt"));
    let key = dir.join(format!("{name}.key"));
    let said = dir.join(format!("{name}.wanted"));
    let line = wanted.line(authority);
    if std::fs::read_to_string(&said).is_ok_and(|was| was == line)
        && good(&crt, authority, now + Duration::days(30))
    {
        return Ok(false);
    }
    let (pem, private) = make(authority, wanted, now)?;
    let at = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    replace(&key, private, 0o600).map_err(|e| at(&key, e))?;
    replace(&crt, pem, 0o600).map_err(|e| at(&crt, e))?;
    replace(&said, line, 0o600).map_err(|e| at(&said, e))?;
    Ok(true)
}

/// A new key, and a year's certificate for it from `authority`.
fn make(
    authority: &Authority,
    wanted: &Wanted,
    now: OffsetDateTime,
) -> Result<(String, String), String> {
    let bad = |e: rcgen::Error| format!("making the certificate for {}: {e}", wanted.name);
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(bad)?;
    let pem = sign(authority, wanted, &key, now..now + Duration::days(365))?;
    Ok((pem, key.serialize_pem()))
}

/// A certificate from `authority` for `key`, holding `during`, from an hour before it begins for
/// a peer whose clock is behind.
fn sign(
    authority: &Authority,
    wanted: &Wanted,
    key: &impl PublicKeyData,
    during: Range<OffsetDateTime>,
) -> Result<String, String> {
    let bad = |e: rcgen::Error| format!("making the certificate for {}: {e}", wanted.name);
    let signer = KeyPair::from_pem(&authority.key).map_err(bad)?;
    let issuer = Issuer::from_ca_cert_pem(&authority.crt, signer).map_err(bad)?;
    let mut params = CertificateParams::default();
    let mut subject = DistinguishedName::new();
    if let Some(organization) = wanted.organization {
        subject.push(DnType::OrganizationName, organization);
    }
    subject.push(DnType::CommonName, wanted.name);
    params.distinguished_name = subject;
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = wanted.usage.purposes();
    params.use_authority_key_identifier_extension = true;
    params.not_before = during.start - Duration::hours(1);
    params.not_after = during.end;
    params.subject_alt_names = wanted
        .names
        .iter()
        .map(|name| match name.parse::<IpAddr>() {
            Ok(address) => Ok(SanType::IpAddress(address)),
            Err(_) => name.clone().try_into().map(SanType::DnsName),
        })
        .collect::<Result<_, _>>()
        .map_err(bad)?;
    Ok(params.signed_by(key, &issuer).map_err(bad)?.pem())
}

/// Whether the certificate at `path` comes from `authority` and still holds at `until`.
fn good(path: &Path, authority: &Authority, until: OffsetDateTime) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    issued(&text, &authority.crt, |certificate| {
        certificate.validity().not_after.timestamp() > until.unix_timestamp()
    })
}

/// Whether the certificate `crt` comes from the authority whose certificate is `ca`, and `holds`.
fn issued(crt: &str, ca: &str, holds: impl FnOnce(&X509Certificate) -> bool) -> bool {
    let (Ok((_, pem)), Ok((_, ca))) = (
        parse_x509_pem(crt.as_bytes()),
        parse_x509_pem(ca.as_bytes()),
    ) else {
        return false;
    };
    let (Ok(certificate), Ok(ca)) = (pem.parse_x509(), ca.parse_x509()) else {
        return false;
    };
    certificate.verify_signature(Some(ca.public_key())).is_ok() && holds(&certificate)
}

/// Whether `crt` comes from the authority whose certificate is `ca`.
pub fn comes_from(crt: &str, ca: &str) -> bool {
    issued(crt, ca, |_| true)
}

/// Whether `crt` comes from the authority whose certificate is `ca`, and is for the private key
/// `key`.
pub fn issued_for(crt: &str, ca: &str, key: &str) -> bool {
    let Ok(key) = KeyPair::from_pem(key) else {
        return false;
    };
    issued(crt, ca, |certificate| {
        certificate.public_key().raw == key.subject_public_key_info()
    })
}

/// A new private key, as PEM.
pub fn new_key() -> Result<String, String> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| format!("a key: {e}"))?;
    Ok(key.serialize_pem())
}

/// The public half of the private key `key`, as PEM.
pub fn public_key(key: &str) -> Result<String, String> {
    let key = KeyPair::from_pem(key).map_err(|e| format!("a key: {e}"))?;
    Ok(key.public_key_pem())
}

/// A new authority for 20 years, named `name`.
pub fn authority(name: &str, now: OffsetDateTime) -> Result<Authority, String> {
    let bad = |e: rcgen::Error| format!("making the authority {name}: {e}");
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(bad)?;
    let mut params = CertificateParams::default();
    params.distinguished_name.push(DnType::CommonName, name);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
    ];
    params.not_before = now;
    params.not_after = now + Duration::days(7300);
    let crt = params.self_signed(&key).map_err(bad)?;
    Ok(Authority {
        crt: crt.pem(),
        key: key.serialize_pem(),
    })
}

/// A node's certificate for the public key `public`, from the cluster's authority. It ends in 30
/// days, as it can't be revoked, and the kubelet renews it well before.
pub fn node_certificate(
    name: &str,
    public: &str,
    authority: &Authority,
    now: OffsetDateTime,
) -> Result<String, String> {
    let public = SubjectPublicKeyInfo::from_pem(public)
        .map_err(|e| format!("the key for {name} isn't a public key: {e}"))?;
    let node = format!("system:node:{name}");
    let wanted = Wanted {
        organization: Some("system:nodes"),
        ..Wanted::client(&node)
    };
    sign(authority, &wanted, &public, now..now + Duration::days(30))
}

/// When the certificate in `pem` begins to hold.
pub fn begins(pem: &str) -> Result<OffsetDateTime, String> {
    let bad = || "the cluster's authority isn't a certificate".to_owned();
    let (_, pem) = parse_x509_pem(pem.as_bytes()).map_err(|_| bad())?;
    let certificate = pem.parse_x509().map_err(|_| bad())?;
    OffsetDateTime::from_unix_timestamp(certificate.validity().not_before.timestamp())
        .map_err(|_| bad())
}

/// Stands for the authority's certificate in a `.wanted` line, so a new authority makes every
/// certificate again.
fn fingerprint(pem: &str) -> String {
    blake3::hash(pem.as_bytes()).to_hex()[..16].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authority(name: &str) -> Authority {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let crt = params.self_signed(&key).unwrap();
        Authority {
            crt: crt.pem(),
            key: key.serialize_pem(),
        }
    }

    fn api(names: &[String]) -> Wanted<'_> {
        Wanted {
            organization: None,
            name: "kube-apiserver",
            usage: Usage::Server,
            names,
        }
    }

    #[test]
    fn one_that_will_do_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let ca = authority("prod");
        let names = vec!["kubernetes".to_owned(), "10.96.0.1".to_owned()];
        let now = OffsetDateTime::now_utc();
        assert!(certificate(dir.path(), "api", &ca, &api(&names), now).unwrap());
        let first = std::fs::read_to_string(dir.path().join("api.crt")).unwrap();
        assert!(!certificate(dir.path(), "api", &ca, &api(&names), now).unwrap());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("api.crt")).unwrap(),
            first
        );
    }

    #[test]
    fn it_is_made_again_for_other_names_another_authority_or_when_it_ends_soon() {
        let dir = tempfile::tempdir().unwrap();
        let ca = authority("prod");
        let names = vec!["kubernetes".to_owned()];
        let now = OffsetDateTime::now_utc();
        certificate(dir.path(), "api", &ca, &api(&names), now).unwrap();
        let more = vec!["kubernetes".to_owned(), "10.0.0.1".to_owned()];
        assert!(certificate(dir.path(), "api", &ca, &api(&more), now).unwrap());
        assert!(certificate(dir.path(), "api", &authority("other"), &api(&more), now).unwrap());
        let later = now + Duration::days(340);
        assert!(certificate(dir.path(), "api", &ca, &api(&more), later).unwrap());
    }

    #[test]
    fn it_says_what_it_was_made_for() {
        let dir = tempfile::tempdir().unwrap();
        let ca = authority("prod");
        let names = vec!["kubernetes".to_owned(), "10.96.0.1".to_owned()];
        let wanted = Wanted {
            organization: Some("system:masters"),
            name: "wrath:cp1",
            usage: Usage::Client,
            names: &names,
        };
        certificate(dir.path(), "admin", &ca, &wanted, OffsetDateTime::now_utc()).unwrap();
        let text = std::fs::read(dir.path().join("admin.crt")).unwrap();
        let (_, pem) = parse_x509_pem(&text).unwrap();
        let made = pem.parse_x509().unwrap();
        let subject = made.subject().to_string();
        assert!(subject.contains("O=system:masters") && subject.contains("CN=wrath:cp1"));
        assert!(good(
            &dir.path().join("admin.crt"),
            &ca,
            OffsetDateTime::now_utc()
        ));
        let sans = made
            .subject_alternative_name()
            .unwrap()
            .unwrap()
            .value
            .general_names
            .len();
        assert_eq!(sans, 2);
    }
}
