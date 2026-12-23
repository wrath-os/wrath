//! Halts (decision 0072): small signed records beside a release that have machines pass it over.
//! `wrath release halt` writes one, and one listed key signs it.

use std::path::Path;
use std::process::ExitCode;

use toml_edit::{DocumentMut, Item};
use wrath_build::whole;

use super::accept::{Found, hash};
use super::make::{comment, read_release, sig_file};
use super::signature::{self, Key};

/// What a halt's signature is made for, so one can't pass for a release's or the other way round.
const NAMESPACE: &str = "wrath-halt";
/// The only format of halt wrath reads so far.
const FORMAT: i64 = 1;

/// A halt as found beside its release.
#[derive(Debug, Clone)]
pub(crate) struct HaltFile {
    pub record: Vec<u8>,
    /// Its `.sig` file, empty when there is none.
    pub signatures: String,
}

/// What a halt says: which release, by serial and the hash of its record, and why.
#[derive(Debug, PartialEq, Eq)]
struct Halt {
    serial: u64,
    release: String,
    why: String,
}

/// Whether a release's halt counts.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Who halted it and why, as `was halted by alice: it breaks etcd`.
    Halted(String),
    /// It has a halt that stops nothing, and why it doesn't.
    Ignored(String),
}

impl Halt {
    fn parse(text: &str) -> Result<Halt, String> {
        let doc: DocumentMut = text.parse().map_err(|_| "isn't TOML")?;
        let int = |key: &str| doc.get(key).and_then(Item::as_integer);
        let string = |key: &str| {
            doc.get(key)
                .and_then(Item::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("has no `{key}`"))
        };
        match int("format") {
            Some(FORMAT) => {}
            Some(other) => return Err(format!("is format {other}, which this wrath can't read")),
            None => return Err("has no `format`".into()),
        }
        let why = string("why")?;
        one_line(&why)?;
        Ok(Halt {
            serial: int("serial")
                .and_then(|n| u64::try_from(n).ok())
                .ok_or("has no `serial`")?,
            release: string("release")?,
            why,
        })
    }

    fn render(&self) -> String {
        format!(
            "format = {FORMAT}\nserial = {}\nrelease = {}\nwhy = {}\n",
            self.serial,
            toml_edit::Value::from(self.release.as_str()),
            toml_edit::Value::from(self.why.as_str()),
        )
    }
}

/// Refuses a reason that wouldn't show as one line where machines print it.
fn one_line(why: &str) -> Result<(), String> {
    if why.trim().is_empty() {
        return Err("says nothing of why".into());
    }
    if why.chars().any(char::is_control) {
        return Err("has a reason that isn't one line of text".into());
    }
    Ok(())
}

/// What the halt beside `found` means to a machine where the keys in `lines` may halt, or `None`
/// when there's no halt.
pub(crate) fn verdict(found: &Found, lines: &[&str]) -> Option<Verdict> {
    let file = found.halt.as_ref()?;
    Some(match read(file, found, lines) {
        Ok(halted) => Verdict::Halted(halted),
        Err(why) => Verdict::Ignored(format!("has a halt that stops nothing here: it {why}")),
    })
}

fn read(file: &HaltFile, found: &Found, lines: &[&str]) -> Result<String, String> {
    let (lines, keys): (Vec<&str>, Vec<Key>) = lines
        .iter()
        .filter_map(|line| Some((*line, Key::parse(line).ok()?)))
        .unzip();
    // Before anything in it is read, as anyone could have written it.
    let signers = signature::signers(&file.signatures, &file.record, NAMESPACE, &keys);
    let by = signers
        .first()
        .ok_or("is signed by no key that may halt releases")?;
    let halt = Halt::parse(&String::from_utf8_lossy(&file.record))?;
    if halt.serial != found.serial || halt.release != hash(&found.record) {
        return Err("names another release".into());
    }
    Ok(format!(
        "was halted by {}: {}",
        comment(lines[*by]),
        halt.why
    ))
}

/// Writes a halt of the release at `file` beside it, to sign and publish.
pub(crate) fn halt(file: &Path, why: &str) -> Result<ExitCode, String> {
    one_line(why).map_err(|e| format!("`--why` {e}"))?;
    let (record, release) = read_release(file)?;
    let path = file.with_extension("halt");
    if path.exists() {
        return Err(format!(
            "release {} has a halt already, {}\n\
             help: sign that one, or remove it first if nobody has",
            release.serial,
            path.display()
        ));
    }
    let halt = Halt {
        serial: release.serial,
        release: hash(&record),
        why: why.to_owned(),
    };
    whole::write(&path, halt.render()).map_err(|e| format!("{}: {e}", path.display()))?;
    println!(
        "wrote {}; sign it with\n  ssh-keygen -Y sign -n {NAMESPACE} -f KEY < {} >> {}\n\
         and publish both",
        path.display(),
        path.display(),
        sig_file(&path).display()
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;

    use super::super::record::tests::text;
    use super::super::signature::tests::FileKey;
    use super::*;

    /// A halt of the release in `record`, signed by `signers`.
    pub(crate) fn halted(serial: u64, record: &[u8], signers: &[&FileKey]) -> HaltFile {
        let halt = Halt {
            serial,
            release: hash(record),
            why: "it breaks etcd".into(),
        };
        let record = halt.render().into_bytes();
        let signatures = signers
            .iter()
            .map(|s| s.sign_in(NAMESPACE, &record))
            .collect();
        HaltFile { record, signatures }
    }

    fn release(halt: impl Fn(&[u8]) -> HaltFile) -> Found {
        let record = text(3, "2026-12-15T10:00:00Z").into_bytes();
        Found {
            serial: 3,
            halt: Some(halt(&record)),
            record,
            signatures: String::new(),
        }
    }

    fn ignored(found: &Found, lines: &[&str]) -> String {
        match verdict(found, lines) {
            Some(Verdict::Ignored(why)) => why,
            other => panic!("not ignored: {other:?}"),
        }
    }

    #[test]
    fn one_listed_key_is_enough() {
        let (alice, bob) = (FileKey::new(1), FileKey::new(2));
        let found = release(|record| halted(3, record, &[&alice]));
        let line = format!("{} alice", key_only(&alice));
        assert_eq!(
            verdict(&found, &[&bob.line(), &line]),
            Some(Verdict::Halted(
                "was halted by alice: it breaks etcd".into()
            ))
        );
    }

    /// The key's line without its comment.
    fn key_only(key: &FileKey) -> String {
        let line = key.line();
        line.split(' ').take(2).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn nobody_else_stops_anything() {
        let (alice, mallory) = (FileKey::new(1), FileKey::new(9));
        for signers in [&[][..], &[&mallory]] {
            let found = release(|record| halted(3, record, signers));
            assert!(ignored(&found, &[&alice.line()]).contains("signed by no key"));
        }
    }

    #[test]
    fn a_releases_signature_halts_nothing() {
        let ci = FileKey::new(1);
        let found = release(|record| {
            let mut file = halted(3, record, &[]);
            file.signatures = ci.sign(&file.record);
            file
        });
        assert!(ignored(&found, &[&ci.line()]).contains("signed by no key"));
    }

    #[test]
    fn a_halt_of_another_release_stops_nothing() {
        let ci = FileKey::new(1);
        for found in [
            release(|record| halted(2, record, &[&ci])),
            release(|_| halted(3, b"another record", &[&ci])),
        ] {
            assert!(ignored(&found, &[&ci.line()]).contains("names another release"));
        }
    }

    #[test]
    fn reads_what_it_writes_and_refuses_the_rest() {
        let halt = Halt {
            serial: 3,
            release: "sha256-abc".into(),
            why: "it \"breaks\" etcd".into(),
        };
        let text = halt.render();
        assert_eq!(Halt::parse(&text).unwrap(), halt);
        for (from, to, why) in [
            ("format = 1", "format = 2", "is format 2"),
            ("serial = 3", "serial = -3", "has no `serial`"),
            ("release = ", "other = ", "has no `release`"),
            ("why = ", "because = ", "has no `why`"),
            ("'it \"breaks\" etcd'", r#""\u001b[2J""#, "isn't one line"),
        ] {
            let error = Halt::parse(&text.replace(from, to)).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
    }

    #[test]
    fn writes_one_halt_beside_the_release() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("3.toml");
        let record = text(3, "2026-12-15T10:00:00Z");
        fs::write(&file, &record).unwrap();
        for bad in ["", " ", "two\nlines"] {
            assert!(super::halt(&file, bad).unwrap_err().starts_with("`--why` "));
        }
        super::halt(&file, "it breaks etcd").unwrap();
        let written = fs::read_to_string(dir.path().join("3.halt")).unwrap();
        let halt = Halt::parse(&written).unwrap();
        assert_eq!((halt.serial, halt.release), (3, hash(record.as_bytes())));
        let error = super::halt(&file, "again").unwrap_err();
        assert!(error.contains("has a halt already"), "{error}");
    }
}
