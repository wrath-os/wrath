//! Caches: part of the configuration's frame, read while loading like `[sources]`. Only a
//! system trusts keys.

use crate::caches::PUBLIC;
use crate::{ConfigKind, Input, MemFs, Sources, evaluate};

use super::{err, ok, schema};

/// What the test schema needs of any configuration.
const HOST: &str = "[system]\nhostname = \"dev\"\n\n";

const KEY: &str = "home:a8bff5ac710872c25c1abc215d0f4b608ff18866c23b71066069e9f1d0cc7501";

/// The caches a configuration declares, beside the public one.
fn caches(evaluation: &crate::Evaluation) -> Vec<String> {
    evaluation
        .declared_caches()
        .iter()
        .filter(|(name, _)| *name != PUBLIC)
        .map(|(name, cache)| format!("{name} {} {:?}", cache.url, cache.keys))
        .collect()
}

#[test]
fn a_system_lists_caches_in_any_local_file_with_the_keys_it_trusts() {
    let evaluation = ok(&[
        (
            "system.toml",
            &format!(
                "[system]\nhostname = \"box\"\n\n[caches.home]\nurl = \"https://cache.lan\"\n\
                 keys = [\"{KEY}\"]\n"
            ),
        ),
        ("services/ci.toml", "[caches.ci]\nurl = \"/srv/cache\"\n"),
    ]);
    assert_eq!(
        caches(&evaluation),
        [
            "ci /srv/cache []".to_owned(),
            format!("home https://cache.lan [\"{KEY}\"]"),
        ]
    );
}

fn eval_project(files: &[(&str, &str)]) -> Result<crate::Evaluation, String> {
    evaluate(Input {
        sources: Sources::default(),
        config: &MemFs::new(files.iter().copied()),
        kind: ConfigKind::Project,
        user: None,
        role: None,
        hardware: None,
        schema: schema(),
        modules: &[],
    })
    .map_err(|e| e.to_string())
}

#[test]
fn a_project_lists_a_cache_by_its_url_and_trusts_no_keys() {
    let evaluation = eval_project(&[(
        "wrath.toml",
        &format!("{HOST}[caches.team]\nurl = \"https://c.example\"\n"),
    )])
    .unwrap();
    assert_eq!(caches(&evaluation), ["team https://c.example []"]);

    let error = eval_project(&[(
        "wrath.toml",
        &format!("{HOST}[caches.team]\nurl = \"https://c.example\"\nkeys = [\"{KEY}\"]\n"),
    )])
    .unwrap_err();
    insta::assert_snapshot!(error, @r#"
    error: only a system's configuration trusts a cache's keys
     --> wrath.toml:6:8
      |
    6 | keys = ["home:a8bff5ac710872c25c1abc215d0f4b608ff18866c23b71066069e9f1d0cc7501"]
      |        ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ trusted here
      = help: list the cache with its `url` alone; what it holds is fetched when the machine's own configuration trusts a key that signed it
    "#);
}

#[test]
fn error_bad_caches() {
    insta::assert_snapshot!(err(&[
        (
            "system.toml",
            "[system]\nhostname = \"box\"\n\n[caches.none]\n\n[caches.bad]\nurl = 3\n\n\
             [caches.typo]\nurl = \"/c\"\nkey = []\n\n[caches.short]\nurl = \"/c\"\n\
             keys = [\"home:abc\"]\n\n[caches.home]\nurl = \"/c\"\n",
        ),
        (
            "services/other.toml",
            "[caches.home]\nurl = \"/elsewhere\"\n"
        ),
        ("services/flat.toml", "caches = \"/c\"\n"),
        (
            "services/s3.toml",
            "[caches.bucket]\nurl = \"s3://bucket\"\n"
        ),
        (
            "services/off.toml",
            "[caches]\nwrath = false\nhome = false\n"
        ),
        ("services/mirror.toml", "[caches.wrath]\nurl = \"/m\"\n"),
    ]));
}

#[test]
fn caches_are_read_before_anything_is_evaluated() {
    let fs = MemFs::new([
        (
            "system.toml",
            "[system]\nhostname = \"box\"\n\n[caches.home]\nurl = \"https://cache.lan\"\n",
        ),
        ("services/ci.toml", "[caches.ci]\nurl = \"/srv/cache\"\n"),
    ]);
    let declared = crate::declared_caches(&fs, None);
    let urls: Vec<(&str, &str)> = declared
        .iter()
        .filter(|(name, _)| *name != PUBLIC)
        .map(|(name, cache)| (name.as_str(), cache.url.as_str()))
        .collect();
    assert_eq!(urls, [("ci", "/srv/cache"), ("home", "https://cache.lan")]);
}

#[test]
fn every_configuration_fetches_from_the_public_cache_unless_it_says_otherwise() {
    let public = |files: &[(&str, &str)]| {
        let cache = ok(files).declared_caches().get(PUBLIC).cloned();
        cache.map(|cache| (cache.url, cache.keys.len()))
    };
    let system = |caches: &str| format!("[system]\nhostname = \"box\"\n\n{caches}");
    assert_eq!(
        public(&[("system.toml", &system(""))]),
        Some(("https://cache.wrath.build".to_owned(), 1))
    );
    assert_eq!(
        public(&[(
            "system.toml",
            &system("[caches.wrath]\nurl = \"https://mirror.lan\"\n")
        )]),
        Some(("https://mirror.lan".to_owned(), 0))
    );
    assert_eq!(
        public(&[("system.toml", &system("[caches]\nwrath = false\n"))]),
        None
    );
    let project = eval_project(&[("wrath.toml", HOST)]).unwrap();
    assert_eq!(project.declared_caches()[PUBLIC].keys.len(), 1);
}

#[test]
fn why_says_which_caches_a_configuration_uses_and_where_each_comes_from() {
    let evaluation = ok(&[(
        "system.toml",
        &format!(
            "[system]\nhostname = \"box\"\n\n[caches.home]\nurl = \"https://cache.lan\"\n\
             keys = [\"{KEY}\"]\n"
        ),
    )]);
    let explain = |name| crate::explain_caches(&evaluation, name);
    insta::assert_snapshot!(explain(None).unwrap(), @r#"
    caches.home = "https://cache.lan"
      trusts home:a8bff5ac710872c25c1abc215d0f4b608ff18866c23b71066069e9f1d0cc7501
      set at system.toml:4:1
    caches.wrath = "https://cache.wrath.build"
      trusts wrath-1:793b2ee271f76e8012a4a25411e9e9a09a432787ee0f693d5d34cfa204b3ba45
      built into wrath: `[caches.wrath]` replaces it, `wrath = false` turns it off
    "#);
    assert!(explain(Some("home")).unwrap().starts_with("caches.home ="));
    assert_eq!(
        explain(Some("lan")).unwrap_err(),
        "no cache `lan`; there's home, wrath"
    );

    let off = ok(&[(
        "system.toml",
        "[system]\nhostname = \"box\"\n\n[caches]\nwrath = false\n",
    )]);
    let explain = |name| crate::explain_caches(&off, name);
    assert_eq!(
        explain(None).unwrap(),
        "the public cache, `wrath`, is turned off\n"
    );
    assert_eq!(
        explain(Some("wrath")).unwrap_err(),
        "the public cache, `wrath`, is turned off"
    );
    assert_eq!(
        explain(Some("lan")).unwrap_err(),
        "no cache `lan`: the configuration fetches from none"
    );
}
